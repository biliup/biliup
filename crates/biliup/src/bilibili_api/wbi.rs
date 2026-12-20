//! Shared Bilibili Web API client with WBI signing, guest `buvid3` support,
//! optional `LoginInfo` cookie authentication, and unified error decoding.

use crate::client::StatelessClient;
use crate::uploader::bilibili::BiliBili;
use crate::uploader::credential::LoginInfo;
use md5::{Digest, Md5};
use reqwest::header::{ACCEPT_LANGUAGE, COOKIE, HeaderMap, HeaderValue, REFERER, USER_AGENT};
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use thiserror::Error;
use tokio::sync::RwLock;
use url::Url;

pub const BILIBILI_API_BASE: &str = "https://api.bilibili.com";
pub const BILIBILI_SUGGEST_BASE: &str = "https://s.search.bilibili.com";
pub const BILIBILI_LIVE_API_BASE: &str = "https://api.live.bilibili.com";
pub const DEFAULT_REFERER: &str = "https://www.bilibili.com/";
pub const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";
pub const DEFAULT_ACCEPT_LANGUAGE: &str = "zh-CN,zh;q=0.9,en;q=0.8";
pub const DEFAULT_WBI_TTL: Duration = Duration::from_secs(2 * 60 * 60);
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// Standard Bilibili WBI mixin permutation table.
pub const MIXIN_KEY_ENC_TAB: [usize; 64] = [
    46, 47, 18, 2, 53, 8, 23, 32, 15, 50, 10, 31, 58, 3, 45, 35, 27, 43, 5, 49, 33, 9, 42, 19, 29,
    28, 14, 39, 12, 38, 41, 13, 37, 48, 7, 16, 24, 55, 40, 61, 26, 17, 0, 1, 60, 51, 30, 4, 22, 25,
    54, 21, 56, 59, 6, 63, 57, 62, 11, 36, 20, 34, 44, 52,
];

pub type BiliApiResult<T> = Result<T, BiliApiError>;

/// Deserializes explicit JSON `null` or missing fields as `T::default()`.
pub(crate) fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

fn strip_url_query(raw: &str) -> &str {
    raw.split(['?', '#']).next().unwrap_or(raw)
}

const SUBTITLE_CDN_SUFFIXES: &[&str] = &[
    "hdslb.com",
    "bilibili.com",
    "bilivideo.com",
    "biliimg.com",
];

fn validate_subtitle_cdn_url(raw: &str) -> BiliApiResult<Url> {
    if raw.is_empty()
        || raw.starts_with('-')
        || raw.chars().any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(BiliApiError::InvalidInput("非法字幕 CDN URL".into()));
    }
    let parsed = Url::parse(raw)
        .map_err(|_| BiliApiError::InvalidInput("非法字幕 CDN URL".into()))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(BiliApiError::InvalidInput(format!(
            "不支持的字幕 URL 协议: {}",
            parsed.scheme()
        )));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(BiliApiError::InvalidInput(
            "字幕 CDN URL 不允许包含认证信息".into(),
        ));
    }
    let domain = match parsed.host() {
        Some(url::Host::Domain(d)) => d.trim_end_matches('.').to_ascii_lowercase(),
        Some(url::Host::Ipv4(_)) | Some(url::Host::Ipv6(_)) => {
            return Err(BiliApiError::InvalidInput(
                "字幕 CDN URL 禁止使用 IP 字面量".into(),
            ));
        }
        None => {
            return Err(BiliApiError::InvalidInput(
                "字幕 CDN URL 缺少有效域名".into(),
            ));
        }
    };
    if domain.is_empty()
        || domain == "localhost"
        || domain.ends_with(".localhost")
        || domain.ends_with(".local")
        || domain.parse::<std::net::IpAddr>().is_ok()
    {
        return Err(BiliApiError::InvalidInput(format!(
            "字幕 CDN 域名不受信任: {domain}"
        )));
    }
    let allowed = SUBTITLE_CDN_SUFFIXES
        .iter()
        .any(|suffix| domain == *suffix || domain.ends_with(&format!(".{suffix}")));
    if !allowed {
        return Err(BiliApiError::InvalidInput(format!(
            "字幕 CDN 域名不在白名单内: {domain}"
        )));
    }
    Ok(parsed)
}

#[derive(Error, Debug)]
pub enum BiliApiError {
    #[error("未登录或登录态已失效 (code={code}): {message}")]
    NotLoggedIn { code: i64, message: String },

    #[error("目标不存在或不可见 (code={code}): {message}")]
    NotFound { code: i64, message: String },

    #[error("触发 B 站风控或请求频率限制 (code={code}): {message}")]
    RiskControl { code: i64, message: String },

    #[error("无权限访问该内容 (code={code}): {message}")]
    PermissionDenied { code: i64, message: String },

    #[error("参数错误: {0}")]
    InvalidInput(String),

    #[error("B 站接口返回错误 (code={code}): {message}")]
    Api { code: i64, message: String },

    #[error("网络请求失败: {0}")]
    Http(reqwest::Error),

