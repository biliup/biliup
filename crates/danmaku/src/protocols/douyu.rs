//! Douyu live danmaku protocol implementation.
//!
//! Douyu uses STT (Serialized Text Transfer) format over TCP / WebSocket:
//! - Binary header: length (4 bytes LE) + length (4 bytes LE) + type (4 bytes LE)
//! - Body: STT-encoded text + null terminator
//! - Message types: loginreq, joingroup, chatmsg, dgb (gift), uenter

use std::time::Duration;

use async_trait::async_trait;
use regex::Regex;
use reqwest::header::{HeaderMap, HeaderValue, ORIGIN, REFERER, USER_AGENT};
use tracing::debug;

use crate::codec::stt;
use crate::error::{DanmakuError, Result};
use crate::message::{ChatMessage, DEFAULT_COLOR, DanmakuEvent, EnterMessage, GiftMessage};
use crate::protocols::{
    ConnectionInfo, DecodeResult, HeartbeatConfig, Platform, PlatformContext, RegistrationData,
};

/// TCP endpoints for Douyu danmaku.
const TCP_URL: &str = "tcp://danmuproxy.douyu.com:8601";
const FALLBACK_TCP_URL: &str = "tcp://danmuproxy.douyu.com:8602";
const USER_AGENT_STRING: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

/// Message type code (client -> server = 689, server -> client = 690).
const MSG_TYPE: u32 = 689; // 0x02b1

/// Minimum payload length field in Douyu header (`len2:4 + msg_type:4 = 8`).
const MIN_PACKET_LEN_FIELD: usize = 8;

/// Maximum single Douyu packet length field (1 MiB) to guard against corrupted headers.
const MAX_PACKET_LEN_FIELD: usize = 1 << 20;

/// Heartbeat packet: type@=mrkl/
const HEARTBEAT: &[u8] = &[
    0x14, 0x00, 0x00, 0x00, // length = 20
    0x14, 0x00, 0x00, 0x00, // length = 20
    0xb1, 0x02, 0x00, 0x00, // type = 689
    0x74, 0x79, 0x70, 0x65, 0x40, 0x3d, 0x6d, 0x72, 0x6b, 0x6c, 0x2f, 0x00, // type@=mrkl/\0
];

/// Map Douyu `col` (`1..=6`) color indices to standard Douyu RGB palette values,
/// defaulting `0` and unrecognized/missing indices to white (`0xFFFFFF`).
fn color_from_code(code: Option<&str>) -> u32 {
    match code.map(str::trim) {
        Some("1") => 0xFF1515,                 // 16717077: red
        Some("2") => 0x1E87F0,                 // 2000880:  blue
        Some("3") => 0x7AC84B,                 // 8046667:  green
        Some("4") => 0xFF7F00,                 // 16744192: orange
        Some("5") => 0x9B39F4,                 // 10172916: purple
        Some("6") => 0xFF69B4,                 // 16738740: pink
        Some("0") | None | _ => DEFAULT_COLOR, // 0xFFFFFF: white
    }
}

/// Douyu live danmaku protocol.
pub struct Douyu;

impl Douyu {
    /// Create a new Douyu protocol handler.
    pub fn new() -> Self {
        Self
    }

    /// Extract room ID from URL (`douyu.com/<id>` or `?rid=<id>`).
    fn extract_room_id(url: &str) -> Option<String> {
        let query_re = Regex::new(r"[?&]rid=(\d+)").ok()?;
        if let Some(id) = query_re.captures(url).and_then(|c| c.get(1)) {
            return Some(id.as_str().to_string());
        }

        let path_re = Regex::new(r"douyu\.com/(\d+)").ok()?;
        path_re
            .captures(url)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
    }

