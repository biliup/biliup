//! YouTube live chat polling implementation.

use std::sync::LazyLock;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use chrono::{DateTime, TimeDelta, Utc};
use rand::Rng;
use regex::Regex;
use reqwest::header::{HeaderMap, HeaderValue, USER_AGENT};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio::time::{Instant, sleep_until};
use tracing::warn;
use url::Url;
use urlencoding::{decode, encode};

use crate::error::{DanmakuError, Result};
use crate::message::{ChatMessage, DanmakuEvent, SuperChatMessage};
use crate::protocols::{ConnectionInfo, DecodeResult, HeartbeatConfig, Platform, PlatformContext};

const USER_AGENT_STRING: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";
const API_KEY: &str = "AIzaSyAO_FJ2SlqU84TSTEHLGCiIlwY_Y9_11qcW8";
const DEFAULT_BASE_URL: &str = "https://www.youtube.com";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const REPLAY_CONTINUATION_FIELD: u64 = 156_074_452;
const MAX_ACTION_DEPTH: usize = 4;

/// Minimum allowed poll interval when clamping server `timeoutMs`.
const MIN_POLL_TIMEOUT_MS: u64 = 1_000;
/// Default poll interval when server omits `timeoutMs`.
const DEFAULT_POLL_TIMEOUT_MS: u64 = 2_000;
/// Maximum allowed poll interval when clamping server `timeoutMs`.
const MAX_POLL_TIMEOUT_MS: u64 = 10_000;

/// Maximum consecutive poll failures before invalidating cached `continuation`
/// so the next reconnect re-fetches a fresh continuation token.
const MAX_CONSECUTIVE_POLL_ERRORS: u32 = 3;

/// Threshold separating Unix epoch microsecond timestamps (`>= 1973-03-03`, ~`1e14` us)
/// from relative stream offsets in microseconds.
const EPOCH_TIMESTAMP_USEC_THRESHOLD: i64 = 100_000_000_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParsedYouTubeUrl {
    Video { video_id: String },
    ChannelId { channel_id: String },
    ChannelPath { base_path: String },
}

pub struct YouTube {
    client: reqwest::Client,
    base_url: String,
    poll_interval_ms: AtomicU64,
    consecutive_poll_errors: AtomicU32,
    next_poll_at: Mutex<Option<Instant>>,
}

impl YouTube {
    pub fn new() -> Self {
        Self::with_base_url(DEFAULT_BASE_URL)
    }

