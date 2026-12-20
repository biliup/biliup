use super::types::*;
use async_trait::async_trait;
use reqwest::header::{ACCEPT, COOKIE, REFERER, USER_AGENT};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use tracing::warn;
use url::Url;

const VIMEO_PLAYER_BASE: &str = "https://player.vimeo.com";
const VIMEO_REFERER: &str = "https://vimeo.com/";
const VIMEO_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36";

pub struct VimeoVod;

impl Default for VimeoVod {
    fn default() -> Self {
        Self::new()
    }
}

impl VimeoVod {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl VodPlugin for VimeoVod {
    fn meta(&self) -> VodPlatformMeta {
        VodPlatformMeta {
            id: "vimeo",
            name: "Vimeo",
            display_name: "Vimeo",
            example_urls: &[
                "https://vimeo.com/76979871",
                "https://player.vimeo.com/video/76979871",
            ],
            supports_quality_selection: true,
            supports_multi_page: false,
        }
    }

    fn matches(&self, url: &str) -> bool {
        validate_vod_url(url).is_ok() && parse_vimeo_id_and_hash(url).is_some()
    }

    async fn extract(&self, request: VodRequest) -> VodResult<VodInfo> {
        extract_with_base(&request, VIMEO_PLAYER_BASE).await
    }
}

fn is_numeric_id(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn parse_vimeo_id_and_hash(raw: &str) -> Option<(String, Option<String>)> {
    let parsed = Url::parse(raw.trim()).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    let segments: Vec<&str> = parsed
        .path_segments()
        .map(|s| s.filter(|p| !p.is_empty()).collect())
        .unwrap_or_default();

    let query_hash = parsed
        .query_pairs()
        .find(|(k, _)| k == "h")
        .map(|(_, v)| v.into_owned())
        .filter(|s| !s.is_empty());

    if host == "player.vimeo.com" {
        if segments.len() >= 2 && segments[0] == "video" && is_numeric_id(segments[1]) {
            return Some((segments[1].to_string(), query_hash));
        }
        return None;
    }

    if matches!(host.as_str(), "vimeo.com" | "www.vimeo.com") {
        if let Some(id) = segments.first()
            && is_numeric_id(id)
        {
            let path_hash = segments
                .get(1)
                .filter(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_alphanumeric()))
                .map(|h| (*h).to_string());
            return Some(((*id).to_string(), path_hash.or(query_hash)));
        }
        if segments.len() >= 3
            && segments[0].eq_ignore_ascii_case("channels")
            && !segments[1].is_empty()
            && is_numeric_id(segments[2])
        {
            let path_hash = segments
                .get(3)
                .filter(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_alphanumeric()))
                .map(|h| (*h).to_string());
            return Some((segments[2].to_string(), path_hash.or(query_hash)));
        }
    }

    None
}

fn is_vimeo_cookie_allowed(request_url: &str, target_url: &Url) -> bool {
    let Some(target_host) = target_url
        .host_str()
        .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
    else {
        return false;
    };
    if target_host == "vimeo.com" || target_host.ends_with(".vimeo.com") {
        return true;
    }
    if let Ok(req_parsed) = Url::parse(request_url)
        && let Some(req_host) = req_parsed
            .host_str()
            .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
        && req_host == target_host
        && req_parsed.port_or_known_default() == target_url.port_or_known_default()
    {
        return true;
    }
    #[cfg(test)]
    if target_host == "127.0.0.1" {
        return true;
    }
    false
}

fn vimeo_headers() -> HashMap<String, String> {
    let mut headers = HashMap::new();
    headers.insert("User-Agent".to_string(), VIMEO_USER_AGENT.to_string());
    headers.insert("Referer".to_string(), VIMEO_REFERER.to_string());
    headers
}