    /// Build default WebSocket headers.
    fn default_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(ORIGIN, HeaderValue::from_static("https://www.douyu.com"));
        headers.insert(REFERER, HeaderValue::from_static("https://www.douyu.com"));
        headers.insert(USER_AGENT, HeaderValue::from_static(USER_AGENT_STRING));
        headers
    }

    /// Build a STT packet with header.
    fn build_packet(data: &str) -> Vec<u8> {
        let body = data.as_bytes();
        let length = (9 + body.len()) as u32; // header(8) + type(4) - length(4) + body + null

        let mut packet = Vec::with_capacity(12 + body.len() + 1);

        // Length (twice, little-endian)
        packet.extend_from_slice(&length.to_le_bytes());
        packet.extend_from_slice(&length.to_le_bytes());

        // Message type (little-endian)
        packet.extend_from_slice(&MSG_TYPE.to_le_bytes());

        // Body + null terminator
        packet.extend_from_slice(body);
        packet.push(0x00);

        packet
    }

    /// Parse all concatenated Douyu binary packets (and any multi-STT segments inside a body)
    /// from a single WebSocket or TCP frame.
    fn parse_messages(data: &[u8]) -> Vec<DanmakuEvent> {
        let mut events = Vec::new();
        if data.is_empty() {
            return events;
        }

        // Plain STT fallback if raw text without 12-byte binary header is passed.
        if data.starts_with(b"type@=") {
            for segment in data.split(|&b| b == 0).filter(|part| !part.is_empty()) {
                let text = String::from_utf8_lossy(segment);
                if let Some(event) = Self::parse_stt_message(&text) {
                    events.push(event);
                }
            }
            return events;
        }

        let mut start = 0;
        while start + 12 <= data.len() {
            let len1 = u32::from_le_bytes([
                data[start],
                data[start + 1],
                data[start + 2],
                data[start + 3],
            ]) as usize;
            let len2 = u32::from_le_bytes([
                data[start + 4],
                data[start + 5],
                data[start + 6],
                data[start + 7],
            ]) as usize;

            if !(MIN_PACKET_LEN_FIELD..=MAX_PACKET_LEN_FIELD).contains(&len1) || len1 != len2 {
                debug!(
                    offset = start,
                    len1,
                    len2,
                    remaining = data.len() - start,
                    "Stopping Douyu multi-packet scan on invalid header length"
                );
                break;
            }

            let Some(frame_end) = start.checked_add(4).and_then(|n| n.checked_add(len1)) else {
                break;
            };
            if frame_end > data.len() {
                break;
            }

            let body_bytes = &data[start + 12..frame_end];
            for segment in body_bytes
                .split(|&b| b == 0)
                .filter(|part| !part.is_empty())
            {
                let text = String::from_utf8_lossy(segment);
                if let Some(event) = Self::parse_stt_message(&text) {
                    events.push(event);
                }
            }

            start = frame_end;
        }

        events
    }

    /// Parse a single STT message.
    fn parse_stt_message(text: &str) -> Option<DanmakuEvent> {
        let msg = stt::decode(text);

        let msg_type = msg.get_str("type")?;

        match msg_type {
            "chatmsg" => {
                let name = msg.get_str("nn").unwrap_or("").to_string();
                let content = msg.get_str("txt").unwrap_or("").to_string();
                let color = color_from_code(msg.get_str("col"));

                if content.is_empty() {
                    return None;
                }

                let mut chat = ChatMessage::new(content).with_color(color);
                if !name.is_empty() {
                    chat = chat.with_name(name);
                }
                if let Some(uid_str) = msg.get_str("uid")
                    && let Ok(uid) = uid_str.parse::<u64>()
                {
                    chat = chat.with_uid(uid);
                }

                Some(DanmakuEvent::Chat(chat))
            }
            "dgb" => {
                // Gift message
                let name = msg.get_str("nn").unwrap_or("").to_string();
                let gift_name = msg.get_str("gfn").unwrap_or("礼物").to_string();
                let num: u32 = msg
                    .get_str("gfcnt")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(1);
                let uid: u64 = msg.get_str("uid").and_then(|s| s.parse().ok()).unwrap_or(0);

                let content = format!("{}投喂了{}个{}", name, num, gift_name);

                Some(DanmakuEvent::Gift(GiftMessage {
                    name,
                    uid,
                    gift_name,
                    price: 0, // Douyu doesn't provide price in basic message
                    num,
                    content,
                    timestamp: chrono::Utc::now(),
                }))
            }
            "uenter" => {
                let name = msg.get_str("nn").unwrap_or("").to_string();
                let uid: Option<u64> = msg.get_str("uid").and_then(|s| s.parse().ok());

                Some(DanmakuEvent::Enter(EnterMessage {
                    name,
                    uid,
                    timestamp: chrono::Utc::now(),
                }))
            }
            "loginres" => {
                debug!("Douyu login response received");
                None
            }
            _ => {
                debug!("Unknown Douyu message type: {}", msg_type);
                None
            }
        }
    }
}

