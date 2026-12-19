//! 直播间封面 / 主播头像的抓取与落盘。
//!
//! 页面直接 `<img src="https://i0.hdslb.com/...">` 会带上 biliup 自己的 Referer，
//! B 站等图片 CDN 对站外 Referer 返回 403，所以都由服务端以直播间页面地址作 Referer 去取。
//! 封面每场直播都可能换，按主播保存最近有效图片，离线和重启后仍可读取；
//! 头像几乎不变，开播时下载一次存到 `data/avatar/`，地址变了才重新下载。

use axum::http::{HeaderValue, header};
use bytes::Bytes;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::io::Cursor;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::{info, warn};

/// 单张图片上限；封面 / 头像通常几十到几百 KB，超出的不缓存、不落盘、不转发
pub const MAX_IMAGE_BYTES: usize = 4 * 1024 * 1024;
const FETCH_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_REDIRECT_HOPS: usize = 5;
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0 Safari/537.36";
/// 头像落盘目录，与 `use_live_cover` 的 `data/cover` 并列
const AVATAR_DIR: &str = "data/avatar";
const ROOM_COVER_DIR: &str = "data/room-cover";
const COVER_TTL: Duration = Duration::from_secs(300);
static THUMBNAIL_SLOTS: LazyLock<std::sync::Arc<tokio::sync::Semaphore>> =
    LazyLock::new(|| std::sync::Arc::new(tokio::sync::Semaphore::new(2)));

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveImage {
    Cover,
    Avatar,
}

impl LiveImage {
    pub fn label(self) -> &'static str {
        match self {
            LiveImage::Cover => "封面",
            LiveImage::Avatar => "头像",
        }
    }

    /// B 站图片 CDN 的缩放后缀（`@宽w_高h_1c` = 等比裁切填满）。
    /// 卡片上的封面按 16:9 缩略图显示，头像只有 22px，用不到原图。
    fn bfs_size_suffix(self) -> &'static str {
        match self {
            LiveImage::Cover => "@480w_270h_1c.jpg",
            LiveImage::Avatar => "@64w_64h_1c.jpg",
        }
    }
}

/// 向上游请求时实际使用的地址。
///
/// B 站的 `*.hdslb.com` 原图可能有上千万像素、几 MB（实测 11520×8640、4 MB），
/// 直接转发给页面既慢又占缓存，借 CDN 的缩放后缀取一张缩略图；已经带后缀的地址不再处理。
/// 其它平台原样使用。
pub fn upstream_url(url: &str, kind: LiveImage) -> String {
    let is_bfs = url::Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(|host| host.ends_with(".hdslb.com")))
        .unwrap_or(false);
    if is_bfs && !url.contains('@') && !url.contains('?') {
        format!("{url}{}", kind.bfs_size_suffix())
    } else {
        url.to_string()
    }
}

/// 判定 IP 是否属于可直连的公网单播地址（拒绝环回、私网、链路本地 169.254.0.0/16、CGNAT、未指定、多播及保留网段）。
pub(crate) fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            let [a, b, c, _] = v.octets();
            !(v.is_private()
                || v.is_loopback()
                || v.is_link_local()
                || v.is_unspecified()
                || v.is_broadcast()
                || v.is_documentation()
                || v.is_multicast()
                || a == 0
                || a >= 240
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && (18..20).contains(&b)))
        }
        IpAddr::V6(v) => {
            if let Some(v4) = v.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(v4));
            }
            let s = v.segments();
            (s[0] & 0xe000) == 0x2000
                && s[0] != 0x2002
                && !(s[0] == 0x2001 && (s[1] == 0 || s[1] == 0x0db8))
        }
    }
}

pub(crate) fn is_disallowed_hostname(host: &str) -> bool {
    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    lower.is_empty()
        || lower == "localhost"
        || lower.ends_with(".localhost")
        || lower == "local"
        || lower.ends_with(".local")
        || lower == "invalid"
        || lower.ends_with(".invalid")
        || lower == "internal"
        || lower.ends_with(".internal")
}

/// 校验 HTTP(S) URL 语法及字面量主机地址（拒绝非 http/https、内嵌凭据、本机域名与私网/保留 IP 字面量）。
pub(crate) fn validate_public_http_url(raw: &str) -> Result<url::Url, String> {
    let url = url::Url::parse(raw).map_err(|_| "请求地址格式无效".to_string())?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("仅支持 http 或 https 协议地址".to_string());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("请求地址不允许包含用户凭据".to_string());
    }
    if url.port_or_known_default().is_none() {
        return Err("请求地址端口无效".to_string());
    }
    match url.host() {
        None => return Err("请求地址缺少主机名".to_string()),
        Some(url::Host::Ipv4(v4)) => {
            if !is_public_ip(IpAddr::V4(v4)) {
                return Err("地址不能指向本机、内网或保留网络".to_string());
            }
        }
        Some(url::Host::Ipv6(v6)) => {
            if !is_public_ip(IpAddr::V6(v6)) {
                return Err("地址不能指向本机、内网或保留网络".to_string());
            }
        }
        Some(url::Host::Domain(domain)) => {
            if let Ok(ip) = domain.parse::<IpAddr>()
                && !is_public_ip(ip)
            {
                return Err("地址不能指向本机、内网或保留网络".to_string());
            }
            if is_disallowed_hostname(domain) {
                return Err("地址不能指向本机、内网或保留网络".to_string());
            }
        }
    }
    Ok(url)
}