    #[error("JSON 解析失败: {0}")]
    Json(#[from] serde_json::Error),

    #[error("IO 错误: {0}")]
    Io(#[from] std::io::Error),

    #[error("URL 解析失败: {0}")]
    Url(#[from] url::ParseError),

    #[error("{0}")]
    Custom(String),
}

impl From<reqwest::Error> for BiliApiError {
    fn from(error: reqwest::Error) -> Self {
        // Never leak signed queries (w_rid/wts) or URL secrets in error strings.
        Self::Http(error.without_url())
    }
}

impl BiliApiError {
    pub fn from_code(code: i64, message: impl Into<String>, endpoint: &str) -> Self {
        let raw_msg = message.into();
        let message = if raw_msg.trim().is_empty() {
            endpoint.to_string()
        } else {
            format!("{raw_msg} [{endpoint}]")
        };
        match code {
            -101 | -111 => Self::NotLoggedIn { code, message },
            -404 | 62002 => Self::NotFound { code, message },
            -412 | -352 | -509 => Self::RiskControl { code, message },
            -403 => Self::PermissionDenied { code, message },
            _ => Self::Api { code, message },
        }
    }

    pub fn api_code(&self) -> Option<i64> {
        match self {
            Self::NotLoggedIn { code, .. }
            | Self::NotFound { code, .. }
            | Self::RiskControl { code, .. }
            | Self::PermissionDenied { code, .. }
            | Self::Api { code, .. } => Some(*code),
            _ => None,
        }
    }

    pub fn is_retryable(&self) -> bool {
        match self {
            Self::RiskControl { code: -509, .. } => true,
            Self::Http(err) => match err.status() {
                Some(status) => status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS,
                None => err.is_connect() || err.is_timeout() || err.is_request() || err.is_body(),
            },
            _ => false,
        }
    }

    pub fn hint(&self) -> Option<&'static str> {
        match self {
            Self::NotLoggedIn { .. } => {
                Some("请先执行 `biliup login` 或通过 `--user-cookie` 指定有效 Cookie 文件。")
            }
            Self::NotFound { .. } => {
                Some("请确认 BV/av 号、UID 或链接是否正确，或检查稿件是否已删除/设私密。")
            }
            Self::RiskControl { code: -509, .. } => Some("请求过于频繁，请稍后重试。"),
            Self::RiskControl { .. } => {
                Some("已触发风控/验证码校验（-412/-352），请稍后重试或使用已登录账号 Cookie。")
            }
            Self::PermissionDenied { .. } => {
                Some("目标内容受隐私设置或登录态限制，请确认权限或登录对应账号。")
            }
            _ => None,
        }
    }
}

/// Extracts the stem key (e.g. `7cd084941338484aae1ad9425b84077c`) from a Bilibili WBI image URL.
pub fn extract_wbi_key_from_url(url: &str) -> Option<String> {
    let without_query = url.split(['?', '#']).next().unwrap_or(url).trim();
    let filename = without_query.rsplit('/').next()?;
    let stem = filename.split('.').next()?.trim();
    (!stem.is_empty()).then(|| stem.to_string())
}

/// Permutes `img_key + sub_key` with [`MIXIN_KEY_ENC_TAB`] and returns the first 32 characters.
pub fn create_mixin_key(img_key: &str, sub_key: &str) -> String {
    let combined: Vec<char> = img_key.chars().chain(sub_key.chars()).collect();
    MIXIN_KEY_ENC_TAB
        .iter()
        .take(32)
        .filter_map(|&idx| combined.get(idx).copied())
        .collect()
}

/// Filters Bilibili WBI disallowed characters: `!`, `'`, `(`, `)`, `*`.
pub fn sanitize_wbi_value(value: &str) -> String {
    value
        .chars()
        .filter(|c| !matches!(c, '!' | '\'' | '(' | ')' | '*'))
        .collect()
}

/// Builds the canonical percent-encoded query string used for both signing and sending WBI params.
pub fn build_wbi_query_string(params: &BTreeMap<String, String>) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{}={}", urlencoding::encode(k), urlencoding::encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Deterministically signs `params` with `mixin_key` and Unix timestamp `wts`,
/// returning a sorted map containing sanitized values plus `wts` and `w_rid`.
pub fn sign_wbi_params(
    params: &BTreeMap<String, String>,
    mixin_key: &str,
    wts: u64,
) -> BTreeMap<String, String> {
    let mut signed: BTreeMap<String, String> = params
        .iter()
        .map(|(k, v)| (k.clone(), sanitize_wbi_value(v)))
        .collect();
    signed.insert("wts".to_string(), wts.to_string());

    let query = build_wbi_query_string(&signed);
    let mut hasher = Md5::new();
    hasher.update(query.as_bytes());
    hasher.update(mixin_key.as_bytes());
    let w_rid = format!("{:x}", hasher.finalize());
    signed.insert("w_rid".to_string(), w_rid);
    signed
}

#[derive(Default)]
struct WbiCache {
    mixin_key: Option<String>,
    fetched_at: Option<Instant>,
    fixed: bool,
}

/// Process-local WBI signer with TTL cache and test key injection.
#[derive(Clone)]
pub struct WbiSigner {
    cache: Arc<RwLock<WbiCache>>,
    ttl: Duration,
    fixed_ts: Option<u64>,
}

impl Default for WbiSigner {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for WbiSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WbiSigner")
            .field("ttl", &self.ttl)
            .field("has_fixed_ts", &self.fixed_ts.is_some())
            .finish()
    }
}

impl WbiSigner {
    pub fn new() -> Self {
        Self::with_ttl(DEFAULT_WBI_TTL)
    }

    pub fn with_ttl(ttl: Duration) -> Self {
        Self {
            cache: Arc::new(RwLock::new(WbiCache::default())),
            ttl,
            fixed_ts: None,
        }
    }