    pub(crate) fn with_base_url(base_url: impl Into<String>) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            client,
            base_url: base_url.into().trim_end_matches('/').to_string(),
            // Start with 1s outer ticker granularity; server `timeoutMs` paces subsequent polls.
            poll_interval_ms: AtomicU64::new(MIN_POLL_TIMEOUT_MS),
            consecutive_poll_errors: AtomicU32::new(0),
            next_poll_at: Mutex::new(None),
        }
    }

    fn default_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_static(USER_AGENT_STRING));
        headers
    }

    async fn fetch_page(&self, path: &str) -> Result<String> {
        let url = format!("{}{}", self.base_url, path);
        let text = self
            .client
            .get(url)
            .headers(Self::default_headers())
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?;
        Ok(text)
    }

    fn extract_channel_id(text: &str) -> Option<String> {
        if let Some(player) = extract_json_object(text, "ytInitialPlayerResponse")
            && let Some(channel_id) = player
                .pointer("/videoDetails/channelId")
                .or_else(|| {
                    player.pointer("/microformat/playerMicroformatRenderer/externalChannelId")
                })
                .and_then(Value::as_str)
                .filter(|id| is_valid_channel_id(id))
        {
            return Some(channel_id.to_string());
        }

        if let Some(data) = extract_json_object(text, "ytInitialData")
            && let Some(channel_id) = data
                .pointer("/metadata/channelMetadataRenderer/externalId")
                .and_then(Value::as_str)
                .filter(|id| is_valid_channel_id(id))
                .or_else(|| find_channel_id_in_json(&data))
        {
            return Some(channel_id.to_string());
        }

        static PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
            [
                r#""channelId":"(UC[A-Za-z0-9_-]{22})""#,
                r#"\\"channelId\\":\\"(UC[A-Za-z0-9_-]{22})\\""#,
                r#""externalChannelId":"(UC[A-Za-z0-9_-]{22})""#,
                r#"\\"externalChannelId\\":\\"(UC[A-Za-z0-9_-]{22})\\""#,
                r#""externalId":"(UC[A-Za-z0-9_-]{22})""#,
                r#""browseId":"(UC[A-Za-z0-9_-]{22})""#,
                r#"\\"browseId\\":\\"(UC[A-Za-z0-9_-]{22})\\""#,
                r#"/channel/(UC[A-Za-z0-9_-]{22})"#,
                r#"(UC[A-Za-z0-9_-]{22})"#,
            ]
            .into_iter()
            .filter_map(|pattern| Regex::new(pattern).ok())
            .collect()
        });

        PATTERNS.iter().find_map(|re| {
            re.captures(text)
                .and_then(|c| c.get(1))
                .map(|m| m.as_str().to_string())
        })
    }

    fn extract_live_video_id(text: &str) -> Option<String> {
        // 1. Canonical or og:url pointing to /watch?v=<id> or /live/<id> on a `/live` page.
        // When a channel is offline, `/live` sets canonical to `/channel/UC...` (no video id).
        static CANONICAL_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
            [
                r#"<link[^>]+rel=["']canonical["'][^>]+href=["']([^"']+)["']"#,
                r#"<link[^>]+href=["']([^"']+)["'][^>]+rel=["']canonical["']"#,
                r#"<meta[^>]+property=["']og:url["'][^>]+content=["']([^"']+)["']"#,
                r#"<meta[^>]+content=["']([^"']+)["'][^>]+property=["']og:url["']"#,
            ]
            .into_iter()
            .filter_map(|p| Regex::new(p).ok())
            .collect()
        });

        for re in CANONICAL_PATTERNS.iter() {
            if let Some(href) = re.captures(text).and_then(|c| c.get(1)).map(|m| m.as_str())
                && let Some(video_id) = extract_video_id_from_href(href)
            {
                return Some(video_id);
            }
        }

        // 2. ytInitialPlayerResponse on active live / waiting-room watch page.
        if let Some(player) = extract_json_object(text, "ytInitialPlayerResponse") {
            let is_live_now = player
                .pointer("/videoDetails/isLive")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || player
                    .pointer(
                        "/microformat/playerMicroformatRenderer/liveBroadcastDetails/isLiveNow",
                    )
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            if is_live_now
                && let Some(video_id) = player
                    .pointer("/videoDetails/videoId")
                    .and_then(Value::as_str)
                    .filter(|id| is_valid_video_id(id))
            {
                return Some(video_id.to_string());
            }
        }

        // 3. ytInitialData: watch-page currentVideoEndpoint or live-badged video renderer.
        if let Some(data) = extract_json_object(text, "ytInitialData") {
            if let Some(video_id) = data
                .pointer("/currentVideoEndpoint/watchEndpoint/videoId")
                .and_then(Value::as_str)
                .filter(|id| is_valid_video_id(id))
            {
                return Some(video_id.to_string());
            }
            if let Some(video_id) = find_live_video_id_in_json(&data) {
                return Some(video_id);
            }
        }

        // 4. Fallback regexes for inline JSON / legacy markup snippets.
        static FALLBACK_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
            [
                r#""canonicalBaseUrl":\s*"/watch\?v=([A-Za-z0-9_-]{6,})""#,
                r#"<meta[^>]+itemprop=["']videoId["'][^>]+content=["']([A-Za-z0-9_-]{6,})["']"#,
                r#""currentVideoEndpoint":\s*\{[^{}]*"watchEndpoint":\s*\{[^{}]*"videoId":\s*"([A-Za-z0-9_-]{6,})""#,
                r#""videoDetails":\s*\{[^{}]*"videoId":\s*"([A-Za-z0-9_-]{6,})"[^{}]*"isLive":\s*true"#,
                r#""videoDetails":\s*\{[^{}]*"isLive":\s*true[^{}]*"videoId":\s*"([A-Za-z0-9_-]{6,})""#,
                r#""(?:videoRenderer|gridVideoRenderer)"(?s:.+?)"(?:label":"(?:LIVE|LIVE NOW|PREMIERING NOW)"|style":"(?:LIVE|BADGE_STYLE_TYPE_LIVE_NOW)")(?s:.+?)"videoId":"([A-Za-z0-9_-]{6,})""#,
                r#""(?:videoRenderer|gridVideoRenderer)"(?s:.+?)"videoId":"([A-Za-z0-9_-]{6,})"(?s:.+?)"(?:label":"(?:LIVE|LIVE NOW|PREMIERING NOW)"|style":"(?:LIVE|BADGE_STYLE_TYPE_LIVE_NOW)")"#,
            ]
            .into_iter()
            .filter_map(|p| Regex::new(p).ok())
            .collect()
        });

        FALLBACK_PATTERNS.iter().find_map(|re| {
            re.captures(text)
                .and_then(|c| c.get(1))
                .map(|m| m.as_str())
                .filter(|id| is_valid_video_id(id))
                .map(str::to_string)
        })
    }

    async fn resolve_channel_id_for_video(&self, video_id: &str) -> Result<String> {
        if let Ok(embed_html) = self.fetch_page(&format!("/embed/{video_id}")).await
            && let Some(channel_id) = Self::extract_channel_id(&embed_html)
        {
            return Ok(channel_id);
        }

        let watch_html = self.fetch_page(&format!("/watch?v={video_id}")).await?;
        Self::extract_channel_id(&watch_html)
            .ok_or_else(|| DanmakuError::Decode("YouTube channel id not found".to_string()))
    }

    async fn resolve_live_from_base_path(
        &self,
        base_path: &str,
    ) -> Result<(Option<String>, String)> {
        // Query `/live` first (modern active live endpoint), then fall back to `/streams`
        // instead of the obsolete `/videos` `gridVideoRenderer` tab.
        let mut discovered_channel_id = None;
        for suffix in ["/live", "/streams"] {
            if let Ok(text) = self.fetch_page(&format!("{base_path}{suffix}")).await {
                if discovered_channel_id.is_none() {
                    discovered_channel_id = Self::extract_channel_id(&text);
                }
                if let Some(video_id) = Self::extract_live_video_id(&text) {
                    return Ok((discovered_channel_id, video_id));
                }
            }
        }
        Err(DanmakuError::Decode(
            "YouTube live video id not found".to_string(),
        ))
    }

    async fn resolve_channel_id(&self, url: &str) -> Result<String> {
        match parse_youtube_url(url)
            .ok_or_else(|| DanmakuError::Decode("Invalid YouTube URL".to_string()))?
        {
            ParsedYouTubeUrl::ChannelId { channel_id } => Ok(channel_id),
            ParsedYouTubeUrl::Video { video_id } => {
                self.resolve_channel_id_for_video(&video_id).await
            }
            ParsedYouTubeUrl::ChannelPath { base_path } => {
                for suffix in ["/live", "/streams"] {
                    if let Ok(text) = self.fetch_page(&format!("{base_path}{suffix}")).await {
                        if let Some(channel_id) = Self::extract_channel_id(&text) {
                            return Ok(channel_id);
                        }
                        if let Some(video_id) = Self::extract_live_video_id(&text) {
                            return self.resolve_channel_id_for_video(&video_id).await;
                        }
                    }
                }
                Err(DanmakuError::Decode(
                    "YouTube channel id not found".to_string(),
                ))
            }
        }
    }

    async fn resolve_live_video_id(&self, channel_id: &str) -> Result<String> {
        let (_, video_id) = self
            .resolve_live_from_base_path(&format!("/channel/{channel_id}"))
            .await?;
        Ok(video_id)
    }

    async fn initial_continuation(&self, url: &str) -> Result<String> {
        match parse_youtube_url(url)
            .ok_or_else(|| DanmakuError::Decode("Invalid YouTube URL".to_string()))?
        {
            ParsedYouTubeUrl::Video { video_id } => {
                let channel_id = self.resolve_channel_id_for_video(&video_id).await?;
                Ok(liveparam(&video_id, &channel_id, 1, false))
            }
            ParsedYouTubeUrl::ChannelId { channel_id } => {
                let video_id = self.resolve_live_video_id(&channel_id).await?;
                Ok(liveparam(&video_id, &channel_id, 1, false))
            }
            ParsedYouTubeUrl::ChannelPath { base_path } => {
                let (maybe_channel_id, video_id) =
                    self.resolve_live_from_base_path(&base_path).await?;
                let channel_id = match maybe_channel_id {
                    Some(id) => id,
                    None => self.resolve_channel_id_for_video(&video_id).await?,
                };
                Ok(liveparam(&video_id, &channel_id, 1, false))
            }
        }
    }

    async fn initial_replay_continuation(
        &self,
        url: &str,
        context: &PlatformContext,
    ) -> Result<String> {
        let video_id = context
            .extra
            .get("video_id")
            .filter(|v| is_valid_video_id(v))
            .cloned()
            .or_else(|| extract_video_id(url))
            .ok_or_else(|| DanmakuError::Decode("YouTube replay video id not found".to_string()))?;
        let channel_id = match context
            .extra
            .get("channel_id")
            .filter(|v| !v.trim().is_empty())
        {
            Some(channel_id) => channel_id.clone(),
            None => match self.resolve_channel_id(url).await {
                Ok(channel_id) => channel_id,
                Err(_) => self.resolve_channel_id_for_video(&video_id).await?,
            },
        };
        let seek_time = context
            .extra
            .get("seek_time")
            .and_then(|value| value.parse::<f64>().ok())
            .unwrap_or_default();
        let topchat_only = is_truthy_flag(context.extra.get("topchat_only"));

        Ok(arcparam(&video_id, seek_time, topchat_only, &channel_id))
    }

    fn live_api_url(&self) -> String {
        format!(
            "{}/youtubei/v1/live_chat/get_live_chat?key={API_KEY}",
            self.base_url
        )
    }

    fn replay_api_url(&self) -> String {
        format!(
            "{}/youtubei/v1/live_chat/get_live_chat_replay?key={API_KEY}",
            self.base_url
        )
    }

    async fn poll_once(&self, context: &mut PlatformContext) -> Result<Vec<DanmakuEvent>> {
        let continuation = context
            .extra
            .get("continuation")
            .cloned()
            .filter(|c| !c.is_empty())
            .ok_or_else(|| DanmakuError::Decode("YouTube continuation missing".to_string()))?;

        let is_replay = should_use_replay_endpoint(context, &continuation);
        let endpoint = if is_replay {
            self.replay_api_url()
        } else {
            self.live_api_url()
        };

        let body = json!({
            "context": {
                "client": {
                    "visitorData": "",
                    "userAgent": USER_AGENT_STRING,
                    "clientName": "WEB",
                    "clientVersion": youtube_client_version(),
                }
            },
            "continuation": continuation,
        });

        let value: Value = self
            .client
            .post(endpoint)
            .headers(Self::default_headers())
            .json(&body)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        let live_chat = value
            .get("continuationContents")
            .and_then(|v| v.get("liveChatContinuation"))
            .ok_or_else(|| {
                DanmakuError::Decode("YouTube live chat continuation missing".to_string())
            })?;

        let (next_token, server_timeout_ms, next_is_replay) = live_chat
            .get("continuations")
            .and_then(Value::as_array)
            .and_then(|items| items.iter().find_map(extract_next_continuation))
            .ok_or_else(|| DanmakuError::Decode("YouTube next continuation missing".to_string()))?;

        let clamped_ms = clamp_timeout_ms(server_timeout_ms);
        self.poll_interval_ms.store(clamped_ms, Ordering::Relaxed);
        *self.next_poll_at.lock().await = Some(Instant::now() + Duration::from_millis(clamped_ms));

        context.extra.insert("continuation".to_string(), next_token);
        context
            .extra
            .insert("timeout_ms".to_string(), clamped_ms.to_string());
        context.extra.insert(
            "continuation_kind".to_string(),
            if next_is_replay { "replay" } else { "live" }.to_string(),
        );

        let raw_mode = is_truthy_flag(context.extra.get("raw"));
        let mut latest_offset_ms: Option<i64> = None;
        let mut events = Vec::new();
        if let Some(actions) = live_chat.get("actions").and_then(Value::as_array) {
            for action in actions {
                if let Some(offset_ms) = action
                    .get("replayChatItemAction")
                    .and_then(|r| r.get("videoOffsetTimeMsec"))
                    .and_then(parse_i64_flexible)
                {
                    latest_offset_ms = Some(offset_ms);
                }
                events.extend(parse_action_events(action, raw_mode, None, 0));
            }
        }

        if let Some(offset_ms) = latest_offset_ms {
            context
                .extra
                .insert("video_offset_time_msec".to_string(), offset_ms.to_string());
            if offset_ms >= 0 {
                context.extra.insert(
                    "seek_time".to_string(),
                    format!("{:.3}", offset_ms as f64 / 1000.0),
                );
            }
        }

        Ok(events)
    }
}

