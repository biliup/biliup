use super::wbi::WbiSigner;
use super::{
    DanmakuSource, DownloaderHint, LiveError, LivePlugin, LiveRequest, LiveResult, LiveStatus,
    LiveStream, media_ext_from_url,
};
use async_trait::async_trait;
use chrono::Utc;
use regex::Regex;
use reqwest::Client;
use reqwest::header::{COOKIE, HeaderMap, HeaderValue, REFERER, USER_AGENT};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{error, warn};
use url::Url;

const BILIBILI_API_BASE: &str = "https://api.live.bilibili.com";
const BILIBILI_REFERER: &str = "https://live.bilibili.com";
const BILIBILI_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";
const WBI_WEB_LOCATION: &str = "444.8";

pub struct Bilibili {
    re: Regex,
    /// WBI key 状态跨 check_stream 共享，避免每轮重建导致 2 小时缓存失效
    wbi_signer: WbiSigner,
}

impl Default for Bilibili {
    fn default() -> Self {
        Self::new()
    }
}

impl Bilibili {
    pub fn new() -> Self {
        Self {
            re: Regex::new(r"^(?:https?://)?(?:b23\.tv|live\.bilibili\.com)(?:[/?#]|$)").unwrap(),
            wbi_signer: WbiSigner::new(),
        }
    }
}

#[async_trait]
impl LivePlugin for Bilibili {
    fn name(&self) -> &'static str {
        "Bilibili"
    }

    fn matches(&self, url: &str) -> bool {
        self.re.is_match(url)
    }

    async fn check_stream(&self, request: LiveRequest) -> LiveResult<LiveStatus> {
        BilibiliLive::new(request, self.wbi_signer.clone())
            .check_stream()
            .await
    }
}

#[cfg(test)]
mod url_and_api_list_tests {
    use super::*;
    use crate::downloader::live::{LiveCredentials, LiveOptions};

    #[test]
    fn bilibili_matches_rejects_embedded_urls_and_dedups_default_api_list() {
        let plugin = Bilibili::new();
        assert!(plugin.matches("https://live.bilibili.com/12345"));
        assert!(plugin.matches("b23.tv/abc123"));
        assert!(!plugin.matches("https://example.com/?u=https://live.bilibili.com/12345"));
        assert!(!plugin.matches("https://live.bilibili.com.evil.example/12345"));

        let default_live = BilibiliLive::new(
            LiveRequest {
                client: Client::new(),
                url: "https://live.bilibili.com/1".to_string(),
                name: "test".to_string(),
                options: LiveOptions::default(),
                credentials: LiveCredentials::default(),
            },
            WbiSigner::new(),
        );
        assert_eq!(default_live.api_list, vec![BILIBILI_API_BASE.to_string()]);

        let mut opts = LiveOptions::default();
        opts.bilibili.live_api = Some("https://mirror.example.com/".to_string());
        let custom_live = BilibiliLive::new(
            LiveRequest {
                client: Client::new(),
                url: "https://live.bilibili.com/1".to_string(),
                name: "test".to_string(),
                options: opts,
                credentials: LiveCredentials::default(),
            },
            WbiSigner::new(),
        );
        assert_eq!(
            custom_live.api_list,
            vec![
                "https://mirror.example.com".to_string(),
                BILIBILI_API_BASE.to_string()
            ]
        );
    }
}

struct BilibiliLive {
    client: Client,
    url: String,
    name: String,
    qn: u32,
    protocol: String,
    cdn: Vec<String>,
    cdn_fallback: bool,
    hls_transcode_timeout: u64,
    anonymous_origin: bool,
    api_list: Vec<String>,
    cookie: Option<String>,
    cookie_file: Option<PathBuf>,
    danmaku: bool,
    danmaku_raw: bool,
    danmaku_detail: bool,
    room_id: Option<u64>,
    wbi_signer: WbiSigner,
    force_source: bool,
    replace_cn01: Vec<String>,
}

impl BilibiliLive {
    fn new(request: LiveRequest, wbi_signer: WbiSigner) -> Self {
        let options = request.options.bilibili;
        let credentials = request.credentials;
        Self {
            wbi_signer,
            client: request.client,
            url: request.url,
            name: request.name,
            qn: options.qn,
            protocol: options.protocol,
            cdn: options.cdn,
            cdn_fallback: options.cdn_fallback,
            hls_transcode_timeout: options.hls_transcode_timeout,
            anonymous_origin: options.anonymous_origin,
            api_list: {
                let primary = normalize_api(options.live_api.as_deref());
                let fallback = normalize_api(options.fallback_api.as_deref());
                if primary == fallback {
                    vec![primary]
                } else {
                    vec![primary, fallback]
                }
            },
            cookie: credentials.bilibili_cookie,
            cookie_file: credentials.bilibili_cookie_file,
            danmaku: options.danmaku,
            danmaku_raw: options.danmaku_raw,
            danmaku_detail: options.danmaku_detail,
            room_id: None,
            force_source: options.force_source,
            replace_cn01: options.replace_cn01,
        }
    }

    async fn check_stream(&mut self) -> LiveResult<LiveStatus> {
        let url = self.resolve_url().await?;
        let room_id = self.room_id(&url)?;
        self.url = url;

        let headers = self.headers(&self.url)?;
        let Some(profile) = self.get_room_info(&room_id, headers.clone()).await? else {
            return Ok(LiveStatus::Offline);
        };
        self.room_id = Some(profile.room_id);
        let mut candidates = self
            .get_stream_candidates(&profile, headers.clone(), &self.protocol)
            .await?;
        if candidates.is_empty() && self.protocol == "hls_fmp4" {
            // fmp4 流可能尚未转码完成：等待窗口内按未开播处理，超时后回退 stream(flv) 协议
            if now_unix().saturating_sub(profile.live_start_time) <= self.hls_transcode_timeout {
                warn!("{}: 暂未提供 hls_fmp4 流，等待下一次检测", self.name);
                return Ok(LiveStatus::Offline);
            }
            candidates = self
                .get_stream_candidates(&profile, headers, "stream")
                .await?;
        }
        if candidates.is_empty() {
            return Err(LiveError::custom(format!("获取 {} 流失败", self.protocol)));
        }
        let raw_stream_url = self.select_stream_url(&candidates).await?;
        let danmaku = self.danmaku_source();

        Ok(LiveStatus::Live {
            stream: Box::new(LiveStream {
                name: self.name.clone(),
                url: self.url.clone(),
                title: profile.title,
                date: Utc::now(),
                live_cover_url: profile.cover,
                avatar_url: (!profile.avatar.is_empty()).then_some(profile.avatar),
                suffix: media_ext_from_url(&raw_stream_url).unwrap_or_else(|| {
                    if raw_stream_url.contains(".m3u8") {
                        "m3u8".to_string()
                    } else {
                        "flv".to_string()
                    }
                }),
                raw_stream_url,
                platform: "bilibili".to_string(),
                stream_headers: self.stream_headers(),
                danmaku,
                downloader_hint: DownloaderHint::StreamGears,
                runtime_options: None,
            }),
        })
    }