    /// Injects a fixed mixin key, bypassing `/x/web-interface/nav` calls.
    pub fn with_fixed_key(mixin_key: impl Into<String>) -> Self {
        Self {
            cache: Arc::new(RwLock::new(WbiCache {
                mixin_key: Some(mixin_key.into()),
                fetched_at: Some(Instant::now()),
                fixed: true,
            })),
            ttl: DEFAULT_WBI_TTL,
            fixed_ts: None,
        }
    }

    /// Fixes the Unix timestamp `wts` used during signing (intended for deterministic tests).
    pub fn with_fixed_timestamp(mut self, wts: u64) -> Self {
        self.fixed_ts = Some(wts);
        self
    }

    fn is_fresh(&self, cache: &WbiCache, now: Instant) -> bool {
        if cache.fixed {
            return cache.mixin_key.is_some();
        }
        cache.mixin_key.is_some()
            && cache
                .fetched_at
                .is_some_and(|ts| now.saturating_duration_since(ts) < self.ttl)
    }

    pub async fn get_mixin_key(&self, client: &BiliApiClient) -> BiliApiResult<String> {
        let now = Instant::now();
        {
            let guard = self.cache.read().await;
            if self.is_fresh(&guard, now)
                && let Some(ref key) = guard.mixin_key
            {
                return Ok(key.clone());
            }
        }

        let mut guard = self.cache.write().await;
        let now = Instant::now();
        if self.is_fresh(&guard, now)
            && let Some(ref key) = guard.mixin_key
        {
            return Ok(key.clone());
        }

        let nav_url = client.resolve_url(&client.api_base, "/x/web-interface/nav");
        let value = client
            .send_json_request(&nav_url, &BTreeMap::new(), None, false)
            .await?;
        let code = value.get("code").and_then(Value::as_i64).unwrap_or(-1);
        let msg = value
            .get("message")
            .or_else(|| value.get("msg"))
            .and_then(Value::as_str)
            .unwrap_or("未知错误");
        // Real Bilibili guest requests to /x/web-interface/nav return code -101
        // while still carrying usable `data.wbi_img` keys.
        let nav_wbi = if code == 0 || code == -101 {
            value
                .pointer("/data/wbi_img")
                .and_then(|v| serde_json::from_value::<WbiImg>(v.clone()).ok())
        } else {
            return Err(BiliApiError::from_code(code, msg, "/x/web-interface/nav"));
        };
        let Some(wbi_img) = nav_wbi else {
            if code != 0 {
                return Err(BiliApiError::from_code(code, msg, "/x/web-interface/nav"));
            }
            return Err(BiliApiError::Custom(
                "B 站 nav 响应缺少 wbi_img".into(),
            ));
        };
        let img = extract_wbi_key_from_url(&wbi_img.img_url)
            .ok_or_else(|| BiliApiError::Custom("提取 B 站 WBI img_key 失败".into()))?;
        let sub = extract_wbi_key_from_url(&wbi_img.sub_url)
            .ok_or_else(|| BiliApiError::Custom("提取 B 站 WBI sub_key 失败".into()))?;
        let mixin = create_mixin_key(&img, &sub);
        guard.mixin_key = Some(mixin.clone());
        guard.fetched_at = Some(now);
        Ok(mixin)
    }

    pub async fn sign(
        &self,
        client: &BiliApiClient,
        params: BTreeMap<String, String>,
    ) -> BiliApiResult<BTreeMap<String, String>> {
        let mixin_key = self.get_mixin_key(client).await?;
        let wts = self.fixed_ts.unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        });
        Ok(sign_wbi_params(&params, &mixin_key, wts))
    }
}

#[derive(Deserialize)]
struct WbiImg {
    img_url: String,
    sub_url: String,
}

#[derive(Deserialize)]
struct FingerSpiData {
    b_3: Option<String>,
}

#[derive(Default)]
struct GuestBuvidState {
    buvid3: Option<String>,
    attempted: bool,
}

/// Builds a `Cookie` header string from a `LoginInfo` structure.
pub fn parse_cookie_header_from_login_info(info: &LoginInfo) -> Option<String> {
    extract_cookie_header_from_value(&info.cookie_info)
}

/// Builds a `Cookie` header string from raw `cookies.json` text.
pub fn parse_cookie_header_from_json(text: &str) -> Option<String> {
    let value: Value = serde_json::from_str(text).ok()?;
    if let Some(info) = value.get("cookie_info") {
        extract_cookie_header_from_value(info)
    } else {
        extract_cookie_header_from_value(&value)
    }
}

fn extract_cookie_header_from_value(value: &Value) -> Option<String> {
    let cookies = value.get("cookies").and_then(Value::as_array)?;
    let joined = cookies
        .iter()
        .filter_map(|cookie| {
            let name = cookie.get("name")?.as_str()?.trim();
            let val = cookie.get("value")?.as_str()?.trim();
            (!name.is_empty()).then(|| format!("{name}={val}"))
        })
        .collect::<Vec<_>>()
        .join("; ");
    (!joined.is_empty()).then_some(joined)
}

/// Extracts a named cookie value from a `Cookie` header string.
pub fn extract_cookie_value(cookie_header: &str, name: &str) -> Option<String> {
    cookie_header.split(';').find_map(|part| {
        let (k, v) = part.trim().split_once('=')?;
        if k.trim() == name {
            let val = v.trim();
            (!val.is_empty()).then(|| val.to_string())
        } else {
            None
        }
    })
}

pub fn has_sessdata(cookie_header: &str) -> bool {
    extract_cookie_value(cookie_header, "SESSDATA").is_some()
}