#[cfg(test)]
type TestEndpointMap = std::collections::HashMap<(String, u16), SocketAddr>;
#[cfg(test)]
type TestDnsMap = std::collections::HashMap<(String, u16), Vec<IpAddr>>;

#[cfg(test)]
static TEST_PUBLIC_ENDPOINTS: LazyLock<std::sync::Mutex<TestEndpointMap>> =
    LazyLock::new(Default::default);
#[cfg(test)]
static TEST_DNS_RECORDS: LazyLock<std::sync::Mutex<TestDnsMap>> = LazyLock::new(Default::default);
#[cfg(test)]
static NEXT_TEST_HOST_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);

#[cfg(test)]
pub(crate) fn register_test_public_origin(addr: SocketAddr) -> String {
    let id = NEXT_TEST_HOST_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let host = format!("public-mock-{id}.example");
    TEST_PUBLIC_ENDPOINTS
        .lock()
        .unwrap()
        .insert((host.clone(), addr.port()), addr);
    format!("http://{host}:{}", addr.port())
}

#[cfg(test)]
pub(crate) fn register_test_dns_records(host: &str, port: u16, ips: Vec<IpAddr>) {
    TEST_DNS_RECORDS
        .lock()
        .unwrap()
        .insert((host.to_ascii_lowercase(), port), ips);
}

async fn resolve_public_addrs(host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        if !is_public_ip(ip) {
            return Err("地址不能指向本机、内网或保留网络".to_string());
        }
        return Ok(vec![SocketAddr::new(ip, port)]);
    }

    if is_disallowed_hostname(host) {
        return Err("地址不能指向本机、内网或保留网络".to_string());
    }

    #[cfg(test)]
    {
        let key = (host.to_ascii_lowercase(), port);
        if let Some(&addr) = TEST_PUBLIC_ENDPOINTS.lock().unwrap().get(&key) {
            return Ok(vec![addr]);
        }
        if let Some(ips) = TEST_DNS_RECORDS.lock().unwrap().get(&key).cloned() {
            if ips.is_empty() || ips.iter().any(|&ip| !is_public_ip(ip)) {
                return Err("地址解析结果包含本机、内网或保留网络 IP".to_string());
            }
            return Ok(ips
                .into_iter()
                .map(|ip| SocketAddr::new(ip, port))
                .collect());
        }
    }

    let resolved: Vec<SocketAddr> =
        tokio::time::timeout(FETCH_TIMEOUT, tokio::net::lookup_host((host, port)))
            .await
            .map_err(|_| "DNS 解析超时".to_string())?
            .map_err(|_| "无法解析上游主机地址".to_string())?
            .collect();

    if resolved.is_empty() || resolved.iter().any(|addr| !is_public_ip(addr.ip())) {
        return Err("地址解析结果包含本机、内网或保留网络 IP".to_string());
    }

    Ok(resolved)
}

/// 发送防 DNS 重绑定与防内网重定向的公网 HTTP(S) GET 请求（最多手动校验 5 跳重定向）。
pub(crate) async fn send_public_get(raw: &str, referer: &str) -> Result<reqwest::Response, String> {
    let mut current = validate_public_http_url(raw)?;
    let mut current_referer = HeaderValue::from_str(referer).ok();

    for hop in 0..=MAX_REDIRECT_HOPS {
        let host = current
            .host_str()
            .ok_or_else(|| "请求地址无效".to_string())?
            .trim_matches(['[', ']'])
            .to_owned();
        let port = current
            .port_or_known_default()
            .ok_or_else(|| "请求地址端口无效".to_string())?;

        let addresses = resolve_public_addrs(&host, port).await?;

        let client = Client::builder()
            .no_proxy()
            .user_agent(USER_AGENT)
            .redirect(reqwest::redirect::Policy::none())
            .resolve_to_addrs(&host, &addresses)
            .connect_timeout(FETCH_TIMEOUT)
            .timeout(FETCH_TIMEOUT)
            .build()
            .map_err(|e| format!("初始化 HTTP 客户端失败: {e}"))?;

        let mut request = client.get(current.clone());
        if let Some(ref value) = current_referer {
            request = request.header(header::REFERER, value.clone());
        }

        let response = tokio::time::timeout(FETCH_TIMEOUT, request.send())
            .await
            .map_err(|_| "请求上游超时".to_string())?
            .map_err(|e| e.without_url().to_string())?;

        if response.status().is_redirection() {
            if hop >= MAX_REDIRECT_HOPS {
                return Err("上游重定向次数过多".to_string());
            }
            let location = response
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| "上游重定向缺少有效 Location".to_string())?;
            let next_url = current
                .join(location)
                .map_err(|_| "上游重定向地址无效".to_string())?;
            let validated = validate_public_http_url(next_url.as_str())?;
            if current.scheme() == "https" && validated.scheme() == "http" {
                current_referer = None;
            }
            current = validated;
            continue;
        }

        return Ok(response);
    }

    Err("上游重定向次数过多".to_string())
}

