use crate::server::common::construct_headers;
use crate::server::errors::{AppError, AppResult};
use crate::uploader::build_stateless_client;
use biliup::downloader::flv_parser::{
    SoundFormat, TagData, aac_audio_packet_header, header, script_data, tag_data, tag_header,
};
use biliup::downloader::flv_writer;
use biliup::downloader::flv_writer::{FlvTag, TagDataHeader};
use biliup::downloader::httpflv::{self, Connection, map_parse_err};
use biliup::downloader::live::{
    DownloaderHint, LiveCredentials, LiveOptions, LiveRequest, LiveStatus, builtin_plugins,
};
use biliup::downloader::util::{LifecycleFile, Segmentable};
use biliup::downloader::{hls, live};
use bytes::{Buf, BufMut, Bytes, BytesMut};
use error_stack::{Report, ResultExt};
use reqwest::header::{ACCEPT_ENCODING, HeaderMap, HeaderValue};
use serde_json::Value;
use std::collections::HashMap;
use std::io::{BufReader, BufWriter, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use tracing::{info, warn};

#[derive(Debug, Clone, PartialEq, Eq)]
struct LoadedCookie {
    header_value: String,
    is_bilibili_login_file: bool,
}

pub async fn download(
    url: &str,
    output: String,
    split_size: Option<u64>,
    split_time: Option<humantime::Duration>,
) -> AppResult<()> {
    download_with_options(url, output, split_size, split_time, None, None).await
}

pub async fn download_with_options(
    url: &str,
    output: String,
    split_size: Option<u64>,
    split_time: Option<humantime::Duration>,
    user_cookie: Option<&Path>,
    proxy: Option<&str>,
) -> AppResult<()> {
    let segmentable = Segmentable::new(split_time.map(|t| t.into()), split_size);
    let check_client = build_stateless_client(HeaderMap::new(), proxy)?;

    let Some(plugin) = builtin_plugins()
        .into_iter()
        .find(|plugin| plugin.matches(url))
    else {
        warn!("not find extractor for {url}");
        return Ok(());
    };

    let loaded_cookie = load_user_cookie(user_cookie, url);
    let mut options = LiveOptions::default();
    let mut credentials = LiveCredentials::default();
    apply_cookie_to_plugin(
        plugin.name(),
        user_cookie,
        loaded_cookie.as_ref(),
        &mut options,
        &mut credentials,
    );

    let request = LiveRequest {
        client: check_client.client,
        url: url.to_string(),
        name: url.to_string(),
        options,
        credentials,
    };

    let status = plugin
        .check_stream(request)
        .await
        .map_err(|err| Report::new(AppError::Custom(err.to_string())))?;
    let LiveStatus::Live { mut stream } = status else {
        warn!("stream is offline: {url}");
        return Ok(());
    };

    if plugin.name() != "Bilibili"
        && let Some(cookie) = loaded_cookie.as_ref().filter(|c| !c.is_bilibili_login_file)
        && !has_cookie_header(&stream.stream_headers)
        && same_host(url, &stream.raw_stream_url)
    {
        stream
            .stream_headers
            .insert("cookie".to_string(), cookie.header_value.clone());
    }

    match stream.downloader_hint {
        DownloaderHint::StreamGears | DownloaderHint::Ffmpeg => {
            download_stream(
                &stream.raw_stream_url,
                &stream.stream_headers,
                &stream.title,
                &output,
                segmentable,
                proxy,
            )
            .await
        }
        DownloaderHint::Streamlink | DownloaderHint::YtDlp => {
            Err(Report::new(AppError::Custom(format!(
                "biliup download 不支持 {} 的 {:?} 运行时下载，请使用服务端录制链路",
                stream.platform, stream.downloader_hint
            ))))
        }
    }
}

fn load_user_cookie(user_cookie: Option<&Path>, target_url: &str) -> Option<LoadedCookie> {
    let path = user_cookie?;
    if !path.exists() {
        if path != Path::new("cookies.json") {
            warn!("指定的 Cookie 文件不存在: {}", path.display());
        }
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    parse_cookie_content(&text, target_url)
}

fn parse_cookie_content(raw: &str, target_url: &str) -> Option<LoadedCookie> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let target_host = url::Url::parse(target_url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()));

    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        if let Some(cookies) = value
            .get("cookie_info")
            .and_then(|info| info.get("cookies"))
            .and_then(Value::as_array)
        {
            let header_value = cookies
                .iter()
                .filter_map(|item| {
                    let name = item.get("name")?.as_str()?.trim();
                    let val = item.get("value")?.as_str()?.trim();
                    (!name.is_empty()).then(|| format!("{name}={val}"))
                })
                .collect::<Vec<_>>()
                .join("; ");
            return (!header_value.is_empty()).then_some(LoadedCookie {
                header_value,
                is_bilibili_login_file: true,
            });
        }

        if let Some(items) = value.as_array() {
            let header_value = items
                .iter()
                .filter(|item| {
                    match (
                        target_host.as_deref(),
                        item.get("domain").and_then(Value::as_str),
                    ) {
                        (Some(host), Some(domain)) => cookie_domain_matches(host, domain),
                        _ => true,
                    }
                })
                .filter_map(|item| {
                    let name = item.get("name")?.as_str()?.trim();
                    let val = item.get("value")?.as_str()?.trim();
                    (!name.is_empty()).then(|| format!("{name}={val}"))
                })
                .collect::<Vec<_>>()
                .join("; ");
            return (!header_value.is_empty()).then_some(LoadedCookie {
                header_value,
                is_bilibili_login_file: false,
            });
        }
        return None;
    }

    // Netscape cookies.txt format (7 tab-separated columns).
    if trimmed.lines().any(|line| {
        let line = line.strip_prefix("#HttpOnly_").unwrap_or(line);
        !line.starts_with('#') && line.split('\t').count() >= 7
    }) {
        let pairs: Vec<String> = trimmed
            .lines()
            .filter_map(|line| {
                let line = line.trim();
                let line = line.strip_prefix("#HttpOnly_").unwrap_or(line);
                if line.is_empty() || line.starts_with('#') {
                    return None;
                }
                let cols: Vec<&str> = line.split('\t').collect();
                if cols.len() < 7 {
                    return None;
                }
                if let Some(host) = target_host.as_deref()
                    && !cookie_domain_matches(host, cols[0])
                {
                    return None;
                }
                let name = cols[5].trim();
                let val = cols[6].trim();
                (!name.is_empty()).then(|| format!("{name}={val}"))
            })
            .collect();
        return (!pairs.is_empty()).then_some(LoadedCookie {
            header_value: pairs.join("; "),
            is_bilibili_login_file: false,
        });
    }

    // Raw single-line Cookie header string.
    let single_line = trimmed
        .strip_prefix("Cookie:")
        .or_else(|| trimmed.strip_prefix("cookie:"))
        .unwrap_or(trimmed)
        .trim();
    if !single_line.is_empty()
        && !single_line.contains('\n')
        && !single_line.contains('\r')
        && single_line.contains('=')
        && HeaderValue::from_str(single_line).is_ok()
    {
        return Some(LoadedCookie {
            header_value: single_line.to_string(),
            is_bilibili_login_file: false,
        });
    }

    None
}

