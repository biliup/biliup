//! Twitch IRC protocol implementation.
//!
//! Twitch uses IRC over WebSocket for chat. The protocol is text-based
//! and relatively simple:
//!
//! - Connect to `wss://irc-ws.chat.twitch.tv`
//! - Send CAP, PASS, NICK, USER, and JOIN commands
//! - Send "PING" heartbeat every 40 seconds
//! - Parse PRIVMSG for chat messages

use std::time::Duration;

use async_trait::async_trait;
use regex::Regex;

use crate::error::Result;
use crate::message::{ChatMessage, DanmakuEvent};
use crate::protocols::{
    ConnectionInfo, DecodeResult, HeartbeatConfig, Platform, PlatformContext, RegistrationData,
};

const TWITCH_IRC_PING: &str = "PING :tmi.twitch.tv\r\n";
const TWITCH_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(40);

/// Twitch IRC protocol implementation.
pub struct Twitch {
    /// Regex for parsing PRIVMSG messages.
    privmsg_regex: Regex,
    /// Regex for extracting display name.
    display_name_regex: Regex,
    /// Regex for extracting color.
    color_regex: Regex,
}

impl Twitch {
    /// Create a new Twitch protocol handler.
    pub fn new() -> Self {
        Self {
            privmsg_regex: Regex::new(r"PRIVMSG [^:]+:(.+)").unwrap(),
            display_name_regex: Regex::new(r"display-name=([^;]+);").unwrap(),
            color_regex: Regex::new(r"color=#([a-fA-F0-9]{6});").unwrap(),
        }
    }

    /// Extract room ID from URL.
    fn extract_room_id(url: &str) -> Option<String> {
        // Match patterns like:
        // https://www.twitch.tv/channel_name
        // twitch.tv/channel_name
        let re = Regex::new(r"twitch\.tv/([^/?]+)").ok()?;
        re.captures(url)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_lowercase())
    }

    /// Generate a random anonymous nick.
    fn random_nick() -> String {
        use std::time::{SystemTime, UNIX_EPOCH};
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let random_part = (timestamp % 80000) + 1000;
        format!("justinfan{}", random_part)
    }
}

impl Default for Twitch {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Platform for Twitch {
    fn name(&self) -> &'static str {
        "Twitch"
    }

    async fn get_connection_info(
        &self,
        url: &str,
        _context: &PlatformContext,
    ) -> Result<ConnectionInfo> {
        let room_id = Self::extract_room_id(url)
            .ok_or_else(|| crate::error::DanmakuError::Decode("Invalid Twitch URL".to_string()))?;

        let nick = Self::random_nick();

        // IRC registration commands
        let reg_data = vec![
            RegistrationData::Text("CAP REQ :twitch.tv/tags twitch.tv/commands".to_string()),
            RegistrationData::Text("PASS oauth:".to_string()),
            RegistrationData::Text(format!("NICK {}", nick)),
            RegistrationData::Text(format!("JOIN #{}", room_id)),
        ];

        Ok(ConnectionInfo::new("wss://irc-ws.chat.twitch.tv:443").with_registration(reg_data))
    }

    fn heartbeat_config(&self) -> HeartbeatConfig {
        HeartbeatConfig::text(TWITCH_IRC_PING, TWITCH_HEARTBEAT_INTERVAL)
            .with_read_timeout(Some(Duration::from_secs(120)))
            .with_ws_ping(Duration::from_secs(30), Duration::from_secs(15))
    }

    fn decode_message(&self, msg: &[u8]) -> Result<DecodeResult> {
        // Twitch uses text protocol
        let text = std::str::from_utf8(msg)
            .map_err(|e| crate::error::DanmakuError::Decode(e.to_string()))?;

        let mut events = Vec::new();
        let mut pong = None;

        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }

            // 一个帧里可能有多条以 CRLF 分隔的 IRC 消息：回应 PING 的同时继续
            // 解析同帧的其余消息，不能提前返回把它们丢掉
            if line.starts_with("PING") {
                let pong_target = line.strip_prefix("PING ").unwrap_or(":tmi.twitch.tv");
                pong = Some(format!("PONG {}", pong_target));
                continue;
            }