/// Normalizes protocol-relative URLs (`//example.com/...`) to `https://...`.
pub fn normalize_https_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with("//") {
        format!("https:{trimmed}")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        if rest.contains("hdslb.com") || rest.contains("bilibili.com") {
            format!("https://{rest}")
        } else {
            trimmed.to_string()
        }
    } else {
        trimmed.to_string()
    }
}

/// Decodes a standard Bilibili `{ code, message|msg, data }` response envelope.
pub fn decode_envelope<T: DeserializeOwned>(value: Value, endpoint: &str) -> BiliApiResult<T> {
    let code = value.get("code").and_then(Value::as_i64).unwrap_or(-1);
    if code != 0 {
        let msg = value
            .get("message")
            .or_else(|| value.get("msg"))
            .and_then(Value::as_str)
            .unwrap_or("未知错误");
        return Err(BiliApiError::from_code(code, msg, endpoint));
    }
    let data = value.get("data").cloned().unwrap_or(Value::Null);
    serde_json::from_value(data).map_err(|err| {
        BiliApiError::Custom(format!("解析 B 站接口数据失败 [{endpoint}]: {err}"))
    })
}

fn default_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(USER_AGENT, HeaderValue::from_static(DEFAULT_USER_AGENT));
    headers.insert(REFERER, HeaderValue::from_static(DEFAULT_REFERER));
    headers.insert(
        ACCEPT_LANGUAGE,
        HeaderValue::from_static(DEFAULT_ACCEPT_LANGUAGE),
    );
    headers
}

fn build_short_link_client(proxy: Option<&str>) -> BiliApiResult<Client> {
    let builder = <reqwest::Client as crate::ReqwestClientBuilderExt>::try_proxy_builder(proxy)
        .map_err(|e| BiliApiError::Custom(e.to_string()))?;
    builder
        .user_agent(DEFAULT_USER_AGENT)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(15))
        .build()
        .map_err(BiliApiError::from)
}