impl Default for YouTube {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Platform for YouTube {
    fn name(&self) -> &'static str {
        "YouTube"
    }

    async fn get_connection_info(
        &self,
        url: &str,
        context: &PlatformContext,
    ) -> Result<ConnectionInfo> {
        *self.next_poll_at.lock().await = None;
        let continuation = match context.extra.get("continuation") {
            Some(value) if !value.is_empty() => value.clone(),
            _ if is_truthy_flag(context.extra.get("replay")) => {
                self.initial_replay_continuation(url, context).await?
            }
            _ => self.initial_continuation(url).await?,
        };
        Ok(ConnectionInfo::new(format!(
            "poll://youtube?continuation={continuation}"
        )))
    }

    fn heartbeat_config(&self) -> HeartbeatConfig {
        HeartbeatConfig::none()
    }

    fn decode_message(&self, _msg: &[u8]) -> Result<DecodeResult> {
        Ok(DecodeResult::empty())
    }

    async fn poll_messages(
        &self,
        _url: &str,
        context: &mut PlatformContext,
    ) -> Result<Vec<DanmakuEvent>> {
        let scheduled_at = *self.next_poll_at.lock().await;
        if let Some(deadline) = scheduled_at {
            let now = Instant::now();
            if deadline > now {
                sleep_until(deadline).await;
            }
        }

        match self.poll_once(context).await {
            Ok(events) => {
                self.consecutive_poll_errors.store(0, Ordering::SeqCst);
                context.extra.remove("poll_error_count");
                Ok(events)
            }
            Err(err) => {
                let errors = self.consecutive_poll_errors.fetch_add(1, Ordering::SeqCst) + 1;
                context
                    .extra
                    .insert("poll_error_count".to_string(), errors.to_string());
                if errors >= MAX_CONSECUTIVE_POLL_ERRORS {
                    warn!(
                        consecutive_errors = errors,
                        error = %err,
                        "YouTube live chat polling hit bounded error threshold; clearing stale continuation to force re-fetch"
                    );
                    context.extra.remove("continuation");
                    context.extra.remove("continuation_kind");
                    context.extra.remove("poll_error_count");
                    self.consecutive_poll_errors.store(0, Ordering::SeqCst);
                    *self.next_poll_at.lock().await = None;
                }
                Err(err)
            }
        }
    }

    fn poll_interval(&self) -> Duration {
        Duration::from_millis(self.poll_interval_ms.load(Ordering::Relaxed))
    }
}

fn clamp_timeout_ms(server_timeout_ms: Option<u64>) -> u64 {
    server_timeout_ms
        .unwrap_or(DEFAULT_POLL_TIMEOUT_MS)
        .clamp(MIN_POLL_TIMEOUT_MS, MAX_POLL_TIMEOUT_MS)
}

fn is_truthy_flag(value: Option<&String>) -> bool {
    value.is_some_and(|v| {
        let trimmed = v.trim();
        trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
    })
}

fn should_use_replay_endpoint(context: &PlatformContext, continuation: &str) -> bool {
    if is_truthy_flag(context.extra.get("replay")) {
        return true;
    }
    match context.extra.get("continuation_kind").map(String::as_str) {
        Some("replay") => true,
        Some("live") => is_replay_continuation_token(continuation),
        _ => is_replay_continuation_token(continuation),
    }
}

fn is_replay_continuation_token(continuation: &str) -> bool {
    let decoded_cow = decode(continuation).unwrap_or(std::borrow::Cow::Borrowed(continuation));
    let raw = decoded_cow.as_ref();
    let Some(bytes) = URL_SAFE
        .decode(raw)
        .ok()
        .or_else(|| URL_SAFE_NO_PAD.decode(raw.trim_end_matches('=')).ok())
    else {
        return false;
    };
    read_varint_prefix(&bytes).is_some_and(|tag| (tag >> 3) == REPLAY_CONTINUATION_FIELD)
}

fn read_varint_prefix(bytes: &[u8]) -> Option<u64> {
    let mut value = 0_u64;
    let mut shift = 0_u32;
    for &byte in bytes.iter().take(10) {
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
        shift += 7;
    }
    None
}

fn parse_i64_flexible(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_u64().and_then(|v| i64::try_from(v).ok()))
        .or_else(|| value.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
}

fn parse_u64_flexible(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_i64().and_then(|v| u64::try_from(v).ok()))
        .or_else(|| value.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
}

/// Parse YouTube's `timestampUsec` value into a UTC [`DateTime<Utc>`].
///
/// InnerTube live chat renderers emit `timestampUsec` as a Unix epoch timestamp in
/// microseconds (around `1.7e15`). Even when `raw == false`, epoch microsecond values
/// (`>= EPOCH_TIMESTAMP_USEC_THRESHOLD`) must be interpreted directly as absolute UTC
/// timestamps rather than relative offsets; only small values (`< threshold`) represent
/// relative microsecond offsets from `anchor` when `raw == false`.
fn parse_timestamp_usec(
    value: &Value,
    raw: bool,
    anchor: Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    let usec = parse_i64_flexible(value)?;
    if usec < 0 {
        return None;
    }

    if usec >= EPOCH_TIMESTAMP_USEC_THRESHOLD || raw {
        return DateTime::from_timestamp_micros(usec);
    }

    if let Some(base) = anchor {
        base.checked_add_signed(TimeDelta::microseconds(usec))
    } else {
        DateTime::from_timestamp_micros(usec)
    }
}

fn extract_next_continuation(value: &Value) -> Option<(String, Option<u64>, bool)> {
    [
        (
            "liveChatReplayContinuationData",
            "timeUntilLastMessageMsec",
            true,
        ),
        ("invalidationContinuationData", "timeoutMs", false),
        ("timedContinuationData", "timeoutMs", false),
        ("reloadContinuationData", "timeoutMs", false),
    ]
    .into_iter()
    .find_map(|(key, timeout_key, is_replay)| {
        let obj = value.get(key)?;
        let token = obj
            .get("continuation")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())?
            .to_string();
        let timeout_ms = obj.get(timeout_key).and_then(parse_u64_flexible);
        Some((token, timeout_ms, is_replay))
    })
}

#[cfg(test)]
fn next_continuation(value: &Value) -> Option<String> {
    extract_next_continuation(value).map(|(token, _, _)| token)
}

fn extract_runs_text(value: &Value) -> Option<String> {
    if let Some(simple) = value.get("simpleText").and_then(Value::as_str) {
        return Some(simple.to_string());
    }
    let runs = value.get("runs")?.as_array()?;
    let content = runs
        .iter()
        .filter_map(|run| {
            if let Some(emoji) = run.get("emoji") {
                emoji
                    .get("shortcuts")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(Value::as_str)
                    .or_else(|| emoji.get("emojiId").and_then(Value::as_str))
            } else {
                run.get("text").and_then(Value::as_str)
            }
        })
        .collect::<String>();
    Some(content)
}

fn parse_purchase_price(renderer: &Value) -> u64 {
    let Some(raw) = renderer
        .get("purchaseAmountText")
        .and_then(extract_runs_text)
    else {
        return 0;
    };
    let numeric: String = raw
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    numeric
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| v as u64)
        .unwrap_or(0)
}

fn resolve_action_timestamp(
    renderer: &Value,
    raw: bool,
    replay_offset_ms: Option<i64>,
) -> DateTime<Utc> {
    if !raw
        && let Some(offset_ms) = replay_offset_ms
        && let Some(dt) = DateTime::from_timestamp_millis(offset_ms.max(0))
    {
        return dt;
    }
    renderer
        .get("timestampUsec")
        .and_then(|v| parse_timestamp_usec(v, raw, None))
        .or_else(|| replay_offset_ms.and_then(|ms| DateTime::from_timestamp_millis(ms.max(0))))
        .unwrap_or_else(Utc::now)
}

