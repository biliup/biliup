//! Douyin (TikTok China) live danmaku protocol implementation.
//!
//! Douyin uses Protocol Buffers over WebSocket:
//! - PushFrame wrapper with gzip-compressed payload
//! - Response containing message list
//! - ChatMessage for danmaku content

use std::borrow::Cow;
use std::collections::HashMap;
use std::time::Duration;

use async_trait::async_trait;
use flate2::read::GzDecoder;
use regex::Regex;
use reqwest::header::{COOKIE, HeaderMap, HeaderValue, ORIGIN, REFERER, USER_AGENT};
use tracing::{debug, warn};

use crate::codec::protobuf::{ProtoReader, ProtoValue, ProtoWriter};
use crate::codec::{MAX_DECOMPRESSED_SIZE, decompress_limited};
use crate::error::{DanmakuError, Result};
use crate::message::{ChatMessage, DEFAULT_COLOR, DanmakuEvent};
use crate::protocols::{ConnectionInfo, DecodeResult, HeartbeatConfig, Platform, PlatformContext};

/// Heartbeat packet.
const HEARTBEAT: &[u8] = b":\x02hb";
const PREFLIGHT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const PREFLIGHT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const USER_AGENT_STRING: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";
const DOUYIN_WS_HOSTS: &[&str] = &[
    "wss://webcast100-ws-web-lq.douyin.com/webcast/im/push/v2/",
    "wss://webcast100-ws-web-hl.douyin.com/webcast/im/push/v2/",
    "wss://webcast100-ws-web-lf.douyin.com/webcast/im/push/v2/",
];
const DEFAULT_TTWID: &str = "1%7Cu7ogdHsSmHtxbt4hjDCNvcLfVJz78CTM0TTWU8Hio8w%7C1751545220%7C18aac967e501e9d6c13384335ced3523c46a0b1cc4535c7213bc2506a7f462c8";
const XBOGUS_ALPHABET: &[u8; 64] =
    b"Dkdpgh4ZKsQB80/Mfvw36XI1R25+WUAlEi7NLboqYTOPuzmFjJnryx9HVGcaStCe";
const STANDARD_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const EMPTY_MD5_BYTES: [u8; 2] = [0x45, 0x3f];

const fn build_lookup() -> [u8; 128] {
    let mut table = [0u8; 128];
    let mut i = 0;
    while i < 64 {
        table[STANDARD_ALPHABET[i] as usize] = XBOGUS_ALPHABET[i];
        i += 1;
    }
    table
}

const ALPHABET_LOOKUP: [u8; 128] = build_lookup();

/// Douyin live danmaku protocol.
pub struct Douyin {
    client: reqwest::Client,
}

struct ParsedPushFrame {
    log_id: Option<u64>,
    payload: Vec<u8>,
    is_gzip: bool,
}

struct Response {
    messages: Vec<(String, Vec<u8>)>,
    need_ack: bool,
    internal_ext: Vec<u8>,
}

impl Douyin {
    fn is_allowed_douyin_host(host: &str) -> bool {
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        host == "douyin.com"
            || host.ends_with(".douyin.com")
            || host == "iesdouyin.com"
            || host.ends_with(".iesdouyin.com")
    }

    fn is_allowed_douyin_url(parsed: &url::Url) -> bool {
        matches!(parsed.scheme(), "http" | "https")
            && parsed.host_str().is_some_and(Self::is_allowed_douyin_host)
    }