            // Try to parse PRIVMSG
            if let Some(content_cap) = self.privmsg_regex.captures(line)
                && let Some(content) = content_cap.get(1)
            {
                let mut chat = ChatMessage::new(content.as_str().to_string());

                // Extract display name
                if let Some(name_cap) = self.display_name_regex.captures(line)
                    && let Some(name) = name_cap.get(1)
                {
                    chat = chat.with_name(name.as_str());
                }

                // Extract color
                if let Some(color_cap) = self.color_regex.captures(line)
                    && let Some(color_hex) = color_cap.get(1)
                    && let Ok(color) = u32::from_str_radix(color_hex.as_str(), 16)
                {
                    chat = chat.with_color(color);
                }

                events.push(DanmakuEvent::Chat(chat));
            }
        }

        let result = DecodeResult::with_events(events);
        Ok(match pong {
            Some(pong) => result.with_text_ack(pong),
            None => result,
        })
    }

    fn is_text_protocol(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_room_id() {
        assert_eq!(
            Twitch::extract_room_id("https://www.twitch.tv/shroud"),
            Some("shroud".to_string())
        );
        assert_eq!(
            Twitch::extract_room_id("twitch.tv/Channel_Name"),
            Some("channel_name".to_string())
        );
        assert_eq!(
            Twitch::extract_room_id("https://twitch.tv/xqc?ref=abc"),
            Some("xqc".to_string())
        );
    }

    #[test]
    fn test_decode_privmsg() {
        let twitch = Twitch::new();
        let msg = b"@badge-info=;badges=;color=#FF0000;display-name=TestUser;emotes=;flags=;id=abc;mod=0;room-id=123;subscriber=0;tmi-sent-ts=1234567890;turbo=0;user-id=456;user-type= :testuser!testuser@testuser.tmi.twitch.tv PRIVMSG #channel :Hello World!";

        let result = twitch.decode_message(msg).unwrap();
        assert_eq!(result.events.len(), 1);

        if let DanmakuEvent::Chat(chat) = &result.events[0] {
            assert_eq!(chat.content, "Hello World!");
            assert_eq!(chat.name, Some("TestUser".to_string()));
            assert_eq!(chat.color, 0xFF0000);
        } else {
            panic!("Expected Chat event");
        }
    }

    /// 一个 WebSocket 帧里可以有多条以 CRLF 分隔的 IRC 消息。修复前遇到 PING
    /// 立即返回只带 PONG 的结果，同帧里其余的 PRIVMSG 全部被静默丢弃。
    #[test]
    fn ping_batched_with_privmsg_keeps_the_chat_messages() {
        let twitch = Twitch::new();
        let msg = b"@color=#FF0000;display-name=Alice;user-type= :alice!alice@alice.tmi.twitch.tv PRIVMSG #channel :first\r\n\
PING :tmi.twitch.tv\r\n\
@display-name=Bob;user-type= :bob!bob@bob.tmi.twitch.tv PRIVMSG #channel :second\r\n";

        let result = twitch.decode_message(msg).unwrap();

        let contents: Vec<&str> = result
            .events
            .iter()
            .map(|event| match event {
                DanmakuEvent::Chat(chat) => chat.content.as_str(),
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(contents, ["first", "second"]);
        assert!(result.ack_is_text);
        assert_eq!(result.ack.as_deref(), Some(&b"PONG :tmi.twitch.tv"[..]));
    }

    #[test]
    fn lone_ping_is_answered_with_pong() {
        let result = Twitch::new()
            .decode_message(b"PING :tmi.twitch.tv\r\n")
            .unwrap();
        assert!(result.events.is_empty());
        assert!(result.ack_is_text);
        assert_eq!(result.ack.as_deref(), Some(&b"PONG :tmi.twitch.tv"[..]));
    }

    #[test]
    fn heartbeat_config_enables_irc_ping_read_timeout_and_ws_ping() {
        use crate::protocols::HeartbeatData;

        let hb = Twitch::new().heartbeat_config();
        assert_eq!(hb.interval, Duration::from_secs(40));
        assert_eq!(hb.read_timeout, Some(Duration::from_secs(120)));
        assert_eq!(hb.ws_ping_interval, Some(Duration::from_secs(30)));
        assert_eq!(hb.ws_pong_timeout, Some(Duration::from_secs(15)));
        match hb.data {
            Some(HeartbeatData::Text(text)) => assert_eq!(text, "PING :tmi.twitch.tv\r\n"),
            other => panic!("expected text IRC PING heartbeat, got {other:?}"),
        }
    }
}