    async fn resolve_url(&self) -> LiveResult<String> {
        if !self.url.contains("b23.tv") {
            return Ok(self.url.clone());
        }

        let resp = self
            .client
            .get(&self.url)
            .header(USER_AGENT, BILIBILI_USER_AGENT)
            .send()
            .await
            .map_err(|err| LiveError::custom(format!("解析 B 站短链接失败: {err}")))?;
        let url = resp.url().to_string();
        if !url.contains("live.bilibili.com") {
            return Err(LiveError::custom("B 站短链接不是直播间地址"));
        }
        Ok(url)
    }

    fn room_id(&self, url: &str) -> LiveResult<String> {
        Regex::new(r"/(\d+)")
            .unwrap()
            .captures(url)
            .map(|captures| captures[1].to_string())
            .ok_or_else(|| LiveError::custom("B 站直播间地址错误"))
    }

    fn headers(&self, referer: &str) -> LiveResult<HeaderMap> {
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_static(BILIBILI_USER_AGENT));
        if let Ok(referer) = HeaderValue::from_str(referer) {
            headers.insert(REFERER, referer);
        }
        if let Some(cookie) = self.cookie()
            && let Ok(cookie) = HeaderValue::from_str(&cookie)
        {
            headers.insert(COOKIE, cookie);
        }
        Ok(headers)
    }

    fn cookie(&self) -> Option<String> {
        if self.cookie.is_some() {
            return self.cookie.clone();
        }

        let path = self.cookie_file.as_ref()?;
        let text = std::fs::read_to_string(path).ok()?;
        let value: Value = serde_json::from_str(&text).ok()?;
        let cookies = value
            .get("cookie_info")
            .and_then(|info| info.get("cookies"))
            .and_then(|cookies| cookies.as_array())?;
        let cookie = cookies
            .iter()
            .filter_map(|cookie| {
                Some(format!(
                    "{}={}",
                    cookie.get("name")?.as_str()?,
                    cookie.get("value")?.as_str()?
                ))
            })
            .collect::<Vec<_>>()
            .join(";");
        (!cookie.is_empty()).then_some(cookie)
    }

    async fn get_room_info(
        &self,
        room_id: &str,
        headers: HeaderMap,
    ) -> LiveResult<Option<BiliRoomProfile>> {
        let mut params = BTreeMap::new();
        params.insert("room_id".to_string(), room_id.to_string());
        params.insert("web_location".to_string(), WBI_WEB_LOCATION.to_string());
        self.wbi_signer
            .sign(&self.client, &mut params, &headers)
            .await?;

        let room_info: Value = self
            .client
            .get(format!(
                "{BILIBILI_API_BASE}/xlive/web-room/v1/index/getInfoByRoom"
            ))
            .query(&params)
            .headers(headers)
            .send()
            .await
            .map_err(|err| LiveError::custom(format!("获取 B 站直播间信息失败: {err}")))?
            .json()
            .await
            .map_err(|err| LiveError::custom(format!("解析 B 站直播间信息失败: {err}")))?;

        parse_room_profile(&room_info)
    }

    async fn get_stream_candidates(
        &self,
        profile: &BiliRoomProfile,
        headers: HeaderMap,
        protocol: &str,
    ) -> LiveResult<Vec<BiliStreamCandidate>> {
        for api in &self.api_list {
            match self
                .request_play_info(api, profile.room_id, headers.clone())
                .await
            {
                Ok(play_info) => {
                    if let Some(candidates) = self
                        .parse_play_info(api, profile, &play_info, &headers, protocol)
                        .await
                        && !candidates.is_empty()
                    {
                        return Ok(candidates);
                    }
                }
                Err(err) => error!("{}: {api} 获取 play_info 失败: {err}", self.name),
            }
        }

        // 与 Python 一致：空结果照常返回，等待/协议回退交给上层处理
        Ok(Vec::new())
    }

    async fn request_play_info(
        &self,
        api: &str,
        room_id: u64,
        headers: HeaderMap,
    ) -> LiveResult<Value> {
        let mut params = BTreeMap::new();
        params.insert("room_id".to_string(), room_id.to_string());
        params.insert("qn".to_string(), self.qn.to_string());
        params.insert("platform".to_string(), "html5".to_string());
        params.insert("protocol".to_string(), "0,1".to_string());
        params.insert("format".to_string(), "0,1,2".to_string());
        params.insert("codec".to_string(), "0".to_string());
        params.insert("dolby".to_string(), "5".to_string());
        params.insert("web_location".to_string(), WBI_WEB_LOCATION.to_string());
        self.wbi_signer
            .sign(&self.client, &mut params, &headers)
            .await?;

        let play_info: Value = self
            .client
            .get(format!("{api}/xlive/web-room/v2/index/getRoomPlayInfo"))
            .query(&params)
            .headers(headers)
            .send()
            .await
            .map_err(|err| LiveError::custom(format!("请求 B 站播放信息失败: {api}: {err}")))?
            .json()
            .await
            .map_err(|err| LiveError::custom(format!("解析 B 站播放信息失败: {api}: {err}")))?;

        if play_info.get("code").and_then(|code| code.as_i64()) != Some(0) {
            return Err(LiveError::custom(format!(
                "B 站播放信息错误: {}",
                play_info
                    .get("message")
                    .or_else(|| play_info.get("msg"))
                    .and_then(|msg| msg.as_str())
                    .unwrap_or_default()
            )));
        }
        Ok(play_info)
    }

    async fn parse_play_info(
        &self,
        api: &str,
        profile: &BiliRoomProfile,
        play_info: &Value,
        headers: &HeaderMap,
        protocol: &str,
    ) -> Option<Vec<BiliStreamCandidate>> {
        let streams = play_info
            .get("data")
            .and_then(|data| data.get("playurl_info"))
            .and_then(|info| info.get("playurl"))
            .and_then(|playurl| playurl.get("stream"))
            .and_then(Value::as_array)?;

        if protocol == "hls_fmp4" {
            match self
                .master_m3u8_candidates(api, profile, play_info, headers)
                .await
            {
                Ok(Some(candidates)) => return Some(candidates),
                Ok(None) => {}
                Err(err) => error!("{}: {api} 获取 m3u8 失败: {err}", self.name),
            }

            let candidates = streams
                .iter()
                .flat_map(|stream| stream.get("format").and_then(Value::as_array))
                .flatten()
                .filter(|format| format.get("format_name").and_then(Value::as_str) == Some("fmp4"))
                .flat_map(|format| format.get("codec").and_then(Value::as_array))
                .flatten()
                .filter_map(parse_codec_urls)
                .flatten()
                .collect::<Vec<_>>();
            if candidates.is_empty() {
                return None;
            }
            // fmp4 可能没有原画
            if matches!(self.qn, 10000 | 25000)
                && !candidates.iter().any(|candidate| candidate.qn == self.qn)
            {
                return None;
            }
            return Some(candidates);
        }

        // The API occasionally puts an empty/unsupported format first (some
        // rooms expose this while a game-specific encoder is starting).  Walk
        // every stream/format/codec and keep the first valid candidate set
        // instead of treating the first entry as authoritative.
        streams
            .iter()
            .flat_map(|stream| stream.get("format").and_then(Value::as_array))
            .flatten()
            .filter(|format| format.get("format_name").and_then(Value::as_str) != Some("fmp4"))
            .filter_map(|format| format.get("codec").and_then(Value::as_array))
            .flatten()
            .find_map(parse_codec_urls)
    }

    async fn master_m3u8_candidates(
        &self,
        api: &str,
        profile: &BiliRoomProfile,
        play_info: &Value,
        headers: &HeaderMap,
    ) -> LiveResult<Option<Vec<BiliStreamCandidate>>> {
        if !self.anonymous_origin {
            return Ok(None);
        }
        let special_types = play_info
            .get("data")
            .and_then(|data| data.get("all_special_types"))
            .and_then(Value::as_array);
        if special_types
            .map(|items| {
                items
                    .iter()
                    .any(|item| item.as_u64() == Some(profile.special_type))
            })
            .unwrap_or(false)
            && self.cookie().is_none()
        {
            return Ok(None);
        }

        let mid = self.login_mid(headers).await.unwrap_or(profile.uid);
        let text = self
            .client
            .get(format!("{api}/xlive/play-gateway/master/url"))
            .query(&[
                ("cid", profile.room_id.to_string()),
                ("mid", mid.to_string()),
                ("pt", "web".to_string()),
                ("p2p_type", "-1".to_string()),
                ("net", "0".to_string()),
                ("free_type", "0".to_string()),
                ("build", "0".to_string()),
                ("feature", "2".to_string()),
                ("qn", self.qn.to_string()),
                ("drm_type", "0".to_string()),
                ("codec", "0,1".to_string()),
            ])
            .headers(headers.clone())
            .send()
            .await
            .map_err(|err| LiveError::custom(format!("获取 B 站 master m3u8 失败: {err}")))?
            .text()
            .await
            .map_err(|err| LiveError::custom(format!("读取 B 站 master m3u8 失败: {err}")))?;

        if !text.starts_with("#EXTM3U") {
            return Ok(None);
        }
        Ok(parse_master_m3u8(&text))
    }

    /// 获取登录用户 mid。与 Python 一致：nav 请求失败或未登录时返回 None，
    /// 由调用方以主播 uid 兜底，不中断整次取流。
    async fn login_mid(&self, headers: &HeaderMap) -> Option<u64> {
        let response = match self
            .client
            .get("https://api.bilibili.com/x/web-interface/nav")
            .headers(headers.clone())
            .send()
            .await
        {
            Ok(response) => response,
            Err(err) => {
                error!("{}: 获取 B 站登录状态失败: {err}", self.name);
                return None;
            }
        };
        let value: Value = match response.json().await {
            Ok(value) => value,
            Err(err) => {
                error!("{}: 解析 B 站登录状态失败: {err}", self.name);
                return None;
            }
        };
        let mid = value
            .get("data")
            .and_then(|data| data.get("isLogin"))
            .and_then(Value::as_bool)
            .filter(|is_login| *is_login)
            .and_then(|_| value.get("data"))
            .and_then(|data| data.get("mid"))
            .and_then(Value::as_u64);
        if mid.is_none() {
            warn!("{}: 未登录，或将只能录制到最低画质。", self.name);
        }
        mid
    }

    fn cdn_probe_headers(&self, referer: &str) -> LiveResult<HeaderMap> {
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_static(BILIBILI_USER_AGENT));
        if let Ok(referer) = HeaderValue::from_str(referer) {
            headers.insert(REFERER, referer);
        }
        Ok(headers)
    }

    async fn check_url_healthy(&self, url: &str) -> Option<String> {
        let probe_headers = self.cdn_probe_headers(&self.url).ok()?;
        if url.contains(".m3u8") {
            let response = self
                .client
                .get(url)
                .headers(probe_headers.clone())
                .send()
                .await
                .ok()?;
            if !response.status().is_success() {
                return None;
            }
            let text = response.text().await.ok()?;
            if let Some(uri) = first_variant_uri(&text) {
                let nested = resolve_url(url, &uri)?;
                let response = self
                    .client
                    .get(&nested)
                    .headers(probe_headers)
                    .send()
                    .await
                    .ok()?;
                return response.status().is_success().then_some(nested);
            }
            return Some(url.to_string());
        }

        let response = self
            .client
            .get(url)
            .headers(probe_headers.clone())
            .send()
            .await
            .ok()?;
        if response.status().is_success() {
            return Some(url.to_string());
        }
        if response.status().is_redirection()
            && let Some(location) = response
                .headers()
                .get("location")
                .and_then(|value| value.to_str().ok())
        {
            let resolved = resolve_url(url, location)?;
            let response = self
                .client
                .get(&resolved)
                .headers(probe_headers)
                .send()
                .await
                .ok()?;
            return response.status().is_success().then_some(resolved);
        }
        None
    }

    async fn select_stream_url(&self, candidates: &[BiliStreamCandidate]) -> LiveResult<String> {
        let first = candidates
            .first()
            .ok_or_else(|| LiveError::custom("B 站可用直播流为空"))?;
        // 按 bili_qn 精确匹配画质，选不中取第一组（master m3u8 已按 qn 降序，即最高画质）
        let target_qn = if candidates.iter().any(|candidate| candidate.qn == self.qn) {
            self.qn
        } else {
            first.qn
        };
        let group: Vec<&BiliStreamCandidate> = candidates
            .iter()
            .filter(|candidate| candidate.qn == target_qn)
            .collect();
        let selected = self
            .cdn
            .iter()
            .find_map(|cdn| {
                group
                    .iter()
                    .copied()
                    .find(|candidate| &candidate.cdn == cdn)
            })
            .unwrap_or(group[0]);

        let mut active_url = selected.url.clone();
        let mut verified_healthy: Option<String> = None;

        // 替换 cn-gotcha01 节点（在强制获取真原画之前生效）
        if !self.replace_cn01.is_empty() && is_cn01_candidate(selected, &active_url) {
            for sid in expand_cn01_replacements(&self.replace_cn01) {
                let Some(replaced) = replace_cn01_stream_url(&active_url, &sid) else {
                    continue;
                };
                if let Some(healthy) = self.check_url_healthy(&replaced).await {
                    active_url = replaced;
                    verified_healthy = Some(healthy);
                    break;
                }
            }
        }

        // 强制原画：移除 _bluray 等二压后缀并探测可用性（不处理 4K qn=20000）
        if self.force_source
            && selected.qn >= 10000
            && selected.qn != 20000
            && let Some(forced) = rewrite_force_source_url(&active_url)
            && let Some(healthy) = self.check_url_healthy(&forced).await
        {
            return Ok(healthy);
        }

        if let Some(healthy) = verified_healthy {
            return Ok(healthy);
        }
        if !self.cdn_fallback {
            return Ok(active_url);
        }
        if let Some(url) = self.check_url_healthy(&active_url).await {
            return Ok(url);
        }
        for candidate in &group {
            if std::ptr::eq(*candidate, selected) {
                continue;
            }
            if let Some(url) = self.check_url_healthy(&candidate.url).await {
                return Ok(url);
            }
        }
        Err(LiveError::custom("B 站所有 CDN 均不可用"))
    }

    fn stream_headers(&self) -> HashMap<String, String> {
        HashMap::from([
            ("referer".to_string(), BILIBILI_REFERER.to_string()),
            ("user-agent".to_string(), BILIBILI_USER_AGENT.to_string()),
        ])
    }

    fn danmaku_source(&self) -> Option<DanmakuSource> {
        if !self.danmaku {
            return None;
        }
        Some(DanmakuSource {
            platform: "bilibili".to_string(),
            url: self.url.clone(),
            room_id: Some(self.room_id?.to_string()),
            cookie: self.cookie(),
            raw: self.danmaku_raw,
            detail: self.danmaku_detail,
            extra: HashMap::new(),
            movie_id: None,
            password: None,
        })
    }
}

