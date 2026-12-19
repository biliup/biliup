use crate::server::errors::{AppError, AppResult};
use axum::http::HeaderValue;
use axum::http::header::{CONTENT_TYPE, USER_AGENT};
use bytes::Bytes;
use error_stack::ResultExt;
use reqwest::header::HeaderMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use tracing::{error, info, instrument};
use url::Url;

const MAX_COVER_BYTES: usize = 16 * 1024 * 1024;
const MAX_COVER_DIMENSION: u32 = 8192;
const MAX_COVER_PIXELS: u64 = 33_554_432;
const MAX_DECODE_ALLOC_BYTES: u64 = 128 * 1024 * 1024;

static COVER_TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// 支持的图片格式
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Jpg,
    Png,
    Webp,
}

impl ImageFormat {
    /// 从 URL 路径中检测图片格式
    fn detect(url_path: &str) -> Option<Self> {
        let lower = url_path.to_ascii_lowercase();
        if let Some((_, ext)) = lower.rsplit_once('.') {
            match ext {
                "jpg" | "jpeg" => return Some(Self::Jpg),
                "png" => return Some(Self::Png),
                "webp" => return Some(Self::Webp),
                _ => {}
            }
        }
        [
            (".jpg", Self::Jpg),
            (".jpeg", Self::Jpg),
            (".png", Self::Png),
            (".webp", Self::Webp),
        ]
        .into_iter()
        .find(|(ext, _)| lower.contains(ext))
        .map(|(_, fmt)| fmt)
    }

    fn from_content_type_or_magic(content_type: Option<&str>, bytes: &[u8]) -> Option<Self> {
        if let Some(ct) = content_type {
            let essence = ct.split(';').next().unwrap_or_default().trim();
            match essence.to_ascii_lowercase().as_str() {
                "image/jpeg" | "image/jpg" => return Some(Self::Jpg),
                "image/png" => return Some(Self::Png),
                "image/webp" => return Some(Self::Webp),
                _ => {}
            }
        }
        match image::guess_format(bytes).ok()? {
            image::ImageFormat::Jpeg => Some(Self::Jpg),
            image::ImageFormat::Png => Some(Self::Png),
            image::ImageFormat::WebP => Some(Self::Webp),
            _ => None,
        }
    }

    const fn as_ext(self) -> &'static str {
        match self {
            Self::Jpg => "jpg",
            Self::Png => "png",
            Self::Webp => "webp",
        }
    }

    const fn needs_conversion(self) -> bool {
        matches!(self, Self::Webp)
    }
}

fn default_cover_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        USER_AGENT,
        HeaderValue::from_static("Mozilla/5.0 (Windows NT 10.0; Win64; x64)"),
    );
    headers
}

/// 封面下载器
/// 下载封面图片
#[instrument(skip(headers, client), fields(url = %url))]
async fn download(
    url: &str,
    filename: &str,
    base_dir: PathBuf,
    headers: &HeaderMap,
    client: reqwest::Client,
) -> AppResult<PathBuf> {
    let parsed =
        Url::parse(url).change_context_lazy(|| AppError::Custom(String::from("无效的 URL")))?;

    let url_format = ImageFormat::detect(parsed.path());
    let save_dir = base_dir;
    tokio::fs::create_dir_all(&save_dir)
        .await
        .change_context_lazy(|| AppError::Custom(String::from("创建目录失败")))?;

    if let Some(format) = url_format {
        let final_ext = if format.needs_conversion() {
            "jpg"
        } else {
            format.as_ext()
        };
        let final_path = save_dir.join(format!("{filename}.{final_ext}"));
        if tokio::fs::try_exists(&final_path).await.unwrap_or(false) {
            return Ok(final_path);
        }
        if format.needs_conversion() {
            let legacy_webp = save_dir.join(format!("{filename}.webp"));
            if tokio::fs::try_exists(&legacy_webp).await.unwrap_or(false) {
                return convert_cached_webp_to_jpg(&legacy_webp, &final_path).await;
            }
        }
    }

    let (raw_bytes, upstream_ct) = fetch_bytes(url, headers, &client).await?;
    let format = url_format
        .or_else(|| ImageFormat::from_content_type_or_magic(upstream_ct.as_deref(), &raw_bytes))
        .ok_or_else(|| AppError::Custom(format!("不支持的图片格式: {url}")))?;

    let (encoded_bytes, out_ext) =
        tokio::task::spawn_blocking(move || validate_and_prepare_cover_bytes(raw_bytes, format))
            .await
            .map_err(|e| AppError::Custom(format!("封面解码任务异常: {e}")))??;

    let final_path = save_dir.join(format!("{filename}.{out_ext}"));
    write_atomically(&save_dir, filename, out_ext, &encoded_bytes).await?;
    Ok(final_path)
}