fn parse_action_events(
    action: &Value,
    raw: bool,
    replay_offset_ms: Option<i64>,
    depth: usize,
) -> Vec<DanmakuEvent> {
    if depth > MAX_ACTION_DEPTH {
        return Vec::new();
    }

    if let Some(replay) = action.get("replayChatItemAction") {
        let offset_ms = replay
            .get("videoOffsetTimeMsec")
            .and_then(parse_i64_flexible)
            .or(replay_offset_ms);
        return replay
            .get("actions")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .flat_map(|inner| parse_action_events(inner, raw, offset_ms, depth + 1))
            .collect();
    }

    let Some(item) = action.get("addChatItemAction").and_then(|v| v.get("item")) else {
        return Vec::new();
    };

    if let Some(renderer) = item.get("liveChatTextMessageRenderer") {
        let Some(name) = renderer.get("authorName").and_then(extract_runs_text) else {
            return Vec::new();
        };
        let Some(content) = renderer.get("message").and_then(extract_runs_text) else {
            return Vec::new();
        };
        let mut chat = ChatMessage::new(content).with_name(name);
        chat.timestamp = resolve_action_timestamp(renderer, raw, replay_offset_ms);
        return vec![DanmakuEvent::Chat(chat)];
    }

    if let Some(renderer) = item.get("liveChatPaidMessageRenderer") {
        let name = renderer
            .get("authorName")
            .and_then(extract_runs_text)
            .unwrap_or_default();
        let content = renderer
            .get("message")
            .and_then(extract_runs_text)
            .unwrap_or_default();
        let price = parse_purchase_price(renderer);
        let timestamp = resolve_action_timestamp(renderer, raw, replay_offset_ms);
        return vec![DanmakuEvent::SuperChat(SuperChatMessage {
            name,
            uid: 0,
            content,
            price,
            timestamp,
        })];
    }

    Vec::new()
}

#[cfg(test)]
fn parse_action(action: &Value) -> Option<DanmakuEvent> {
    parse_action_events(action, false, None, 0)
        .into_iter()
        .next()
}

fn is_youtube_host(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    host == "youtube.com"
        || host.ends_with(".youtube.com")
        || host == "youtu.be"
        || host.ends_with(".youtu.be")
        || host == "youtube-nocookie.com"
        || host.ends_with(".youtube-nocookie.com")
}

fn is_valid_video_id(id: &str) -> bool {
    (6..=32).contains(&id.len())
        && !matches!(
            id,
            "watch" | "live" | "embed" | "channel" | "streams" | "videos" | "shorts" | "feeds"
        )
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn is_valid_channel_id(id: &str) -> bool {
    id.len() == 24
        && id.starts_with("UC")
        && id[2..]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn is_safe_path_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg != "."
        && seg != ".."
        && seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'@' | b'-' | b'_' | b'.' | b'%'))
}

fn parse_youtube_url(raw_url: &str) -> Option<ParsedYouTubeUrl> {
    let parsed = Url::parse(raw_url.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?;
    if !is_youtube_host(host) {
        return None;
    }

    let segments: Vec<&str> = parsed
        .path_segments()
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect();

    let host_lower = host.to_ascii_lowercase();
    if host_lower == "youtu.be" || host_lower.ends_with(".youtu.be") {
        let id = *segments.first()?;
        return is_valid_video_id(id).then(|| ParsedYouTubeUrl::Video {
            video_id: id.to_string(),
        });
    }

    match segments.as_slice() {
        ["watch", ..] => {
            let video_id = parsed.query_pairs().find_map(|(k, v)| {
                (k == "v" && is_valid_video_id(v.as_ref())).then(|| v.into_owned())
            })?;
            Some(ParsedYouTubeUrl::Video { video_id })
        }
        ["live" | "embed" | "v" | "shorts", id, ..] if is_valid_video_id(id) => {
            Some(ParsedYouTubeUrl::Video {
                video_id: (*id).to_string(),
            })
        }
        ["channel", channel_id, ..]
            if is_valid_channel_id(channel_id) || is_safe_path_segment(channel_id) =>
        {
            Some(ParsedYouTubeUrl::ChannelId {
                channel_id: (*channel_id).to_string(),
            })
        }
        [handle, ..]
            if handle.starts_with('@') && handle.len() > 1 && is_safe_path_segment(handle) =>
        {
            Some(ParsedYouTubeUrl::ChannelPath {
                base_path: format!("/{handle}"),
            })
        }
        [prefix @ ("c" | "user"), name, ..] if is_safe_path_segment(name) => {
            Some(ParsedYouTubeUrl::ChannelPath {
                base_path: format!("/{prefix}/{name}"),
            })
        }
        ["feeds", "videos.xml"] => {
            let channel_id = parsed.query_pairs().find_map(|(k, v)| {
                (k == "channel_id"
                    && (is_valid_channel_id(v.as_ref()) || is_safe_path_segment(v.as_ref())))
                .then(|| v.into_owned())
            })?;
            Some(ParsedYouTubeUrl::ChannelId { channel_id })
        }
        _ => None,
    }
}

fn extract_video_id(url: &str) -> Option<String> {
    match parse_youtube_url(url)? {
        ParsedYouTubeUrl::Video { video_id } => Some(video_id),
        ParsedYouTubeUrl::ChannelId { .. } | ParsedYouTubeUrl::ChannelPath { .. } => None,
    }
}

fn extract_video_id_from_href(href: &str) -> Option<String> {
    let unescaped = href.replace("&amp;", "&");
    if let Some(id) = extract_video_id(&unescaped) {
        return Some(id);
    }
    if unescaped.starts_with('/') {
        let full = format!("{DEFAULT_BASE_URL}{unescaped}");
        return extract_video_id(&full);
    }
    None
}

fn extract_json_object(text: &str, marker: &str) -> Option<Value> {
    let mut search_from = 0;
    while let Some(rel_pos) = text[search_from..].find(marker) {
        let after_marker = search_from + rel_pos + marker.len();
        let rest = &text[after_marker..];
        let trimmed = rest.trim_start();
        if let Some(after_eq) = trimmed
            .strip_prefix("= ")
            .or_else(|| trimmed.strip_prefix('='))
            .or_else(|| trimmed.strip_prefix("\"] ="))
            .or_else(|| trimmed.strip_prefix("\"]="))
            .or_else(|| trimmed.strip_prefix("'] ="))
            .or_else(|| trimmed.strip_prefix("']="))
        {
            let json_start_trimmed = after_eq.trim_start();
            if json_start_trimmed.starts_with('{')
                && let Some(json_slice) = slice_balanced_braces(json_start_trimmed)
                && let Ok(val) = serde_json::from_str::<Value>(json_slice)
            {
                return Some(val);
            }
        }
        search_from = after_marker;
    }
    None
}

fn slice_balanced_braces(input: &str) -> Option<&str> {
    let bytes = input.as_bytes();
    if bytes.first().copied() != Some(b'{') {
        return None;
    }
    let mut depth = 0_usize;
    let mut in_string = false;
    let mut escaped = false;

    for (idx, &b) in bytes.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(&input[..=idx]);
                }
            }
            _ => {}
        }
    }
    None
}

fn find_channel_id_in_json(value: &Value) -> Option<&str> {
    match value {
        Value::Object(map) => {
            for key in ["channelId", "externalChannelId", "externalId", "browseId"] {
                if let Some(id) = map
                    .get(key)
                    .and_then(Value::as_str)
                    .filter(|id| is_valid_channel_id(id))
                {
                    return Some(id);
                }
            }
            map.values().find_map(find_channel_id_in_json)
        }
        Value::Array(items) => items.iter().find_map(find_channel_id_in_json),
        _ => None,
    }
}

fn find_live_video_id_in_json(value: &Value) -> Option<String> {
    match value {
        Value::Object(map) => {
            for renderer_key in [
                "videoRenderer",
                "gridVideoRenderer",
                "compactVideoRenderer",
                "reelItemRenderer",
            ] {
                if let Some(renderer) = map.get(renderer_key)
                    && let Some(video_id) = renderer
                        .get("videoId")
                        .and_then(Value::as_str)
                        .filter(|id| is_valid_video_id(id))
                    && subtree_has_live_indicator(renderer)
                {
                    return Some(video_id.to_string());
                }
            }
            map.values().find_map(find_live_video_id_in_json)
        }
        Value::Array(items) => items.iter().find_map(find_live_video_id_in_json),
        _ => None,
    }
}