async fn read_bytes_bounded(mut resp: reqwest::Response, max_bytes: usize) -> BiliApiResult<Vec<u8>> {
    if let Some(len) = resp.content_length()
        && len > max_bytes as u64
    {
        return Err(BiliApiError::Custom(format!(
            "响应体过大 ({len} bytes > {max_bytes} bytes)"
        )));
    }
    let cap = resp
        .content_length()
        .and_then(|l| usize::try_from(l).ok())
        .unwrap_or(0)
        .min(256 * 1024)
        .min(max_bytes);
    let mut buf = Vec::with_capacity(cap);
    while let Some(chunk) = resp.chunk().await? {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(BiliApiError::Custom(format!(
                "响应体超过最大允许大小 ({max_bytes} bytes)"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Reusable Bilibili Web API client supporting both guest and cookie-authenticated modes.
#[derive(Clone)]
pub struct BiliApiClient {
    client: Client,
    short_link_client: Client,
    api_base: String,
    suggest_base: String,
    live_api_base: String,
    cookie_header: Option<String>,
    bili_jct: Option<String>,
    dede_user_id: Option<u64>,
    guest_buvid: Arc<RwLock<GuestBuvidState>>,
    fetch_guest_buvid: bool,
    allow_loopback_targets: bool,
    wbi: WbiSigner,
}

impl fmt::Debug for BiliApiClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BiliApiClient")
            .field("api_base", &self.api_base)
            .field("suggest_base", &self.suggest_base)
            .field("live_api_base", &self.live_api_base)
            .field("authenticated", &self.is_authenticated())
            .field("dede_user_id", &self.dede_user_id)
            .field("has_bili_jct", &self.bili_jct.is_some())
            .field("fetch_guest_buvid", &self.fetch_guest_buvid)
            .field("allow_loopback_targets", &self.allow_loopback_targets)
            .finish()
    }
}

impl BiliApiClient {
    pub fn new_guest(proxy: Option<&str>) -> BiliApiResult<Self> {
        Self::from_cookie_header(None, None, proxy)
    }

    pub fn from_login_info(info: &LoginInfo, proxy: Option<&str>) -> BiliApiResult<Self> {
        let cookie_header = parse_cookie_header_from_login_info(info);
        let mid = (info.token_info.mid > 0).then_some(info.token_info.mid);
        Self::from_cookie_header(cookie_header, mid, proxy)
    }

    pub fn from_bilibili(bili: &BiliBili, proxy: Option<&str>) -> BiliApiResult<Self> {
        Self::from_login_info(&bili.login_info, proxy)
    }

    pub fn from_cookie_file(path: impl AsRef<Path>, proxy: Option<&str>) -> BiliApiResult<Self> {
        let text = std::fs::read_to_string(path.as_ref())?;
        if let Ok(info) = serde_json::from_str::<LoginInfo>(&text) {
            return Self::from_login_info(&info, proxy);
        }
        if let Some(cookie_header) = parse_cookie_header_from_json(&text) {
            return Self::from_cookie_header(Some(cookie_header), None, proxy);
        }
        let info: LoginInfo = serde_json::from_str(&text)?;
        Self::from_login_info(&info, proxy)
    }

    pub fn from_cookie_header(
        cookie_header: Option<String>,
        mid_hint: Option<u64>,
        proxy: Option<&str>,
    ) -> BiliApiResult<Self> {
        let cookie_header = cookie_header
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let bili_jct = cookie_header
            .as_deref()
            .and_then(|c| extract_cookie_value(c, "bili_jct"));
        let dede_user_id = mid_hint.or_else(|| {
            cookie_header
                .as_deref()
                .and_then(|c| extract_cookie_value(c, "DedeUserID"))
                .and_then(|s| s.parse::<u64>().ok())
                .filter(|&id| id > 0)
        });
        // Reuse repository StatelessClient so proxy handling & timeouts remain consistent.
        let stateless = StatelessClient::new(default_headers(), proxy);
        let short_link_client = build_short_link_client(proxy)?;
        Ok(Self {
            client: stateless.client,
            short_link_client,
            api_base: BILIBILI_API_BASE.to_string(),
            suggest_base: BILIBILI_SUGGEST_BASE.to_string(),
            live_api_base: BILIBILI_LIVE_API_BASE.to_string(),
            cookie_header,
            bili_jct,
            dede_user_id,
            guest_buvid: Arc::new(RwLock::new(GuestBuvidState::default())),
            fetch_guest_buvid: true,
            allow_loopback_targets: false,
            wbi: WbiSigner::new(),
        })
    }

    pub fn with_api_base(mut self, base: impl Into<String>) -> Self {
        self.api_base = base.into().trim_end_matches('/').to_string();
        self
    }

    pub fn with_suggest_base(mut self, base: impl Into<String>) -> Self {
        self.suggest_base = base.into().trim_end_matches('/').to_string();
        self
    }

    pub fn with_live_api_base(mut self, base: impl Into<String>) -> Self {
        self.live_api_base = base.into().trim_end_matches('/').to_string();
        self
    }

    pub fn with_bases(
        self,
        api_base: impl Into<String>,
        suggest_base: impl Into<String>,
        live_api_base: impl Into<String>,
    ) -> Self {
        self.with_api_base(api_base)
            .with_suggest_base(suggest_base)
            .with_live_api_base(live_api_base)
    }

    pub fn with_wbi_signer(mut self, wbi: WbiSigner) -> Self {
        self.wbi = wbi;
        self
    }

    pub fn with_fetch_guest_buvid(mut self, enabled: bool) -> Self {
        self.fetch_guest_buvid = enabled;
        self
    }

    pub fn with_allow_loopback_targets(mut self, allow: bool) -> Self {
        self.allow_loopback_targets = allow;
        self
    }

    pub fn is_authenticated(&self) -> bool {
        self.cookie_header.as_deref().is_some_and(has_sessdata)
    }

    pub fn current_uid(&self) -> Option<u64> {
        self.dede_user_id
    }

    pub fn bili_jct(&self) -> Option<&str> {
        self.bili_jct.as_deref()
    }

    pub fn require_auth_uid(&self) -> BiliApiResult<u64> {
        if !self.is_authenticated() {
            return Err(BiliApiError::NotLoggedIn {
                code: -101,
                message: "该操作需要登录态".into(),
            });
        }
        self.dede_user_id.ok_or_else(|| BiliApiError::NotLoggedIn {
            code: -101,
            message: "Cookie 中缺少 DedeUserID".into(),
        })
    }

    pub fn api_base(&self) -> &str {
        &self.api_base
    }

    pub fn suggest_base(&self) -> &str {
        &self.suggest_base
    }

    pub fn live_api_base(&self) -> &str {
        &self.live_api_base
    }

    pub fn allow_loopback_targets(&self) -> bool {
        self.allow_loopback_targets
    }

    pub fn short_link_client(&self) -> &Client {
        &self.short_link_client
    }

    pub fn wbi_signer(&self) -> &WbiSigner {
        &self.wbi
    }

    fn resolve_url(&self, base: &str, path_or_url: &str) -> String {
        if path_or_url.starts_with("http://") || path_or_url.starts_with("https://") {
            path_or_url.to_string()
        } else {
            let trimmed = path_or_url.trim_start_matches('/');
            format!("{}/{trimmed}", base.trim_end_matches('/'))
        }
    }

    async fn effective_cookie_header(&self, allow_buvid_fetch: bool) -> Option<String> {
        let base_cookie = self.cookie_header.clone();
        let has_buvid3 = base_cookie
            .as_deref()
            .and_then(|c| extract_cookie_value(c, "buvid3"))
            .is_some();
        if has_buvid3 || self.is_authenticated() || !allow_buvid_fetch || !self.fetch_guest_buvid {
            return base_cookie;
        }
        let buvid3 = self.ensure_guest_buvid().await.ok().flatten();
        match (base_cookie, buvid3) {
            (Some(existing), Some(b3)) => Some(format!("{existing}; buvid3={b3}")),
            (None, Some(b3)) => Some(format!("buvid3={b3}")),
            (existing, None) => existing,
        }
    }

    /// Lazily fetches a guest `buvid3` cookie via `/x/frontend/finger/spi` at most once per client.
    pub async fn ensure_guest_buvid(&self) -> BiliApiResult<Option<String>> {
        {
            let guard = self.guest_buvid.read().await;
            if guard.attempted {
                return Ok(guard.buvid3.clone());
            }
        }
        let mut guard = self.guest_buvid.write().await;
        if guard.attempted {
            return Ok(guard.buvid3.clone());
        }
        guard.attempted = true;

        let url = self.resolve_url(&self.api_base, "/x/frontend/finger/spi");
        let resp = match self.client.get(&url).headers(default_headers()).send().await {
            Ok(r) => r,
            Err(_) => return Ok(None),
        };
        if !resp.status().is_success() {
            return Ok(None);
        }
        let bytes = match read_bytes_bounded(resp, 1024 * 1024).await {
            Ok(b) => b,
            Err(_) => return Ok(None),
        };
        let value: Value = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(_) => return Ok(None),
        };
        let data: FingerSpiData = match decode_envelope(value, "/x/frontend/finger/spi") {
            Ok(d) => d,
            Err(_) => return Ok(None),
        };
        guard.buvid3 = data.b_3.filter(|s| !s.trim().is_empty());
        Ok(guard.buvid3.clone())
    }

    async fn send_json_request(
        &self,
        url: &str,
        params: &BTreeMap<String, String>,
        raw_query: Option<&str>,
        allow_buvid_fetch: bool,
    ) -> BiliApiResult<Value> {
        let mut parsed = Url::parse(url)?;
        if let Some(q) = raw_query {
            parsed.set_query(Some(q));
        } else if !params.is_empty() {
            let mut qp = parsed.query_pairs_mut();
            for (k, v) in params {
                qp.append_pair(k, v);
            }
        }

        let mut req = self.client.get(parsed).headers(default_headers());
        if let Some(cookie) = self.effective_cookie_header(allow_buvid_fetch).await
            && let Ok(val) = HeaderValue::from_str(&cookie)
        {
            req = req.header(COOKIE, val);
        }

        let resp = req.send().await?;
        let status = resp.status();
        let bytes = read_bytes_bounded(resp, MAX_RESPONSE_BYTES).await?;
        if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
            if !status.is_success() && value.get("code").is_none() {
                return Err(status_error(status, url));
            }
            return Ok(value);
        }
        if !status.is_success() {
            return Err(status_error(status, url));
        }
        let value: Value = serde_json::from_slice(&bytes)?;
        Ok(value)
    }

    async fn get_raw_envelope_internal<T: DeserializeOwned>(
        &self,
        path_or_url: &str,
        params: &BTreeMap<String, String>,
        allow_buvid_fetch: bool,
    ) -> BiliApiResult<T> {
        let url = self.resolve_url(&self.api_base, path_or_url);
        let value = self
            .send_json_request(&url, params, None, allow_buvid_fetch)
            .await?;
        decode_envelope(value, path_or_url)
    }

    pub async fn get_envelope<T: DeserializeOwned>(
        &self,
        path_or_url: &str,
        params: &BTreeMap<String, String>,
    ) -> BiliApiResult<T> {
        let allow_buvid = !path_or_url.contains("/x/web-interface/nav")
            && !path_or_url.contains("/x/frontend/finger/spi");
        self.get_raw_envelope_internal(path_or_url, params, allow_buvid)
            .await
    }

    pub async fn get_wbi_envelope<T: DeserializeOwned>(
        &self,
        path_or_url: &str,
        params: BTreeMap<String, String>,
    ) -> BiliApiResult<T> {
        let signed = self.wbi.sign(self, params).await?;
        let query = build_wbi_query_string(&signed);
        let url = self.resolve_url(&self.api_base, path_or_url);
        let value = self.send_json_request(&url, &signed, Some(&query), true).await?;
        decode_envelope(value, path_or_url)
    }

    pub async fn get_raw_json(
        &self,
        url: &str,
        params: &BTreeMap<String, String>,
    ) -> BiliApiResult<Value> {
        self.send_json_request(url, params, None, false).await
    }

    /// Fetches text content without attaching user cookies or following redirects (safe for CDN subtitle URLs).
    pub async fn get_text_unauth(&self, raw_url: &str) -> BiliApiResult<String> {
        let normalized = normalize_https_url(raw_url);
        let parsed = if !self.allow_loopback_targets {
            validate_subtitle_cdn_url(&normalized)?
        } else {
            Url::parse(&normalized)?
        };
        let resp = self
            .short_link_client
            .get(parsed)
            .headers(default_headers())
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(status_error(status, strip_url_query(&normalized)));
        }
        let bytes = read_bytes_bounded(resp, MAX_RESPONSE_BYTES).await?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
}

fn status_error(status: StatusCode, endpoint: &str) -> BiliApiError {
    let endpoint = strip_url_query(endpoint);
    match status {
        StatusCode::PRECONDITION_FAILED => BiliApiError::RiskControl {
            code: -412,
            message: format!("HTTP 412 风控拦截 [{endpoint}]"),
        },
        StatusCode::TOO_MANY_REQUESTS => BiliApiError::RiskControl {
            code: -509,
            message: format!("HTTP 429 请求过频 [{endpoint}]"),
        },
        StatusCode::NOT_FOUND => BiliApiError::NotFound {
            code: -404,
            message: format!("HTTP 404 未找到 [{endpoint}]"),
        },
        StatusCode::FORBIDDEN => BiliApiError::PermissionDenied {
            code: -403,
            message: format!("HTTP 403 无权限 [{endpoint}]"),
        },
        StatusCode::UNAUTHORIZED => BiliApiError::NotLoggedIn {
            code: -101,
            message: format!("HTTP 401 未登录 [{endpoint}]"),
        },
        other => BiliApiError::Api {
            code: other.as_u16() as i64,
            message: format!("HTTP {other} [{endpoint}]"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_server(body: &'static str) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn wbi_mixin_and_sign_match_reference_vector() {
        // Canonical vector from SocialSisterYi/bilibili-API-collect WBI docs.
        let img = extract_wbi_key_from_url(
            "https://i0.hdslb.com/bfs/wbi/7cd084941338484aae1ad9425b84077c.png",
        )
        .unwrap();
        let sub = extract_wbi_key_from_url(
            "https://i0.hdslb.com/bfs/wbi/4932caff0ff746eab6f01bf08b70ac45.png",
        )
        .unwrap();
        assert_eq!(img, "7cd084941338484aae1ad9425b84077c");
        assert_eq!(sub, "4932caff0ff746eab6f01bf08b70ac45");

        let mixin = create_mixin_key(&img, &sub);
        assert_eq!(mixin, "ea1db124af3c7062474693fa704f4ff8");

        let mut params = BTreeMap::new();
        params.insert("foo".into(), "114".into());
        params.insert("bar".into(), "514".into());
        params.insert("baz".into(), "1919810".into());
        let signed = sign_wbi_params(&params, &mixin, 1702204169);
        assert_eq!(signed.get("wts").map(String::as_str), Some("1702204169"));
        assert_eq!(
            signed.get("w_rid").map(String::as_str),
            Some("6149fdadf571698ca7e6a567265cd0ee")
        );
    }

    #[test]
    fn wbi_sanitizes_reserved_punctuation() {
        assert_eq!(sanitize_wbi_value("a!b'c(d)e*f"), "abcdef");
        let mut params = BTreeMap::new();
        params.insert("q".into(), "hello!(world)*'test'".into());
        let signed = sign_wbi_params(&params, "ea1db124af3c7062474693fa704f4ff8", 1700000000);
        assert_eq!(signed.get("q").map(String::as_str), Some("helloworldtest"));
        assert_eq!(signed.get("w_rid").map(String::len), Some(32));
    }

    #[test]
    fn error_codes_map_semantically_with_hints() {
        let e101 = BiliApiError::from_code(-101, "账号未登录", "/x/test");
        assert!(matches!(e101, BiliApiError::NotLoggedIn { code: -101, .. }));
        assert!(!e101.is_retryable());
        assert!(e101.hint().is_some());

        let e404 = BiliApiError::from_code(-404, "啥都木有", "/x/test");
        assert!(matches!(e404, BiliApiError::NotFound { code: -404, .. }));

        let e412 = BiliApiError::from_code(-412, "请求被拦截", "/x/test");
        assert!(matches!(e412, BiliApiError::RiskControl { code: -412, .. }));
        assert!(!e412.is_retryable());

        let e352 = BiliApiError::from_code(-352, "风控校验失败", "/x/test");
        assert!(matches!(e352, BiliApiError::RiskControl { code: -352, .. }));

        let e509 = BiliApiError::from_code(-509, "请求过于频繁", "/x/test");
        assert!(e509.is_retryable());
    }

    #[tokio::test]
    async fn wbi_signer_caches_nav_response_within_ttl() {
        let nav_body = r#"{"code":0,"message":"0","data":{"wbi_img":{"img_url":"https://i0.hdslb.com/bfs/wbi/7cd084941338484aae1ad9425b84077c.png","sub_url":"https://i0.hdslb.com/bfs/wbi/4932caff0ff746eab6f01bf08b70ac45.png"}}}"#;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let handle = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let _ = socket.read(&mut buf).await;
                hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    nav_body.len(),
                    nav_body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });

        let client = BiliApiClient::new_guest(None)
            .unwrap()
            .with_api_base(format!("http://{addr}"))
            .with_fetch_guest_buvid(false);
        let k1 = client.wbi_signer().get_mixin_key(&client).await.unwrap();
        let k2 = client.wbi_signer().get_mixin_key(&client).await.unwrap();
        assert_eq!(k1, "ea1db124af3c7062474693fa704f4ff8");
        assert_eq!(k1, k2);
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        handle.abort();
    }

    #[tokio::test]
    async fn client_fetches_guest_buvid3_and_decodes_envelope() {
        let spi_body = r#"{"code":0,"message":"0","data":{"b_3":"GUEST-BUVID-123"}}"#;
        let (base, handle) = spawn_mock_server(spi_body).await;
        let client = BiliApiClient::new_guest(None)
            .unwrap()
            .with_api_base(base);
        let buvid = client.ensure_guest_buvid().await.unwrap();
        assert_eq!(buvid.as_deref(), Some("GUEST-BUVID-123"));
        assert!(!format!("{client:?}").contains("GUEST-BUVID-123"));
        handle.abort();
    }

    #[test]
    fn cookie_helpers_extract_fields_and_redact_debug() {
        let raw = r#"{"cookie_info":{"cookies":[{"name":"SESSDATA","value":"secret-sess"},{"name":"bili_jct","value":"secret-csrf"},{"name":"DedeUserID","value":"424242"}]}}"#;
        let header = parse_cookie_header_from_json(raw).unwrap();
        assert!(has_sessdata(&header));
        assert_eq!(extract_cookie_value(&header, "bili_jct").as_deref(), Some("secret-csrf"));
        let client = BiliApiClient::from_cookie_header(Some(header), None, None).unwrap();
        assert!(client.is_authenticated());
        assert_eq!(client.current_uid(), Some(424242));
        let dbg = format!("{client:?}");
        assert!(!dbg.contains("secret-sess"));
        assert!(!dbg.contains("secret-csrf"));
    }

    #[tokio::test]
    async fn envelope_and_http_errors_map_correctly() {
        let (base412, h1) = spawn_mock_server(r#"{"code":-412,"message":"blocked"}"#).await;
        let client = BiliApiClient::new_guest(None)
            .unwrap()
            .with_api_base(base412)
            .with_fetch_guest_buvid(false);
        let err = client
            .get_envelope::<serde_json::Value>("/x/test", &BTreeMap::new())
            .await
            .unwrap_err();
        assert!(matches!(err, BiliApiError::RiskControl { code: -412, .. }));
        h1.abort();

        let (base101, h2) = spawn_mock_server(r#"{"code":-101,"message":"not login"}"#).await;
        let client = BiliApiClient::new_guest(None)
            .unwrap()
            .with_api_base(base101)
            .with_fetch_guest_buvid(false);
        let err = client
            .get_envelope::<serde_json::Value>("/x/test", &BTreeMap::new())
            .await
            .unwrap_err();
        assert!(matches!(err, BiliApiError::NotLoggedIn { code: -101, .. }));
        h2.abort();

        let (base404, h3) = spawn_mock_server(r#"{"code":-404,"message":"missing"}"#).await;
        let client = BiliApiClient::new_guest(None)
            .unwrap()
            .with_api_base(base404)
            .with_fetch_guest_buvid(false);
        let err = client
            .get_envelope::<serde_json::Value>("/x/test", &BTreeMap::new())
            .await
            .unwrap_err();
        assert!(matches!(err, BiliApiError::NotFound { code: -404, .. }));
        h3.abort();
    }

    #[tokio::test]
    async fn wbi_signer_refetches_after_ttl_expires() {
        let nav_body = r#"{"code":0,"message":"0","data":{"wbi_img":{"img_url":"https://i0.hdslb.com/bfs/wbi/7cd084941338484aae1ad9425b84077c.png","sub_url":"https://i0.hdslb.com/bfs/wbi/4932caff0ff746eab6f01bf08b70ac45.png"}}}"#;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let handle = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let _ = socket.read(&mut buf).await;
                hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    nav_body.len(),
                    nav_body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });

        let client = BiliApiClient::new_guest(None)
            .unwrap()
            .with_api_base(format!("http://{addr}"))
            .with_wbi_signer(WbiSigner::with_ttl(Duration::from_millis(20)))
            .with_fetch_guest_buvid(false);
        let _ = client.wbi_signer().get_mixin_key(&client).await.unwrap();
        tokio::time::sleep(Duration::from_millis(35)).await;
        let _ = client.wbi_signer().get_mixin_key(&client).await.unwrap();
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
        handle.abort();
    }

    #[tokio::test]
    async fn wbi_signer_accepts_guest_nav_code_minus_101() {
        let nav_body = r#"{"code":-101,"message":"账号未登录","data":{"isLogin":false,"wbi_img":{"img_url":"https://i0.hdslb.com/bfs/wbi/7cd084941338484aae1ad9425b84077c.png","sub_url":"https://i0.hdslb.com/bfs/wbi/4932caff0ff746eab6f01bf08b70ac45.png"}}}"#;
        let (base, handle) = spawn_mock_server(nav_body).await;
        let client = BiliApiClient::new_guest(None)
            .unwrap()
            .with_api_base(base)
            .with_fetch_guest_buvid(false);
        let mixin = client.wbi_signer().get_mixin_key(&client).await.unwrap();
        assert_eq!(mixin, "ea1db124af3c7062474693fa704f4ff8");
        handle.abort();

        // Missing wbi_img with -101 must still fail with NotLoggedIn.
        let (base_err, handle_err) =
            spawn_mock_server(r#"{"code":-101,"message":"账号未登录","data":{"isLogin":false}}"#)
                .await;
        let client_err = BiliApiClient::new_guest(None)
            .unwrap()
            .with_api_base(base_err)
            .with_fetch_guest_buvid(false);
        let err = client_err
            .wbi_signer()
            .get_mixin_key(&client_err)
            .await
            .unwrap_err();
        assert!(matches!(err, BiliApiError::NotLoggedIn { code: -101, .. }));
        handle_err.abort();
    }

    #[tokio::test]
    async fn subtitle_cdn_url_validation_and_no_redirect_ssrf_guard() {
        assert!(validate_subtitle_cdn_url("https://aisubtitle.hdslb.com/bfs/subtitle/abc.json").is_ok());
        assert!(validate_subtitle_cdn_url("https://i0.hdslb.com/sub.json").is_ok());
        assert!(validate_subtitle_cdn_url("https://api.bilibili.com/sub.json").is_ok());
        assert!(validate_subtitle_cdn_url("https://upos.bilivideo.com/sub.json").is_ok());
        assert!(validate_subtitle_cdn_url("https://i1.biliimg.com/sub.json").is_ok());

        for bad in [
            "http://127.0.0.1:8080/sub.json",
            "http://localhost/sub.json",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]/sub.json",
            "https://evil.com/sub.json",
            "https://aisubtitle.hdslb.com.evil.com/sub.json",
            "https://user:pass@aisubtitle.hdslb.com/sub.json",
            "file:///etc/passwd",
        ] {
            assert!(
                validate_subtitle_cdn_url(bad).is_err(),
                "expected rejection for {bad}"
            );
        }

        // Even with allow_loopback_targets=true, 302 redirects must NOT be followed
        // and query strings (auth_key) must not appear in status errors.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let resp = "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });
        let client = BiliApiClient::new_guest(None)
            .unwrap()
            .with_allow_loopback_targets(true);
        let err = client
            .get_text_unauth(&format!("http://{addr}/sub.json?auth_key=SUPER_SECRET"))
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("302"), "{msg}");
        assert!(!msg.contains("SUPER_SECRET"), "query leaked: {msg}");
        handle.abort();

        // Without allow_loopback_targets, loopback URL is rejected before any network call.
        let strict = BiliApiClient::new_guest(None).unwrap();
        assert!(strict.get_text_unauth(&format!("http://{addr}/sub.json")).await.is_err());
    }
}