fn cookie_domain_matches(host: &str, cookie_domain: &str) -> bool {
    let domain = cookie_domain
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase();
    !domain.is_empty() && (host == domain || host.ends_with(&format!(".{domain}")))
}

fn same_host(a: &str, b: &str) -> bool {
    let (Ok(ua), Ok(ub)) = (url::Url::parse(a), url::Url::parse(b)) else {
        return false;
    };
    match (ua.host_str(), ub.host_str()) {
        (Some(ha), Some(hb)) => ha.eq_ignore_ascii_case(hb),
        _ => false,
    }
}

fn has_cookie_header(headers: &HashMap<String, String>) -> bool {
    headers.keys().any(|k| k.eq_ignore_ascii_case("cookie"))
}

fn apply_cookie_to_plugin(
    plugin_name: &str,
    cookie_path: Option<&Path>,
    loaded: Option<&LoadedCookie>,
    options: &mut LiveOptions,
    credentials: &mut LiveCredentials,
) {
    match plugin_name {
        "Bilibili" => {
            if let Some(path) = cookie_path.filter(|p| p.is_file()) {
                credentials.bilibili_cookie_file = Some(path.to_path_buf());
            }
            if let Some(cookie) = loaded {
                credentials.bilibili_cookie = Some(cookie.header_value.clone());
            }
        }
        "Youtube" => {
            if let Some(path) = cookie_path.filter(|p| p.is_file())
                && loaded.is_none_or(|c| !c.is_bilibili_login_file)
            {
                credentials.youtube_cookie = Some(path.to_path_buf());
            }
        }
        _ => {
            let Some(cookie) = loaded.filter(|c| !c.is_bilibili_login_file) else {
                return;
            };
            let val = cookie.header_value.clone();
            match plugin_name {
                "Douyin" => credentials.douyin_cookie = Some(val),
                "Douyu" => credentials.douyu_cookie = Some(val),
                "TwitCasting" => credentials.twitcasting_cookie = Some(val),
                "Twitch" | "TwitchVideos" => credentials.twitch_cookie = Some(val),
                "Kuaishou" => options.kuaishou.cookie = Some(val),
                _ => {}
            }
        }
    }
}