struct BiliRoomProfile {
    room_id: u64,
    uid: u64,
    live_start_time: u64,
    special_type: u64,
    title: String,
    cover: String,
    /// 主播头像（`anchor_info.base_info.face`），与房间信息来自同一次响应
    avatar: String,
}

/// 解析 `getInfoByRoom` 的响应；未开播返回 `Ok(None)`。
fn parse_room_profile(room_info: &Value) -> LiveResult<Option<BiliRoomProfile>> {
    if room_info.get("code").and_then(|code| code.as_i64()) != Some(0) {
        return Err(LiveError::custom(format!(
            "获取 B 站直播间信息错误: {}",
            room_info
                .get("message")
                .or_else(|| room_info.get("msg"))
                .and_then(|msg| msg.as_str())
                .unwrap_or_default()
        )));
    }

    let room = room_info
        .get("data")
        .and_then(|data| data.get("room_info"))
        .ok_or_else(|| LiveError::custom("B 站直播间信息为空"))?;
    if room.get("live_status").and_then(|status| status.as_i64()) != Some(1) {
        return Ok(None);
    }

    Ok(Some(BiliRoomProfile {
        room_id: room
            .get("room_id")
            .and_then(|room_id| room_id.as_u64())
            .ok_or_else(|| LiveError::custom("B 站真实房间号为空"))?,
        uid: room
            .get("uid")
            .and_then(|uid| uid.as_u64())
            .unwrap_or_default(),
        live_start_time: room
            .get("live_start_time")
            .and_then(|time| time.as_u64())
            .unwrap_or_default(),
        special_type: room
            .get("special_type")
            .and_then(|special_type| special_type.as_u64())
            .unwrap_or_default(),
        title: room
            .get("title")
            .and_then(|title| title.as_str())
            .unwrap_or_default()
            .to_string(),
        cover: room
            .get("cover")
            .and_then(|cover| cover.as_str())
            .unwrap_or_default()
            .to_string(),
        avatar: room_info
            .pointer("/data/anchor_info/base_info/face")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    }))
}