/// 图片抓取用的 HTTP 客户端：浏览器 UA、禁用自动重定向、15 秒总超时
pub fn image_client() -> Client {
    Client::builder()
        .no_proxy()
        .user_agent(USER_AGENT)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(FETCH_TIMEOUT)
        .timeout(FETCH_TIMEOUT)
        .build()
        .expect("reqwest client for live images")
}

#[derive(Debug, Clone)]
pub struct FetchedImage {
    pub content_type: String,
    pub body: Bytes,
}

fn thumbnail(image: FetchedImage, kind: LiveImage) -> FetchedImage {
    let converted = (|| -> Result<Vec<u8>, image::ImageError> {
        let mut reader = image::ImageReader::new(Cursor::new(&image.body)).with_guessed_format()?;
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(64 * 1024 * 1024);
        limits.max_image_width = Some(16_384);
        limits.max_image_height = Some(16_384);
        reader.limits(limits);
        let decoded = reader.decode()?;
        let (width, height) = match kind {
            LiveImage::Cover => (480, 270),
            LiveImage::Avatar => (64, 64),
        };
        let resized = if decoded.width() > width || decoded.height() > height {
            decoded.thumbnail(width, height).to_rgb8()
        } else {
            decoded.to_rgb8()
        };
        let mut output = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut output, 70)
            .encode_image(&resized)?;
        Ok(output)
    })();
    match converted {
        Ok(bytes) => FetchedImage {
            content_type: "image/jpeg".into(),
            body: Bytes::from(bytes),
        },
        // Some platform formats (notably AVIF without a native decoder) are already compact.
        // Retain compatibility and cache this result instead of retrying conversion on every poll.
        Err(_) => image,
    }
}

/// 带 Referer 拉一张图。拦截私网/环回/重定向 SSRF，非 2xx、超过大小上限、上游不是图片都算失败。
pub async fn fetch_image(
    _client: &Client,
    url: &str,
    referer: &str,
) -> Result<FetchedImage, String> {
    let mut response = send_public_get(url, referer).await?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("上游返回 {status}"));
    }
    if response
        .content_length()
        .is_some_and(|len| len > MAX_IMAGE_BYTES as u64)
    {
        return Err(format!("图片超过 {MAX_IMAGE_BYTES} 字节"));
    }
    let upstream_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.to_string());
    let mut body = Vec::new();
    while let Some(chunk) = tokio::time::timeout(FETCH_TIMEOUT, response.chunk())
        .await
        .map_err(|_| "读取图片响应超时".to_string())?
        .map_err(|e| e.without_url().to_string())?
    {
        if body.len().saturating_add(chunk.len()) > MAX_IMAGE_BYTES {
            return Err(format!("图片超过 {MAX_IMAGE_BYTES} 字节"));
        }
        body.extend_from_slice(&chunk);
    }
    let content_type = image_content_type(upstream_type.as_deref(), &body)
        .ok_or_else(|| "上游返回的不是图片".to_string())?;
    Ok(FetchedImage {
        content_type,
        body: Bytes::from(body),
    })
}

/// 上游标了 `image/*` 就用上游的；否则按文件头识别常见格式，都认不出就拒绝。
pub fn image_content_type(upstream: Option<&str>, body: &[u8]) -> Option<String> {
    if let Some(upstream) = upstream {
        let essence = upstream.split(';').next().unwrap_or_default().trim();
        if essence.starts_with("image/") {
            return Some(essence.to_string());
        }
    }
    sniff_image_type(body).map(str::to_string)
}

fn sniff_image_type(body: &[u8]) -> Option<&'static str> {
    if body.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if body.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else if body.starts_with(b"GIF87a") || body.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if body.len() >= 12 && &body[0..4] == b"RIFF" && &body[8..12] == b"WEBP" {
        Some("image/webp")
    } else if body.len() >= 12 && &body[4..8] == b"ftyp" && &body[8..12] == b"avif" {
        Some("image/avif")
    } else {
        None
    }
}