async fn download_stream(
    url: &str,
    headers: &HashMap<String, String>,
    title: &str,
    output: &str,
    segmentable: Segmentable,
    proxy: Option<&str>,
) -> AppResult<()> {
    let output = expand_download_output(output, title);
    let headers = construct_headers(headers).map_err(|err| Report::new(AppError::Custom(err)))?;
    let mut client = build_stateless_client(headers.clone(), proxy)?;
    client.headers = headers;

    match live::media_ext_from_url(url).as_deref() {
        Some("m3u8" | "ts") => {
            let file = LifecycleFile::new(&output, "ts");
            hls::download(url, &client, file, segmentable, None)
                .await
                .change_context_lazy(|| AppError::Unknown)
        }
        _ => {
            client
                .headers
                .append(ACCEPT_ENCODING, HeaderValue::from_static("gzip, deflate"));
            let response = client
                .retryable(url)
                .await
                .change_context_lazy(|| AppError::Unknown)?;
            let mut connection = Connection::new(response);
            let flv_header = connection
                .read_frame(9)
                .await
                .change_context_lazy(|| AppError::Unknown)?;
            map_parse_err(header(&flv_header), "flv header")
                .change_context_lazy(|| AppError::Unknown)?;
            let file = LifecycleFile::new(&output, "flv");
            httpflv::download_with_result(connection, file, segmentable, None)
                .await
                .change_context_lazy(|| AppError::Unknown)
        }
    }
}