struct BiliStreamCandidate {
    qn: u32,
    cdn: String,
    url: String,
}

fn is_cn01_candidate(candidate: &BiliStreamCandidate, url: &str) -> bool {
    candidate.cdn.contains("cn-gotcha01") || url.contains("cn-gotcha01")
}

fn expand_cn01_replacements(entries: &[String]) -> Vec<String> {
    entries
        .iter()
        .flat_map(|entry| entry.split(','))
        .map(|item| item.trim().trim_end_matches('/'))
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .collect()
}

fn replace_cn01_stream_url(stream_url: &str, replacement: &str) -> Option<String> {
    let parsed = Url::parse(stream_url).ok()?;
    let target_origin = if replacement.starts_with("http://") || replacement.starts_with("https://")
    {
        Url::parse(replacement).ok()?
    } else if replacement.contains('.') || replacement.contains(':') {
        Url::parse(&format!("{}://{replacement}", parsed.scheme())).ok()?
    } else {
        Url::parse(&format!("https://{replacement}.bilivideo.com")).ok()?
    };

    let host = target_origin.host_str()?;
    let mut updated = parsed;
    updated.set_scheme(target_origin.scheme()).ok()?;
    updated.set_host(Some(host)).ok()?;
    updated.set_port(target_origin.port()).ok()?;
    Some(updated.to_string())
}