/// 文件扩展名按 Content-Type 定，认不出的存成 `.img`（响应时仍按记录的 Content-Type 返回）
fn extension_for(content_type: &str) -> &'static str {
    match content_type {
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/avif" => "avif",
        _ => "img",
    }
}

/// 已落盘的头像：图片文件旁有一份同名 `.json` 记录来源地址与类型，
/// 服务重启后据此判断要不要重新下载。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredAvatar {
    /// 平台给的原始地址（不含 B 站缩放后缀），变了才重新下载
    pub url: String,
    pub content_type: String,
    /// 图片文件名（相对头像目录）
    pub file: String,
}

/// 主播头像的本地存储：`<dir>/<主播 id>.<ext>` + `<dir>/<主播 id>.json`。
pub struct AvatarStore {
    dir: PathBuf,
    client: Client,
    /// Same-room writes stay serialized; unrelated rooms share four bounded download lanes.
    write_locks: [Mutex<()>; 4],
    kind: LiveImage,
    thumbnail_locks: [Mutex<()>; 4],
}

/// 进程内共用的头像存储，录制流程与 Web 接口都用它。
pub fn avatar_store() -> &'static AvatarStore {
    static STORE: LazyLock<AvatarStore> = LazyLock::new(|| AvatarStore::new(AVATAR_DIR));
    &STORE
}

/// 封面与头像共用落盘协议，但封面同一 URL 也定期刷新（部分 CDN 地址不随开播变化）。
pub fn cover_store() -> &'static AvatarStore {
    static STORE: LazyLock<AvatarStore> = LazyLock::new(|| {
        let mut store = AvatarStore::new(ROOM_COVER_DIR);
        store.kind = LiveImage::Cover;
        store
    });
    &STORE
}

impl AvatarStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            client: image_client(),
            write_locks: std::array::from_fn(|_| Mutex::new(())),
            kind: LiveImage::Avatar,
            thumbnail_locks: std::array::from_fn(|_| Mutex::new(())),
        }
    }

    fn meta_path(&self, id: i64) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    /// 已落盘且文件确实存在的头像。
    pub async fn load(&self, id: i64) -> Option<StoredAvatar> {
        let text = tokio::fs::read_to_string(self.meta_path(id)).await.ok()?;
        let stored: StoredAvatar = serde_json::from_str(&text).ok()?;
        tokio::fs::metadata(self.dir.join(&stored.file))
            .await
            .ok()
            .filter(|meta| meta.is_file())?;
        Some(stored)
    }

    pub fn image_path(&self, stored: &StoredAvatar) -> PathBuf {
        self.dir.join(&stored.file)
    }

    async fn is_current(&self, id: i64, stored: &StoredAvatar, url: &str) -> bool {
        if stored.url != url {
            return false;
        }
        if self.kind == LiveImage::Avatar {
            return true;
        }
        tokio::fs::metadata(self.meta_path(id))
            .await
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|elapsed| elapsed < COVER_TTL)
    }

    /// 确保本地有 `url` 对应的头像：已存且地址相同就直接用；否则带 Referer 下载后写盘。
    /// 下载失败时返回错误，磁盘上的旧文件原样保留。
    pub async fn ensure(&self, id: i64, url: &str, referer: &str) -> Result<StoredAvatar, String> {
        validate_public_http_url(url)?;
        if let Some(stored) = self.load(id).await
            && self.is_current(id, &stored, url).await
        {
            return Ok(stored);
        }
        let _guard = self.write_locks[id.rem_euclid(4) as usize].lock().await;
        // 拿到锁后再看一次，前一个持锁者可能刚刚下完同一张
        if let Some(stored) = self.load(id).await
            && self.is_current(id, &stored, url).await
        {
            return Ok(stored);
        }
        let image = fetch_image(&self.client, &upstream_url(url, self.kind), referer).await?;
        let stored = StoredAvatar {
            url: url.to_string(),
            content_type: image.content_type.clone(),
            file: format!("{id}.{}", extension_for(&image.content_type)),
        };
        let previous = self.load(id).await;
        self.write(id, &stored, &image.body)
            .await
            .map_err(|e| format!("写入{}失败: {e}", self.kind.label()))?;
        if let Some(previous) = previous
            && previous.file != stored.file
        {
            let _ = tokio::fs::remove_file(self.dir.join(previous.file)).await;
        }
        info!(id, kind = self.kind.label(), file = %self.image_path(&stored).display(), "直播间图片已保存到本地");
        Ok(stored)
    }

    /// Lazily migrate existing caches too. Decode once per source revision, off the async
    /// runtime, with a shared two-job budget; subsequent requests only read the small file.
    pub async fn read_thumbnail(
        &self,
        id: i64,
        stored: &StoredAvatar,
    ) -> Result<FetchedImage, String> {
        let _guard = self.thumbnail_locks[id.rem_euclid(4) as usize].lock().await;
        let source = self.image_path(stored);
        let output = self.dir.join(format!("{id}.thumb-v1"));
        let metadata = self.dir.join(format!("{id}.thumb-v1.json"));
        let stat = tokio::fs::metadata(&source)
            .await
            .map_err(|e| e.to_string())?;
        let fingerprint = format!("{}:{}:{:?}", stored.file, stat.len(), stat.modified().ok());
        if let Ok(bytes) = tokio::fs::read(&metadata).await
            && let Ok((saved, content_type)) = serde_json::from_slice::<(String, String)>(&bytes)
            && saved == fingerprint
            && let Ok(bytes) = tokio::fs::read(&output).await
        {
            return Ok(FetchedImage {
                content_type,
                body: Bytes::from(bytes),
            });
        }
        let permit = THUMBNAIL_SLOTS
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| e.to_string())?;
        let body = tokio::fs::read(&source).await.map_err(|e| e.to_string())?;
        let image = FetchedImage {
            body: Bytes::from(body),
            content_type: stored.content_type.clone(),
        };
        let kind = self.kind;
        let image = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            thumbnail(image, kind)
        })
        .await
        .map_err(|e| e.to_string())?;
        write_atomically(&output, &image.body)
            .await
            .map_err(|e| e.to_string())?;
        write_atomically(
            &metadata,
            &serde_json::to_vec(&(fingerprint, &image.content_type)).map_err(|e| e.to_string())?,
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(image)
    }

    /// 先写临时文件再改名，避免页面读到半张图或半份 json
    async fn write(&self, id: i64, stored: &StoredAvatar, body: &[u8]) -> std::io::Result<()> {
        tokio::fs::create_dir_all(&self.dir).await?;
        write_atomically(&self.image_path(stored), body).await?;
        write_atomically(
            &self.meta_path(id),
            serde_json::to_string_pretty(stored)
                .map_err(std::io::Error::other)?
                .as_bytes(),
        )
        .await
    }
}