async fn extract_with_base(request: &VodRequest, player_base: &str) -> VodResult<VodInfo> {
    validate_vod_url(&request.url)?;
    let (video_id, unlisted_hash) = parse_vimeo_id_and_hash(&request.url)
        .ok_or_else(|| VodError::UnsupportedUrl(request.url.clone()))?;

    let mut config_url = Url::parse(&format!(
        "{}/video/{video_id}/config",
        player_base.trim_end_matches('/')
    ))?;
    if let Some(h) = unlisted_hash.as_deref() {
        config_url.query_pairs_mut().append_pair("h", h);
    }

    let mut req = request
        .client
        .get(config_url.clone())
        .header(REFERER, VIMEO_REFERER)
        .header(USER_AGENT, VIMEO_USER_AGENT)
        .header(ACCEPT, "application/json");
    if let Some(raw_cookie) = request
        .credentials
        .raw_cookie
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && is_vimeo_cookie_allowed(&request.url, &config_url)
    {
        req = req.header(COOKIE, raw_cookie);
    }
    let resp = req.send().await?;

    let status = resp.status();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(VodError::LoginRequired(format!(
            "Vimeo 视频 {video_id} 需要权限或密码访问 (HTTP {status})"
        )));
    }
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err(VodError::custom(format!("未找到 Vimeo 视频: {video_id}")));
    }
    if !status.is_success() {
        return Err(VodError::custom(format!("Vimeo 配置请求失败 HTTP {status}")));
    }

    let config: Value = read_json_bounded(resp, MAX_VOD_RESPONSE_BYTES).await?;
    let headers = vimeo_headers();
    let mut info = parse_vimeo_config(&video_id, &config, &headers)?;

    // Fetch HLS master playlist when progressive is empty or lacks Full HD qualities
    let max_prog_height = info
        .formats
        .iter()
        .filter_map(|f| effective_height(f.width, f.height))
        .max()
        .unwrap_or(0);
    if (info.formats.is_empty() || max_prog_height < 1080)
        && let Some(hls_url) = pick_vimeo_hls_url(&config)
    {
        match fetch_vimeo_hls(&request.client, &hls_url, &headers).await {
            Ok(hls_formats) => {
                let existing_heights: HashSet<u32> = info
                    .formats
                    .iter()
                    .filter_map(|f| effective_height(f.width, f.height))
                    .collect();
                for fmt in hls_formats {
                    let is_new_height = effective_height(fmt.width, fmt.height)
                        .map(|h| !existing_heights.contains(&h))
                        .unwrap_or(info.formats.is_empty());
                    if info.formats.is_empty() || is_new_height {
                        info.formats.push(fmt);
                    }
                }
                sort_formats(&mut info.formats);
            }
            Err(err) => {
                warn!(video_id = video_id, error = %err, "Failed to fetch Vimeo HLS playlist");
            }
        }
    }

    if info.formats.is_empty() {
        return Err(VodError::custom(format!(
            "Vimeo 视频 {video_id} 未解析到可下载清晰度"
        )));
    }

    Ok(info)
}

async fn fetch_vimeo_hls(
    http: &reqwest::Client,
    hls_url: &str,
    headers: &HashMap<String, String>,
) -> VodResult<Vec<VodFormat>> {
    validate_vod_url(hls_url)?;
    let resp = http
        .get(hls_url)
        .header(REFERER, VIMEO_REFERER)
        .header(USER_AGENT, VIMEO_USER_AGENT)
        .send()
        .await?;
    if !resp.status().is_success() {
        return Err(VodError::custom(format!(
            "Vimeo HLS HTTP {}",
            resp.status()
        )));
    }
    let manifest = read_text_bounded(resp, MAX_VOD_M3U8_BYTES).await?;
    Ok(parse_hls_master_qualities(hls_url, &manifest, headers))
}