fn rewrite_force_source_url(stream_url: &str) -> Option<String> {
    let (before_fragment, fragment) = match stream_url.split_once('#') {
        Some((head, frag)) => (head, Some(frag)),
        None => (stream_url, None),
    };
    let (base_part, query_part) = match before_fragment.split_once('?') {
        Some((base, query)) => (base, Some(query)),
        None => (before_fragment, None),
    };

    let query_suffix = query_part.and_then(|query| {
        url::form_urlencoded::parse(query.as_bytes()).find_map(|(k, v)| {
            (k == "suffix" && !v.trim().is_empty()).then(|| v.trim().to_string())
        })
    });
    if let Some(suffix) = query_suffix.as_deref()
        && matches!(
            suffix.to_ascii_lowercase().as_str(),
            "origin" | "uhd" | "maxhevc"
        )
    {
        return None;
    }

    let new_base = strip_stream_quality_suffix(base_part, query_suffix.as_deref())?;
    let new_query = query_part.map(truncate_sk_query_param);

    let mut out = new_base;
    if let Some(query) = new_query {
        out.push('?');
        out.push_str(&query);
    }
    if let Some(frag) = fragment {
        out.push('#');
        out.push_str(frag);
    }
    Some(out)
}

fn strip_stream_quality_suffix(base_url: &str, explicit_suffix: Option<&str>) -> Option<String> {
    let mut segments: Vec<&str> = base_url.split('/').collect();
    let stream_idx = segments.iter().position(|seg| seg.starts_with("live_"))?;
    let seg = segments[stream_idx];
    let (stem, ext) = match seg.split_once('.') {
        Some((stem, ext)) => (stem, Some(ext)),
        None => (seg, None),
    };

    let suffix_to_strip = match explicit_suffix {
        Some(sfx) => sfx,
        None => {
            let parts: Vec<&str> = stem.split('_').collect();
            if parts.len() < 4 {
                return None;
            }
            let tag = *parts.last()?;
            if tag.is_empty()
                || tag.chars().all(|ch| ch.is_ascii_digit())
                || matches!(
                    tag.to_ascii_lowercase().as_str(),
                    "origin" | "uhd" | "maxhevc"
                )
            {
                return None;
            }
            tag
        }
    };

    let needle = format!("_{suffix_to_strip}");
    let stripped_stem = stem.strip_suffix(&needle).map(str::to_string).or_else(|| {
        stem.contains(&needle)
            .then(|| stem.replacen(&needle, "", 1))
    })?;
    if stripped_stem == stem {
        return None;
    }

    let rebuilt_seg = match ext {
        Some(ext) => format!("{stripped_stem}.{ext}"),
        None => stripped_stem,
    };
    let mut out_segments: Vec<String> = segments.drain(..).map(str::to_string).collect();
    out_segments[stream_idx] = rebuilt_seg;
    Some(out_segments.join("/"))
}

fn truncate_sk_query_param(query: &str) -> String {
    query
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some(("sk", value)) if value.len() > 32 => format!("sk={}", &value[..32]),
            _ => pair.to_string(),
        })
        .collect::<Vec<_>>()
        .join("&")
}

fn parse_codec_urls(codec: &Value) -> Option<Vec<BiliStreamCandidate>> {
    let current_qn = codec.get("current_qn")?.as_u64()? as u32;
    let base_url = codec.get("base_url")?.as_str()?;
    let url_info = codec.get("url_info")?.as_array()?;
    let candidates = url_info
        .iter()
        .filter_map(|info| {
            let host = info.get("host")?.as_str()?;
            let extra = info.get("extra")?.as_str()?;
            Some(BiliStreamCandidate {
                qn: current_qn,
                cdn: extract_cdn(extra),
                url: format!("{host}{base_url}{extra}"),
            })
        })
        .collect::<Vec<_>>();
    (!candidates.is_empty()).then_some(candidates)
}

fn parse_master_m3u8(text: &str) -> Option<Vec<BiliStreamCandidate>> {
    let mut current_qn = None;
    let mut groups: BTreeMap<u32, Vec<BiliStreamCandidate>> = BTreeMap::new();
    for line in text.lines().map(str::trim) {
        if line.starts_with("#EXT-X-STREAM-INF:") {
            // 仅保留 CODECS 含 avc 的变体（跳过 hevc/av1）
            current_qn = parse_stream_inf_qn(line).filter(|_| {
                parse_stream_inf_codecs(line)
                    .is_some_and(|codecs| codecs.to_ascii_lowercase().contains("avc"))
            });
        } else if line.starts_with("http")
            && let Some(qn) = current_qn
        {
            let cdn = extract_cdn(line);
            if cdn.is_empty() {
                continue;
            }
            let group = groups.entry(qn).or_default();
            if !group.iter().any(|candidate| candidate.cdn == cdn) {
                group.push(BiliStreamCandidate {
                    qn,
                    cdn,
                    url: line.to_string(),
                });
            }
        }
    }
    // 按 qn 降序展开，供选流时缺省取最高画质
    let candidates: Vec<_> = groups
        .into_iter()
        .rev()
        .flat_map(|(_, group)| group)
        .collect();
    (!candidates.is_empty()).then_some(candidates)
}

fn parse_stream_inf_qn(line: &str) -> Option<u32> {
    Regex::new(r"BILI-QN=(\d+)")
        .unwrap()
        .captures(line)
        .and_then(|captures| captures[1].parse().ok())
}