async fn fetch_bytes(
    url: &str,
    headers: &HeaderMap,
    client: &reqwest::Client,
) -> AppResult<(Bytes, Option<String>)> {
    let mut response = client
        .get(url)
        .headers(headers.clone())
        .send()
        .await
        .change_context_lazy(|| AppError::Custom(String::from("网络请求失败")))?
        .error_for_status()
        .change_context_lazy(|| AppError::Custom(String::from("服务器返回错误状态")))?;

    if let Some(len) = response.content_length()
        && len > MAX_COVER_BYTES as u64
    {
        return Err(AppError::Custom("封面图片体积超过上限".into()).into());
    }

    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .change_context_lazy(|| AppError::Custom(String::from("读取响应数据失败")))?
    {
        if body.len().saturating_add(chunk.len()) > MAX_COVER_BYTES {
            return Err(AppError::Custom("封面图片体积超过上限".into()).into());
        }
        body.extend_from_slice(&chunk);
    }
    if body.is_empty() {
        return Err(AppError::Custom("封面图片内容为空".into()).into());
    }
    Ok((Bytes::from(body), content_type))
}

fn validate_dimensions(bytes: &[u8]) -> AppResult<(image::ImageFormat, u32, u32)> {
    let reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .change_context_lazy(|| AppError::Custom(String::from("识别封面格式失败")))?;
    let guessed = reader
        .format()
        .ok_or_else(|| AppError::Custom(String::from("无法识别封面图片格式")))?;
    let (width, height) = reader
        .into_dimensions()
        .change_context_lazy(|| AppError::Custom(String::from("读取封面尺寸失败")))?;
    if width == 0
        || height == 0
        || width > MAX_COVER_DIMENSION
        || height > MAX_COVER_DIMENSION
        || (width as u64).saturating_mul(height as u64) > MAX_COVER_PIXELS
    {
        return Err(AppError::Custom(format!("封面尺寸超出安全上限: {width}x{height}")).into());
    }
    Ok((guessed, width, height))
}

fn validate_and_prepare_cover_bytes(
    bytes: Bytes,
    declared_format: ImageFormat,
) -> AppResult<(Bytes, &'static str)> {
    let (guessed, _, _) = validate_dimensions(&bytes)?;
    let needs_jpeg = declared_format.needs_conversion() || guessed == image::ImageFormat::WebP;
    if !needs_jpeg {
        let ext = match guessed {
            image::ImageFormat::Jpeg => "jpg",
            image::ImageFormat::Png => "png",
            _ => declared_format.as_ext(),
        };
        return Ok((bytes, ext));
    }

    let mut reader = image::ImageReader::with_format(Cursor::new(&bytes), guessed);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_COVER_DIMENSION);
    limits.max_image_height = Some(MAX_COVER_DIMENSION);
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    reader.limits(limits);

    let rgb = reader
        .decode()
        .change_context_lazy(|| AppError::Custom(String::from("打开图片失败")))?
        .to_rgb8();
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 90)
        .encode_image(&rgb)
        .change_context_lazy(|| AppError::Custom(String::from("保存 JPG 失败")))?;
    Ok((Bytes::from(out), "jpg"))
}

async fn convert_cached_webp_to_jpg(src: &Path, dst: &Path) -> AppResult<PathBuf> {
    let raw = tokio::fs::read(src)
        .await
        .change_context_lazy(|| AppError::Custom(String::from("读取缓存封面失败")))?;
    let (jpg_bytes, _) = tokio::task::spawn_blocking(move || {
        validate_and_prepare_cover_bytes(Bytes::from(raw), ImageFormat::Webp)
    })
    .await
    .map_err(|e| AppError::Custom(format!("封面解码任务异常: {e}")))??;

    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    let stem = dst.file_stem().and_then(|s| s.to_str()).unwrap_or("cover");
    write_atomically(parent, stem, "jpg", &jpg_bytes).await?;
    let _ = tokio::fs::remove_file(src).await;
    Ok(dst.to_path_buf())
}

async fn write_atomically(
    dir: &Path,
    filename: &str,
    ext: &str,
    bytes: &[u8],
) -> AppResult<PathBuf> {
    let seq = COVER_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_path = dir.join(format!(
        ".{filename}.{}.{seq}.{ext}.part",
        std::process::id()
    ));
    let final_path = dir.join(format!("{filename}.{ext}"));
    if let Err(e) = tokio::fs::write(&temp_path, bytes).await {
        let _ = tokio::fs::remove_file(&temp_path).await;
        return Err(e).change_context_lazy(|| AppError::Custom(String::from("写入文件失败")));
    }
    if let Err(e) = tokio::fs::rename(&temp_path, &final_path).await {
        let _ = tokio::fs::remove_file(&temp_path).await;
        return Err(e).change_context_lazy(|| AppError::Custom(String::from("保存封面文件失败")));
    }
    Ok(final_path)
}