fn pick_vimeo_hls_url(config: &Value) -> Option<String> {
    let hls = config.pointer("/request/files/hls")?;
    let cdns = hls.get("cdns")?.as_object()?;
    let default_cdn = hls.get("default_cdn").and_then(Value::as_str);

    let extract_cdn_url = |cdn_val: &Value| -> Option<String> {
        cdn_val
            .get("url")
            .or_else(|| cdn_val.get("avc_url"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && validate_vod_url(s).is_ok())
            .map(ToOwned::to_owned)
    };

    if let Some(name) = default_cdn
        && let Some(val) = cdns.get(name)
        && let Some(url) = extract_cdn_url(val)
    {
        return Some(url);
    }

    cdns.values().find_map(extract_cdn_url)
}

fn parse_vimeo_config(
    video_id: &str,
    config: &Value,
    headers: &HashMap<String, String>,
) -> VodResult<VodInfo> {
    let video = config.get("video");
    let title = video
        .and_then(|v| v.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("vimeo-{video_id}"));
    let uploader = video
        .and_then(|v| v.pointer("/owner/name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let duration_secs = video
        .and_then(|v| v.get("duration"))
        .and_then(|d| d.as_f64().or_else(|| d.as_u64().map(|n| n as f64)));
    let cover_url = video
        .and_then(|v| v.get("thumbs"))
        .and_then(pick_best_thumb)
        .filter(|u| validate_vod_url(u).is_ok());
    let webpage_url = video
        .and_then(|v| v.get("share_url").or_else(|| v.get("url")))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && validate_vod_url(s).is_ok())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("https://vimeo.com/{video_id}"));
    validate_vod_url(&webpage_url)?;

    let mut formats = Vec::new();
    if let Some(progressive) = config
        .pointer("/request/files/progressive")
        .and_then(Value::as_array)
    {
        for (idx, item) in progressive.iter().enumerate() {
            let Some(url) = item
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && validate_vod_url(s).is_ok())
            else {
                continue;
            };
            let width = item
                .get("width")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&v| v > 0);
            let height = item
                .get("height")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&v| v > 0);
            let eff_h = effective_height(width, height);
            let fps = sanitize_fps(item.get("fps").and_then(Value::as_f64).map(|v| v as f32));
            let quality = item
                .get("quality")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let mime = item.get("mime").and_then(Value::as_str).unwrap_or("video/mp4");
            let is_webm = mime.to_ascii_lowercase().contains("webm");
            let ext = if is_webm { "webm" } else { "mp4" };
            let vcodec = item
                .get("codec")
                .or_else(|| item.get("codecs"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(normalize_codec)
                .or_else(|| if is_webm { None } else { Some("AVC".to_string()) });
            let acodec = if is_webm {
                None
            } else {
                Some("AAC".to_string())
            };
            let format_id = match (eff_h, quality) {
                (Some(h), _) => format!("vimeo-{h}p-{idx}"),
                (None, Some(q)) => format!("vimeo-{q}-{idx}"),
                _ => format!("vimeo-prog-{idx}"),
            };
            let container_bonus = if is_webm { 1 } else { 5 };
            let quality_rank = eff_h
                .unwrap_or(0)
                .saturating_mul(100)
                .saturating_add(fps_rank_u32(fps, 90))
                .saturating_add(container_bonus)
                .saturating_add(video_codec_rank_bonus(vcodec.as_deref()));
            let label = format_quality_label(eff_h, fps, vcodec.as_deref(), false, None);

            formats.push(VodFormat {
                format_id,
                label,
                quality_rank,
                width,
                height,
                fps,
                vcodec,
                acodec,
                bitrate_kbps: None,
                filesize: None,
                ext: ext.to_string(),
                kind: VodStreamKind::Progressive {
                    url: url.to_string(),
                    backup_urls: Vec::new(),
                },
                headers: headers.clone(),
                requires_login: false,
                audio_only: false,
            });
        }
    }

    sort_formats(&mut formats);

    Ok(VodInfo {
        platform: "vimeo".to_string(),
        id: video_id.to_string(),
        title,
        uploader,
        duration_secs,
        cover_url,
        webpage_url,
        description: None,
        current_page: None,
        pages: Vec::new(),
        formats,
    })
}