fn parse_stream_inf_codecs(line: &str) -> Option<String> {
    Regex::new(r#"CODECS="([^"]+)""#)
        .unwrap()
        .captures(line)
        .map(|captures| captures[1].to_string())
}

fn first_variant_uri(text: &str) -> Option<String> {
    let mut variant = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with("#EXT-X-STREAM-INF:") {
            variant = true;
        } else if variant && !line.is_empty() && !line.starts_with('#') {
            return Some(line.to_string());
        }
    }
    None
}

fn resolve_url(base: &str, value: &str) -> Option<String> {
    let resolved = Url::parse(base).ok()?.join(value).ok()?;
    matches!(resolved.scheme(), "http" | "https").then(|| resolved.to_string())
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

fn extract_cdn(extra: &str) -> String {
    Regex::new(r"(?:^|[?&])cdn=([^&]+)")
        .unwrap()
        .captures(extra)
        .map(|captures| captures[1].to_string())
        .unwrap_or_default()
}

fn normalize_api(value: Option<&str>) -> String {
    let value = value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(BILIBILI_API_BASE);
    let value = if value.starts_with("http://") || value.starts_with("https://") {
        value.to_string()
    } else {
        format!("https://{value}")
    };
    value.trim_end_matches('/').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_only_live_and_short_urls() {
        let plugin = Bilibili::new();
        assert!(plugin.matches("https://live.bilibili.com/12345"));
        assert!(plugin.matches("http://live.bilibili.com/12345"));
        assert!(plugin.matches("live.bilibili.com/12345"));
        assert!(plugin.matches("https://b23.tv/abc123"));
        assert!(plugin.matches("b23.tv/abc123"));
        // 普通视频页/主站不应被认领
        assert!(!plugin.matches("https://www.bilibili.com/video/BV1xx411c7mD"));
        assert!(!plugin.matches("https://m.bilibili.com/video/BV1xx411c7mD"));
        assert!(!plugin.matches("https://bilibili.com/12345"));
        assert!(!plugin.matches("https://space.bilibili.com/1"));
    }

    const MASTER_M3U8: &str = concat!(
        "#EXTM3U\n",
        "#EXT-X-STREAM-INF:BANDWIDTH=5000000,CODECS=\"hev1.1.6.L120.90,mp4a.40.2\",RESOLUTION=1920x1080,BILI-QN=20000\n",
        "https://cn-hevc.example.com/live-bvc/0/live_1_2/index.m3u8?cdn=cn-gotcha09&expires=1\n",
        "#EXT-X-STREAM-INF:BANDWIDTH=2000000,CODECS=\"avc1.640028,mp4a.40.2\",RESOLUTION=1280x720,BILI-QN=400\n",
        "https://cn-sd.example.com/live-bvc/0/live_1_2/index.m3u8?cdn=cn-gotcha02&expires=1\n",
        "#EXT-X-STREAM-INF:BANDWIDTH=4000000,CODECS=\"avc1.640032,mp4a.40.2\",RESOLUTION=1920x1080,BILI-QN=10000\n",
        "https://cn-hd.example.com/live-bvc/0/live_1_2/index.m3u8?cdn=cn-gotcha01&expires=1\n",
        "#EXT-X-STREAM-INF:BANDWIDTH=4000000,CODECS=\"avc1.640032,mp4a.40.2\",RESOLUTION=1920x1080,BILI-QN=10000\n",
        "https://ov-hd.example.com/live-bvc/0/live_1_2/index.m3u8?cdn=ov-gotcha05&expires=1\n",
    );

    #[test]
    fn parse_master_m3u8_filters_non_avc_and_sorts_by_qn_desc() {
        let candidates = parse_master_m3u8(MASTER_M3U8).unwrap();

        // hevc 变体被过滤
        assert!(candidates.iter().all(|candidate| candidate.qn != 20000));
        // 按 qn 降序：两个 10000 在前，400 在最后
        assert_eq!(
            candidates
                .iter()
                .map(|candidate| candidate.qn)
                .collect::<Vec<_>>(),
            vec![10000, 10000, 400]
        );
        // cdn 从 URL 的 cdn= 参数提取
        assert_eq!(candidates[0].cdn, "cn-gotcha01");
        assert_eq!(candidates[1].cdn, "ov-gotcha05");
        assert_eq!(candidates[2].cdn, "cn-gotcha02");
        assert!(candidates[0].url.starts_with("https://cn-hd.example.com/"));
    }

    #[test]
    fn parse_master_m3u8_skips_variants_without_qn_or_codecs() {
        let text = concat!(
            "#EXTM3U\n",
            "#EXT-X-STREAM-INF:BANDWIDTH=4000000,CODECS=\"avc1.640032,mp4a.40.2\"\n",
            "https://a.example.com/index.m3u8?cdn=cn-gotcha01\n",
            "#EXT-X-STREAM-INF:BANDWIDTH=4000000,BILI-QN=10000\n",
            "https://b.example.com/index.m3u8?cdn=cn-gotcha02\n",
        );
        assert!(parse_master_m3u8(text).is_none());
    }

    #[test]
    fn parse_master_m3u8_dedups_same_qn_and_cdn() {
        let text = concat!(
            "#EXTM3U\n",
            "#EXT-X-STREAM-INF:CODECS=\"avc1.640032\",BILI-QN=10000\n",
            "https://a.example.com/index.m3u8?cdn=cn-gotcha01\n",
            "#EXT-X-STREAM-INF:CODECS=\"avc1.640032\",BILI-QN=10000\n",
            "https://b.example.com/index.m3u8?cdn=cn-gotcha01\n",
        );
        let candidates = parse_master_m3u8(text).unwrap();
        assert_eq!(candidates.len(), 1);
        assert!(candidates[0].url.starts_with("https://a.example.com/"));
    }

    #[tokio::test]
    async fn parse_play_info_skips_empty_first_format() {
        let live = BilibiliLive {
            client: Client::new(),
            url: "https://live.bilibili.com/1".to_string(),
            name: "fixture".to_string(),
            qn: 400,
            protocol: "stream".to_string(),
            cdn: Vec::new(),
            cdn_fallback: false,
            hls_transcode_timeout: 60,
            anonymous_origin: false,
            api_list: Vec::new(),
            cookie: None,
            cookie_file: None,
            danmaku: false,
            danmaku_raw: false,
            danmaku_detail: false,
            room_id: None,
            wbi_signer: WbiSigner::new(),
            force_source: false,
            replace_cn01: Vec::new(),
        };
        let play_info = serde_json::json!({
            "data": {"playurl_info": {"playurl": {"stream": [{
                "format": [
                    {"format_name": "flv", "codec": []},
                    {"format_name": "flv", "codec": [{
                        "current_qn": 400,
                        "base_url": "/live.flv",
                        "url_info": [{"host": "https://cdn.example", "extra": "?cdn=test"}]
                    }]}
                ]
            }]}}}
        });

        let profile = BiliRoomProfile {
            room_id: 1,
            uid: 2,
            live_start_time: 0,
            special_type: 0,
            title: "fixture".to_string(),
            cover: String::new(),
            avatar: String::new(),
        };
        let candidates = live
            .parse_play_info(
                "https://api.example",
                &profile,
                &play_info,
                &HeaderMap::new(),
                "stream",
            )
            .await
            .unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].url, "https://cdn.example/live.flv?cdn=test");
    }

    #[test]
    fn force_source_and_cn01_url_rewrites_handle_bluray_flv_and_hls_urls() {
        let hls = "https://cn-gotcha01.bilivideo.com/live-bvc/678901/live_12345_67890_bluray/index.m3u8?cdn=cn-gotcha01&expires=1700000000&suffix=bluray&sk=0123456789abcdef0123456789abcdef99999999";
        let replaced = replace_cn01_stream_url(hls, "cn-tj-ct-01-01").unwrap();
        assert_eq!(
            replaced,
            "https://cn-tj-ct-01-01.bilivideo.com/live-bvc/678901/live_12345_67890_bluray/index.m3u8?cdn=cn-gotcha01&expires=1700000000&suffix=bluray&sk=0123456789abcdef0123456789abcdef99999999"
        );

        let forced_hls = rewrite_force_source_url(&replaced).unwrap();
        assert_eq!(
            forced_hls,
            "https://cn-tj-ct-01-01.bilivideo.com/live-bvc/678901/live_12345_67890/index.m3u8?cdn=cn-gotcha01&expires=1700000000&suffix=bluray&sk=0123456789abcdef0123456789abcdef"
        );

        let flv = "https://cn-gotcha01.bilivideo.com/live-bvc/678901/live_12345_67890_bluray.flv?cdn=cn-gotcha01&expires=1700000000";
        assert_eq!(
            rewrite_force_source_url(flv).as_deref(),
            Some(
                "https://cn-gotcha01.bilivideo.com/live-bvc/678901/live_12345_67890.flv?cdn=cn-gotcha01&expires=1700000000"
            )
        );

        let already_origin = "https://cn-gotcha01.bilivideo.com/live-bvc/678901/live_12345_67890/index.m3u8?cdn=cn-gotcha01&suffix=origin&sk=0123456789abcdef0123456789abcdef99999999";
        assert!(rewrite_force_source_url(already_origin).is_none());
        let bare_origin = "https://cn-gotcha01.bilivideo.com/live-bvc/678901/live_12345_67890.flv?cdn=cn-gotcha01";
        assert!(rewrite_force_source_url(bare_origin).is_none());
    }

    #[tokio::test]
    async fn select_stream_url_applies_cn01_replacement_then_force_source_with_fallback() {
        use axum::{Router, http::StatusCode, routing::get};

        let dead_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = dead_listener.local_addr().unwrap();
        let dead_srv = tokio::spawn(async move {
            let app = Router::new().fallback(|| async { StatusCode::NOT_FOUND });
            let _ = axum::serve(dead_listener, app).await;
        });

        let healthy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let healthy_addr = healthy_listener.local_addr().unwrap();
        let healthy_srv = tokio::spawn(async move {
            let app = Router::new()
                .route(
                    "/live-bvc/10/live_100_200_bluray.flv",
                    get(|| async { StatusCode::OK }),
                )
                .route(
                    "/live-bvc/10/live_100_200.flv",
                    get(|| async { StatusCode::OK }),
                );
            let _ = axum::serve(healthy_listener, app).await;
        });

        let candidate = BiliStreamCandidate {
            qn: 10000,
            cdn: "cn-gotcha01".to_string(),
            url: format!(
                "http://{dead_addr}/live-bvc/10/live_100_200_bluray.flv?cdn=cn-gotcha01&suffix=bluray&sk=0123456789abcdef0123456789abcdefdeadbeef"
            ),
        };

        let mut req = LiveRequest {
            client: Client::new(),
            url: "https://live.bilibili.com/100".to_string(),
            name: "bili-test".to_string(),
            options: Default::default(),
            credentials: Default::default(),
        };
        req.options.bilibili.force_source = true;
        req.options.bilibili.replace_cn01 =
            vec![format!("http://{dead_addr}, http://{healthy_addr}")];

        let live = BilibiliLive::new(req, WbiSigner::new());
        let selected = live
            .select_stream_url(std::slice::from_ref(&candidate))
            .await
            .unwrap();
        assert_eq!(
            selected,
            format!(
                "http://{healthy_addr}/live-bvc/10/live_100_200.flv?cdn=cn-gotcha01&suffix=bluray&sk=0123456789abcdef0123456789abcdef"
            )
        );

        // When forced origin returns 404, keeps the healthy cn01-replaced _bluray URL.
        let bluray_only_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bluray_only_addr = bluray_only_listener.local_addr().unwrap();
        let bluray_only_srv = tokio::spawn(async move {
            let app = Router::new().route(
                "/live-bvc/10/live_100_200_bluray.flv",
                get(|| async { StatusCode::OK }),
            );
            let _ = axum::serve(bluray_only_listener, app).await;
        });

        let mut req2 = LiveRequest {
            client: Client::new(),
            url: "https://live.bilibili.com/100".to_string(),
            name: "bili-test-2".to_string(),
            options: Default::default(),
            credentials: Default::default(),
        };
        req2.options.bilibili.force_source = true;
        req2.options.bilibili.replace_cn01 = vec![format!("http://{bluray_only_addr}")];
        let live2 = BilibiliLive::new(req2, WbiSigner::new());
        let fallback_selected = live2.select_stream_url(&[candidate]).await.unwrap();
        assert_eq!(
            fallback_selected,
            format!(
                "http://{bluray_only_addr}/live-bvc/10/live_100_200_bluray.flv?cdn=cn-gotcha01&suffix=bluray&sk=0123456789abcdef0123456789abcdefdeadbeef"
            )
        );

        dead_srv.abort();
        healthy_srv.abort();
        bluray_only_srv.abort();
    }

    /// 头像与房间信息来自同一次 getInfoByRoom 响应，字段缺失时留空而不是报错
    #[test]
    fn room_profile_takes_cover_and_anchor_face_from_one_response() {
        let response = serde_json::json!({
            "code": 0,
            "data": {
                "room_info": {
                    "room_id": 1, "uid": 2, "live_status": 1, "live_start_time": 3,
                    "special_type": 0, "title": "t",
                    "cover": "https://i0.hdslb.com/bfs/live/cover.jpg"
                },
                "anchor_info": {
                    "base_info": { "face": "https://i1.hdslb.com/bfs/face/face.jpg" }
                }
            }
        });
        let profile = parse_room_profile(&response).unwrap().unwrap();
        assert_eq!(profile.cover, "https://i0.hdslb.com/bfs/live/cover.jpg");
        assert_eq!(profile.avatar, "https://i1.hdslb.com/bfs/face/face.jpg");

        let without_anchor = serde_json::json!({
            "code": 0,
            "data": { "room_info": { "room_id": 1, "live_status": 1, "title": "t" } }
        });
        let profile = parse_room_profile(&without_anchor).unwrap().unwrap();
        assert_eq!(profile.avatar, "");

        let offline = serde_json::json!({
            "code": 0,
            "data": { "room_info": { "room_id": 1, "live_status": 0 } }
        });
        assert!(parse_room_profile(&offline).unwrap().is_none());
    }

    #[test]
    fn normalize_api_defaults_bare_hosts_to_https() {
        assert_eq!(normalize_api(None), "https://api.live.bilibili.com");
        assert_eq!(normalize_api(Some("  ")), "https://api.live.bilibili.com");
        assert_eq!(
            normalize_api(Some("custom-api.example.com/")),
            "https://custom-api.example.com"
        );
        assert_eq!(
            normalize_api(Some("https://custom-api.example.com/v1/")),
            "https://custom-api.example.com/v1"
        );
        assert_eq!(
            normalize_api(Some("http://127.0.0.1:8080/")),
            "http://127.0.0.1:8080"
        );
    }

    #[tokio::test]
    async fn stream_and_cdn_redirect_probes_never_attach_account_cookies() {
        use axum::{
            Router,
            http::{HeaderMap as AxumHeaderMap, StatusCode, header},
            response::IntoResponse,
            routing::get,
        };
        use std::sync::{Arc, Mutex};

        let seen_cookies: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));

        let redirect_seen = seen_cookies.clone();
        let target_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let target_app = Router::new().route(
            "/stream.flv",
            get(move |headers: AxumHeaderMap| {
                let redirect_seen = redirect_seen.clone();
                async move {
                    let cookie = headers
                        .get(header::COOKIE)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    redirect_seen.lock().unwrap().push(cookie);
                    StatusCode::OK
                }
            }),
        );
        let target_srv =
            tokio::spawn(async move { axum::serve(target_listener, target_app).await });

        let origin_seen = seen_cookies.clone();
        let redirect_url = format!("http://{target_addr}/stream.flv");
        let redirect_url_for_handler = redirect_url.clone();
        let origin_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin_listener.local_addr().unwrap();
        let origin_app = Router::new().route(
            "/edge.flv",
            get(move |headers: AxumHeaderMap| {
                let origin_seen = origin_seen.clone();
                let loc = redirect_url_for_handler.clone();
                async move {
                    let cookie = headers
                        .get(header::COOKIE)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    origin_seen.lock().unwrap().push(cookie);
                    (StatusCode::FOUND, [(header::LOCATION, loc)]).into_response()
                }
            }),
        );
        let origin_srv =
            tokio::spawn(async move { axum::serve(origin_listener, origin_app).await });

        let no_redirect_client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let live = BilibiliLive {
            client: no_redirect_client,
            url: "https://live.bilibili.com/100".to_string(),
            name: "cookie-leak-check".to_string(),
            qn: 10000,
            protocol: "stream".to_string(),
            cdn: Vec::new(),
            cdn_fallback: true,
            hls_transcode_timeout: 60,
            anonymous_origin: false,
            api_list: Vec::new(),
            cookie: Some("SESSDATA=top-secret-sessdata; bili_jct=csrf-token".to_string()),
            cookie_file: None,
            danmaku: true,
            danmaku_raw: false,
            danmaku_detail: false,
            room_id: Some(100),
            wbi_signer: WbiSigner::new(),
            force_source: false,
            replace_cn01: Vec::new(),
        };

        // Main-site API headers and danmaku_source still retain the configured cookie:
        assert!(
            live.headers(&live.url)
                .unwrap()
                .get(COOKIE)
                .unwrap()
                .to_str()
                .unwrap()
                .contains("top-secret-sessdata")
        );
        assert!(
            live.danmaku_source()
                .unwrap()
                .cookie
                .unwrap()
                .contains("top-secret-sessdata")
        );

        // Stream headers and 302 CDN redirect probes must NEVER carry Cookie:
        let stream_headers = live.stream_headers();
        assert!(!stream_headers.contains_key("cookie"));
        assert!(
            !stream_headers
                .values()
                .any(|v| v.contains("top-secret-sessdata"))
        );

        let healthy = live
            .check_url_healthy(&format!("http://{origin_addr}/edge.flv"))
            .await;
        assert_eq!(healthy.as_deref(), Some(redirect_url.as_str()));
        let recorded = seen_cookies.lock().unwrap().clone();
        assert_eq!(recorded, vec![None, None]);

        origin_srv.abort();
        target_srv.abort();
    }
}