impl Default for Douyu {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Platform for Douyu {
    fn name(&self) -> &'static str {
        "Douyu"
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
            Self::extract_room_id(url)
                .ok_or_else(|| DanmakuError::Decode("Invalid Douyu URL".to_string()))?
        };

        // Build registration packets
        let login_packet = Self::build_packet(&format!("type@=loginreq/roomid@={}/", room_id));
        let join_packet =
            Self::build_packet(&format!("type@=joingroup/rid@={}/gid@=-9999/", room_id));

        Ok(ConnectionInfo::new(TCP_URL)
            .with_fallback_ws_urls(vec![FALLBACK_TCP_URL.to_string()])
            .with_tcp_transport()
            .with_registration(vec![
                RegistrationData::Binary(login_packet),
                RegistrationData::Binary(join_packet),
            ])
            .with_headers(Self::default_headers()))
    }

    fn heartbeat_config(&self) -> HeartbeatConfig {
        HeartbeatConfig::binary(HEARTBEAT.to_vec(), Duration::from_secs(45))
    }

    fn decode_message(&self, msg: &[u8]) -> Result<DecodeResult> {
        let events = Self::parse_messages(msg);
        Ok(DecodeResult::with_events(events))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_room_id() {
        assert_eq!(
            Douyu::extract_room_id("https://www.douyu.com/123456"),
            Some("123456".to_string())
        );
        assert_eq!(
            Douyu::extract_room_id("https://douyu.com/789"),
            Some("789".to_string())
        );
        assert_eq!(
            Douyu::extract_room_id("https://www.douyu.com/topic/LPL?rid=288016"),
            Some("288016".to_string())
        );
    }

    #[tokio::test]
    async fn test_connection_prefers_tcp_and_exposes_tcp_fallback() {
        let conn = Douyu::new()
            .get_connection_info("https://www.douyu.com/9999", &PlatformContext::new())
            .await
            .unwrap();

        assert_eq!(conn.ws_url, TCP_URL);
        assert_eq!(conn.fallback_ws_urls, vec![FALLBACK_TCP_URL.to_string()]);
        assert_eq!(conn.transport, crate::protocols::ConnectionTransport::Tcp);
        assert!(matches!(
            conn.registration_data.as_slice(),
            [RegistrationData::Binary(_), RegistrationData::Binary(_)]
        ));
    }

    #[test]
    fn test_build_packet() {
        let data = "type@=mrkl/";
        let packet = Douyu::build_packet(data);

        // Length should be 9 + 11 = 20
        assert_eq!(packet[0..4], [0x14, 0x00, 0x00, 0x00]);
        assert_eq!(packet[4..8], [0x14, 0x00, 0x00, 0x00]);
        assert_eq!(packet[8..12], [0xb1, 0x02, 0x00, 0x00]);
        assert_eq!(&packet[12..23], data.as_bytes());
        assert_eq!(packet[23], 0x00);
    }

    #[test]
    fn test_parse_stt_message() {
        let text = "type@=chatmsg/nn@=TestUser/txt@=Hello World/col@=1/";
        let event = Douyu::parse_stt_message(text);

        assert!(event.is_some());
        if let Some(DanmakuEvent::Chat(chat)) = event {
            assert_eq!(chat.name, Some("TestUser".to_string()));
            assert_eq!(chat.content, "Hello World");
            assert_eq!(chat.color, 16717077); // red (0xFF1515)
        }
    }

    #[test]
    fn douyu_color_indices_map_to_rgb_palette_and_default_to_white() {
        let expected = [
            (Some("0"), 0xFFFFFF),
            (Some("1"), 0xFF1515),
            (Some("2"), 0x1E87F0),
            (Some("3"), 0x7AC84B),
            (Some("4"), 0xFF7F00),
            (Some("5"), 0x9B39F4),
            (Some("6"), 0xFF69B4),
            (Some(" 3 "), 0x7AC84B),
            (Some("7"), 0xFFFFFF),
            (Some("-1"), 0xFFFFFF),
            (Some(""), 0xFFFFFF),
            (None, 0xFFFFFF),
        ];

        for (col, rgb) in expected {
            let mapped = color_from_code(col);
            assert_eq!(mapped, rgb, "unexpected color for col={col:?}");
            assert!(
                mapped > 0x0000FF,
                "Douyu color index {col:?} must not map to near-black raw index {mapped:#x}"
            );
        }
    }

    #[test]
    fn multi_packet_ws_frame_decodes_all_concatenated_packets() {
        let douyu = Douyu::new();
        let mut combined = Vec::new();
        // Leading non-event control packet (`loginres`) must not cause early return.
        combined.extend_from_slice(&Douyu::build_packet("type@=loginres/userid@=0/"));
        combined.extend_from_slice(&Douyu::build_packet(
            "type@=chatmsg/nn@=Alice/uid@=101/txt@=First message/col@=1/",
        ));
        combined.extend_from_slice(&Douyu::build_packet(
            "type@=dgb/nn@=Bob/uid@=202/gfn@=火箭/gfcnt@=2/",
        ));
        combined.extend_from_slice(&Douyu::build_packet("type@=uenter/nn@=Carol/uid@=303/"));
        combined.extend_from_slice(&Douyu::build_packet(
            "type@=chatmsg/nn@=Dave/uid@=404/txt@=Trailing @S slash @A at/col@=5/",
        ));

        let decoded = douyu.decode_message(&combined).unwrap();
        assert_eq!(decoded.events.len(), 4);

        match &decoded.events[0] {
            DanmakuEvent::Chat(c) => {
                assert_eq!(c.name.as_deref(), Some("Alice"));
                assert_eq!(c.uid, Some(101));
                assert_eq!(c.content, "First message");
                assert_eq!(c.color, 0xFF1515);
            }
            other => panic!("expected Chat, got {other:?}"),
        }
        match &decoded.events[1] {
            DanmakuEvent::Gift(g) => {
                assert_eq!(g.name, "Bob");
                assert_eq!(g.gift_name, "火箭");
                assert_eq!(g.num, 2);
            }
            other => panic!("expected Gift, got {other:?}"),
        }
        match &decoded.events[2] {
            DanmakuEvent::Enter(e) => {
                assert_eq!(e.name, "Carol");
                assert_eq!(e.uid, Some(303));
            }
            other => panic!("expected Enter, got {other:?}"),
        }
        match &decoded.events[3] {
            DanmakuEvent::Chat(c) => {
                assert_eq!(c.name.as_deref(), Some("Dave"));
                assert_eq!(c.content, "Trailing / slash @ at");
                assert_eq!(c.color, 0x9B39F4);
            }
            other => panic!("expected Chat, got {other:?}"),
        }
    }

    #[test]
    fn malformed_or_zero_length_trailing_packet_preserves_decoded_prefix_without_hanging() {
        let mut combined = Douyu::build_packet("type@=chatmsg/nn@=Alice/txt@=Valid/col@=0/");
        // Append a malformed zero-length header (`len1 = 0, len2 = 0, type = 690`).
        combined.extend_from_slice(&0u32.to_le_bytes());
        combined.extend_from_slice(&0u32.to_le_bytes());
        combined.extend_from_slice(&690u32.to_le_bytes());

        let decoded = Douyu::new().decode_message(&combined).unwrap();
        assert_eq!(decoded.events.len(), 1);
        match &decoded.events[0] {
            DanmakuEvent::Chat(c) => {
                assert_eq!(c.content, "Valid");
                assert_eq!(c.color, 0xFFFFFF);
            }
            other => panic!("expected Chat, got {other:?}"),
        }
    }
}