    fn build_preflight_client() -> reqwest::Client {
        let redirect_policy = reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 10 {
                return attempt.error("too many redirects");
            }
            if !Self::is_allowed_douyin_url(attempt.url()) {
                return attempt.error("blocked cross-domain Douyin redirect");
            }
            attempt.follow()
        });
        reqwest::Client::builder()
            .connect_timeout(PREFLIGHT_CONNECT_TIMEOUT)
            .timeout(PREFLIGHT_REQUEST_TIMEOUT)
            .redirect(redirect_policy)
            .build()
            .expect("failed to build Douyin preflight HTTP client")
    }

    /// Create a new Douyin protocol handler.
    pub fn new() -> Self {
        Self {
            client: Self::build_preflight_client(),
        }
    }

    /// Extract room ID from URL after validating host ownership.
    fn extract_room_id(url: &str) -> Option<String> {
        let parsed = if url.contains("://") {
            url::Url::parse(url).ok()?
        } else {
            url::Url::parse(&format!("https://{url}")).ok()?
        };
        if !Self::is_allowed_douyin_url(&parsed) {
            return None;
        }
        let host = parsed.host_str()?.trim_end_matches('.');
        let segments: Vec<&str> = parsed
            .path_segments()
            .map(|it| it.filter(|s| !s.is_empty()).collect())
            .unwrap_or_default();
        let candidate = if host.eq_ignore_ascii_case("live.douyin.com") {
            segments.first().copied()
        } else if segments
            .first()
            .is_some_and(|s| s.eq_ignore_ascii_case("live"))
        {
            segments.get(1).copied()
        } else {
            None
        }?;
        candidate
            .chars()
            .all(|c| c.is_ascii_digit())
            .then(|| candidate.to_string())
    }

    /// Resolve room ID via preflight HTTP redirect/page inspection when URL is a short or profile link.
    async fn resolve_room_id(&self, url: &str, context: &PlatformContext) -> Result<String> {
        if let Some(id) = Self::extract_room_id(url) {
            return Ok(id);
        }
        let parsed = url::Url::parse(url)
            .map_err(|_| DanmakuError::Decode("Invalid Douyin URL".to_string()))?;
        if !Self::is_allowed_douyin_url(&parsed) {
            return Err(DanmakuError::Decode("Invalid Douyin URL".to_string()));
        }

        let resp = self
            .client
            .get(parsed)
            .headers(Self::default_headers(context))
            .send()
            .await?;
        if let Some(id) = Self::extract_room_id(resp.url().as_str()) {
            return Ok(id);
        }
        let body = resp.text().await?;
        let room_re = Regex::new(r#"roomId["\\]*\s*:\s*["\\]*(\d+)"#)
            .map_err(|e| DanmakuError::Decode(e.to_string()))?;
        room_re
            .captures(&body)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
            .ok_or_else(|| DanmakuError::Decode("Invalid Douyin URL".to_string()))
    }

    /// Generate a random user unique ID.
    fn generate_user_unique_id() -> String {
        use std::time::{SystemTime, UNIX_EPOCH};
        let base = 7300000000000000000u64;
        let range = 699999999999999999u64;
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        let id = base + (ts % range);
        id.to_string()
    }

    /// Generate X-MS-Stub (MD5 of params).
    fn get_x_ms_stub(params: &[(&str, &str)]) -> [u8; 32] {
        let sig_params: String = params
            .iter()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect::<Vec<_>>()
            .join(",");

        hex_md5(sig_params.as_bytes())
    }

    /// Build WebSocket URL with parameters.
    fn build_ws_url(room_id: &str, host: &str) -> String {
        let user_unique_id = Self::generate_user_unique_id();
        let version_code = "180800";
        let webcast_sdk_version = "1.0.15";

        let sig_params = [
            ("live_id", "1"),
            ("aid", "6383"),
            ("version_code", version_code),
            ("webcast_sdk_version", webcast_sdk_version),
            ("room_id", room_id),
            ("sub_room_id", ""),
            ("sub_channel_id", ""),
            ("did_rule", "3"),
            ("user_unique_id", &user_unique_id),
            ("device_platform", "web"),
            ("device_type", ""),
            ("ac", ""),
            ("identity", "audience"),
        ];
        let x_ms_stub = Self::get_x_ms_stub(&sig_params);
        let signature = generate_xbogus(&x_ms_stub, 1);
        let signature = String::from_utf8_lossy(&signature);

        Self::build_ws_url_with_signature(room_id, host, &user_unique_id, &signature)
    }

    fn build_ws_url_with_signature(
        room_id: &str,
        host: &str,
        user_unique_id: &str,
        signature: &str,
    ) -> String {
        let version_code = "180800";
        let webcast_sdk_version = "1.0.15";
        let update_version_code = "1.0.15";

        let ws_params = [
            ("app_name", "douyin_web"),
            ("compress", "gzip"),
            ("device_platform", "web"),
            ("browser_language", "zh-CN"),
            ("browser_platform", "Win32"),
            ("browser_name", "Mozilla"),
            ("browser_version", "120.0.0.0"),
            ("aid", "6383"),
            ("live_id", "1"),
            ("enter_from", "web_live"),
            ("version_code", version_code),
            ("webcast_sdk_version", webcast_sdk_version),
            ("update_version_code", update_version_code),
            ("host", "https://live.douyin.com"),
            ("did_rule", "3"),
            ("identity", "audience"),
            ("endpoint", "live_pc"),
            ("need_persist_msg_count", "15"),
            ("heartbeatDuration", "0"),
            ("room_id", room_id),
            ("user_unique_id", user_unique_id),
            ("signature", signature),
        ];

        let query: String = ws_params
            .iter()
            .map(|(k, v)| format!("{}={}", k, urlencoding::encode(v)))
            .collect::<Vec<_>>()
            .join("&");

        format!("{}?{}", host, query)
    }

    fn build_connection_info(room_id: &str) -> ConnectionInfo {
        let urls = DOUYIN_WS_HOSTS
            .iter()
            .map(|host| Self::build_ws_url(room_id, host))
            .collect::<Vec<_>>();
        let mut iter = urls.into_iter();
        ConnectionInfo::new(iter.next().unwrap()).with_fallback_ws_urls(iter.collect())
    }

    fn default_headers(context: &PlatformContext) -> HeaderMap {
        let mut headers = HeaderMap::new();

        let user_agent = context
            .extra
            .get("user-agent")
            .map(String::as_str)
            .unwrap_or(USER_AGENT_STRING);
        if let Ok(value) = HeaderValue::from_str(user_agent) {
            headers.insert(USER_AGENT, value);
        } else {
            headers.insert(USER_AGENT, HeaderValue::from_static(USER_AGENT_STRING));
        }

        headers.insert(ORIGIN, HeaderValue::from_static("https://live.douyin.com"));

        let referer = context
            .extra
            .get("referer")
            .map(String::as_str)
            .unwrap_or("https://live.douyin.com/");
        if let Ok(value) = HeaderValue::from_str(referer) {
            headers.insert(REFERER, value);
        } else {
            headers.insert(
                REFERER,
                HeaderValue::from_static("https://live.douyin.com/"),
            );
        }

        let cookie = context
            .cookie
            .as_deref()
            .filter(|value| !value.is_empty())
            .map(|value| {
                if value.contains("ttwid") {
                    value.to_string()
                } else if value.ends_with(';') {
                    format!("{}ttwid={};", value, DEFAULT_TTWID)
                } else {
                    format!("{};ttwid={};", value, DEFAULT_TTWID)
                }
            })
            .unwrap_or_else(|| format!("ttwid={};", DEFAULT_TTWID));
        if let Ok(value) = HeaderValue::from_str(&cookie) {
            headers.insert(COOKIE, value);
        }

        headers
    }

    /// Decompress gzip data.
    fn decompress_gzip(data: &[u8]) -> Result<Vec<u8>> {
        decompress_limited(GzDecoder::new(data), "gzip", MAX_DECOMPRESSED_SIZE)
    }

    /// Parse PushFrame.
    /// Fields: 1=seqId, 2=logId, 5=headersList, 6=payloadEncoding, 7=payloadType, 8=payload
    fn parse_push_frame(data: &[u8]) -> Option<ParsedPushFrame> {
        if data.is_empty() {
            return None;
        }
        let mut reader = ProtoReader::new(data);
        let fields = reader.parse_all_strict()?;
        if fields.is_empty() {
            return None;
        }

        let payload_type = match fields.get(&7).and_then(|v| v.first()) {
            Some(value) => value.as_utf8_str()?,
            None => "",
        };
        let payload_encoding = match fields.get(&6).and_then(|v| v.first()) {
            Some(value) => value.as_utf8_str()?,
            None => "",
        };
        let header_declares_gzip = Self::headers_declare_gzip(&fields);

        // Heartbeat / control frames can omit logId; message frames still require it.
        let log_id = match fields.get(&2) {
            Some(values) => Some(values.first()?.as_u64()?),
            None if payload_type != "msg" => None,
            None => return None,
        };
        let mut payload = match fields.get(&8).and_then(|v| v.first()) {
            Some(value) => value.as_raw_bytes()?.to_vec(),
            None => Vec::new(),
        };
        payload.shrink_to_fit();

        let is_gzip = payload.starts_with(&[0x1f, 0x8b])
            || payload_encoding.eq_ignore_ascii_case("gzip")
            || header_declares_gzip;

        Some(ParsedPushFrame {
            log_id,
            payload,
            is_gzip,
        })
    }

    fn headers_declare_gzip(fields: &HashMap<u32, Vec<ProtoValue>>) -> bool {
        fields
            .get(&5)
            .into_iter()
            .flatten()
            .filter_map(ProtoValue::as_raw_bytes)
            .any(|hdr_bytes| {
                let mut rdr = ProtoReader::new(hdr_bytes);
                let Some(hdr_fields) = rdr.parse_all_strict() else {
                    return false;
                };
                let key = hdr_fields
                    .get(&1)
                    .and_then(|v| v.first())
                    .and_then(ProtoValue::as_utf8_str)
                    .unwrap_or("");
                let val = hdr_fields
                    .get(&2)
                    .and_then(|v| v.first())
                    .and_then(ProtoValue::as_utf8_str)
                    .unwrap_or("");
                (key.eq_ignore_ascii_case("compress_type")
                    || key.eq_ignore_ascii_case("content-encoding"))
                    && val.eq_ignore_ascii_case("gzip")
            })
    }

    /// Parse Response.
    /// Fields: 1=messagesList, 5=internalExt, 9=needAck
    fn parse_response(data: &[u8]) -> Option<Response> {
        let mut reader = ProtoReader::new(data);
        let fields = reader.parse_all_strict()?;

        let mut messages = Vec::new();

        // Parse messages list (field 1, repeated); isolate individual malformed sub-messages
        // so one bad entry cannot drop the entire batch or suppress `need_ack`.
        if let Some(msg_list) = fields.get(&1) {
            for msg_value in msg_list {
                let Some(msg_bytes) = msg_value.as_raw_bytes() else {
                    warn!("skipping Douyin Response message entry with non-bytes wire type");
                    continue;
                };
                let mut msg_reader = ProtoReader::new(msg_bytes);
                let Some(msg_fields) = msg_reader.parse_all_strict() else {
                    warn!("skipping malformed Douyin sub-message in Response batch");
                    continue;
                };
                let Some(method) = msg_fields
                    .get(&1)
                    .and_then(|v| v.first())
                    .and_then(ProtoValue::as_utf8_str)
                    .map(|s| {
                        let mut owned = s.to_owned();
                        owned.shrink_to_fit();
                        owned
                    })
                else {
                    continue;
                };
                let payload = match msg_fields.get(&2).and_then(|values| values.first()) {
                    Some(value) => match value.as_raw_bytes() {
                        Some(bytes) => {
                            let mut owned = bytes.to_vec();
                            owned.shrink_to_fit();
                            owned
                        }
                        None => continue,
                    },
                    None => Vec::new(),
                };

                messages.push((method, payload));
            }
        }

        let need_ack = match fields.get(&9).and_then(|v| v.first()) {
            Some(value) => value.as_u64()? != 0,
            None => false,
        };

        let internal_ext = match fields.get(&5).and_then(|v| v.first()) {
            Some(value) => {
                let mut raw = value.as_raw_bytes()?.to_vec();
                raw.shrink_to_fit();
                raw
            }
            None => Vec::new(),
        };

        Some(Response {
            messages,
            need_ack,
            internal_ext,
        })
    }

    /// Parse ChatMessage.
    /// Fields: 2=user(3=nickName), 3=content
    fn parse_chat_message(data: &[u8]) -> Option<(String, String)> {
        let mut reader = ProtoReader::new(data);
        let fields = reader.parse_all_strict()?;

        let content = fields
            .get(&3)
            .and_then(|v| v.first())
            .and_then(ProtoValue::to_string_lossy)
            .map(|s| {
                let mut owned = s.into_owned();
                owned.shrink_to_fit();
                owned
            })?;

        // Try to get username from user field (field 2)
        let name = fields
            .get(&2)
            .and_then(|v| v.first())
            .and_then(ProtoValue::as_raw_bytes)
            .and_then(|user_bytes| {
                let mut user_reader = ProtoReader::new(user_bytes);
                let user_fields = user_reader.parse_all_strict()?;
                user_fields
                    .get(&3) // nickName
                    .and_then(|v| v.first())
                    .and_then(ProtoValue::to_string_lossy)
                    .map(|s| {
                        let mut owned = s.into_owned();
                        owned.shrink_to_fit();
                        owned
                    })
            })
            .unwrap_or_default();

        Some((name, content))
    }

    /// Build ACK packet.
    fn build_ack(log_id: u64, internal_ext: impl AsRef<[u8]>) -> Vec<u8> {
        let mut writer = ProtoWriter::new();
        writer.write_varint_field(2, log_id);
        writer.write_string(7, "ack");
        writer.write_bytes(8, internal_ext.as_ref());
        writer.into_buffer()
    }
}