fn pick_best_thumb(thumbs: &Value) -> Option<String> {
    let map = thumbs.as_object()?;
    let best_numeric = map
        .iter()
        .filter_map(|(k, v)| {
            let size = k.parse::<u32>().ok()?;
            let url = v.as_str()?.trim();
            (!url.is_empty()).then(|| (size, url.to_string()))
        })
        .max_by_key(|(size, _)| *size)
        .map(|(_, url)| url);
    if best_numeric.is_some() {
        return best_numeric;
    }
    map.get("base")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            map.values()
                .find_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(ToOwned::to_owned))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_server(responses: Vec<(String, String)>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut idx = 0usize;
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 8192];
                let _ = socket.read(&mut buf).await;
                let (ct, body) = responses
                    .get(idx)
                    .or_else(|| responses.last())
                    .cloned()
                    .unwrap_or_else(|| ("application/json".to_string(), "{}".to_string()));
                idx += 1;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });
        format!("http://{addr}")
    }

    #[test]
    fn matches_vimeo_urls_properly() {
        let vimeo = VimeoVod::new();
        assert!(vimeo.matches("https://vimeo.com/76979871"));
        assert!(vimeo.matches("https://www.vimeo.com/76979871"));
        assert!(vimeo.matches("https://vimeo.com/76979871/abcdef1234"));
        assert!(vimeo.matches("https://vimeo.com/channels/staffpicks/76979871"));
        assert!(vimeo.matches("https://player.vimeo.com/video/76979871"));
        assert!(vimeo.matches("https://player.vimeo.com/video/76979871?h=abcdef1234"));

        assert!(!vimeo.matches("https://vimeo.com/"));
        assert!(!vimeo.matches("https://vimeo.com/channels/staffpicks"));
        assert!(!vimeo.matches("https://vimeo.com/watch"));
        assert!(!vimeo.matches("https://vimeo.com/abc"));
        assert!(!vimeo.matches("https://www.youtube.com/watch?v=dQw4w9WgXcQ"));

        assert_eq!(
            parse_vimeo_id_and_hash("https://vimeo.com/76979871/deadbeef"),
            Some(("76979871".to_string(), Some("deadbeef".to_string())))
        );
        assert_eq!(
            parse_vimeo_id_and_hash("https://player.vimeo.com/video/76979871?h=cafebabe"),
            Some(("76979871".to_string(), Some("cafebabe".to_string())))
        );
    }

    #[tokio::test]
    async fn extracts_progressive_and_hls_fallback_from_config() {
        let server = spawn_mock_server(vec![
            (
                "application/json".to_string(),
                json!({
                    "video": {
                        "id": 76979871,
                        "title": "The New Vimeo Player",
                        "duration": 62,
                        "owner": { "name": "Vimeo Staff" },
                        "thumbs": {
                            "640": "https://i.vimeocdn.com/640.jpg",
                            "1280": "https://i.vimeocdn.com/1280.jpg",
                            "base": "https://i.vimeocdn.com/base.jpg"
                        }
                    },
                    "request": {
                        "files": {
                            "progressive": [
                                {
                                    "quality": "360p",
                                    "width": 640,
                                    "height": 360,
                                    "fps": 24,
                                    "mime": "video/mp4",
                                    "url": "https://vod-progressive.example/360.mp4"
                                },
                                {
                                    "quality": "720p",
                                    "width": 1280,
                                    "height": 720,
                                    "fps": 24,
                                    "mime": "video/mp4",
                                    "url": "https://vod-progressive.example/720.mp4"
                                }
                            ]
                        }
                    }
                })
                .to_string(),
            ),
        ])
        .await;

        let req = VodRequest {
            client: reqwest::Client::new(),
            url: "https://vimeo.com/76979871".to_string(),
            page: None,
            credentials: VodCredentials::default(),
        };
        let info = extract_with_base(&req, &server).await.unwrap();
        assert_eq!(info.platform, "vimeo");
        assert_eq!(info.id, "76979871");
        assert_eq!(info.title, "The New Vimeo Player");
        assert_eq!(info.uploader.as_deref(), Some("Vimeo Staff"));
        assert_eq!(info.duration_secs, Some(62.0));
        assert_eq!(
            info.cover_url.as_deref(),
            Some("https://i.vimeocdn.com/1280.jpg")
        );
        assert_eq!(info.formats.len(), 2);
        assert_eq!(info.formats[0].height, Some(720));
        assert_eq!(info.formats[1].height, Some(360));
    }

    #[tokio::test]
    async fn extracts_hls_when_progressive_empty() {
        let hls_manifest = "\
#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080,FRAME-RATE=30,CODECS=\"avc1.640028,mp4a.40.2\"
https://skyfire.example/1080p.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=1280x720,FRAME-RATE=30,CODECS=\"avc1.4d401f,mp4a.40.2\"
https://skyfire.example/720p.m3u8
";
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let cfg = json!({
            "video": { "id": 42, "title": "HLS Only Vimeo", "duration": 15 },
            "request": {
                "files": {
                    "progressive": [],
                    "hls": {
                        "default_cdn": "akfire_interconnect_quic",
                        "cdns": {
                            "akfire_interconnect_quic": {
                                "url": format!("{base}/master.m3u8")
                            }
                        }
                    }
                }
            }
        })
        .to_string();
        tokio::spawn(async move {
            for (ct, body) in [
                ("application/json", cfg),
                ("application/vnd.apple.mpegurl", hls_manifest.to_string()),
            ] {
                if let Ok((mut socket, _)) = listener.accept().await {
                    let mut buf = vec![0u8; 4096];
                    let _ = socket.read(&mut buf).await;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                }
            }
        });

        let req = VodRequest {
            client: reqwest::Client::new(),
            url: "https://vimeo.com/42/secret".to_string(),
            page: None,
            credentials: VodCredentials::default(),
        };
        let info = extract_with_base(&req, &base).await.unwrap();
        assert_eq!(info.formats.len(), 2);
        assert_eq!(info.formats[0].height, Some(1080));
        assert!(matches!(info.formats[0].kind, VodStreamKind::Hls { .. }));
    }

    #[tokio::test]
    async fn honors_raw_cookie_and_avoids_avc_aac_labels_on_webm_progressive() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let body = json!({
                "video": { "id": 76979871, "title": "WebM Test", "duration": 10 },
                "request": {
                    "files": {
                        "progressive": [{
                            "quality": "1080p",
                            "width": 1920,
                            "height": 1080,
                            "fps": 30,
                            "mime": "video/webm",
                            "url": "https://vod-progressive.example/1080.webm"
                        }]
                    }
                }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            req
        });

        let req = VodRequest {
            client: reqwest::Client::new(),
            url: "https://vimeo.com/channels/staffpicks/76979871".to_string(),
            page: None,
            credentials: VodCredentials {
                raw_cookie: Some("vimeo_sess=xyz".to_string()),
                ..Default::default()
            },
        };
        let info = extract_with_base(&req, &format!("http://{addr}"))
            .await
            .unwrap();
        let captured = server.await.unwrap();
        assert!(captured.to_ascii_lowercase().contains("cookie: vimeo_sess=xyz"));
        assert_eq!(info.formats[0].ext, "webm");
        assert_eq!(info.formats[0].vcodec, None);
        assert_eq!(info.formats[0].acodec, None);
        assert!(!info.formats[0].headers.contains_key("Cookie"));
    }
}