fn subtree_has_live_indicator(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            if map
                .get("style")
                .and_then(Value::as_str)
                .is_some_and(|s| matches!(s, "LIVE" | "BADGE_STYLE_TYPE_LIVE_NOW"))
            {
                return true;
            }
            if map
                .get("iconType")
                .and_then(Value::as_str)
                .is_some_and(|s| s == "LIVE")
            {
                return true;
            }
            if map
                .get("label")
                .and_then(Value::as_str)
                .is_some_and(|s| matches!(s, "LIVE" | "LIVE NOW" | "PREMIERING NOW"))
            {
                return true;
            }
            if map.get("isLive").and_then(Value::as_bool) == Some(true) {
                return true;
            }
            map.values().any(subtree_has_live_indicator)
        }
        Value::Array(items) => items.iter().any(subtree_has_live_indicator),
        _ => false,
    }
}

fn youtube_client_version() -> String {
    let date = chrono::Utc::now()
        .date_naive()
        .pred_opt()
        .unwrap_or_else(|| chrono::Utc::now().date_naive());
    format!("2.{}.01.00", date.format("%Y%m%d"))
}

fn liveparam(video_id: &str, channel_id: &str, past_sec: u64, topchat_only: bool) -> String {
    let times = liveparam_times(past_sec);
    build_liveparam(video_id, channel_id, times, topchat_only)
}

fn liveparam_times(past_sec: u64) -> [u64; 5] {
    let now = chrono::Utc::now().timestamp() as f64;
    let mut rng = rand::thread_rng();
    [
        ((now - rng.gen_range(0.0..3.0)) * 1_000_000.0) as u64,
        ((now - rng.gen_range(0.01..0.99)) * 1_000_000.0) as u64,
        ((now - past_sec as f64 + rng.gen_range(0.0..1.0)) * 1_000_000.0) as u64,
        ((now - rng.gen_range(600.0..3600.0)) * 1_000_000.0) as u64,
        ((now - rng.gen_range(0.01..0.99)) * 1_000_000.0) as u64,
    ]
}

fn build_liveparam(
    video_id: &str,
    channel_id: &str,
    [ts1, ts2, ts3, ts4, ts5]: [u64; 5],
    topchat_only: bool,
) -> String {
    let chat_type = if topchat_only { 4 } else { 1 };

    let body = [
        nm(1, 0),
        nm(2, 0),
        nm(3, 0),
        nm(4, 0),
        rs(7, b""),
        nm(8, 0),
        rs(9, b""),
        nm(10, ts2),
        nm(11, 3),
        nm(15, 0),
    ]
    .concat();

    let entity = [
        rs(3, &liveparam_header(video_id, channel_id)),
        nm(5, ts1),
        nm(6, 0),
        nm(7, 0),
        nm(8, 1),
        rs(9, &body),
        nm(10, ts3),
        nm(11, ts4),
        nm(13, chat_type),
        rs(16, &nm(1, chat_type)),
        nm(17, 0),
        rs(19, &nm(1, 0)),
        nm(20, ts5),
    ]
    .concat();

    encode(&URL_SAFE.encode(rs(119693434, &entity))).into_owned()
}

fn arcparam(video_id: &str, seek_time: f64, _topchat_only: bool, channel_id: &str) -> String {
    let timestamp = (seek_time.max(0.0) * 1_000_000.0) as u64;
    let entity = [
        rs(3, &liveparam_header(video_id, channel_id)),
        nm(5, timestamp),
        nm(6, 0),
        nm(7, 0),
        nm(8, 0),
        nm(9, 4),
        rs(10, &nm(4, 0)),
        rs(14, &nm(1, 4)),
        nm(15, 0),
    ]
    .concat();

    encode(&URL_SAFE.encode(rs(REPLAY_CONTINUATION_FIELD, &entity))).into_owned()
}

fn liveparam_header(video_id: &str, channel_id: &str) -> Vec<u8> {
    let s1_3 = rs(1, video_id.as_bytes());
    let s1_5 = [rs(1, channel_id.as_bytes()), rs(2, video_id.as_bytes())].concat();
    let s1 = [rs(3, &s1_3), rs(5, &s1_5)].concat();
    let s3 = rs(48687757, &rs(1, video_id.as_bytes()));
    URL_SAFE
        .encode([rs(1, &s1), rs(3, &s3), nm(4, 1)].concat())
        .into_bytes()
}

fn vn(mut value: u64) -> Vec<u8> {
    let mut buf = Vec::new();
    while value >> 7 != 0 {
        buf.push((value as u8) | 0x80);
        value >>= 7;
    }
    buf.push(value as u8);
    buf
}

fn tp(wire_type: u64, field: u64, data: Vec<u8>) -> Vec<u8> {
    [vn((field << 3) | wire_type), data].concat()
}

fn rs(field: u64, data: &[u8]) -> Vec<u8> {
    tp(2, field, [vn(data.len() as u64), data.to_vec()].concat())
}