fn hex_md5(input: &[u8]) -> [u8; 32] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = md5::compute(input);
    let mut output = [0u8; 32];
    for (i, byte) in digest.0.iter().enumerate() {
        output[i * 2] = HEX[(byte >> 4) as usize];
        output[i * 2 + 1] = HEX[(byte & 0x0f) as usize];
    }
    output
}

fn hex_byte(h: u8, l: u8) -> u8 {
    let hi = if h >= b'a' { h - b'a' + 10 } else { h - b'0' };
    let lo = if l >= b'a' { l - b'a' + 10 } else { l - b'0' };
    (hi << 4) | lo
}

fn md5_last2(hex_str: &[u8; 32]) -> [u8; 2] {
    let mut bytes = [0u8; 16];
    for i in 0..16 {
        bytes[i] = hex_byte(hex_str[i * 2], hex_str[i * 2 + 1]);
    }
    let hash = md5::compute(bytes);
    [hash.0[14], hash.0[15]]
}

fn rc4_encrypt(key: u8, data: &mut [u8]) {
    let mut s: [u8; 256] = core::array::from_fn(|i| i as u8);
    let mut j: usize = 0;

    for i in 0..256 {
        j = (j + s[i] as usize + key as usize) % 256;
        s.swap(i, j);
    }

    let mut i: usize = 0;
    j = 0;
    for byte in data.iter_mut() {
        i = (i + 1) % 256;
        j = (j + s[i] as usize) % 256;
        s.swap(i, j);
        *byte ^= s[(s[i] as usize + s[j] as usize) % 256];
    }
}