pub fn generate_json(mut file_name: PathBuf) -> AppResult<()> {
    // let args: Vec<String> = env::args().collect();
    // let file_name = &args[1];
    let flv_file = std::fs::File::open(&file_name).change_context_lazy(|| AppError::Unknown)?;
    let buf_reader = BufReader::new(flv_file);
    let mut reader = Reader::new(buf_reader);

    let mut script_tag_count = 0;
    let mut audio_tag_count = 0;
    let mut video_tag_count = 0;
    let mut tag_count = 0;
    let _err_count = 0;
    let flv_header = reader
        .read_required_frame(9)
        .change_context_lazy(|| AppError::Unknown)?;
    // file_name.parent().and_then(|p|p + file_name.file_name()+".json");
    // Vec::clear()
    let (_, header) = map_parse_err(header(&flv_header), "flv header")
        .change_context_lazy(|| AppError::Unknown)?;
    file_name = json_output_path(&file_name);
    // file_name.extend(".json");
    // file_name.with_extension()
    let file = std::fs::File::options()
        .create_new(true)
        .write(true)
        .open(&file_name)
        .change_context_lazy(|| AppError::Custom(format!("file name: {}", file_name.display())))?;
    let mut writer = BufWriter::new(file);
    flv_writer::to_json(&mut writer, &header).change_context_lazy(|| AppError::Unknown)?;
    loop {
        let _previous_tag_size = reader
            .read_required_frame(4)
            .change_context_lazy(|| AppError::Unknown)?;

        let t_header = reader
            .read_frame(11)
            .change_context_lazy(|| AppError::Unknown)?;
        if t_header.is_empty() {
            break;
        }
        let (_, tag_header) =
            map_parse_err(tag_header(&t_header), "tag header").change_context(AppError::Unknown)?;
        tag_count += 1;
        let bytes = reader
            .read_required_frame(tag_header.data_size as usize)
            .change_context_lazy(|| AppError::Unknown)?;
        let (i, flv_tag_data) = map_parse_err(
            tag_data(tag_header.tag_type, tag_header.data_size as usize)(&bytes),
            "tag data",
        )
        .change_context(AppError::Unknown)?;

        let flv_tag = match flv_tag_data {
            TagData::Audio(audio_data) => {
                audio_tag_count += 1;

                let packet_type = if audio_data.sound_format == SoundFormat::AAC {
                    let (_, packet_header) = map_parse_err(
                        aac_audio_packet_header(audio_data.sound_data),
                        "AAC packet header",
                    )
                    .change_context(AppError::Unknown)?;
                    Some(packet_header.packet_type)
                } else {
                    None
                };

                FlvTag {
                    header: tag_header,
                    data: TagDataHeader::Audio {
                        sound_format: audio_data.sound_format,
                        sound_rate: audio_data.sound_rate,
                        sound_size: audio_data.sound_size,
                        sound_type: audio_data.sound_type,
                        packet_type,
                    },
                }
            }
            TagData::Video(video_data) => {
                video_tag_count += 1;

                FlvTag {
                    header: tag_header,
                    data: TagDataHeader::Video {
                        frame_type: video_data.frame_type,
                        codec_id: video_data.codec_id,
                        packet_type: video_data.packet_type,
                        composition_time: video_data
                            .packet_type
                            .map(|_| video_data.composition_time),
                        fourcc: video_data.fourcc_name(),
                    },
                }
            }
            TagData::Script => {
                script_tag_count += 1;

                let (_, tag_data) = map_parse_err(script_data(i), "script data")
                    .change_context(AppError::Unknown)?;

                FlvTag {
                    header: tag_header,
                    data: TagDataHeader::Script(tag_data),
                }
            }
        };
        flv_writer::to_json(&mut writer, &flv_tag).change_context_lazy(|| AppError::Unknown)?;
    }
    writer.flush().change_context(AppError::Unknown)?;
    info!("tag count: {tag_count}");
    info!("script tag count: {script_tag_count}");
    info!("audio tag count: {audio_tag_count}");
    info!("video tag count: {video_tag_count}");
    Ok(())
}

fn sanitize_download_title(title: &str) -> String {
    let mut sanitized = String::with_capacity(title.len());
    for ch in title.chars() {
        match ch {
            '/' | '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*' => sanitized.push('_'),
            c if c.is_control() => sanitized.push('_'),
            _ => sanitized.push(ch),
        }
    }
    while sanitized.contains("..") {
        sanitized = sanitized.replace("..", "_");
    }
    let trimmed = sanitized.trim_start().trim_end_matches([' ', '.']);
    if trimmed.is_empty() || trimmed == "." {
        return "_".to_string();
    }
    if is_windows_reserved_device_name(trimmed) {
        return format!("_{trimmed}");
    }
    trimmed.to_string()
}

fn is_windows_reserved_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_matches(' ');
    matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn expand_download_output(output: &str, title: &str) -> String {
    if !output.contains("{title}") {
        return output.to_string();
    }
    let safe_title = sanitize_download_title(title).replace('%', "%%");
    output.replace("{title}", &safe_title)
}

fn json_output_path(file_name: &std::path::Path) -> PathBuf {
    let mut out = file_name.to_path_buf();
    match out.extension().filter(|ext| !ext.is_empty()) {
        Some(ext) => {
            let mut combined = ext.to_os_string();
            combined.push(".json");
            out.set_extension(combined);
        }
        None => {
            out.set_extension("json");
        }
    }
    out
}

pub struct Reader<T> {
    read: T,
    buffer: BytesMut,
}

impl<T: Read> Reader<T> {
    fn new(read: T) -> Reader<T> {
        Reader {
            read,
            buffer: BytesMut::with_capacity(8 * 1024),
        }
    }