async fn write_atomically(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension(format!(
        "{}.tmp",
        path.extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
    ));
    tokio::fs::write(&tmp, bytes).await?;
    tokio::fs::rename(&tmp, path).await
}

/// 开播 / 换流时在后台把头像存到本地。失败只记日志，不影响录制；页面请求时还会再试一次。
pub fn spawn_avatar_download(id: i64, url: Option<String>, referer: String) {
    let Some(url) = url else { return };
    tokio::spawn(async move {
        if let Err(reason) = avatar_store().ensure(id, &url, &referer).await {
            warn!(id, url, reason, "下载主播头像失败");
        }
    });
}

pub fn spawn_cover_download(id: i64, url: Option<String>, referer: String) {
    let Some(url) = url else { return };
    tokio::spawn(async move {
        if let Err(reason) = cover_store().ensure(id, &url, &referer).await {
            warn!(id, reason, "下载直播间封面失败，保留最近有效封面");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use axum::{Router, http::HeaderMap};
    use std::sync::{Arc, Mutex as StdMutex};

    #[test]
    fn bilibili_bfs_urls_get_a_thumbnail_suffix_and_others_pass_through() {
        assert_eq!(
            upstream_url(
                "https://i0.hdslb.com/bfs/live/user_cover/abc.jpg",
                LiveImage::Cover
            ),
            "https://i0.hdslb.com/bfs/live/user_cover/abc.jpg@480w_270h_1c.jpg"
        );
        assert_eq!(
            upstream_url("https://i1.hdslb.com/bfs/face/def.jpg", LiveImage::Avatar),
            "https://i1.hdslb.com/bfs/face/def.jpg@64w_64h_1c.jpg"
        );
        // 已带缩放参数的不重复追加
        assert_eq!(
            upstream_url(
                "https://i0.hdslb.com/bfs/live/abc.jpg@100w_100h.jpg",
                LiveImage::Cover
            ),
            "https://i0.hdslb.com/bfs/live/abc.jpg@100w_100h.jpg"
        );
        // 其它平台（含签名 query 的抖音、虎牙截图）原样使用
        for url in [
            "https://p3-webcast.douyinpic.com/img/x~tplv-obj.image",
            "https://tx-live-cover.msstatic.com/huyalive/a/20260922.jpg?sign=abc",
            "https://rpic.douyucdn.cn/asrpic/260922/1_src.avif/dy4",
        ] {
            assert_eq!(upstream_url(url, LiveImage::Cover), url);
        }
    }

    #[test]
    fn content_type_prefers_upstream_image_type_then_sniffs() {
        assert_eq!(
            image_content_type(Some("image/webp; charset=binary"), b"junk").as_deref(),
            Some("image/webp")
        );
        assert_eq!(
            image_content_type(
                Some("application/octet-stream"),
                &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]
            )
            .as_deref(),
            Some("image/png")
        );
        let avif = [
            0u8, 0, 0, 0x1c, b'f', b't', b'y', b'p', b'a', b'v', b'i', b'f',
        ];
        assert_eq!(
            image_content_type(None, &avif).as_deref(),
            Some("image/avif")
        );
        assert_eq!(image_content_type(Some("text/html"), b"<html>"), None);
    }

    #[tokio::test]
    async fn old_full_size_caches_get_small_reusable_thumbnails_without_an_upstream_request() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = AvatarStore::new(dir.path());
        store.kind = LiveImage::Cover;
        let input = image::RgbImage::from_fn(1920, 1080, |x, y| {
            image::Rgb([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8])
        });
        let mut body = Cursor::new(Vec::new());
        input.write_to(&mut body, image::ImageFormat::Png).unwrap();
        let original = body.into_inner();
        let stored = StoredAvatar {
            url: "https://offline.invalid/cover.png".into(),
            content_type: "image/png".into(),
            file: "5.png".into(),
        };
        store.write(5, &stored, &original).await.unwrap();
        let first = store.read_thumbnail(5, &stored).await.unwrap();
        let decoded = image::load_from_memory(&first.body).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (480, 270));
        assert_eq!(first.content_type, "image/jpeg");
        assert!(first.body.len() < original.len() / 4);
        let thumb_path = dir.path().join("5.thumb-v1");
        let written = std::fs::metadata(&thumb_path).unwrap().modified().unwrap();
        let repeated = store.read_thumbnail(5, &stored).await.unwrap();
        assert_eq!(repeated.body, first.body);
        assert_eq!(
            std::fs::metadata(&thumb_path).unwrap().modified().unwrap(),
            written,
            "cached thumbnails must not be re-encoded"
        );
        // Replacing a source invalidates its thumbnail, even when its URL stays the same.
        image::RgbImage::from_pixel(32, 18, image::Rgb([255, 0, 0]))
            .save(store.image_path(&stored))
            .unwrap();
        let updated = store.read_thumbnail(5, &stored).await.unwrap();
        let decoded = image::load_from_memory(&updated.body).unwrap();
        assert_eq!(
            (decoded.width(), decoded.height()),
            (32, 18),
            "small sources are not enlarged"
        );
        assert_ne!(updated.body, first.body);
        eprintln!(
            "1920x1080 PNG {} bytes -> 480x270 JPEG {} bytes",
            original.len(),
            first.body.len()
        );
    }

    #[test]
    fn avatar_thumbnails_are_bounded_and_unsupported_formats_remain_usable() {
        let mut bytes = Cursor::new(Vec::new());
        image::RgbImage::new(256, 256)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        let output = thumbnail(
            FetchedImage {
                body: Bytes::from(bytes.into_inner()),
                content_type: "image/png".into(),
            },
            LiveImage::Avatar,
        );
        let decoded = image::load_from_memory(&output.body).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (64, 64));
        let svg = Bytes::from_static(b"<svg xmlns='http://www.w3.org/2000/svg'/>");
        let output = thumbnail(
            FetchedImage {
                body: svg.clone(),
                content_type: "image/svg+xml".into(),
            },
            LiveImage::Cover,
        );
        assert_eq!(output.body, svg);
        assert_eq!(output.content_type, "image/svg+xml");
    }

    /// (请求路径, Referer) 记录
    type Seen = Arc<StdMutex<Vec<(String, Option<String>)>>>;

    /// 一个记下每次请求 Referer 的本地图片服务；`/broken` 返回 403
    async fn image_server() -> (String, Seen) {
        let seen: Seen = Arc::default();
        let record = {
            let seen = seen.clone();
            move |path: &str, headers: &HeaderMap| {
                seen.lock().unwrap().push((
                    path.to_string(),
                    headers
                        .get(header::REFERER)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string),
                ));
            }
        };
        let jpeg = Bytes::from_static(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46]);
        let png = Bytes::from_static(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0]);
        let app = Router::new()
            .route(
                "/a.jpg",
                get({
                    let record = record.clone();
                    let jpeg = jpeg.clone();
                    move |headers: HeaderMap| {
                        let (record, jpeg) = (record.clone(), jpeg.clone());
                        async move {
                            record("/a.jpg", &headers);
                            jpeg
                        }
                    }
                }),
            )
            .route(
                "/b.png",
                get({
                    let record = record.clone();
                    move |headers: HeaderMap| {
                        let (record, png) = (record.clone(), png.clone());
                        async move {
                            record("/b.png", &headers);
                            ([("content-type", "image/png")], png)
                        }
                    }
                }),
            )
            .route(
                "/broken",
                get(move |headers: HeaderMap| {
                    let record = record.clone();
                    async move {
                        record("/broken", &headers);
                        (axum::http::StatusCode::FORBIDDEN, "denied")
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (register_test_public_origin(addr), seen)
    }

    #[tokio::test]
    async fn avatar_is_downloaded_once_with_referer_and_survives_a_restart() {
        let (base, seen) = image_server().await;
        let dir = tempfile::tempdir().unwrap();
        let store = AvatarStore::new(dir.path());
        let referer = "https://live.bilibili.com/1";

        let stored = store
            .ensure(7, &format!("{base}/a.jpg"), referer)
            .await
            .unwrap();
        assert_eq!(stored.file, "7.jpg");
        assert_eq!(stored.content_type, "image/jpeg");
        assert!(dir.path().join("7.jpg").is_file());
        assert!(dir.path().join("7.json").is_file());
        assert_eq!(
            std::fs::read(dir.path().join("7.jpg")).unwrap()[..3],
            [0xFF, 0xD8, 0xFF]
        );

        // 同一地址再来一次：不请求上游
        let again = store
            .ensure(7, &format!("{base}/a.jpg"), referer)
            .await
            .unwrap();
        assert_eq!(again, stored);
        assert_eq!(
            *seen.lock().unwrap(),
            vec![("/a.jpg".to_string(), Some(referer.to_string()))]
        );

        // 「重启」：新的 store 实例读同一目录
        let reopened = AvatarStore::new(dir.path());
        assert_eq!(reopened.load(7).await, Some(stored.clone()));
        assert_eq!(reopened.load(8).await, None);

        // 地址变了才重新下载；类型变了旧文件被清掉
        let switched = reopened
            .ensure(7, &format!("{base}/b.png"), referer)
            .await
            .unwrap();
        assert_eq!(switched.file, "7.png");
        assert!(dir.path().join("7.png").is_file());
        assert!(!dir.path().join("7.jpg").exists(), "旧扩展名的文件应被删除");
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_failed_download_keeps_the_previous_avatar() {
        let (base, _seen) = image_server().await;
        let dir = tempfile::tempdir().unwrap();
        let store = AvatarStore::new(dir.path());
        let ok = store
            .ensure(3, &format!("{base}/a.jpg"), "https://live.bilibili.com/1")
            .await
            .unwrap();

        let err = store
            .ensure(3, &format!("{base}/broken"), "https://live.bilibili.com/1")
            .await
            .unwrap_err();
        assert!(err.contains("403"), "{err}");
        assert_eq!(store.load(3).await, Some(ok), "失败时保留旧头像");

        assert!(
            store
                .ensure(3, "data:image/png;base64,AAAA", "x")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn covers_refresh_unchanged_urls_after_ttl_and_keep_valid_files_on_failure() {
        let (base, seen) = image_server().await;
        let dir = tempfile::tempdir().unwrap();
        let mut store = AvatarStore::new(dir.path());
        store.kind = LiveImage::Cover;
        let url = format!("{base}/a.jpg");
        let first = store
            .ensure(4, &url, "https://example.com/room")
            .await
            .unwrap();
        assert_eq!(
            store
                .ensure(4, &url, "https://example.com/room")
                .await
                .unwrap(),
            first
        );
        assert_eq!(seen.lock().unwrap().len(), 1);
        let old = std::time::SystemTime::now() - COVER_TTL - Duration::from_secs(1);
        std::fs::File::options()
            .write(true)
            .open(store.meta_path(4))
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();
        assert!(
            store
                .ensure(4, &url, "https://example.com/room")
                .await
                .is_ok()
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            2,
            "same CDN URL must be refreshed after TTL"
        );
        assert!(
            store
                .ensure(4, &format!("{base}/broken"), "https://example.com/room")
                .await
                .is_err()
        );
        assert_eq!(store.load(4).await, Some(first));
        let reopened = AvatarStore::new(dir.path());
        assert!(
            reopened.load(4).await.is_some(),
            "offline file survives a restart"
        );
    }

    #[tokio::test]
    async fn fetch_image_blocks_direct_and_redirected_private_or_metadata_ips() {
        use axum::response::Redirect;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let internal_hits = Arc::new(AtomicUsize::new(0));
        let internal_app = Router::new().route(
            "/secret.png",
            get({
                let internal_hits = internal_hits.clone();
                move || {
                    let internal_hits = internal_hits.clone();
                    async move {
                        internal_hits.fetch_add(1, Ordering::SeqCst);
                        (
                            [("content-type", "image/png")],
                            Bytes::from_static(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
                        )
                    }
                }
            }),
        );
        let internal_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let internal_addr = internal_listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(internal_listener, internal_app).await.unwrap() });

        let client = image_client();
        let referer = "https://live.bilibili.com/1";

        // 1. 直接访问环回 / 云元数据 / RFC1918 私网 / CGNAT / IPv6 映射地址均被阻断
        for blocked in [
            format!("http://127.0.0.1:{}/secret.png", internal_addr.port()),
            format!("http://localhost:{}/secret.png", internal_addr.port()),
            "http://169.254.169.254/latest/meta-data/".to_string(),
            "http://10.0.0.1/secret.png".to_string(),
            "http://172.16.0.1/secret.png".to_string(),
            "http://192.168.1.1/secret.png".to_string(),
            "http://100.64.0.1/secret.png".to_string(),
            "http://[::1]/secret.png".to_string(),
            "http://[::ffff:127.0.0.1]/secret.png".to_string(),
        ] {
            let err = fetch_image(&client, &blocked, referer).await.unwrap_err();
            assert!(
                err.contains("本机") || err.contains("内网") || err.contains("保留"),
                "expected SSRF block for {blocked}, got: {err}"
            );
        }
        assert_eq!(internal_hits.load(Ordering::SeqCst), 0);

        // 2. DNS 重绑定（域名解析结果含 127.0.0.1 / 169.254.169.254 / 10.x）被阻断
        register_test_dns_records(
            "rebind-loopback.example",
            80,
            vec![
                "93.184.216.34".parse().unwrap(),
                "127.0.0.1".parse().unwrap(),
            ],
        );
        register_test_dns_records(
            "rebind-imds.example",
            80,
            vec!["169.254.169.254".parse().unwrap()],
        );
        register_test_dns_records(
            "rebind-lan.example",
            80,
            vec!["10.20.30.40".parse().unwrap()],
        );
        for host in [
            "http://rebind-loopback.example/a.png",
            "http://rebind-imds.example/a.png",
            "http://rebind-lan.example/a.png",
        ] {
            assert!(fetch_image(&client, host, referer).await.is_err());
        }

        // 3. 公网地址通过 302 重定向跳往 127.0.0.1 / 169.254.169.254 / 10.x 或超过 5 跳均被阻断
        let loop_port = internal_addr.port();
        let redirect_app = Router::new()
            .route(
                "/to-loopback",
                get(move || async move {
                    Redirect::temporary(&format!("http://127.0.0.1:{loop_port}/secret.png"))
                }),
            )
            .route(
                "/to-imds",
                get(|| async { Redirect::temporary("http://169.254.169.254/latest/meta-data/") }),
            )
            .route(
                "/to-private",
                get(|| async { Redirect::temporary("http://10.0.0.8/secret.png") }),
            )
            .route(
                "/hop/{n}",
                get(
                    |axum::extract::Path(n): axum::extract::Path<usize>| async move {
                        Redirect::temporary(&format!("/hop/{}", n + 1))
                    },
                ),
            );
        let redirect_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirect_origin = register_test_public_origin(redirect_listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(redirect_listener, redirect_app).await.unwrap() });

        for path in ["/to-loopback", "/to-imds", "/to-private"] {
            let err = fetch_image(&client, &format!("{redirect_origin}{path}"), referer)
                .await
                .unwrap_err();
            assert!(
                err.contains("本机") || err.contains("内网") || err.contains("保留"),
                "expected 302 SSRF block for {path}, got: {err}"
            );
        }
        let loop_err = fetch_image(&client, &format!("{redirect_origin}/hop/0"), referer)
            .await
            .unwrap_err();
        assert!(loop_err.contains("重定向次数过多"), "{loop_err}");
        assert_eq!(
            internal_hits.load(Ordering::SeqCst),
            0,
            "内网目标服务绝不应收到任何探测或重定向请求"
        );
    }

    #[tokio::test]
    async fn fetch_image_aborts_oversized_chunked_stream_without_buffering_full_body() {
        use futures::StreamExt;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let chunks_sent = Arc::new(AtomicUsize::new(0));
        let app = Router::new().route(
            "/huge.jpg",
            get({
                let chunks_sent = chunks_sent.clone();
                move || {
                    let chunks_sent = chunks_sent.clone();
                    async move {
                        let stream = futures::stream::iter(0..20usize).map(move |_| {
                            chunks_sent.fetch_add(1, Ordering::SeqCst);
                            Ok::<_, std::convert::Infallible>(Bytes::from(vec![
                                0xFFu8;
                                1024 * 1024
                            ]))
                        });
                        (
                            [("content-type", "image/jpeg")],
                            axum::body::Body::from_stream(stream),
                        )
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = register_test_public_origin(listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let err = fetch_image(
            &image_client(),
            &format!("{origin}/huge.jpg"),
            "https://live.bilibili.com/1",
        )
        .await
        .unwrap_err();
        assert!(err.contains("超过"), "{err}");
        assert!(
            chunks_sent.load(Ordering::SeqCst) <= 8,
            "应在超过 4 MiB 上限后立即中断读取，实际拉取分块数: {}",
            chunks_sent.load(Ordering::SeqCst)
        );
    }
}