fn encode_base64(data: &[u8; 12], out: &mut [u8; 16]) {
    const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    let mut input = 0;
    let mut output = 0;
    while input < 12 {
        let b0 = data[input] as usize;
        let b1 = data[input + 1] as usize;
        let b2 = data[input + 2] as usize;

        out[output] = ALPHABET_LOOKUP[B64[(b0 >> 2) & 0x3f] as usize];
        out[output + 1] = ALPHABET_LOOKUP[B64[((b0 << 4) | (b1 >> 4)) & 0x3f] as usize];
        out[output + 2] = ALPHABET_LOOKUP[B64[((b1 << 2) | (b2 >> 6)) & 0x3f] as usize];
        out[output + 3] = ALPHABET_LOOKUP[B64[b2 & 0x3f] as usize];

        input += 3;
        output += 4;
    }
}

fn generate_xbogus(ms_stub: &[u8; 32], counter: u8) -> [u8; 16] {
    let random1 = rand::random::<u8>();
    let random2 = (rand::random::<u8>() as u16 * 255 / 256) as u8;
    let header = 0x40 | (random1 & 0x1f);
    let md5_bytes = md5_last2(ms_stub);
    let mut payload: [u8; 10] = [
        counter & 0x3f,
        0,
        1,
        0x0e,
        EMPTY_MD5_BYTES[0],
        EMPTY_MD5_BYTES[1],
        md5_bytes[0],
        md5_bytes[1],
        random2,
        0,
    ];
    payload[9] = payload[..9].iter().fold(0, |acc, &item| acc ^ item);
    rc4_encrypt(random2, &mut payload);

    let mut final_data = [0u8; 12];
    final_data[0] = header;
    final_data[1] = random2;
    final_data[2..].copy_from_slice(&payload);

    let mut result = [0u8; 16];
    encode_base64(&final_data, &mut result);
    result
}