    fn read_frame(&mut self, chunk_size: usize) -> std::io::Result<Bytes> {
        let mut buf = [0u8; 8 * 1024];
        loop {
            if chunk_size <= self.buffer.len() {
                let bytes = Bytes::copy_from_slice(&self.buffer[..chunk_size]);
                self.buffer.advance(chunk_size);
                return Ok(bytes);
            }
            // BytesMut::with_capacity(0).deref_mut()
            // tokio::fs::File::open("").read()
            // self.read_buf.
            let n = match self.read.read(&mut buf) {
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if n == 0 {
                if !self.buffer.is_empty() {
                    return Err(std::io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "truncated FLV frame",
                    ));
                }
                return Ok(self.buffer.split().freeze());
            }
            self.buffer.put_slice(&buf[..n]);
        }
    }

    fn read_required_frame(&mut self, chunk_size: usize) -> std::io::Result<Bytes> {
        let bytes = self.read_frame(chunk_size)?;
        if bytes.len() != chunk_size {
            return Err(std::io::Error::new(
                ErrorKind::UnexpectedEof,
                "missing FLV frame",
            ));
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod cli_safety_tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn sanitize_and_expand_download_title_blocks_traversal_and_illegal_filename_chars() {
        let out = expand_download_output(
            "recordings/{title}_%Y-%m-%d",
            "../../etc/passwd\\..\\1/2 决赛: <冠军?> *|\" 100%...",
        );
        assert!(!out.contains(".."), "path traversal remained: {out}");
        assert!(
            out.starts_with("recordings/"),
            "explicit output directory should be preserved: {out}"
        );
        let after_dir = out.strip_prefix("recordings/").unwrap();
        assert!(
            !after_dir.contains('/') && !after_dir.contains('\\'),
            "title injected path separator: {after_dir}"
        );
        for illegal in ['<', '>', ':', '"', '|', '?', '*'] {
            assert!(
                !after_dir.contains(illegal),
                "illegal char {illegal} in {after_dir}"
            );
        }

        // Trailing dots/spaces stripped when {title} is at the end of the template.
        let bare = expand_download_output("{title}", "room title. . .   ");
        assert_eq!(bare, "room title");

        // Degenerate and reserved device names remain safe on Windows & Unix.
        assert_eq!(sanitize_download_title(".."), "_");
        assert_eq!(sanitize_download_title("...   "), "_");
        assert_eq!(sanitize_download_title("CON"), "_CON");
        assert_eq!(sanitize_download_title("nul.flv"), "_nul.flv");

        // Escaped `%` in title survives chrono strftime formatting in LifecycleFile.
        let formatted = biliup::downloader::util::format_filename(&expand_download_output(
            "{title}_%Y",
            "50% off %",
        ));
        assert!(formatted.starts_with("50% off %_"));
    }

    #[test]
    fn dump_flv_extensionless_input_writes_single_dot_json() {
        let dir = tempfile::tempdir().unwrap();
        let valid = super::tests_flv_fixture();

        let no_ext = dir.path().join("raw_capture");
        std::fs::write(&no_ext, &valid).unwrap();
        generate_json(no_ext.clone()).unwrap();

        let expected = dir.path().join("raw_capture.json");
        let double_dot = dir.path().join("raw_capture..json");
        assert!(
            expected.is_file(),
            "expected {} to exist",
            expected.display()
        );
        assert!(
            !double_dot.exists(),
            "extensionless input must not create {}",
            double_dot.display()
        );

        assert_eq!(
            json_output_path(Path::new("trailing_dot.")),
            PathBuf::from("trailing_dot.json")
        );
        assert_eq!(
            json_output_path(Path::new("video.flv")),
            PathBuf::from("video.flv.json")
        );
    }
}

#[cfg(test)]
fn tests_flv_fixture() -> Vec<u8> {
    let payload = b"\xaf\x01";
    let mut data = b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00".to_vec();
    data.push(8);
    data.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
    data.extend_from_slice(&[0; 7]);
    data.extend_from_slice(payload);
    data.extend_from_slice(&(11 + payload.len() as u32).to_be_bytes());
    data
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn flv_with_tag(tag_type: u8, payload: &[u8]) -> Vec<u8> {
        let mut data = b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00".to_vec();
        data.push(tag_type);
        data.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
        data.extend_from_slice(&[0; 7]);
        data.extend_from_slice(payload);
        data.extend_from_slice(&(11 + payload.len() as u32).to_be_bytes());
        data
    }

    #[test]
    fn dump_flv_rejects_truncated_codec_and_script_headers_without_panicking() {
        let dir = tempfile::tempdir().unwrap();
        for (name, tag_type, payload) in [
            ("aac", 8, &b"\xaf"[..]),
            ("avc", 9, &b"\x17"[..]),
            ("script", 18, &b"\x02"[..]),
        ] {
            let path = dir.path().join(format!("{name}.flv"));
            std::fs::write(&path, flv_with_tag(tag_type, payload)).unwrap();
            assert!(
                generate_json(path).is_err(),
                "accepted malformed {name} header"
            );
        }
    }

    #[test]
    fn dump_flv_distinguishes_clean_eof_from_truncated_frames() {
        let dir = tempfile::tempdir().unwrap();
        let valid = flv_with_tag(8, b"\xaf\x01");
        let path = dir.path().join("valid.flv");
        std::fs::write(&path, &valid).unwrap();
        generate_json(path.clone()).unwrap();
        let json = std::fs::read_to_string(path.with_extension("flv.json")).unwrap();
        assert_eq!(json.lines().count(), 2);

        let path = dir.path().join("truncated.flv");
        std::fs::write(&path, &valid[..valid.len() - 2]).unwrap();
        assert!(generate_json(path).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn dump_flv_output_creation_failure_does_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input.flv");
        std::fs::write(&path, flv_with_tag(8, b"\xaf\x01")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("missing"), path.with_extension("flv.json"))
            .unwrap();
        assert!(generate_json(path).is_err());
    }

    async fn spawn_flv_server(payload: Vec<u8>) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_requests = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen_requests);

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let seen = Arc::clone(&seen_clone);
                let body = payload.clone();
                tokio::spawn(async move {
                    let mut buf = [0_u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    seen.lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&buf[..n]).into_owned());
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&body).await;
                });
            }
        });

        (format!("http://{addr}/live.flv"), seen_requests)
    }

    fn valid_minimal_flv() -> Vec<u8> {
        let mut data = Vec::new();
        // 9-byte FLV header + 4-byte PreviousTagSize0
        data.extend_from_slice(b"FLV\x01\x04\x00\x00\x00\x09\x00\x00\x00\x00");
        // Audio tag (AAC sequence header, 4 bytes payload: 0xAF 0x00 0x12 0x10)
        let payload = [0xAF_u8, 0x00, 0x12, 0x10];
        data.push(8); // Audio tag type
        data.extend_from_slice(&[0x00, 0x00, payload.len() as u8]); // DataSize = 4
        data.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]); // Timestamp = 0
        data.extend_from_slice(&[0x00, 0x00, 0x00]); // StreamID = 0
        data.extend_from_slice(&payload);
        data.extend_from_slice(&((11 + payload.len()) as u32).to_be_bytes());
        data
    }

    #[tokio::test]
    async fn flv_download_propagates_non_flv_and_corrupt_tag_errors() {
        let dir = tempfile::tempdir().unwrap();
        let out_template = dir.path().join("out").to_string_lossy().into_owned();

        // 1. Non-FLV payload must return Err (non-zero CLI exit).
        let (bad_header_url, _) = spawn_flv_server(b"<html>403 Forbidden</html>".to_vec()).await;
        let err_res = download_stream(
            &bad_header_url,
            &HashMap::new(),
            "test",
            &out_template,
            Segmentable::default(),
            None,
        )
        .await;
        assert!(err_res.is_err(), "non-FLV response must fail");

        // 2. Valid 9-byte FLV header followed by truncated tag header before any valid tag must fail via download_with_result.
        let mut corrupt_flv = b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00".to_vec();
        corrupt_flv.extend_from_slice(b"\x09\x00\x00\x10\x00"); // 5-byte truncated tag header
        let (corrupt_url, _) = spawn_flv_server(corrupt_flv).await;
        let corrupt_res = download_stream(
            &corrupt_url,
            &HashMap::new(),
            "test",
            &out_template,
            Segmentable::default(),
            None,
        )
        .await;
        assert!(
            corrupt_res.is_err(),
            "corrupted FLV stream must propagate Err instead of returning Ok"
        );
    }

    #[tokio::test]
    async fn download_stream_routes_via_http_proxy_and_sends_cookie_header() {
        let dir = tempfile::tempdir().unwrap();
        let out_prefix = dir.path().join("proxy_live").to_string_lossy().into_owned();
        let flv_bytes = valid_minimal_flv();

        // Spawn an HTTP forward proxy returning the FLV stream directly and recording the request.
        let (proxy_endpoint, seen_reqs) = spawn_flv_server(flv_bytes).await;
        let proxy_origin = proxy_endpoint.trim_end_matches("/live.flv").to_string();

        let mut headers = HashMap::new();
        headers.insert("cookie".to_string(), "sid=abc123; token=xyz".to_string());

        download_stream(
            "http://stream.origin.invalid/room/test.flv",
            &headers,
            "room",
            &out_prefix,
            Segmentable::default(),
            Some(&proxy_origin),
        )
        .await
        .expect("proxied FLV download should succeed");

        let reqs = seen_reqs.lock().unwrap();
        assert!(!reqs.is_empty(), "proxy must receive the download request");
        let raw_req = reqs[0].to_ascii_lowercase();
        assert!(
            raw_req.contains("http://stream.origin.invalid/room/test.flv"),
            "proxy should receive target URL: {}",
            reqs[0]
        );
        assert!(
            raw_req.contains("cookie: sid=abc123; token=xyz"),
            "cookie header must be forwarded: {}",
            reqs[0]
        );
    }

    #[test]
    fn user_cookie_wires_bilibili_and_platform_cookies_without_cross_site_leak() {
        let dir = tempfile::tempdir().unwrap();
        let bili_cookie_path = dir.path().join("cookies.json");
        std::fs::write(
            &bili_cookie_path,
            r#"{"cookie_info":{"cookies":[{"name":"SESSDATA","value":"secret_sess"},{"name":"bili_jct","value":"csrf123"}]}}"#,
        )
        .unwrap();

        let bili_loaded =
            load_user_cookie(Some(&bili_cookie_path), "https://live.bilibili.com/100").unwrap();
        assert!(bili_loaded.is_bilibili_login_file);
        assert_eq!(
            bili_loaded.header_value,
            "SESSDATA=secret_sess; bili_jct=csrf123"
        );

        // Bilibili plugin receives bilibili_cookie + bilibili_cookie_file.
        let mut opts = LiveOptions::default();
        let mut creds = LiveCredentials::default();
        apply_cookie_to_plugin(
            "Bilibili",
            Some(&bili_cookie_path),
            Some(&bili_loaded),
            &mut opts,
            &mut creds,
        );
        assert_eq!(
            creds.bilibili_cookie.as_deref(),
            Some("SESSDATA=secret_sess; bili_jct=csrf123")
        );
        assert_eq!(
            creds.bilibili_cookie_file.as_deref(),
            Some(bili_cookie_path.as_path())
        );

        // Non-Bilibili plugin must NOT receive Bilibili SESSDATA from default cookies.json!
        let mut other_opts = LiveOptions::default();
        let mut other_creds = LiveCredentials::default();
        apply_cookie_to_plugin(
            "Douyu",
            Some(&bili_cookie_path),
            Some(&bili_loaded),
            &mut other_opts,
            &mut other_creds,
        );
        assert!(other_creds.douyu_cookie.is_none());

        // Raw Cookie file wires cleanly to Douyin / Douyu / Kuaishou.
        let raw_cookie_path = dir.path().join("douyin_cookie.txt");
        std::fs::write(&raw_cookie_path, "Cookie: ttwid=1%7Cabc; odin_tt=xyz\n").unwrap();
        let raw_loaded =
            load_user_cookie(Some(&raw_cookie_path), "https://live.douyin.com/123").unwrap();
        assert!(!raw_loaded.is_bilibili_login_file);
        let mut dy_opts = LiveOptions::default();
        let mut dy_creds = LiveCredentials::default();
        apply_cookie_to_plugin(
            "Douyin",
            Some(&raw_cookie_path),
            Some(&raw_loaded),
            &mut dy_opts,
            &mut dy_creds,
        );
        assert_eq!(
            dy_creds.douyin_cookie.as_deref(),
            Some("ttwid=1%7Cabc; odin_tt=xyz")
        );
    }
}