fn nm(field: u64, value: u64) -> Vec<u8> {
    tp(0, field, vn(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_yt_mock<F>(
        handler: F,
    ) -> (
        String,
        Arc<std::sync::Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    )
    where
        F: Fn(&str, usize) -> (u16, &'static str, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_server = seen.clone();
        let handler = Arc::new(handler);

        let task = tokio::spawn(async move {
            let mut idx = 0usize;
            while let Ok((mut stream, _)) = listener.accept().await {
                let call_idx = idx;
                idx += 1;
                let seen_server = seen_server.clone();
                let handler = handler.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("").to_string();
                    seen_server.lock().unwrap().push(first_line.clone());

                    let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                    let (status, content_type, body) = handler(path, call_idx);
                    let reason = match status {
                        200 => "OK",
                        404 => "Not Found",
                        _ => "Error",
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        (format!("http://{addr}"), seen, task)
    }

    async fn spawn_mock_http_server<F>(handler: F) -> (String, Arc<std::sync::Mutex<Vec<String>>>)
    where
        F: Fn(&str, &str, &str) -> (u16, &'static str, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen);
        let handler = Arc::new(handler);

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let seen_req = Arc::clone(&seen_clone);
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0_u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0_usize;

                    loop {
                        let Ok(n) = stream.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if header_end.is_none()
                            && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            let end = pos + 4;
                            header_end = Some(end);
                            let head_str = String::from_utf8_lossy(&buf[..end]);
                            for line in head_str.lines() {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(end) = header_end
                            && buf.len() >= end + content_len
                        {
                            break;
                        }
                    }

                    let Some(end) = header_end else {
                        return;
                    };
                    let head_str = String::from_utf8_lossy(&buf[..end]);
                    let first_line = head_str.lines().next().unwrap_or_default();
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or_default().to_string();
                    let path = parts.next().unwrap_or_default().to_string();
                    let body = String::from_utf8_lossy(&buf[end..end + content_len]).into_owned();

                    seen_req.lock().unwrap().push(format!("{method} {path}"));
                    let (status, content_type, resp_body) = handler(&method, &path, &body);
                    let status_text = if status == 200 { "OK" } else { "Not Found" };
                    let response = format!(
                        "HTTP/1.1 {status} {status_text}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });

        (format!("http://{addr}"), seen)
    }

    #[test]
    fn test_parse_action() {
        let action = json!({
            "addChatItemAction": {
                "item": {
                    "liveChatTextMessageRenderer": {
                        "authorName": { "simpleText": "Alice" },
                        "message": { "runs": [{ "text": "hello" }] },
                        "timestampUsec": "1700000000123456"
                    }
                }
            }
        });

        let event = parse_action(&action).unwrap();
        match event {
            DanmakuEvent::Chat(chat) => {
                assert_eq!(chat.name.as_deref(), Some("Alice"));
                assert_eq!(chat.content, "hello");
                assert_eq!(
                    chat.timestamp,
                    DateTime::from_timestamp_micros(1_700_000_000_123_456).unwrap()
                );
            }
            _ => panic!("expected chat"),
        }
    }

    #[test]
    fn test_parse_replay_action_unwraps_multiple_actions_and_offset() {
        let action = json!({
            "replayChatItemAction": {
                "videoOffsetTimeMsec": "12345",
                "actions": [
                    {
                        "addChatItemAction": {
                            "item": {
                                "liveChatTextMessageRenderer": {
                                    "authorName": { "simpleText": "Bob" },
                                    "message": { "runs": [{ "text": "replay text " }, { "emoji": { "shortcuts": [":wave:"] } }] },
                                    "timestampUsec": "1700000012345000"
                                }
                            }
                        }
                    },
                    {
                        "addChatItemAction": {
                            "item": {
                                "liveChatPaidMessageRenderer": {
                                    "authorName": { "simpleText": "Carol" },
                                    "purchaseAmountText": { "simpleText": "$25.00" },
                                    "message": { "runs": [{ "text": "superchat!" }] }
                                }
                            }
                        }
                    }
                ]
            }
        });

        let events = parse_action_events(&action, false, None, 0);
        assert_eq!(events.len(), 2);
        match &events[0] {
            DanmakuEvent::Chat(chat) => {
                assert_eq!(chat.name.as_deref(), Some("Bob"));
                assert_eq!(chat.content, "replay text :wave:");
                assert_eq!(chat.timestamp.timestamp_millis(), 12345);
            }
            other => panic!("expected chat event, got {other:?}"),
        }
        match &events[1] {
            DanmakuEvent::SuperChat(sc) => {
                assert_eq!(sc.name, "Carol");
                assert_eq!(sc.price, 25);
                assert_eq!(sc.content, "superchat!");
                assert_eq!(sc.timestamp.timestamp_millis(), 12345);
            }
            other => panic!("expected superchat event, got {other:?}"),
        }
    }

    #[test]
    fn test_modern_youtube_url_parsing() {
        for (url, expected_video_id) in [
            ("https://www.youtube.com/watch?v=dQw4w9WgXcQ", "dQw4w9WgXcQ"),
            (
                "https://www.youtube.com/watch?feature=shared&list=PL123&v=dQw4w9WgXcQ&t=30s",
                "dQw4w9WgXcQ",
            ),
            (
                "https://m.youtube.com/watch?si=abc&v=vid_123-XYZ",
                "vid_123-XYZ",
            ),
            ("https://youtu.be/dQw4w9WgXcQ?si=share123", "dQw4w9WgXcQ"),
            (
                "https://www.youtube.com/live/dQw4w9WgXcQ?feature=share",
                "dQw4w9WgXcQ",
            ),
            (
                "https://www.youtube.com/embed/dQw4w9WgXcQ?autoplay=1",
                "dQw4w9WgXcQ",
            ),
            (
                "https://www.youtube-nocookie.com/embed/dQw4w9WgXcQ",
                "dQw4w9WgXcQ",
            ),
            ("https://www.youtube.com/v/dQw4w9WgXcQ", "dQw4w9WgXcQ"),
            ("https://www.youtube.com/shorts/dQw4w9WgXcQ", "dQw4w9WgXcQ"),
        ] {
            assert_eq!(
                extract_video_id(url).as_deref(),
                Some(expected_video_id),
                "failed to extract video id from {url}"
            );
        }

        for (url, expected) in [
            (
                "https://www.youtube.com/@SomeHandle",
                ParsedYouTubeUrl::ChannelPath {
                    base_path: "/@SomeHandle".to_string(),
                },
            ),
            (
                "https://www.youtube.com/@SomeHandle/live",
                ParsedYouTubeUrl::ChannelPath {
                    base_path: "/@SomeHandle".to_string(),
                },
            ),
            (
                "https://www.youtube.com/c/CustomChannel",
                ParsedYouTubeUrl::ChannelPath {
                    base_path: "/c/CustomChannel".to_string(),
                },
            ),
            (
                "https://www.youtube.com/c/CustomChannel/live",
                ParsedYouTubeUrl::ChannelPath {
                    base_path: "/c/CustomChannel".to_string(),
                },
            ),
            (
                "https://www.youtube.com/user/LegacyName",
                ParsedYouTubeUrl::ChannelPath {
                    base_path: "/user/LegacyName".to_string(),
                },
            ),
            (
                "https://www.youtube.com/user/LegacyName/live",
                ParsedYouTubeUrl::ChannelPath {
                    base_path: "/user/LegacyName".to_string(),
                },
            ),
            (
                "https://www.youtube.com/channel/UC1234567890123456789012",
                ParsedYouTubeUrl::ChannelId {
                    channel_id: "UC1234567890123456789012".to_string(),
                },
            ),
            (
                "https://www.youtube.com/channel/UC1234567890123456789012/live",
                ParsedYouTubeUrl::ChannelId {
                    channel_id: "UC1234567890123456789012".to_string(),
                },
            ),
            (
                "https://www.youtube.com/feeds/videos.xml?channel_id=UC1234567890123456789012",
                ParsedYouTubeUrl::ChannelId {
                    channel_id: "UC1234567890123456789012".to_string(),
                },
            ),
        ] {
            assert_eq!(parse_youtube_url(url), Some(expected), "url: {url}");
        }

        for invalid in [
            "https://evil.example/watch?v=dQw4w9WgXcQ",
            "https://notyoutube.com/@handle/live",
            "file:///etc/passwd",
            "https://www.youtube.com/watch?list=PL123",
            "https://www.youtube.com/live",
        ] {
            assert_eq!(parse_youtube_url(invalid), None, "should reject {invalid}");
        }
    }

    #[test]
    fn test_extract_live_video_id_from_canonical_and_yt_initial_data() {
        let canonical_html = r#"
            <html><head>
            <link rel="canonical" href="https://www.youtube.com/watch?v=LiveVid_001">
            </head><body></body></html>
        "#;
        assert_eq!(
            YouTube::extract_live_video_id(canonical_html).as_deref(),
            Some("LiveVid_001")
        );

        let initial_data_watch_html = r#"
            <html><body><script>
            var ytInitialData = {"metadata":{"channelMetadataRenderer":{"externalId":"UC1234567890123456789012"}},"currentVideoEndpoint":{"clickTrackingParams":"abc","watchEndpoint":{"videoId":"LiveVid_002"}}};
            </script></body></html>
        "#;
        assert_eq!(
            YouTube::extract_live_video_id(initial_data_watch_html).as_deref(),
            Some("LiveVid_002")
        );
        assert_eq!(
            YouTube::extract_channel_id(initial_data_watch_html).as_deref(),
            Some("UC1234567890123456789012")
        );

        let initial_data_badge_html = r#"
            <html><body><script>
            var ytInitialData = {"contents":{"richGridRenderer":{"contents":[
                {"richItemRenderer":{"content":{"videoRenderer":{"videoId":"OldVod_111","title":{"simpleText":"Old"}}}}},
                {"richItemRenderer":{"content":{"videoRenderer":{"videoId":"LiveVid_003","badges":[{"metadataBadgeRenderer":{"style":"BADGE_STYLE_TYPE_LIVE_NOW","label":"LIVE"}}]}}}}
            ]}}};
            </script></body></html>
        "#;
        assert_eq!(
            YouTube::extract_live_video_id(initial_data_badge_html).as_deref(),
            Some("LiveVid_003")
        );

        // Offline channel page with only VODs and channel canonical must NOT match old VODs.
        let offline_channel_html = r#"
            <html><head>
            <link rel="canonical" href="https://www.youtube.com/channel/UC1234567890123456789012">
            </head><body><script>
            var ytInitialData = {"contents":{"twoColumnBrowseResultsRenderer":{"tabs":[{"tabRenderer":{"content":{"richGridRenderer":{"contents":[
                {"richItemRenderer":{"content":{"videoRenderer":{"videoId":"OldVod_999","thumbnailOverlays":[{"thumbnailOverlayTimeStatusRenderer":{"style":"DEFAULT","text":{"simpleText":"12:34"}}}]}}}}
            ]}}}}]}}};
            </script></body></html>
        "#;
        assert_eq!(YouTube::extract_live_video_id(offline_channel_html), None);
    }

    #[tokio::test]
    async fn test_channel_and_handle_live_resolution_uses_live_endpoint() {
        let channel_id = "UC1234567890123456789012";
        let (base_url, seen) = spawn_mock_http_server(move |_method, path, _body| match path {
            "/@Streamer/live" | "/c/Streamer/live" | "/user/Streamer/live" => (
                200,
                "text/html",
                format!(
                    r#"<link rel="canonical" href="https://www.youtube.com/watch?v=StreamVid01"><script>var ytInitialData = {{"metadata":{{"channelMetadataRenderer":{{"externalId":"{channel_id}"}}}}}};</script>"#
                ),
            ),
            "/channel/UC1234567890123456789012/live" => (
                200,
                "text/html",
                r#"<script>var ytInitialPlayerResponse = {"videoDetails":{"videoId":"StreamVid02","channelId":"UC1234567890123456789012","isLive":true}};</script>"#.to_string(),
            ),
            "/embed/WatchVid03" => (
                200,
                "text/html",
                format!(r#"{{"channelId":"{channel_id}"}}"#),
            ),
            _ => (404, "text/plain", "not found".to_string()),
        })
        .await;

        let yt = YouTube::with_base_url(base_url);
        let ctx = PlatformContext::default();

        for url in [
            "https://www.youtube.com/@Streamer",
            "https://www.youtube.com/@Streamer/live",
            "https://www.youtube.com/c/Streamer",
            "https://www.youtube.com/user/Streamer/live",
            "https://www.youtube.com/channel/UC1234567890123456789012",
            "https://www.youtube.com/channel/UC1234567890123456789012/live",
            "https://www.youtube.com/watch?feature=shared&v=WatchVid03",
            "https://www.youtube.com/live/WatchVid03",
            "https://www.youtube.com/embed/WatchVid03",
            "https://www.youtube.com/v/WatchVid03",
            "https://youtu.be/WatchVid03?si=xyz",
        ] {
            let info = yt.get_connection_info(url, &ctx).await.unwrap();
            assert!(
                info.ws_url.starts_with("poll://youtube?continuation="),
                "unexpected ws_url for {url}: {}",
                info.ws_url
            );
        }

        let requests = seen.lock().unwrap().clone();
        assert!(
            !requests.iter().any(|r| r.contains("/videos")),
            "must never request dead /videos endpoint: {requests:?}"
        );
        assert!(requests.contains(&"GET /@Streamer/live".to_string()));
        assert!(requests.contains(&"GET /channel/UC1234567890123456789012/live".to_string()));
    }

    #[tokio::test]
    async fn test_replay_polling_hits_replay_endpoint_and_unwraps_actions() {
        let replay_api_path = format!("/youtubei/v1/live_chat/get_live_chat_replay?key={API_KEY}");
        let (base_url, seen) = spawn_mock_http_server(move |method, path, _body| {
            if method == "GET" && path == "/embed/ReplayVid99" {
                return (
                    200,
                    "text/html",
                    r#"{"channelId":"UC1234567890123456789012"}"#.to_string(),
                );
            }
            if method == "POST" && path == replay_api_path {
                let payload = json!({
                    "continuationContents": {
                        "liveChatContinuation": {
                            "continuations": [
                                {
                                    "playerSeekContinuationData": {
                                        "continuation": "seek-only-token"
                                    }
                                },
                                {
                                    "liveChatReplayContinuationData": {
                                        "timeUntilLastMessageMsec": 2000,
                                        "continuation": "next-replay-cont-token"
                                    }
                                }
                            ],
                            "actions": [
                                {
                                    "replayChatItemAction": {
                                        "videoOffsetTimeMsec": "45678",
                                        "actions": [
                                            {
                                                "addChatItemAction": {
                                                    "item": {
                                                        "liveChatTextMessageRenderer": {
                                                            "authorName": { "simpleText": "ReplayUser" },
                                                            "message": { "runs": [{ "text": "hello from replay" }] }
                                                        }
                                                    }
                                                }
                                            }
                                        ]
                                    }
                                }
                            ]
                        }
                    }
                });
                return (200, "application/json", payload.to_string());
            }
            (404, "text/plain", "unexpected endpoint".to_string())
        })
        .await;

        let yt = YouTube::with_base_url(base_url);
        let url = "https://www.youtube.com/live/ReplayVid99";
        let mut ctx = PlatformContext::default();
        ctx.extra.insert("replay".to_string(), "true".to_string());

        let conn = yt.get_connection_info(url, &ctx).await.unwrap();
        let initial_token = conn
            .ws_url
            .strip_prefix("poll://youtube?continuation=")
            .unwrap()
            .to_string();
        assert!(is_replay_continuation_token(&initial_token));

        // Even if caller only passes a replay continuation without `replay=true`,
        // `poll_messages` detects the replay continuation token AND `liveChatReplayContinuationData`.
        let mut poll_ctx = PlatformContext::default();
        poll_ctx
            .extra
            .insert("continuation".to_string(), initial_token);

        let events = yt.poll_messages(url, &mut poll_ctx).await.unwrap();
        assert_eq!(events.len(), 1);
        match &events[0] {
            DanmakuEvent::Chat(chat) => {
                assert_eq!(chat.name.as_deref(), Some("ReplayUser"));
                assert_eq!(chat.content, "hello from replay");
                assert_eq!(chat.timestamp.timestamp_millis(), 45678);
            }
            other => panic!("expected chat, got {other:?}"),
        }
        assert_eq!(
            poll_ctx.extra.get("continuation").map(String::as_str),
            Some("next-replay-cont-token")
        );
        assert_eq!(
            poll_ctx.extra.get("continuation_kind").map(String::as_str),
            Some("replay")
        );
        assert_eq!(
            poll_ctx
                .extra
                .get("video_offset_time_msec")
                .map(String::as_str),
            Some("45678")
        );

        // Second poll using opaque `liveChatReplayContinuationData` token also hits `get_live_chat_replay`.
        let events2 = yt.poll_messages(url, &mut poll_ctx).await.unwrap();
        assert_eq!(events2.len(), 1);

        let requests = seen.lock().unwrap().clone();
        let replay_posts = requests
            .iter()
            .filter(|r| r.starts_with("POST /youtubei/v1/live_chat/get_live_chat_replay"))
            .count();
        assert_eq!(replay_posts, 2, "requests: {requests:?}");
        assert!(
            !requests
                .iter()
                .any(|r| r.starts_with("POST /youtubei/v1/live_chat/get_live_chat?")),
            "must not hit live endpoint during replay: {requests:?}"
        );
    }

    #[test]
    fn parse_timestamp_usec_preserves_epoch_micros_when_raw_is_false() {
        let epoch_usec = json!("1700000000654321");
        let anchor = DateTime::from_timestamp_millis(1_700_000_000_000).unwrap();

        // Both raw=false and raw=true must treat real YouTube epoch microsecond values as
        // absolute UTC timestamps rather than relative offsets!
        let ts_non_raw = parse_timestamp_usec(&epoch_usec, false, Some(anchor)).unwrap();
        let ts_raw = parse_timestamp_usec(&epoch_usec, true, Some(anchor)).unwrap();
        let expected_epoch = DateTime::from_timestamp_micros(1_700_000_000_654_321).unwrap();
        assert_eq!(ts_non_raw, expected_epoch);
        assert_eq!(ts_raw, expected_epoch);

        // Small relative microsecond offset (< threshold) adds to anchor when raw == false.
        let rel_offset = json!("5000000"); // +5.0s
        let ts_rel = parse_timestamp_usec(&rel_offset, false, Some(anchor)).unwrap();
        assert_eq!(ts_rel, anchor + TimeDelta::seconds(5));

        // Negative or non-numeric values return None safely.
        assert!(parse_timestamp_usec(&json!("-10"), false, Some(anchor)).is_none());
        assert!(parse_timestamp_usec(&json!("invalid"), false, None).is_none());
    }

    #[test]
    fn clamp_timeout_ms_bounds_server_intervals_sanely() {
        assert_eq!(clamp_timeout_ms(None), DEFAULT_POLL_TIMEOUT_MS);
        assert_eq!(clamp_timeout_ms(Some(0)), MIN_POLL_TIMEOUT_MS);
        assert_eq!(clamp_timeout_ms(Some(250)), MIN_POLL_TIMEOUT_MS);
        assert_eq!(clamp_timeout_ms(Some(4_500)), 4_500);
        assert_eq!(clamp_timeout_ms(Some(120_000)), MAX_POLL_TIMEOUT_MS);
    }

    #[tokio::test]
    async fn channel_resolution_uses_live_and_streams_endpoints_instead_of_obsolete_videos() {
        let channel_id = "UC1234567890abcdefghijkl";
        let (base_url, seen, server) = spawn_yt_mock(move |path, _| {
            if path.ends_with("/live") {
                // Simulate `/live` without canonical video id so fallback to `/streams` is also exercised.
                let html = format!(
                    r#"<html><head><link rel="canonical" href="https://www.youtube.com/channel/{channel_id}"></head></html>"#
                );
                (200, "text/html", html)
            } else if path.ends_with("/streams") {
                let html = format!(
                    r#"<html><script>var ytInitialData = {{"metadata":{{"channelMetadataRenderer":{{"externalId":"{channel_id}"}}}},"contents":{{"richItemRenderer":{{"content":{{"videoRenderer":{{"videoId":"LiveVidAbc12","thumbnailOverlays":[{{"thumbnailOverlayTimeStatusRenderer":{{"style":"LIVE","text":{{"runs":[{{"text":"LIVE"}}]}}}}}}]}}}}}}}}}};</script></html>"#
                );
                (200, "text/html", html)
            } else {
                (404, "text/plain", "obsolete /videos must not be queried".to_string())
            }
        })
        .await;

        let yt = YouTube::with_base_url(base_url);
        let conn = yt
            .get_connection_info(
                &format!("https://www.youtube.com/channel/{channel_id}"),
                &PlatformContext::new(),
            )
            .await
            .unwrap();
        assert!(conn.ws_url.starts_with("poll://youtube?continuation="));

        let requests = seen.lock().unwrap().clone();
        assert!(
            requests.iter().any(|r| r.contains("/live ")),
            "expected /live lookup, saw {requests:?}"
        );
        assert!(
            requests.iter().any(|r| r.contains("/streams ")),
            "expected /streams fallback lookup, saw {requests:?}"
        );
        assert!(
            !requests.iter().any(|r| r.contains("/videos")),
            "must never hit obsolete /videos endpoint: {requests:?}"
        );

        server.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn poll_messages_honors_clamped_server_timeout_ms_and_recovers_after_bounded_errors() {
        let channel_id = "UCabcdefghijklmnopqrstuv";
        let (base_url, seen, server) = spawn_yt_mock(move |path, call_idx| {
            if path.starts_with("/channel/") && path.ends_with("/live") {
                let html = format!(
                    r#"<html><head><link rel="canonical" href="https://www.youtube.com/watch?v=Stream99999"></head><script>var ytInitialData = {{"metadata":{{"channelMetadataRenderer":{{"externalId":"{channel_id}"}}}}}};</script></html>"#
                );
                return (200, "text/html", html);
            }
            if path.starts_with("/youtubei/v1/live_chat/get_live_chat") {
                return match call_idx {
                    // Call #1 (idx 1 after /live idx 0): valid response with timeoutMs = 4200ms
                    1 => (
                        200,
                        "application/json",
                        json!({
                            "continuationContents": {
                                "liveChatContinuation": {
                                    "continuations": [{
                                        "timedContinuationData": {
                                            "continuation": "cont-token-2",
                                            "timeoutMs": 4200
                                        }
                                    }],
                                    "actions": [{
                                        "addChatItemAction": {
                                            "item": {
                                                "liveChatTextMessageRenderer": {
                                                    "authorName": { "simpleText": "Viewer1" },
                                                    "message": { "runs": [{ "text": "msg-1" }] },
                                                    "timestampUsec": "1700000001000000"
                                                }
                                            }
                                        }
                                    }]
                                }
                            }
                        })
                        .to_string(),
                    ),
                    // Calls #2, #3, #4: 3 consecutive 503 failures -> must evict stale continuation!
                    2..=4 => (503, "text/plain", "upstream unavailable".to_string()),
                    // After re-fetching fresh continuation via `/live`, next poll succeeds with huge timeoutMs (clamped to 10_000ms)
                    _ => (
                        200,
                        "application/json",
                        json!({
                            "continuationContents": {
                                "liveChatContinuation": {
                                    "continuations": [{
                                        "timedContinuationData": {
                                            "continuation": "cont-token-recovered",
                                            "timeoutMs": 99000
                                        }
                                    }],
                                    "actions": [{
                                        "addChatItemAction": {
                                            "item": {
                                                "liveChatTextMessageRenderer": {
                                                    "authorName": { "simpleText": "Viewer2" },
                                                    "message": { "runs": [{ "text": "recovered" }] },
                                                    "timestampUsec": "1700000009000000"
                                                }
                                            }
                                        }
                                    }]
                                }
                            }
                        })
                        .to_string(),
                    ),
                };
            }
            (404, "text/plain", "not found".to_string())
        })
        .await;

        let yt = YouTube::with_base_url(base_url);
        let room_url = format!("https://www.youtube.com/channel/{channel_id}");
        let mut ctx = PlatformContext::new();

        // Initial connection setup fetches `/live`.
        let conn1 = yt.get_connection_info(&room_url, &ctx).await.unwrap();
        let initial_token = conn1
            .ws_url
            .strip_prefix("poll://youtube?continuation=")
            .unwrap()
            .to_string();
        ctx.extra
            .insert("continuation".to_string(), initial_token.clone());

        // Poll #1 succeeds and updates poll_interval to 4200ms.
        let t0 = Instant::now();
        let events1 = yt.poll_messages(&room_url, &mut ctx).await.unwrap();
        assert_eq!(events1.len(), 1);
        assert_eq!(yt.poll_interval(), Duration::from_millis(4_200));
        assert_eq!(
            ctx.extra.get("continuation").map(String::as_str),
            Some("cont-token-2")
        );

        // Poll #2 honors the 4200ms server `timeoutMs` pacing before sending the request.
        assert!(yt.poll_messages(&room_url, &mut ctx).await.is_err());
        assert!(
            t0.elapsed() >= Duration::from_millis(4_200),
            "expected poll #2 to wait at least 4200ms, elapsed={:?}",
            t0.elapsed()
        );
        // After 1st & 2nd consecutive errors, continuation is still preserved for transient blips.
        assert_eq!(
            ctx.extra.get("continuation").map(String::as_str),
            Some("cont-token-2")
        );
        assert!(yt.poll_messages(&room_url, &mut ctx).await.is_err());
        assert_eq!(
            ctx.extra.get("continuation").map(String::as_str),
            Some("cont-token-2")
        );

        // 3rd consecutive error reaches MAX_CONSECUTIVE_POLL_ERRORS (3) -> clears stale continuation!
        assert!(yt.poll_messages(&room_url, &mut ctx).await.is_err());
        assert!(
            !ctx.extra.contains_key("continuation"),
            "stale continuation must be cleared after {MAX_CONSECUTIVE_POLL_ERRORS} consecutive poll errors"
        );

        // Next `get_connection_info` re-fetches `/live` and mints a fresh continuation!
        let conn2 = yt.get_connection_info(&room_url, &ctx).await.unwrap();
        let refreshed_token = conn2
            .ws_url
            .strip_prefix("poll://youtube?continuation=")
            .unwrap()
            .to_string();
        assert_ne!(refreshed_token, "cont-token-2");
        ctx.extra
            .insert("continuation".to_string(), refreshed_token);

        // Poll after recovery succeeds and clamps huge 99_000ms timeoutMs down to MAX_POLL_TIMEOUT_MS (10_000ms).
        let events_recovered = yt.poll_messages(&room_url, &mut ctx).await.unwrap();
        assert_eq!(events_recovered.len(), 1);
        assert_eq!(
            yt.poll_interval(),
            Duration::from_millis(MAX_POLL_TIMEOUT_MS)
        );

        let requests = seen.lock().unwrap().clone();
        let live_fetches = requests.iter().filter(|r| r.contains("/live ")).count();
        assert_eq!(
            live_fetches, 2,
            "expected initial + recovery /live fetch: {requests:?}"
        );

        server.abort();
    }

    #[test]
    fn test_liveparam_is_url_encoded() {
        let param = liveparam("video", "channel", 1, false);
        assert!(!param.is_empty());
        assert!(!param.contains('='));
        assert!(!is_replay_continuation_token(&param));
    }

    #[test]
    fn test_arcparam_is_url_encoded() {
        let param = arcparam("video", -1.0, false, "channel");
        assert!(!param.is_empty());
        assert!(!param.contains('='));
        assert!(is_replay_continuation_token(&param));
        assert!(
            next_continuation(&json!({
                "liveChatReplayContinuationData": { "continuation": param }
            }))
            .is_some()
        );
    }
}