impl Default for Douyin {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Platform for Douyin {
    fn name(&self) -> &'static str {
        "Douyin"
    }

    async fn get_connection_info(
        &self,
        url: &str,
        context: &PlatformContext,
    ) -> Result<ConnectionInfo> {
        // Get room ID
        let room_id = if let Some(ref id) = context.room_id {
            id.clone()
        } else {
            self.resolve_room_id(url, context).await?
        };

        if let Some(ws_url) = context.extra.get("ws_url") {
            debug!("Douyin WebSocket URL: {}", ws_url);
            return Ok(
                ConnectionInfo::new(ws_url.clone()).with_headers(Self::default_headers(context))
            );
        }

        let ws_info = Self::build_connection_info(&room_id);
        debug!("Douyin WebSocket URL: {}", ws_info.ws_url);

        Ok(ws_info.with_headers(Self::default_headers(context)))
    }

    fn heartbeat_config(&self) -> HeartbeatConfig {
        HeartbeatConfig::binary(HEARTBEAT.to_vec(), Duration::from_secs(10))
            .with_read_timeout(Some(Duration::from_secs(45)))
            .with_ws_ping(Duration::from_secs(20), Duration::from_secs(10))
    }

    fn decode_message(&self, msg: &[u8]) -> Result<DecodeResult> {
        let mut events = Vec::new();
        let mut ack_data = None;

        let ParsedPushFrame {
            log_id,
            payload,
            is_gzip,
        } = Self::parse_push_frame(msg)
            .ok_or_else(|| DanmakuError::Decode("invalid Douyin PushFrame".to_string()))?;

        if payload.is_empty() {
            return Ok(DecodeResult::empty());
        }

        let response_bytes: Cow<'_, [u8]> = if is_gzip {
            Cow::Owned(Self::decompress_gzip(&payload)?)
        } else {
            Cow::Borrowed(payload.as_slice())
        };
        let Response {
            messages,
            need_ack,
            internal_ext,
        } = Self::parse_response(&response_bytes)
            .ok_or_else(|| DanmakuError::Decode("invalid Douyin Response".to_string()))?;