pub async fn download_cover_with(
    url: &str,
    enabled: bool,
    fmtname: &str,
    client: reqwest::Client,
) -> Option<PathBuf> {
    if !enabled {
        return None;
    }

    let headers = default_cover_headers();

    match download(url, fmtname, PathBuf::from("data/cover"), &headers, client).await {
        Ok(path) => {
            let display_path = tokio::fs::canonicalize(&path)
                .await
                .unwrap_or_else(|_| path.clone());
            info!("封面下载成功，路径：{}", display_path.display());
            Some(path)
        }
        Err(e) => {
            error!("封面下载失败: {e:#}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn serve_once(
        content_type: &'static str,
        body: Vec<u8>,
    ) -> (std::net::SocketAddr, Arc<Mutex<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured_req = Arc::new(Mutex::new(String::new()));
        let captured_clone = Arc::clone(&captured_req);
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut req_buf = Vec::new();
                let mut chunk = [0_u8; 1024];
                loop {
                    let n = stream.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    req_buf.extend_from_slice(&chunk[..n]);
                    if req_buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                *captured_clone.lock().unwrap() = String::from_utf8_lossy(&req_buf).into_owned();
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes()).await;
                let _ = stream.write_all(&body).await;
            }
        });
        (addr, captured_req)
    }

    #[tokio::test]
    async fn download_attaches_headers_and_transcodes_webp_to_jpg_off_executor() {
        let mut webp_bytes = Vec::new();
        let img = image::RgbaImage::from_pixel(16, 12, image::Rgba([200, 40, 60, 255]));
        img.write_to(&mut Cursor::new(&mut webp_bytes), image::ImageFormat::WebP)
            .unwrap();

        let (addr, captured_req) = serve_once("image/webp", webp_bytes).await;
        let dir = tempfile::tempdir().unwrap();
        let headers = default_cover_headers();
        let url = format!("http://{addr}/live/cover.webp");

        let saved = download(
            &url,
            "room-cover",
            dir.path().to_path_buf(),
            &headers,
            reqwest::Client::new(),
        )
        .await
        .unwrap();

        assert_eq!(saved, dir.path().join("room-cover.jpg"));
        assert!(saved.exists());
        assert!(!dir.path().join("room-cover.webp").exists());

        let req_text = captured_req.lock().unwrap().to_ascii_lowercase();
        assert!(
            req_text.contains("user-agent: mozilla/5.0 (windows nt 10.0; win64; x64)"),
            "constructed headers must be sent on the HTTP request, got:\n{req_text}"
        );

        let (fmt, w, h) = validate_dimensions(&std::fs::read(&saved).unwrap()).unwrap();
        assert_eq!(fmt, image::ImageFormat::Jpeg);
        assert_eq!((w, h), (16, 12));
    }

    #[tokio::test]
    async fn download_rejects_oversized_image_dimensions_before_full_decode() {
        // Minimal PNG header + IHDR chunk claiming 20000x20000 pixels (~1.6 GB RGBA if decoded).
        let mut crafted_png = Vec::from(&b"\x89PNG\r\n\x1a\n"[..]);
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&20_000_u32.to_be_bytes());
        ihdr.extend_from_slice(&20_000_u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA
        crafted_png.extend_from_slice(&(ihdr.len() as u32).to_be_bytes());
        crafted_png.extend_from_slice(b"IHDR");
        crafted_png.extend_from_slice(&ihdr);
        crafted_png.extend_from_slice(&0_u32.to_be_bytes()); // CRC placeholder (into_dimensions reads IHDR width/height)

        let (addr, _) = serve_once("image/png", crafted_png).await;
        let dir = tempfile::tempdir().unwrap();
        let headers = default_cover_headers();
        let url = format!("http://{addr}/bomb.png");

        let err = download(
            &url,
            "bomb",
            dir.path().to_path_buf(),
            &headers,
            reqwest::Client::new(),
        )
        .await
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("尺寸超出安全上限") || msg.contains("读取封面尺寸失败"),
            "unexpected error: {msg}"
        );
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            0,
            "rejected cover must leave zero files on disk"
        );
    }

    #[tokio::test]
    async fn download_supports_extensionless_cdn_cover_urls() {
        let mut png_bytes = Vec::new();
        let img = image::RgbImage::from_pixel(8, 8, image::Rgb([10, 20, 30]));
        img.write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .unwrap();

        let (addr, _) = serve_once("image/png", png_bytes).await;
        let dir = tempfile::tempdir().unwrap();
        let headers = default_cover_headers();
        let url = format!("http://{addr}/bfs/live/new_room_cover_no_ext");

        let saved = download(
            &url,
            "extless",
            dir.path().to_path_buf(),
            &headers,
            reqwest::Client::new(),
        )
        .await
        .unwrap();
        assert_eq!(saved, dir.path().join("extless.png"));
        assert!(saved.exists());
    }
}