        if need_ack {
            let log_id = log_id
                .ok_or_else(|| DanmakuError::Decode("missing Douyin logId for ACK".to_string()))?;
            ack_data = Some(Self::build_ack(log_id, &internal_ext));
        }

        for (method, msg_payload) in messages {
            if method == "WebcastChatMessage" {
                if let Some((name, content)) = Self::parse_chat_message(&msg_payload) {
                    let mut chat = ChatMessage::new(content).with_color(DEFAULT_COLOR);
                    if !name.is_empty() {
                        chat = chat.with_name(name);
                    }
                    events.push(DanmakuEvent::Chat(chat));
                } else {
                    warn!(
                        payload_len = msg_payload.len(),
                        "failed to decode Douyin WebcastChatMessage"
                    );
                }
            }
        }

        let mut result = DecodeResult::with_events(events);
        if let Some(ack) = ack_data {
            result = result.with_ack(ack);
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write;

    fn push_frame(method: &str, payload: &[u8], need_ack: bool) -> Vec<u8> {
        let mut message = ProtoWriter::new();
        message.write_string(1, method);
        message.write_bytes(2, payload);

        let mut response = ProtoWriter::new();
        response.write_bytes(1, &message.into_buffer());
        response.write_string(5, "internal_ext");
        response.write_varint_field(9, u64::from(need_ack));
        wrap_response("msg", Some(42), response)
    }

    fn wrap_response(kind: &str, log_id: Option<u64>, response: ProtoWriter) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&response.into_buffer()).unwrap();
        let compressed = encoder.finish().unwrap();

        let mut push = ProtoWriter::new();
        if let Some(id) = log_id {
            push.write_varint_field(2, id);
        }
        push.write_string(7, kind);
        push.write_bytes(8, &compressed);
        push.into_buffer()
    }

    fn chat_payload(name: &str, content: &str) -> Vec<u8> {
        let mut user = ProtoWriter::new();
        user.write_string(3, name);

        let mut chat = ProtoWriter::new();
        chat.write_bytes(2, &user.into_buffer());
        chat.write_string(3, content);
        chat.into_buffer()
    }

    #[test]
    fn test_extract_room_id() {
        assert_eq!(
            Douyin::extract_room_id("https://live.douyin.com/123456789"),
            Some("123456789".to_string())
        );
    }

    #[test]
    fn test_generate_user_unique_id() {
        let id = Douyin::generate_user_unique_id();
        let num: u64 = id.parse().unwrap();
        assert!(num >= 7300000000000000000);
        assert!(num < 8000000000000000000);
    }

    #[test]
    fn test_get_x_ms_stub() {
        let params = [("room_id", "123"), ("live_id", "1")];
        let stub = Douyin::get_x_ms_stub(&params);
        assert_eq!(stub.len(), 32); // MD5 hex length
    }

    #[test]
    fn test_build_ack_matches_python_behavior() {
        let ack = Douyin::build_ack(12345, "internal_src:dim|seq:1");
        let mut reader = ProtoReader::new(&ack);
        let fields = reader.parse_all();

        assert_eq!(fields[&2][0].as_u64(), Some(12345));
        assert_eq!(fields[&7][0].as_str(), Some("ack"));
        assert_eq!(fields[&8][0].as_str(), Some("internal_src:dim|seq:1"));
    }

    #[test]
    fn test_default_headers_use_context_values() {
        let context = PlatformContext::new().with_cookie("ttwid=test;");
        let mut context = context;
        context
            .extra
            .insert("user-agent".to_string(), "TestAgent/1.0".to_string());
        context.extra.insert(
            "referer".to_string(),
            "https://live.douyin.com/123".to_string(),
        );

        let headers = Douyin::default_headers(&context);
        assert_eq!(headers[USER_AGENT], "TestAgent/1.0");
        assert_eq!(headers[REFERER], "https://live.douyin.com/123");
        assert_eq!(headers[COOKIE], "ttwid=test;");
        assert_eq!(headers[ORIGIN], "https://live.douyin.com");
    }

    #[test]
    fn decode_chat_message_and_ack() {
        let result = Douyin::new()
            .decode_message(&push_frame(
                "WebcastChatMessage",
                &chat_payload("测试用户", "测试弹幕"),
                true,
            ))
            .unwrap();

        assert_eq!(result.events.len(), 1);
        assert!(result.ack.is_some());
        match &result.events[0] {
            DanmakuEvent::Chat(chat) => {
                assert_eq!(chat.content, "测试弹幕");
                assert_eq!(chat.name.as_deref(), Some("测试用户"));
            }
            event => panic!("expected chat event, got {event:?}"),
        }
    }

    #[test]
    fn non_chat_message_is_a_valid_empty_result() {
        let result = Douyin::new()
            .decode_message(&push_frame("WebcastLikeMessage", b"ignored", false))
            .unwrap();
        assert!(result.events.is_empty());
        assert!(result.ack.is_none());
    }

    #[test]
    fn heartbeat_without_log_id_is_not_a_decode_error() {
        let mut response = ProtoWriter::new();
        response.write_varint_field(3, 1);
        let result = Douyin::new()
            .decode_message(&wrap_response("hb", None, response))
            .unwrap();
        assert!(result.events.is_empty());
        assert!(result.ack.is_none());
    }

    #[test]
    fn missing_log_id_is_still_an_error_for_messages_and_ack_requests() {
        for (kind, need_ack) in [("msg", false), ("hb", true)] {
            let mut response = ProtoWriter::new();
            response.write_varint_field(9, u64::from(need_ack));
            let frame = wrap_response(kind, None, response);
            assert!(Douyin::new().decode_message(&frame).is_err());
        }
    }

    #[test]
    fn malformed_push_frame_and_gzip_are_errors() {
        assert!(Douyin::new().decode_message(b"not protobuf").is_err());

        let mut heartbeat = ProtoWriter::new();
        heartbeat.write_string(7, "hb");
        heartbeat.write_bytes(8, b"not gzip");
        assert!(
            Douyin::new()
                .decode_message(&heartbeat.into_buffer())
                .is_err()
        );

        let mut push = ProtoWriter::new();
        push.write_varint_field(2, 42);
        push.write_string(7, "msg");
        push.write_bytes(8, b"not gzip");
        assert!(Douyin::new().decode_message(&push.into_buffer()).is_err());
    }

    #[test]
    fn oversized_gzip_payload_is_rejected() {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(&vec![b'x'; MAX_DECOMPRESSED_SIZE + 1])
            .unwrap();
        let compressed = encoder.finish().unwrap();
        assert!(matches!(
            Douyin::decompress_gzip(&compressed),
            Err(DanmakuError::Compression(_))
        ));
    }

    #[test]
    fn omitted_or_uncompressed_push_frame_payload_is_handled_gracefully() {
        // 1. Heartbeat reply omitting both logId (2) and payload (8), matching `HEARTBEAT = b":\x02hb"`.
        let empty_hb = Douyin::new().decode_message(HEARTBEAT).unwrap();
        assert!(empty_hb.events.is_empty());
        assert!(empty_hb.ack.is_none());

        // 2. PushFrame with explicit empty payload (field 8 = b"").
        let mut empty_msg = ProtoWriter::new();
        empty_msg.write_varint_field(2, 99);
        empty_msg.write_string(7, "msg");
        empty_msg.write_bytes(8, b"");
        let empty_res = Douyin::new()
            .decode_message(&empty_msg.into_buffer())
            .unwrap();
        assert!(empty_res.events.is_empty());
        assert!(empty_res.ack.is_none());

        // 3. Uncompressed Response payload (non-gzip PushFrame.payload).
        let mut sub_msg = ProtoWriter::new();
        sub_msg.write_string(1, "WebcastChatMessage");
        sub_msg.write_bytes(2, &chat_payload("Alice", "Uncompressed hello"));

        let mut response = ProtoWriter::new();
        response.write_bytes(1, &sub_msg.into_buffer());
        response.write_string(5, "ext_plain");
        response.write_varint_field(9, 1);

        let mut raw_push = ProtoWriter::new();
        raw_push.write_varint_field(2, 77);
        raw_push.write_string(7, "msg");
        raw_push.write_bytes(8, &response.into_buffer());

        let decoded = Douyin::new()
            .decode_message(&raw_push.into_buffer())
            .unwrap();
        assert_eq!(decoded.events.len(), 1);
        assert!(decoded.ack.is_some());
        match &decoded.events[0] {
            DanmakuEvent::Chat(chat) => {
                assert_eq!(chat.name.as_deref(), Some("Alice"));
                assert_eq!(chat.content, "Uncompressed hello");
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn internal_ext_and_chat_with_control_chars_or_groups_preserve_batch_and_ack() {
        use crate::codec::protobuf::WireType;

        let mut sub_msg = ProtoWriter::new();
        sub_msg.write_string(1, "WebcastChatMessage");
        sub_msg.write_bytes(2, &chat_payload("昵称\x7f用户", "弹幕\x7f内容"));
        // Add a deprecated group inside the sub-message to verify end-to-end skipping.
        sub_msg.write_tag(15, WireType::StartGroup);
        sub_msg.write_varint_field(1, 123);
        sub_msg.write_tag(15, WireType::EndGroup);

        let mut response = ProtoWriter::new();
        response.write_bytes(1, &sub_msg.into_buffer());
        // Malformed sibling sub-message must not abort valid messages or need_ack.
        response.write_bytes(1, &[0x0a, 0x05, b'x']);
        let ext_with_del = b"cursor:1\x7fext:\x80";
        response.write_bytes(5, ext_with_del);
        response.write_varint_field(9, 1);

        let frame = wrap_response("msg", Some(888), response);
        let result = Douyin::new().decode_message(&frame).unwrap();
        assert_eq!(result.events.len(), 1);
        match &result.events[0] {
            DanmakuEvent::Chat(chat) => {
                assert_eq!(chat.name.as_deref(), Some("昵称\x7f用户"));
                assert_eq!(chat.content, "弹幕\x7f内容");
                assert_eq!(chat.content.capacity(), chat.content.len());
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let ack = result.ack.expect("need_ack must produce ACK frame");
        let ack_fields = ProtoReader::new(&ack).parse_all_strict().unwrap();
        assert_eq!(ack_fields[&2][0].as_u64(), Some(888));
        assert_eq!(ack_fields[&7][0].as_str(), Some("ack"));
        assert_eq!(ack_fields[&8][0].as_raw_bytes(), Some(&ext_with_del[..]));
    }

    #[test]
    fn xbogus_signature_special_chars_are_percent_encoded_in_ws_url() {
        let sig = "Dkdp+h4Z/sQB80==";
        let ws_url = Douyin::build_ws_url_with_signature(
            "123456",
            "wss://webcast100-ws-web-lq.douyin.com/webcast/im/push/v2/",
            "7300000000000000001",
            sig,
        );
        assert!(
            ws_url.contains("signature=Dkdp%2Bh4Z%2FsQB80%3D%3D"),
            "unexpected ws_url: {ws_url}"
        );
        let parsed = url::Url::parse(&ws_url).unwrap();
        let decoded_sig = parsed
            .query_pairs()
            .find(|(k, _)| k == "signature")
            .map(|(_, v)| v.into_owned());
        assert_eq!(decoded_sig.as_deref(), Some(sig));
    }

    #[tokio::test]
    async fn resolve_room_id_rejects_spoofed_hosts_and_cross_domain_redirects() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let douyin = Douyin::new();
        let ctx = PlatformContext::new().with_cookie("sessionid=secret_token;");

        for spoofed in [
            "https://evil.example/?douyin.com",
            "https://evil.example/?ref=live.douyin.com/123456",
            "https://evil-douyin.com/123456",
            "https://douyin.com.evil.example/live/123456",
            "ftp://live.douyin.com/123456",
        ] {
            assert!(Douyin::extract_room_id(spoofed).is_none(), "{spoofed}");
            let err = douyin.get_connection_info(spoofed, &ctx).await.unwrap_err();
            assert!(matches!(err, DanmakuError::Decode(_)), "{spoofed}: {err:?}");
        }

        for allowed in [
            "https://douyin.com/live/1",
            "https://www.douyin.com/live/1",
            "https://v.douyin.com/abc",
            "https://iesdouyin.com/share/live/1",
            "https://www.iesdouyin.com/share/live/1",
        ] {
            let parsed = url::Url::parse(allowed).unwrap();
            assert!(Douyin::is_allowed_douyin_url(&parsed), "{allowed}");
        }

        // Verify `build_preflight_client` blocks 3xx redirects leaving douyin.com / iesdouyin.com
        // before ever connecting to the redirect target.
        let attacker = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let attacker_addr = attacker.local_addr().unwrap();

        let redirector = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirector_addr = redirector.local_addr().unwrap();
        let redirect_task = tokio::spawn(async move {
            if let Ok((mut stream, _)) = redirector.accept().await {
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{attacker_addr}/leak\r\nContent-Length: 0\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let client = Douyin::build_preflight_client();
        let res = client
            .get(format!("http://{redirector_addr}/start"))
            .header(COOKIE, "sessionid=secret")
            .send()
            .await;
        assert!(res.is_err(), "redirect to non-Douyin host must fail");
        assert!(
            tokio::time::timeout(Duration::from_millis(50), attacker.accept())
                .await
                .is_err(),
            "attacker target must never receive redirected request"
        );
        redirect_task.abort();
    }

    #[test]
    fn heartbeat_config_enables_read_timeout_and_ws_ping_liveness() {
        let hb = Douyin::new().heartbeat_config();
        assert_eq!(hb.interval, Duration::from_secs(10));
        assert_eq!(hb.read_timeout, Some(Duration::from_secs(45)));
        assert_eq!(hb.ws_ping_interval, Some(Duration::from_secs(20)));
        assert_eq!(hb.ws_pong_timeout, Some(Duration::from_secs(10)));
    }
}
