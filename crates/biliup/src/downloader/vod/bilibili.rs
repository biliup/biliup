use super::types::*;
use crate::downloader::live::wbi::WbiSigner;
use async_trait::async_trait;
use reqwest::header::{
    ACCEPT, ACCEPT_LANGUAGE, COOKIE, HeaderMap, HeaderValue, REFERER, USER_AGENT,
};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use url::Url;

const BILIBILI_API_BASE: &str = "https://api.bilibili.com";
const BILIBILI_REFERER: &str = "https://www.bilibili.com/";
const BILIBILI_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36";
const BILIBILI_ACCEPT: &str = "application/json, text/plain, */*";
const BILIBILI_ACCEPT_LANGUAGE: &str = "zh-CN,zh;q=0.9";

pub struct BilibiliVod {
    wbi_signer: WbiSigner,
    api_base: String,
}

impl Default for BilibiliVod {
    fn default() -> Self {
        Self::new()
    }
}

impl BilibiliVod {
    pub fn new() -> Self {
        Self {
            wbi_signer: WbiSigner::new(),
            api_base: BILIBILI_API_BASE.to_string(),
        }
    }

    #[cfg(test)]
    fn with_api_base(api_base: impl Into<String>) -> Self {
        let base = api_base.into().trim_end_matches('/').to_string();
        Self {
            wbi_signer: WbiSigner::with_nav_url(format!("{base}/x/web-interface/nav")),
            api_base: base,
        }
    }

    fn build_request_headers(cookie: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_static(BILIBILI_USER_AGENT));
        headers.insert(REFERER, HeaderValue::from_static(BILIBILI_REFERER));
        headers.insert(ACCEPT, HeaderValue::from_static(BILIBILI_ACCEPT));
        headers.insert(
            ACCEPT_LANGUAGE,
            HeaderValue::from_static(BILIBILI_ACCEPT_LANGUAGE),
        );
        if let Some(c) = cookie.map(str::trim).filter(|s| !s.is_empty())
            && let Ok(val) = HeaderValue::from_str(c)
        {
            headers.insert(COOKIE, val);
        }
        headers
    }

    fn format_headers() -> HashMap<String, String> {
        HashMap::from([
            ("Referer".to_string(), BILIBILI_REFERER.to_string()),
            ("User-Agent".to_string(), BILIBILI_USER_AGENT.to_string()),
        ])
    }

    fn resolve_cookie(credentials: &VodCredentials) -> Option<String> {
        if let Some(cookie) = credentials.cookie_for("bilibili") {
            return Some(cookie.to_string());
        }
        let path = credentials.bilibili_cookie_file.as_ref()?;
        let text = std::fs::read_to_string(path).ok()?;
        parse_bilibili_cookies_json(&text)
    }

    async fn resolve_b23_short_link(client: &reqwest::Client, url: &str) -> VodResult<String> {
        let (final_url, _) = resolve_short_link(
            client,
            url,
            BILIBILI_USER_AGENT,
            Some("zh-CN,zh;q=0.9"),
            |u| {
                u.host_str().is_some_and(|h| {
                    matches!(
                        h.trim_end_matches('.').to_ascii_lowercase().as_str(),
                        "b23.tv" | "www.b23.tv"
                    )
                })
            },
            |u| {
                matches!(
                    parse_bili_target(u.as_str()),
                    Some(BiliTarget::Video { .. } | BiliTarget::Bangumi { .. })
                )
            },
            false,
        )
        .await
        .map_err(|err| match err {
            VodError::UnsupportedUrl(u) => VodError::UnsupportedUrl(u),
            other => VodError::custom(format!("解析 b23.tv 短链失败: {other}")),
        })?;
        Ok(final_url)
    }

    async fn extract_normal_video(
        &self,
        request: &VodRequest,
        headers: &HeaderMap,
        is_authenticated: bool,
        bvid: Option<String>,
        aid: Option<u64>,
        requested_page: Option<usize>,
    ) -> VodResult<VodInfo> {
        let mut view_params = BTreeMap::new();
        if let Some(ref bv) = bvid {
            view_params.insert("bvid".to_string(), bv.clone());
        } else if let Some(id) = aid {
            view_params.insert("aid".to_string(), id.to_string());
        } else {
            return Err(VodError::UnsupportedUrl(request.url.clone()));
        }

        let view_resp = request
            .client
            .get(format!("{}/x/web-interface/view", self.api_base))
            .query(&view_params)
            .headers(headers.clone())
            .send()
            .await
            .map_err(|err| VodError::custom(format!("获取 B 站视频信息失败: {err}")))?;
        let mut outcome = read_bili_api_response(view_resp, "B 站视频接口").await?;
        let mut effective_headers = headers.clone();

        if should_fallback_to_wbi_view(&outcome) {
            let wbi_headers = with_temp_buvid3_cookie_if_missing(headers);
            let mut wbi_params = view_params.clone();
            if self
                .wbi_signer
                .sign(&request.client, &mut wbi_params, &wbi_headers)
                .await
                .is_ok()
                && let Ok(wbi_resp) = request
                    .client
                    .get(format!("{}/x/web-interface/wbi/view", self.api_base))
                    .query(&wbi_params)
                    .headers(wbi_headers.clone())
                    .send()
                    .await
                && let Ok(wbi_outcome) = read_bili_api_response(wbi_resp, "B 站视频接口").await
            {
                outcome = wbi_outcome;
                effective_headers = wbi_headers;
            }
        }

        let view_json = match outcome {
            BiliApiOutcome::Ok(json) => json,
            BiliApiOutcome::ApiError { code, message, .. } => {
                return Err(match code {
                    -101 | -111 | -403 => VodError::LoginRequired(format!("{message} (code={code})")),
                    _ => VodError::custom(format!("B 站视频接口返回错误: {message} (code={code})")),
                });
            }
            BiliApiOutcome::HttpStatusError { status } => {
                return Err(format_bili_http_error("B 站视频接口", status));
            }
        };

        let data = view_json
            .get("data")
            .ok_or_else(|| VodError::custom("B 站视频接口缺少 data 字段"))?;
        let view: VideoViewData = serde_json::from_value(data.clone())
            .map_err(|err| VodError::custom(format!("解析 B 站视频详情失败: {err}")))?;

        let canonical_bvid = view
            .bvid
            .clone()
            .filter(|s| !s.is_empty())
            .or(bvid)
            .unwrap_or_default();
        let canonical_aid = view.aid.or(aid);
        let id = if !canonical_bvid.is_empty() {
            canonical_bvid.clone()
        } else if let Some(a) = canonical_aid {
            format!("av{a}")
        } else {
            return Err(VodError::custom("B 站视频响应缺少 bvid 和 aid"));
        };

        let pages_raw: Vec<VideoPageRaw> = if view.pages.is_empty() {
            if let Some(cid) = view.cid {
                vec![VideoPageRaw {
                    cid,
                    page: 1,
                    part: view.title.clone(),
                    duration: view.duration,
                }]
            } else {
                return Err(VodError::custom("B 站视频响应缺少 cid"));
            }
        } else {
            view.pages
        };

        let selected_idx = validate_page_index(requested_page, pages_raw.len())?;
        let selected_page = &pages_raw[selected_idx - 1];

        let pages: Vec<VodPage> = pages_raw
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let page_num = if p.page > 0 { p.page } else { i + 1 };
                let page_title = if p.part.trim().is_empty() {
                    format!("P{page_num}")
                } else {
                    p.part.trim().to_string()
                };
                VodPage {
                    index: page_num,
                    title: page_title,
                    duration_secs: p.duration.map(|d| d as f64),
                    url: Some(format!("https://www.bilibili.com/video/{id}?p={page_num}")),
                }
            })
            .collect();

        let play_data = self
            .fetch_normal_playurl(
                &request.client,
                &effective_headers,
                if canonical_bvid.is_empty() {
                    None
                } else {
                    Some(canonical_bvid.as_str())
                },
                canonical_aid,
                selected_page.cid,
            )
            .await?;

        let duration_secs = selected_page
            .duration
            .or(play_data.dash.as_ref().and_then(|d| d.duration))
            .or(view.duration)
            .map(|d| d as f64);

        let formats = build_formats_from_playurl(&play_data, duration_secs, is_authenticated)?;

        let webpage_url = if pages.len() > 1 {
            format!("https://www.bilibili.com/video/{id}?p={selected_idx}")
        } else {
            format!("https://www.bilibili.com/video/{id}")
        };
        validate_vod_url(&webpage_url)?;

        let title = if pages.len() > 1 && !selected_page.part.trim().is_empty() {
            let part = selected_page.part.trim();
            if part == view.title.trim() {
                view.title.clone()
            } else {
                format!("{} - P{} {}", view.title.trim(), selected_idx, part)
            }
        } else {
            view.title.clone()
        };

        Ok(VodInfo {
            platform: "bilibili".to_string(),
            id,
            title,
            uploader: view.owner.and_then(|o| non_empty(o.name)),
            duration_secs,
            cover_url: view.pic.as_deref().and_then(normalize_cover_url),
            webpage_url,
            description: view.desc.and_then(non_empty),
            current_page: Some(selected_idx),
            pages,
            formats,
        })
    }

    async fn fetch_normal_playurl(
        &self,
        client: &reqwest::Client,
        headers: &HeaderMap,
        bvid: Option<&str>,
        aid: Option<u64>,
        cid: u64,
    ) -> VodResult<PlayUrlData> {
        let mut base_params = BTreeMap::new();
        if let Some(bv) = bvid {
            base_params.insert("bvid".to_string(), bv.to_string());
        } else if let Some(a) = aid {
            base_params.insert("avid".to_string(), a.to_string());
        }
        base_params.insert("cid".to_string(), cid.to_string());
        base_params.insert("qn".to_string(), "127".to_string());
        base_params.insert("fnver".to_string(), "0".to_string());
        base_params.insert("fnval".to_string(), "4048".to_string());
        base_params.insert("fourk".to_string(), "1".to_string());

        // Attempt WBI-signed endpoint first; fall back cleanly to unsigned endpoint if nav/sign/WBI fails.
        let mut wbi_params = base_params.clone();
        if self
            .wbi_signer
            .sign(client, &mut wbi_params, headers)
            .await
            .is_ok()
            && let Ok(resp) = client
                .get(format!("{}/x/player/wbi/playurl", self.api_base))
                .query(&wbi_params)
                .headers(headers.clone())
                .send()
                .await
            && let Ok(json) = read_json_bounded::<Value>(resp, MAX_VOD_RESPONSE_BYTES).await
            && let Some(parsed) = parse_playurl_envelope(&json, false)
        {
            return Ok(parsed);
        }

        // Unsigned fallback
        let fallback_resp = client
            .get(format!("{}/x/player/playurl", self.api_base))
            .query(&base_params)
            .headers(headers.clone())
            .send()
            .await
            .map_err(|err| VodError::custom(format!("获取 B 站播放地址失败: {err}")))?;
        let resp_json = match read_bili_api_response(fallback_resp, "B 站播放地址接口").await? {
            BiliApiOutcome::Ok(json) => json,
            BiliApiOutcome::ApiError { code, message, .. } => {
                return Err(match code {
                    -101 | -111 | -403 => {
                        VodError::LoginRequired(format!("{message} (code={code})"))
                    }
                    _ => VodError::custom(format!(
                        "B 站播放地址接口返回错误: {message} (code={code})"
                    )),
                });
            }
            BiliApiOutcome::HttpStatusError { status } => {
                return Err(format_bili_http_error("B 站播放地址接口", status));
            }
        };

        parse_playurl_envelope(&resp_json, false)
            .ok_or_else(|| VodError::custom("B 站播放地址响应缺少有效 data 字段"))
    }

    async fn extract_bangumi(
        &self,
        request: &VodRequest,
        headers: &HeaderMap,
        is_authenticated: bool,
        ep_id: Option<u64>,
        season_id: Option<u64>,
        requested_page: Option<usize>,
    ) -> VodResult<VodInfo> {
        let mut season_url = Url::parse(&format!("{}/pgc/view/web/season", self.api_base))?;
        {
            let mut qp = season_url.query_pairs_mut();
            if let Some(ep) = ep_id {
                qp.append_pair("ep_id", &ep.to_string());
            } else if let Some(ss) = season_id {
                qp.append_pair("season_id", &ss.to_string());
            } else {
                return Err(VodError::UnsupportedUrl(request.url.clone()));
            }
        }

        let season_resp = request
            .client
            .get(season_url)
            .headers(headers.clone())
            .send()
            .await
            .map_err(|err| VodError::custom(format!("获取 B 站番剧信息失败: {err}")))?;
        let season_json = match read_bili_api_response(season_resp, "B 站番剧接口").await? {
            BiliApiOutcome::Ok(json) => json,
            BiliApiOutcome::ApiError { code, message, .. } => {
                return Err(match code {
                    -101 | -111 | -403 => {
                        VodError::LoginRequired(format!("{message} (code={code})"))
                    }
                    _ => VodError::custom(format!("B 站番剧接口返回错误: {message} (code={code})")),
                });
            }
            BiliApiOutcome::HttpStatusError { status } => {
                return Err(format_bili_http_error("B 站番剧接口", status));
            }
        };

        let result = season_json
            .get("result")
            .ok_or_else(|| VodError::custom("B 站番剧接口缺少 result 字段"))?;
        let season: BangumiSeason = serde_json::from_value(result.clone())
            .map_err(|err| VodError::custom(format!("解析 B 站番剧详情失败: {err}")))?;

        let all_episodes = flatten_bangumi_episodes(&season);
        if all_episodes.is_empty() {
            return Err(VodError::custom("B 站番剧剧集列表为空"));
        }

        let selected_idx = if let Some(page) = requested_page {
            validate_page_index(Some(page), all_episodes.len())?
        } else if let Some(target_ep) = ep_id {
            all_episodes
                .iter()
                .position(|ep| ep.id == target_ep)
                .map(|i| i + 1)
                .ok_or_else(|| {
                    VodError::FormatNotFound(format!("未在番剧剧集列表中找到 ep{target_ep}"))
                })?
        } else {
            1
        };

        let selected_ep = &all_episodes[selected_idx - 1];
        let pages: Vec<VodPage> = all_episodes
            .iter()
            .enumerate()
            .map(|(i, ep)| {
                let label = format_bangumi_episode_title(ep, i + 1);
                VodPage {
                    index: i + 1,
                    title: label,
                    duration_secs: ep.duration.map(|ms| ms as f64 / 1000.0),
                    url: Some(format!("https://www.bilibili.com/bangumi/play/ep{}", ep.id)),
                }
            })
            .collect();

        let play_data = self
            .fetch_bangumi_playurl(&request.client, headers, selected_ep)
            .await?;

        let duration_secs = selected_ep
            .duration
            .map(|ms| ms as f64 / 1000.0)
            .or(play_data.dash.as_ref().and_then(|d| d.duration).map(|d| d as f64));

        let mut formats = build_formats_from_playurl(&play_data, duration_secs, is_authenticated)?;
        let is_vip_ep = selected_ep
            .badge
            .as_deref()
            .is_some_and(|b| b.contains("会员") || b.contains("付费"));
        if is_vip_ep && !is_authenticated {
            for fmt in &mut formats {
                fmt.requires_login = true;
            }
        }

        let ep_title = format_bangumi_episode_title(selected_ep, selected_idx);
        let base_title = non_empty(season.title)
            .or(season.season_title.and_then(non_empty))
            .unwrap_or_else(|| format!("ep{}", selected_ep.id));
        let full_title = format!("{base_title} - {ep_title}");

        let webpage_url = format!("https://www.bilibili.com/bangumi/play/ep{}", selected_ep.id);
        validate_vod_url(&webpage_url)?;

        Ok(VodInfo {
            platform: "bilibili".to_string(),
            id: format!("ep{}", selected_ep.id),
            title: full_title,
            uploader: season.up_info.and_then(|u| non_empty(u.uname)),
            duration_secs,
            cover_url: selected_ep
                .cover
                .as_deref()
                .or(season.cover.as_deref())
                .and_then(normalize_cover_url),
            webpage_url,
            description: season.evaluate.and_then(non_empty),
            current_page: Some(selected_idx),
            pages,
            formats,
        })
    }

    async fn fetch_bangumi_playurl(
        &self,
        client: &reqwest::Client,
        headers: &HeaderMap,
        ep: &BangumiEpisode,
    ) -> VodResult<PlayUrlData> {
        let mut params = vec![
            ("ep_id", ep.id.to_string()),
            ("cid", ep.cid.to_string()),
            ("qn", "127".to_string()),
            ("fnver", "0".to_string()),
            ("fnval", "4048".to_string()),
            ("fourk", "1".to_string()),
        ];
        if let Some(aid) = ep.aid {
            params.push(("avid", aid.to_string()));
        }
        if let Some(ref bvid) = ep.bvid
            && !bvid.is_empty()
        {
            params.push(("bvid", bvid.clone()));
        }

        // Try v2 endpoint first
        if let Ok(resp) = client
            .get(format!("{}/pgc/player/web/v2/playurl", self.api_base))
            .query(&params)
            .headers(headers.clone())
            .send()
            .await
            && let Ok(json) = read_json_bounded::<Value>(resp, MAX_VOD_RESPONSE_BYTES).await
            && let Some(parsed) = parse_playurl_envelope(&json, true)
        {
            return Ok(parsed);
        }

        // Fall back to legacy v1 endpoint
        let v1_resp = client
            .get(format!("{}/pgc/player/web/playurl", self.api_base))
            .query(&params)
            .headers(headers.clone())
            .send()
            .await
            .map_err(|err| VodError::custom(format!("获取 B 站番剧播放地址失败: {err}")))?;
        let resp_json = match read_bili_api_response(v1_resp, "B 站番剧播放地址接口").await? {
            BiliApiOutcome::Ok(json) => json,
            BiliApiOutcome::ApiError { code, message, .. } => {
                return Err(match code {
                    -101 | -111 | -403 | -10403 => {
                        VodError::LoginRequired(format!("{message} (code={code})"))
                    }
                    _ => VodError::custom(format!(
                        "B 站番剧播放地址接口返回错误: {message} (code={code})"
                    )),
                });
            }
            BiliApiOutcome::HttpStatusError { status } => {
                return Err(format_bili_http_error("B 站番剧播放地址接口", status));
            }
        };

        parse_playurl_envelope(&resp_json, true)
            .ok_or_else(|| VodError::custom("B 站番剧播放地址响应缺少有效 result 字段"))
    }
}

#[async_trait]
impl VodPlugin for BilibiliVod {
    fn meta(&self) -> VodPlatformMeta {
        VodPlatformMeta {
            id: "bilibili",
            name: "Bilibili",
            display_name: "哔哩哔哩",
            example_urls: &[
                "https://www.bilibili.com/video/BV1xx411c7mD",
                "https://www.bilibili.com/bangumi/play/ep12345",
                "https://b23.tv/xxxxxx",
            ],
            supports_quality_selection: true,
            supports_multi_page: true,
        }
    }

    fn matches(&self, url: &str) -> bool {
        if validate_vod_url(url).is_err() {
            return false;
        }
        parse_bili_target(url).is_some()
    }

    async fn extract(&self, request: VodRequest) -> VodResult<VodInfo> {
        validate_vod_url(&request.url)?;
        let cookie = Self::resolve_cookie(&request.credentials);
        let is_authenticated = cookie
            .as_deref()
            .is_some_and(has_bilibili_session_cookie);
        let headers = Self::build_request_headers(cookie.as_deref());

        let mut target = parse_bili_target(&request.url)
            .ok_or_else(|| VodError::UnsupportedUrl(request.url.clone()))?;

        if let BiliTarget::ShortLink = target {
            // NEVER send SESSDATA / Cookie to `b23.tv`!
            let resolved = Self::resolve_b23_short_link(&request.client, &request.url).await?;
            target = match parse_bili_target(&resolved) {
                Some(BiliTarget::ShortLink) | None => {
                    return Err(VodError::UnsupportedUrl(resolved));
                }
                Some(t) => t,
            };
        }

        match target {
            BiliTarget::Video { bvid, aid, url_page } => {
                let page = request.page.or(url_page);
                self.extract_normal_video(&request, &headers, is_authenticated, bvid, aid, page)
                    .await
            }
            BiliTarget::Bangumi {
                ep_id,
                season_id,
                url_page,
            } => {
                let page = request.page.or(url_page);
                self.extract_bangumi(&request, &headers, is_authenticated, ep_id, season_id, page)
                    .await
            }
            BiliTarget::ShortLink => Err(VodError::UnsupportedUrl(request.url)),
        }
    }
}

enum BiliApiOutcome {
    Ok(Value),
    ApiError {
        status: reqwest::StatusCode,
        code: i64,
        message: String,
    },
    HttpStatusError {
        status: reqwest::StatusCode,
    },
}

async fn read_bili_api_response(
    resp: reqwest::Response,
    endpoint_label: &str,
) -> VodResult<BiliApiOutcome> {
    let status = resp.status();
    let bytes = read_bytes_bounded(resp, MAX_VOD_RESPONSE_BYTES)
        .await
        .map_err(|err| VodError::custom(format!("读取{endpoint_label}响应失败: {err}")))?;
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(json) => {
            if let Some(code) = json.get("code").and_then(Value::as_i64) {
                if code == 0 {
                    Ok(BiliApiOutcome::Ok(json))
                } else {
                    let message = json
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("未知错误")
                        .to_string();
                    Ok(BiliApiOutcome::ApiError {
                        status,
                        code,
                        message,
                    })
                }
            } else if !status.is_success() {
                Ok(BiliApiOutcome::HttpStatusError { status })
            } else {
                Ok(BiliApiOutcome::ApiError {
                    status,
                    code: -1,
                    message: "未知错误".to_string(),
                })
            }
        }
        Err(parse_err) => {
            if !status.is_success() {
                Ok(BiliApiOutcome::HttpStatusError { status })
            } else {
                Err(VodError::custom(format!(
                    "解析{endpoint_label}失败: 解析 JSON 响应失败: {parse_err}"
                )))
            }
        }
    }
}

fn should_fallback_to_wbi_view(outcome: &BiliApiOutcome) -> bool {
    match outcome {
        BiliApiOutcome::Ok(_) => false,
        BiliApiOutcome::HttpStatusError { status } => !status.is_success(),
        BiliApiOutcome::ApiError { status, code, .. } => {
            !status.is_success() || matches!(*code, -352 | -412)
        }
    }
}

fn format_bili_http_error(endpoint_label: &str, status: reqwest::StatusCode) -> VodError {
    let code = status.as_u16();
    let hint = match code {
        412 => "触发风控，请稍后重试或配置 Cookie",
        403 => "访问被拒绝，请检查网络或配置 Cookie",
        429 => "请求过于频繁，请稍后重试",
        _ => status.canonical_reason().unwrap_or("请求失败"),
    };
    VodError::custom(format!("{endpoint_label}返回 HTTP {code} ({hint})"))
}

fn generate_temp_buvid3() -> String {
    let mut b: [u8; 16] = rand::random();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let suffix = rand::random::<u32>() % 100_000;
    format!(
        "{:02X}{:02X}{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}{:05}infoc",
        b[0],
        b[1],
        b[2],
        b[3],
        b[4],
        b[5],
        b[6],
        b[7],
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15],
        suffix
    )
}

fn with_temp_buvid3_cookie_if_missing(headers: &HeaderMap) -> HeaderMap {
    let mut out = headers.clone();
    let has_cookie = out
        .get(COOKIE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| !s.trim().is_empty());
    if !has_cookie
        && let Ok(val) = HeaderValue::from_str(&format!("buvid3={}", generate_temp_buvid3()))
    {
        out.insert(COOKIE, val);
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BiliTarget {
    Video {
        bvid: Option<String>,
        aid: Option<u64>,
        url_page: Option<usize>,
    },
    Bangumi {
        ep_id: Option<u64>,
        season_id: Option<u64>,
        url_page: Option<usize>,
    },
    ShortLink,
}

fn parse_bili_target(raw_url: &str) -> Option<BiliTarget> {
    let parsed = Url::parse(raw_url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    let url_page = parsed
        .query_pairs()
        .find(|(k, _)| k.eq_ignore_ascii_case("p"))
        .and_then(|(_, v)| v.parse::<usize>().ok());

    if host == "b23.tv" || host == "www.b23.tv" {
        let seg = parsed.path_segments()?.next().unwrap_or("");
        if seg.is_empty() {
            return None;
        }
        return Some(BiliTarget::ShortLink);
    }

    if !matches!(
        host.as_str(),
        "bilibili.com" | "www.bilibili.com" | "m.bilibili.com"
    ) {
        return None;
    }

    let segments: Vec<&str> = parsed
        .path_segments()?
        .filter(|s| !s.is_empty())
        .collect();

    if segments.len() >= 2 && segments[0].eq_ignore_ascii_case("video") {
        let id = segments[1];
        if id.get(..2).is_some_and(|p| p.eq_ignore_ascii_case("bv"))
            && let Some(rest) = id.get(2..)
        {
            if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric()) {
                return Some(BiliTarget::Video {
                    bvid: Some(format!("BV{rest}")),
                    aid: None,
                    url_page,
                });
            }
        } else if id.get(..2).is_some_and(|p| p.eq_ignore_ascii_case("av"))
            && let Some(digits) = id.get(2..)
            && let Ok(aid) = digits.parse::<u64>()
            && aid > 0
        {
            return Some(BiliTarget::Video {
                bvid: None,
                aid: Some(aid),
                url_page,
            });
        }
        return None;
    }

    if segments.len() >= 3
        && segments[0].eq_ignore_ascii_case("bangumi")
        && segments[1].eq_ignore_ascii_case("play")
    {
        let id = segments[2];
        if id.get(..2).is_some_and(|p| p.eq_ignore_ascii_case("ep"))
            && let Some(digits) = id.get(2..)
        {
            if let Ok(ep_id) = digits.parse::<u64>()
                && ep_id > 0
            {
                return Some(BiliTarget::Bangumi {
                    ep_id: Some(ep_id),
                    season_id: None,
                    url_page,
                });
            }
        } else if id.get(..2).is_some_and(|p| p.eq_ignore_ascii_case("ss"))
            && let Some(digits) = id.get(2..)
            && let Ok(season_id) = digits.parse::<u64>()
            && season_id > 0
        {
            return Some(BiliTarget::Bangumi {
                ep_id: None,
                season_id: Some(season_id),
                url_page,
            });
        }
        return None;
    }

    None
}

fn parse_bilibili_cookies_json(text: &str) -> Option<String> {
    let value: Value = serde_json::from_str(text).ok()?;
    let cookies = value
        .get("cookie_info")
        .and_then(|info| info.get("cookies"))
        .and_then(Value::as_array)?;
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

fn has_bilibili_session_cookie(cookie: &str) -> bool {
    cookie.split(';').any(|part| {
        let trimmed = part.trim();
        if let Some((k, v)) = trimmed.split_once('=') {
            k.trim() == "SESSDATA" && !v.trim().is_empty()
        } else {
            false
        }
    })
}

fn validate_page_index(requested: Option<usize>, total: usize) -> VodResult<usize> {
    if total == 0 {
        return Err(VodError::custom("视频分 P 列表为空"));
    }
    let page = requested.unwrap_or(1);
    if page == 0 || page > total {
        return Err(VodError::FormatNotFound(format!(
            "分 P {page} 超出范围（共 {total} P）"
        )));
    }
    Ok(page)
}

fn non_empty(s: String) -> Option<String> {
    let trimmed = s.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn normalize_cover_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = if trimmed.starts_with("//") {
        format!("https:{trimmed}")
    } else {
        trimmed.to_string()
    };
    validate_vod_url(&candidate).ok()?;
    Some(candidate)
}

fn format_bangumi_episode_title(ep: &BangumiEpisode, fallback_idx: usize) -> String {
    let short = ep.title.as_deref().map(str::trim).unwrap_or("");
    let long = ep.long_title.as_deref().map(str::trim).unwrap_or("");
    match (short.is_empty(), long.is_empty()) {
        (false, false) => format!("第{short}话 {long}"),
        (false, true) => {
            if short.chars().all(|c| c.is_ascii_digit()) {
                format!("第{short}话")
            } else {
                short.to_string()
            }
        }
        (true, false) => long.to_string(),
        (true, true) => format!("第{fallback_idx}话"),
    }
}

#[derive(Debug, Deserialize)]
struct VideoViewData {
    #[serde(default)]
    bvid: Option<String>,
    #[serde(default)]
    aid: Option<u64>,
    #[serde(default)]
    cid: Option<u64>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    desc: Option<String>,
    #[serde(default)]
    pic: Option<String>,
    #[serde(default)]
    duration: Option<u64>,
    #[serde(default)]
    owner: Option<VideoOwner>,
    #[serde(default)]
    pages: Vec<VideoPageRaw>,
}

#[derive(Debug, Deserialize)]
struct VideoOwner {
    #[serde(default)]
    name: String,
}

#[derive(Debug, Deserialize)]
struct VideoPageRaw {
    cid: u64,
    #[serde(default)]
    page: usize,
    #[serde(default)]
    part: String,
    #[serde(default)]
    duration: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct BangumiSeason {
    #[serde(default)]
    title: String,
    #[serde(default)]
    season_title: Option<String>,
    #[serde(default)]
    cover: Option<String>,
    #[serde(default)]
    evaluate: Option<String>,
    #[serde(default)]
    up_info: Option<BangumiUpInfo>,
    #[serde(default)]
    episodes: Vec<BangumiEpisode>,
    #[serde(default)]
    section: Vec<BangumiSection>,
}

#[derive(Debug, Deserialize)]
struct BangumiSection {
    #[serde(default)]
    episodes: Vec<BangumiEpisode>,
}

#[derive(Debug, Deserialize)]
struct BangumiUpInfo {
    #[serde(default)]
    uname: String,
}

#[derive(Debug, Clone, Deserialize)]
struct BangumiEpisode {
    id: u64,
    cid: u64,
    #[serde(default)]
    aid: Option<u64>,
    #[serde(default)]
    bvid: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    long_title: Option<String>,
    #[serde(default)]
    duration: Option<u64>,
    #[serde(default)]
    cover: Option<String>,
    #[serde(default)]
    badge: Option<String>,
}

fn flatten_bangumi_episodes(season: &BangumiSeason) -> Vec<BangumiEpisode> {
    let mut out = Vec::new();
    let mut seen_ids = HashSet::new();
    for ep in &season.episodes {
        if ep.id > 0 && ep.cid > 0 && seen_ids.insert(ep.id) {
            out.push(ep.clone());
        }
    }
    for sec in &season.section {
        for ep in &sec.episodes {
            if ep.id > 0 && ep.cid > 0 && seen_ids.insert(ep.id) {
                out.push(ep.clone());
            }
        }
    }
    out
}

#[derive(Debug, Deserialize)]
struct PlayUrlData {
    #[serde(default)]
    quality: Option<u32>,
    #[serde(default)]
    accept_quality: Vec<u32>,
    #[serde(default)]
    accept_description: Vec<String>,
    #[serde(default)]
    dash: Option<DashInfo>,
    #[serde(default)]
    durl: Option<Vec<DurlEntry>>,
}

#[derive(Debug, Deserialize)]
struct DashInfo {
    #[serde(default)]
    duration: Option<u64>,
    #[serde(default)]
    video: Vec<DashStream>,
    #[serde(default)]
    audio: Option<Vec<DashStream>>,
    #[serde(default)]
    dolby: Option<DolbyInfo>,
    #[serde(default)]
    flac: Option<FlacInfo>,
}

#[derive(Debug, Deserialize)]
struct DolbyInfo {
    #[serde(default)]
    audio: Option<Vec<DashStream>>,
}

#[derive(Debug, Deserialize)]
struct FlacInfo {
    #[serde(default)]
    audio: Option<DashStream>,
}

#[derive(Debug, Clone, Deserialize)]
struct DashStream {
    #[serde(default)]
    id: u32,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default, rename = "baseUrl")]
    base_url_camel: Option<String>,
    #[serde(default)]
    backup_url: Option<Vec<String>>,
    #[serde(default, rename = "backupUrl")]
    backup_url_camel: Option<Vec<String>>,
    #[serde(default)]
    bandwidth: Option<u64>,
    #[serde(default)]
    mime_type: Option<String>,
    #[serde(default, rename = "mimeType")]
    mime_type_camel: Option<String>,
    #[serde(default)]
    codecs: Option<String>,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
    #[serde(default)]
    frame_rate: Option<String>,
    #[serde(default, rename = "frameRate")]
    frame_rate_camel: Option<String>,
    #[serde(default)]
    codecid: Option<u32>,
}

fn pick_non_empty<'a>(snake: Option<&'a str>, camel: Option<&'a str>) -> Option<&'a str> {
    snake
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| camel.map(str::trim).filter(|s| !s.is_empty()))
}

fn merge_backup_urls(snake: Option<&[String]>, camel: Option<&[String]>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in snake
        .unwrap_or(&[])
        .iter()
        .chain(camel.unwrap_or(&[]).iter())
    {
        let trimmed = raw.trim();
        if !trimmed.is_empty()
            && validate_vod_url(trimmed).is_ok()
            && seen.insert(trimmed.to_string())
        {
            out.push(trimmed.to_string());
        }
    }
    out
}

impl DashStream {
    fn raw_base_url(&self) -> Option<&str> {
        pick_non_empty(self.base_url.as_deref(), self.base_url_camel.as_deref())
    }

    fn raw_mime_type(&self) -> Option<&str> {
        pick_non_empty(self.mime_type.as_deref(), self.mime_type_camel.as_deref())
    }

    fn raw_frame_rate(&self) -> Option<&str> {
        pick_non_empty(self.frame_rate.as_deref(), self.frame_rate_camel.as_deref())
    }

    fn clean_base_url(&self) -> Option<String> {
        let trimmed = self.raw_base_url()?;
        validate_vod_url(trimmed).ok()?;
        Some(trimmed.to_string())
    }

    fn backup_urls(&self) -> Vec<String> {
        merge_backup_urls(self.backup_url.as_deref(), self.backup_url_camel.as_deref())
    }

    fn resolved_codec(&self, is_audio: bool) -> Option<String> {
        if let Some(ref c) = self.codecs
            && !c.trim().is_empty()
        {
            return Some(normalize_codec(c));
        }
        if is_audio {
            if self.id == 30250 {
                return Some("Dolby".to_string());
            }
            if self.id == 30251 {
                return Some("FLAC".to_string());
            }
            if self
                .raw_mime_type()
                .is_some_and(|m| m.to_ascii_lowercase().contains("mp4"))
            {
                return Some("AAC".to_string());
            }
            return None;
        }
        match self.codecid {
            Some(7) => Some("AVC".to_string()),
            Some(12) => Some("HEVC".to_string()),
            Some(13) => Some("AV1".to_string()),
            _ => None,
        }
    }

    fn is_aac_mp4(&self) -> bool {
        let codec_is_aac = self
            .codecs
            .as_deref()
            .is_some_and(|c| c.trim().to_ascii_lowercase().starts_with("mp4a"));
        let mime_is_mp4 = self
            .raw_mime_type()
            .is_some_and(|m| m.to_ascii_lowercase().contains("mp4"));
        codec_is_aac || (self.codecs.is_none() && mime_is_mp4)
    }

    fn bitrate_kbps(&self) -> Option<u32> {
        self.bandwidth
            .map(|bps| u32::try_from(bps / 1000).unwrap_or(u32::MAX))
    }

    fn parsed_fps(&self) -> Option<f32> {
        let raw = self.raw_frame_rate()?;
        if let Some((num, den)) = raw.split_once('/') {
            let n = num.trim().parse::<f32>().ok()?;
            let d = den.trim().parse::<f32>().ok()?;
            if d > 0.0 {
                return sanitize_fps(Some(n / d));
            }
            return None;
        }
        sanitize_fps(raw.parse::<f32>().ok())
    }
}

#[derive(Debug, Deserialize)]
struct DurlEntry {
    #[serde(default)]
    url: String,
    #[serde(default)]
    backup_url: Option<Vec<String>>,
    #[serde(default, rename = "backupUrl")]
    backup_url_camel: Option<Vec<String>>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    length: Option<u64>,
}

impl DurlEntry {
    fn backup_urls(&self) -> Vec<String> {
        merge_backup_urls(self.backup_url.as_deref(), self.backup_url_camel.as_deref())
    }
}

fn parse_playurl_envelope(json: &Value, is_bangumi: bool) -> Option<PlayUrlData> {
    let code = json.get("code").and_then(Value::as_i64).unwrap_or(-1);
    if code != 0 {
        return None;
    }
    let payload = if is_bangumi {
        let result = json.get("result")?;
        // /pgc/player/web/v2/playurl wraps stream info in result.video_info;
        // legacy /pgc/player/web/playurl puts dash/durl directly under result.
        result.get("video_info").unwrap_or(result)
    } else {
        json.get("data")?
    };
    match serde_json::from_value(payload.clone()) {
        Ok(data) => Some(data),
        Err(err) => {
            tracing::warn!("Bilibili playurl payload deserialization failed: {err}");
            None
        }
    }
}

fn build_formats_from_playurl(
    play_data: &PlayUrlData,
    duration_secs: Option<f64>,
    is_authenticated: bool,
) -> VodResult<Vec<VodFormat>> {
    let headers = BilibiliVod::format_headers();
    let max_accept_qn = play_data.accept_quality.iter().copied().max().unwrap_or(0);
    let mut formats = Vec::new();
    let mut used_ids = HashSet::new();

    if let Some(ref dash) = play_data.dash
        && (!dash.video.is_empty()
            || dash.audio.as_ref().is_some_and(|a| !a.is_empty())
            || dash
                .dolby
                .as_ref()
                .and_then(|d| d.audio.as_ref())
                .is_some_and(|a| !a.is_empty())
            || dash.flac.as_ref().and_then(|f| f.audio.as_ref()).is_some())
    {
        let mut standard_audios: Vec<&DashStream> = dash
            .audio
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .filter(|a| a.clean_base_url().is_some())
            .collect();
        let dolby_audios: Vec<&DashStream> = dash
            .dolby
            .as_ref()
            .and_then(|d| d.audio.as_deref())
            .unwrap_or(&[])
            .iter()
            .filter(|a| a.clean_base_url().is_some())
            .collect();
        let flac_audio: Option<&DashStream> = dash
            .flac
            .as_ref()
            .and_then(|f| f.audio.as_ref())
            .filter(|a| a.clean_base_url().is_some());

        // Prefer AAC/MP4A for maximum mobile compatibility on iOS/Android, then highest bandwidth.
        standard_audios.sort_by(|a, b| {
            b.is_aac_mp4()
                .cmp(&a.is_aac_mp4())
                .then_with(|| b.bandwidth.unwrap_or(0).cmp(&a.bandwidth.unwrap_or(0)))
                .then_with(|| b.id.cmp(&a.id))
        });

        let best_audio: Option<&DashStream> = standard_audios
            .first()
            .copied()
            .or_else(|| dolby_audios.first().copied())
            .or(flac_audio);
        let best_audio_url = best_audio.and_then(DashStream::clean_base_url);

        let max_returned_qn = dash
            .video
            .iter()
            .map(|v| v.id)
            .max()
            .or(play_data.quality)
            .unwrap_or(0);
        let unauth_capped = !is_authenticated && max_accept_qn > max_returned_qn;

        for (idx, v) in dash.video.iter().enumerate() {
            let Some(video_url) = v.clean_base_url() else {
                continue;
            };
            let fps = v.parsed_fps();
            let vcodec = v.resolved_codec(false);
            let acodec = best_audio.and_then(|a| a.resolved_codec(true));
            let height = v.height.or_else(|| qn_to_height(v.id));
            let width = v.width;
            let eff_h = effective_height(width, height);
            let codec_slug = vcodec
                .as_deref()
                .unwrap_or("vid")
                .to_ascii_lowercase();
            let base_id = format!("dash-{}-{codec_slug}", v.id);
            let format_id = ensure_unique_id(base_id, idx, &mut used_ids);
            let bitrate_kbps = v.bitrate_kbps();
            let total_bps = v
                .bandwidth
                .unwrap_or(0)
                .saturating_add(best_audio.and_then(|a| a.bandwidth).unwrap_or(0));
            let filesize = duration_secs
                .filter(|d| *d > 0.0 && total_bps > 0)
                .map(|d| (total_bps as f64 * d / 8.0) as u64);

            let label = format_quality_label(eff_h, fps, vcodec.as_deref(), false, bitrate_kbps);
            let quality_rank = bili_video_quality_rank(v.id, eff_h, fps, vcodec.as_deref());
            let requires_login = v.id >= 80 || unauth_capped;

            formats.push(VodFormat {
                format_id,
                label,
                quality_rank,
                width,
                height,
                fps,
                vcodec,
                acodec,
                bitrate_kbps,
                filesize,
                ext: "mp4".to_string(),
                kind: VodStreamKind::Dash {
                    video_url,
                    video_backup_urls: v.backup_urls(),
                    audio_url: best_audio_url.clone(),
                    audio_backup_urls: best_audio.map(|a| a.backup_urls()).unwrap_or_default(),
                },
                headers: headers.clone(),
                requires_login,
                audio_only: false,
            });
        }

        // Expose standalone audio-only formats (standard AAC, Dolby, FLAC).
        let mut audio_entries: Vec<(&DashStream, bool)> = Vec::new();
        for a in &standard_audios {
            audio_entries.push((*a, false));
        }
        for a in &dolby_audios {
            audio_entries.push((*a, true));
        }
        if let Some(a) = flac_audio {
            audio_entries.push((a, true));
        }

        for (idx, (a, is_premium_audio)) in audio_entries.into_iter().enumerate() {
            let Some(audio_base_url) = a.clean_base_url() else {
                continue;
            };
            let acodec = a.resolved_codec(true);
            let codec_slug = acodec
                .as_deref()
                .unwrap_or("aud")
                .to_ascii_lowercase();
            let base_id = format!("audio-{}-{codec_slug}", a.id);
            let format_id = ensure_unique_id(base_id, idx, &mut used_ids);
            let bitrate_kbps = a.bitrate_kbps();
            let filesize = match (duration_secs, a.bandwidth) {
                (Some(d), Some(bps)) if d > 0.0 && bps > 0 => Some((bps as f64 * d / 8.0) as u64),
                _ => None,
            };
            let base_label = format_quality_label(None, None, None, true, bitrate_kbps);
            let label = match acodec.as_deref() {
                Some("FLAC") => format!("{base_label} · FLAC"),
                Some("Dolby") => format!("{base_label} · Dolby"),
                _ => base_label,
            };
            let quality_rank = bili_audio_quality_rank(a.id, bitrate_kbps, acodec.as_deref());

            formats.push(VodFormat {
                format_id,
                label,
                quality_rank,
                width: None,
                height: None,
                fps: None,
                vcodec: None,
                acodec,
                bitrate_kbps,
                filesize,
                ext: "m4a".to_string(),
                kind: VodStreamKind::Dash {
                    video_url: audio_base_url,
                    video_backup_urls: a.backup_urls(),
                    audio_url: None,
                    audio_backup_urls: Vec::new(),
                },
                headers: headers.clone(),
                requires_login: is_premium_audio || unauth_capped,
                audio_only: true,
            });
        }
    }

    // Progressive durl fallback when DASH is absent.
    if formats.is_empty()
        && let Some(ref durls) = play_data.durl
    {
        let valid_durls: Vec<&DurlEntry> = durls
            .iter()
            .filter(|d| validate_vod_url(d.url.trim()).is_ok())
            .collect();
        if valid_durls.len() > 1 {
            return Err(VodError::custom(format!(
                "该旧版 B 站视频仅返回多段分片流（共 {} 段），为避免仅下载首段造成截断已拒绝，请提供登录 Cookie 获取完整 DASH 流",
                valid_durls.len()
            )));
        }

        let qn = play_data.quality.unwrap_or(0);
        let unauth_capped = !is_authenticated && max_accept_qn > qn;
        let height = qn_to_height(qn);
        let qn_desc = play_data
            .accept_quality
            .iter()
            .position(|&q| q == qn)
            .and_then(|idx| play_data.accept_description.get(idx))
            .map(String::as_str);

        if let Some(d) = valid_durls.first().copied() {
            let clean_url = d.url.trim().to_string();
            let ext = detect_progressive_ext(&clean_url);
            let seg_duration = d
                .length
                .map(|ms| ms as f64 / 1000.0)
                .filter(|s| *s > 0.0)
                .or(duration_secs);
            let bitrate_kbps = match (d.size, seg_duration) {
                (Some(bytes), Some(secs)) if bytes > 0 && secs > 0.0 => {
                    Some(((bytes as f64 * 8.0) / secs / 1000.0) as u32)
                }
                _ => None,
            };
            let base_id = format!("durl-{qn}-0");
            let format_id = ensure_unique_id(base_id, 0, &mut used_ids);
            let label = qn_desc
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|| format_quality_label(height, None, None, false, bitrate_kbps));
            let quality_rank = bili_video_quality_rank(qn, height, None, None);

            formats.push(VodFormat {
                format_id,
                label,
                quality_rank,
                width: None,
                height,
                fps: None,
                vcodec: None,
                acodec: None,
                bitrate_kbps,
                filesize: d.size,
                ext,
                kind: VodStreamKind::Progressive {
                    url: clean_url,
                    backup_urls: d.backup_urls(),
                },
                headers: headers.clone(),
                requires_login: qn >= 80 || unauth_capped,
                audio_only: false,
            });
        }
    }

    if formats.is_empty() {
        return Err(VodError::FormatNotFound("未获取到任何可播放的视频流".into()));
    }

    sort_formats(&mut formats);
    Ok(formats)
}

fn ensure_unique_id(base: String, idx: usize, used: &mut HashSet<String>) -> String {
    if used.insert(base.clone()) {
        return base;
    }
    let mut candidate = format!("{base}-{idx}");
    let mut n = idx;
    while !used.insert(candidate.clone()) {
        n += 1;
        candidate = format!("{base}-{n}");
    }
    candidate
}

fn qn_to_height(qn: u32) -> Option<u32> {
    match qn {
        127 => Some(4320),
        126 | 125 | 120 => Some(2160),
        116 | 112 | 80 => Some(1080),
        74 | 64 => Some(720),
        32 => Some(480),
        16 => Some(360),
        _ => None,
    }
}

fn bili_video_quality_rank(
    qn: u32,
    height: Option<u32>,
    fps: Option<f32>,
    vcodec: Option<&str>,
) -> u32 {
    let base = height
        .or_else(|| qn_to_height(qn))
        .unwrap_or(0)
        .saturating_mul(100);
    let qn_bonus = match qn {
        127 => 90,
        126 => 85,
        125 => 80,
        120 => 70,
        116 => 60,
        112 => 50,
        80 => 40,
        74 => 35,
        64 => 30,
        32 => 20,
        16 => 10,
        _ => qn.min(99),
    };
    let fps_bonus = if sanitize_fps(fps).unwrap_or(0.0) >= 50.0 {
        5
    } else {
        0
    };
    let codec_bonus = video_codec_rank_bonus(vcodec);
    base.saturating_add(qn_bonus)
        .saturating_add(fps_bonus)
        .saturating_add(codec_bonus)
}

fn bili_audio_quality_rank(id: u32, bitrate_kbps: Option<u32>, acodec: Option<&str>) -> u32 {
    match acodec {
        Some("FLAC") => return 95,
        Some("Dolby") => return 90,
        _ => {}
    }
    match id {
        30280 => 80,
        30232 => 50,
        30216 => 20,
        _ => bitrate_kbps
            .map(|kb| (kb / 10).clamp(1, 85))
            .unwrap_or(10),
    }
}

fn detect_progressive_ext(raw_url: &str) -> String {
    if let Ok(parsed) = Url::parse(raw_url)
        && let Some(seg) = parsed.path_segments().and_then(|mut s| s.next_back())
        && let Some((_, ext)) = seg.rsplit_once('.')
    {
        let lower = ext.to_ascii_lowercase();
        if matches!(lower.as_str(), "mp4" | "flv" | "m4s" | "webm") {
            return lower;
        }
    }
    "mp4".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_server(
        routes: Vec<(String, String, String)>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 8192];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    continue;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let path_only = path.split('?').next().unwrap_or(path);
                let matched = routes.iter().find(|(p, _, _)| p == path_only);
                let response = match matched {
                    Some((_, status, body)) => format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    ),
                    None => {
                        let body = r#"{"code":-404,"message":"not found"}"#;
                        format!(
                            "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                };
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        (base, handle)
    }

    #[test]
    fn matches_bilibili_vod_urls_and_rejects_live_and_embedded() {
        let plugin = BilibiliVod::new();

        assert!(plugin.matches("https://www.bilibili.com/video/BV1xx411c7mD"));
        assert!(plugin.matches("https://www.bilibili.com/video/BV1xx411c7mD/?p=2&spm=1"));
        assert!(plugin.matches("https://bilibili.com/video/av170001"));
        assert!(plugin.matches("https://m.bilibili.com/video/BV1xx411c7mD"));
        assert!(plugin.matches("https://www.bilibili.com/bangumi/play/ep123456"));
        assert!(plugin.matches("https://www.bilibili.com/bangumi/play/ss12345"));
        assert!(plugin.matches("https://b23.tv/abcdef1"));

        // Must reject live, embedded, empty ids, and invalid schemes
        assert!(!plugin.matches("https://live.bilibili.com/12345"));
        assert!(!plugin.matches("https://www.bilibili.com/live/12345"));
        assert!(!plugin.matches("https://evil.example/?u=bilibili.com/video/BV1xx411c7mD"));
        assert!(!plugin.matches("https://bilibili.com.evil.example/video/BV1xx411c7mD"));
        assert!(!plugin.matches("https://www.bilibili.com/video/"));
        assert!(!plugin.matches("https://b23.tv/"));
        assert!(!plugin.matches("ftp://www.bilibili.com/video/BV1xx411c7mD"));
    }

    #[test]
    fn parses_cookies_json_and_detects_sessdata() {
        let json = r#"{
            "cookie_info": {
                "cookies": [
                    { "name": "SESSDATA", "value": "abc123" },
                    { "name": "bili_jct", "value": "xyz789" }
                ]
            }
        }"#;
        let parsed = parse_bilibili_cookies_json(json).unwrap();
        assert!(parsed.contains("SESSDATA=abc123"));
        assert!(parsed.contains("bili_jct=xyz789"));
        assert!(has_bilibili_session_cookie(&parsed));
        assert!(!has_bilibili_session_cookie("bili_jct=xyz789; DedeUserID=1"));

        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(json.as_bytes()).unwrap();
        let creds = VodCredentials {
            bilibili_cookie_file: Some(tmp.path().to_path_buf()),
            ..Default::default()
        };
        let resolved = BilibiliVod::resolve_cookie(&creds).unwrap();
        assert!(resolved.contains("SESSDATA=abc123"));
    }

    #[test]
    fn parses_dash_pairing_aac_preference_dolby_flac_and_login_flags() {
        let payload = serde_json::json!({
            "code": 0,
            "data": {
                "quality": 64,
                "accept_quality": [116, 80, 64, 32],
                "dash": {
                    "duration": 120,
                    "video": [
                        {
                            "id": 64,
                            "baseUrl": "https://cdn.example/720-avc.m4s",
                            "backupUrl": ["https://bak.example/720-avc.m4s"],
                            "bandwidth": 1_500_000,
                            "codecs": "avc1.64001f",
                            "width": 1280,
                            "height": 720,
                            "frameRate": "30000/1001"
                        },
                        {
                            "id": 80,
                            "baseUrl": "https://cdn.example/1080-hevc.m4s",
                            "bandwidth": 3_000_000,
                            "codecs": "hev1.1.6.L120.90",
                            "width": 1920,
                            "height": 1080,
                            "frameRate": "60"
                        }
                    ],
                    "audio": [
                        {
                            "id": 30216,
                            "baseUrl": "https://cdn.example/a-64.m4s",
                            "bandwidth": 64_000,
                            "codecs": "mp4a.40.2"
                        },
                        {
                            "id": 30280,
                            "baseUrl": "https://cdn.example/a-192.m4s",
                            "backupUrl": ["https://bak.example/a-192.m4s"],
                            "bandwidth": 192_000,
                            "codecs": "mp4a.40.2"
                        },
                        {
                            "id": 30299,
                            "baseUrl": "https://cdn.example/a-opus.m4s",
                            "bandwidth": 320_000,
                            "codecs": "opus"
                        }
                    ],
                    "dolby": {
                        "audio": [
                            {
                                "id": 30250,
                                "baseUrl": "https://cdn.example/a-dolby.m4s",
                                "bandwidth": 448_000,
                                "codecs": "ec-3"
                            }
                        ]
                    },
                    "flac": {
                        "audio": {
                            "id": 30251,
                            "baseUrl": "https://cdn.example/a-flac.m4s",
                            "bandwidth": 1_200_000,
                            "codecs": "fLaC"
                        }
                    }
                }
            }
        });

        let data = parse_playurl_envelope(&payload, false).unwrap();
        let formats = build_formats_from_playurl(&data, Some(120.0), false).unwrap();

        // Video formats come first, sorted best-to-worst
        assert!(!formats[0].audio_only);
        assert_eq!(formats[0].height, Some(1080));
        assert_eq!(formats[0].fps, Some(60.0));
        assert_eq!(formats[0].vcodec.as_deref(), Some("HEVC"));
        assert_eq!(formats[0].acodec.as_deref(), Some("AAC"));
        assert!(formats[0].requires_login);
        assert!(!formats[0].headers.contains_key("Cookie"));
        assert_eq!(
            formats[0].headers.get("Referer").map(String::as_str),
            Some("https://www.bilibili.com/")
        );

        // Paired audio prefers highest-bitrate AAC over higher-bitrate Opus
        match &formats[0].kind {
            VodStreamKind::Dash {
                video_url,
                audio_url,
                audio_backup_urls,
                ..
            } => {
                assert_eq!(video_url, "https://cdn.example/1080-hevc.m4s");
                assert_eq!(audio_url.as_deref(), Some("https://cdn.example/a-192.m4s"));
                assert_eq!(audio_backup_urls, &vec!["https://bak.example/a-192.m4s".to_string()]);
            }
            other => panic!("expected Dash, got {other:?}"),
        }

        // Unauthenticated response capped below accept_quality (116 > 80) marks formats login-required
        assert!(formats[1].requires_login);
        assert!((formats[1].fps.unwrap() - 29.97).abs() < 0.05);

        // Audio-only entries at the end, all with ext == "m4a"
        let audio_only: Vec<&VodFormat> = formats.iter().filter(|f| f.audio_only).collect();
        assert_eq!(audio_only.len(), 5);
        assert!(audio_only.iter().all(|f| f.ext == "m4a"));
        assert!(audio_only.iter().all(|f| f.quality_rank <= 99));
        assert_eq!(audio_only[0].acodec.as_deref(), Some("FLAC"));
        assert!(audio_only[0].requires_login);
    }

    #[test]
    fn parses_durl_progressive_fallback() {
        let payload = serde_json::json!({
            "code": 0,
            "data": {
                "quality": 32,
                "accept_quality": [80, 64, 32],
                "accept_description": ["高清 1080P", "高清 720P", "清晰 480P"],
                "durl": [
                    {
                        "url": "https://cdn.example/video.flv?token=1",
                        "backup_url": ["https://bak.example/video.flv?token=1"],
                        "size": 12_345_678,
                        "length": 60_000
                    }
                ]
            }
        });

        let data = parse_playurl_envelope(&payload, false).unwrap();
        let formats = build_formats_from_playurl(&data, Some(60.0), true).unwrap();
        assert_eq!(formats.len(), 1);
        assert_eq!(formats[0].ext, "flv");
        assert_eq!(formats[0].height, Some(480));
        assert_eq!(formats[0].label, "清晰 480P");
        assert_eq!(formats[0].filesize, Some(12_345_678));
        assert!(!formats[0].requires_login);
        match &formats[0].kind {
            VodStreamKind::Progressive { url, backup_urls } => {
                assert!(url.contains("video.flv"));
                assert_eq!(backup_urls.len(), 1);
            }
            other => panic!("expected Progressive, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn extract_multi_page_video_with_wbi_fallback_via_mock_http() {
        let view_body = serde_json::json!({
            "code": 0,
            "data": {
                "bvid": "BV1xx411c7mD",
                "aid": 170001,
                "title": "测试多P视频",
                "desc": "简介内容",
                "pic": "//i0.hdslb.com/bfs/archive/cover.jpg",
                "duration": 300,
                "owner": { "name": "UP主" },
                "pages": [
                    { "cid": 1001, "page": 1, "part": "第一集", "duration": 120 },
                    { "cid": 1002, "page": 2, "part": "第二集", "duration": 180 }
                ]
            }
        })
        .to_string();

        let playurl_body = serde_json::json!({
            "code": 0,
            "data": {
                "quality": 64,
                "accept_quality": [64, 32],
                "dash": {
                    "duration": 180,
                    "video": [
                        {
                            "id": 64,
                            "baseUrl": "https://upos.bilivideo.com/p2-720.m4s",
                            "bandwidth": 2_000_000,
                            "codecs": "avc1.64001f",
                            "width": 1280,
                            "height": 720,
                            "frameRate": "30"
                        }
                    ],
                    "audio": [
                        {
                            "id": 30280,
                            "baseUrl": "https://upos.bilivideo.com/p2-audio.m4s",
                            "bandwidth": 128_000,
                            "codecs": "mp4a.40.2"
                        }
                    ]
                }
            }
        })
        .to_string();

        // Intentionally fail /x/player/wbi/playurl to verify unsigned fallback to /x/player/playurl
        let (base, handle) = spawn_mock_server(vec![
            ("/x/web-interface/view".to_string(), "200 OK".to_string(), view_body),
            (
                "/x/player/wbi/playurl".to_string(),
                "403 Forbidden".to_string(),
                r#"{"code":-403,"message":"wbi denied"}"#.to_string(),
            ),
            (
                "/x/player/playurl".to_string(),
                "200 OK".to_string(),
                playurl_body,
            ),
        ])
        .await;

        let plugin = BilibiliVod::with_api_base(base);
        let req = VodRequest {
            client: reqwest::Client::new(),
            url: "https://www.bilibili.com/video/BV1xx411c7mD?p=2".to_string(),
            page: None,
            credentials: VodCredentials::default(),
        };

        let info = plugin.extract(req).await.unwrap();
        assert_eq!(info.platform, "bilibili");
        assert_eq!(info.id, "BV1xx411c7mD");
        assert_eq!(info.uploader.as_deref(), Some("UP主"));
        assert_eq!(
            info.cover_url.as_deref(),
            Some("https://i0.hdslb.com/bfs/archive/cover.jpg")
        );
        assert_eq!(info.current_page, Some(2));
        assert_eq!(info.pages.len(), 2);
        assert_eq!(info.duration_secs, Some(180.0));
        assert_eq!(info.webpage_url, "https://www.bilibili.com/video/BV1xx411c7mD?p=2");
        assert!(info.formats.len() >= 2);
        assert_eq!(info.formats[0].height, Some(720));

        handle.abort();
    }

    #[tokio::test]
    async fn extract_bangumi_v2_and_shortlink_redirect_to_live_rejected() {
        let season_body = serde_json::json!({
            "code": 0,
            "result": {
                "title": "测试番剧",
                "cover": "https://i0.hdslb.com/season.jpg",
                "evaluate": "番剧简介",
                "episodes": [
                    {
                        "id": 9001,
                        "cid": 5001,
                        "aid": 111,
                        "bvid": "BV1aa4111111",
                        "title": "1",
                        "long_title": "序章",
                        "duration": 1440000
                    }
                ]
            }
        })
        .to_string();

        let v2_playurl_body = serde_json::json!({
            "code": 0,
            "result": {
                "video_info": {
                    "quality": 80,
                    "accept_quality": [80, 64],
                    "dash": {
                        "duration": 1440,
                        "video": [
                            {
                                "id": 80,
                                "baseUrl": "https://upos.bilivideo.com/ep9001.m4s",
                                "bandwidth": 4_000_000,
                                "codecs": "avc1.640032",
                                "width": 1920,
                                "height": 1080,
                                "frameRate": "24"
                            }
                        ],
                        "audio": [
                            {
                                "id": 30280,
                                "baseUrl": "https://upos.bilivideo.com/ep9001-a.m4s",
                                "bandwidth": 192_000,
                                "codecs": "mp4a.40.2"
                            }
                        ]
                    }
                }
            }
        })
        .to_string();

        let (base, handle) = spawn_mock_server(vec![
            (
                "/pgc/view/web/season".to_string(),
                "200 OK".to_string(),
                season_body,
            ),
            (
                "/pgc/player/web/v2/playurl".to_string(),
                "200 OK".to_string(),
                v2_playurl_body,
            ),
        ])
        .await;

        let plugin = BilibiliVod::with_api_base(base);
        let req = VodRequest {
            client: reqwest::Client::new(),
            url: "https://www.bilibili.com/bangumi/play/ep9001".to_string(),
            page: None,
            credentials: VodCredentials::default(),
        };
        let info = plugin.extract(req).await.unwrap();
        assert_eq!(info.id, "ep9001");
        assert_eq!(info.title, "测试番剧 - 第1话 序章");
        assert_eq!(info.duration_secs, Some(1440.0));
        assert_eq!(info.formats[0].height, Some(1080));

        // Ensure short-link redirect landing on live.bilibili.com is rejected as UnsupportedUrl
        let live_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live_addr = live_listener.local_addr().unwrap();
        let redir_handle = tokio::spawn(async move {
            if let Ok((mut s, _)) = live_listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf).await;
                let resp = "HTTP/1.1 302 Found\r\nLocation: https://live.bilibili.com/99999\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        // Verify helper rejects live redirect target directly without hitting real internet
        assert!(parse_bili_target("https://live.bilibili.com/99999").is_none());
        let resp = client
            .get(format!("http://{live_addr}/short"))
            .send()
            .await
            .unwrap();
        let loc = resp.headers().get("location").unwrap().to_str().unwrap();
        assert!(parse_bili_target(loc).is_none());

        redir_handle.abort();
        handle.abort();
    }

    #[test]
    fn non_ascii_video_and_bangumi_ids_never_panic_and_multi_part_durl_is_guarded() {
        let plugin = BilibiliVod::new();
        for url in [
            "https://www.bilibili.com/video/中",
            "https://www.bilibili.com/video/中123",
            "https://www.bilibili.com/bangumi/play/中",
            "https://www.bilibili.com/bangumi/play/中99",
        ] {
            assert!(!plugin.matches(url), "expected false without panic for {url}");
        }

        let multi_durl = serde_json::json!({
            "code": 0,
            "data": {
                "quality": 32,
                "accept_quality": [32],
                "durl": [
                    { "url": "https://cdn.example/part1.flv", "size": 1000, "length": 360000 },
                    { "url": "https://cdn.example/part2.flv", "size": 1000, "length": 360000 }
                ]
            }
        });
        let parsed = parse_playurl_envelope(&multi_durl, false).unwrap();
        assert!(build_formats_from_playurl(&parsed, Some(720.0), false).is_err());
    }

    #[tokio::test]
    async fn bangumi_section_episodes_and_b23_shortlink_cookie_isolation() {
        let season_body = serde_json::json!({
            "code": 0,
            "result": {
                "title": "测试番剧OVA",
                "episodes": [
                    { "id": 9001, "cid": 5001, "title": "1", "long_title": "本篇", "duration": 1440000 }
                ],
                "section": [
                    {
                        "episodes": [
                            { "id": 9999, "cid": 5999, "title": "OVA", "long_title": "特别篇", "duration": 1800000 }
                        ]
                    }
                ]
            }
        })
        .to_string();
        let ova_playurl_body = serde_json::json!({
            "code": 0,
            "result": {
                "video_info": {
                    "quality": 80,
                    "accept_quality": [80],
                    "dash": {
                        "duration": 1800,
                        "video": [{
                            "id": 80,
                            "baseUrl": "https://upos.bilivideo.com/ova9999.m4s",
                            "bandwidth": 3_000_000,
                            "codecs": "avc1.640032",
                            "width": 1920,
                            "height": 1080,
                            "frameRate": "24"
                        }],
                        "audio": [{
                            "id": 30280,
                            "baseUrl": "https://upos.bilivideo.com/ova9999-a.m4s",
                            "bandwidth": 192_000,
                            "codecs": "mp4a.40.2"
                        }]
                    }
                }
            }
        })
        .to_string();

        let (base, handle) = spawn_mock_server(vec![
            (
                "/pgc/view/web/season".to_string(),
                "200 OK".to_string(),
                season_body,
            ),
            (
                "/pgc/player/web/v2/playurl".to_string(),
                "200 OK".to_string(),
                ova_playurl_body,
            ),
        ])
        .await;

        let plugin = BilibiliVod::with_api_base(base);
        let info = plugin
            .extract(VodRequest {
                client: reqwest::Client::new(),
                url: "https://www.bilibili.com/bangumi/play/ep9999".to_string(),
                page: None,
                credentials: VodCredentials::default(),
            })
            .await
            .unwrap();
        assert_eq!(info.id, "ep9999");
        assert_eq!(info.current_page, Some(2));
        assert_eq!(info.pages.len(), 2);

        // Missing ep<id> must error instead of silently falling back to Episode 1
        let missing_err = plugin
            .extract(VodRequest {
                client: reqwest::Client::new(),
                url: "https://www.bilibili.com/bangumi/play/ep8888".to_string(),
                page: None,
                credentials: VodCredentials::default(),
            })
            .await
            .unwrap_err();
        assert!(matches!(missing_err, VodError::FormatNotFound(_)));

        // Verify b23.tv short-link resolution works with Policy::none(), rejects external host,
        // and never sends Cookie on the redirector request.
        let redir_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redir_addr = redir_listener.local_addr().unwrap();
        let saw_cookie_handle = tokio::spawn(async move {
            let mut saw_cookie = false;
            for target_loc in [
                "https://www.bilibili.com/video/BV1xx411c7mD",
                "https://evil.example/video/BV1xx411c7mD",
            ] {
                if let Ok((mut s, _)) = redir_listener.accept().await {
                    let mut buf = [0u8; 2048];
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                    if req.contains("cookie:") {
                        saw_cookie = true;
                    }
                    let resp = format!(
                        "HTTP/1.1 302 Found\r\nLocation: {target_loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                }
            }
            saw_cookie
        });

        let no_redir_client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let ok_resolved =
            BilibiliVod::resolve_b23_short_link(&no_redir_client, &format!("http://{redir_addr}/s1"))
                .await
                .unwrap();
        assert_eq!(ok_resolved, "https://www.bilibili.com/video/BV1xx411c7mD");

        let evil_err =
            BilibiliVod::resolve_b23_short_link(&no_redir_client, &format!("http://{redir_addr}/s2"))
                .await
                .unwrap_err();
        assert!(matches!(evil_err, VodError::UnsupportedUrl(_)));
        assert!(!saw_cookie_handle.await.unwrap());

        handle.abort();
    }

    #[tokio::test]
    async fn extract_normal_video_falls_back_to_wbi_view_on_http_412_and_reports_http_status() {
        use std::sync::{Arc, Mutex};

        let nav_body = serde_json::json!({
            "code": 0,
            "data": {
                "wbi_img": {
                    "img_url": "https://i0.hdslb.com/bfs/wbi/7cd084941338484aae1ad9425b84077c.png",
                    "sub_url": "https://i0.hdslb.com/bfs/wbi/4932caff0ff746eab6f01bf08b70ac45.png"
                }
            }
        })
        .to_string();

        let view_body = serde_json::json!({
            "code": 0,
            "data": {
                "bvid": "BV1GJ411x7h7",
                "aid": 80433022,
                "cid": 137649199,
                "title": "风控回退测试视频",
                "duration": 212,
                "owner": { "name": "测试UP" },
                "pages": [
                    { "cid": 137649199, "page": 1, "part": "主视频", "duration": 212 }
                ]
            }
        })
        .to_string();

        let playurl_body = serde_json::json!({
            "code": 0,
            "data": {
                "quality": 64,
                "accept_quality": [64, 32],
                "dash": {
                    "duration": 212,
                    "video": [
                        {
                            "id": 64,
                            "baseUrl": "https://upos.bilivideo.com/wbi-720.m4s",
                            "bandwidth": 1_800_000,
                            "codecs": "avc1.64001f",
                            "width": 1280,
                            "height": 720,
                            "frameRate": "30"
                        }
                    ],
                    "audio": [
                        {
                            "id": 30280,
                            "baseUrl": "https://upos.bilivideo.com/wbi-audio.m4s",
                            "bandwidth": 128_000,
                            "codecs": "mp4a.40.2"
                        }
                    ]
                }
            }
        })
        .to_string();

        let recorded_wbi_req = Arc::new(Mutex::new(None::<String>));
        let recorded_clone = recorded_wbi_req.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let server_handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 8192];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    continue;
                }
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let path_only = path.split('?').next().unwrap_or(path);
                let (status, content_type, body) = match path_only {
                    "/x/web-interface/view" => (
                        "412 Precondition Failed",
                        "text/html",
                        "<html><body>412 Precondition Failed</body></html>".to_string(),
                    ),
                    "/x/web-interface/nav" => ("200 OK", "application/json", nav_body.clone()),
                    "/x/web-interface/wbi/view" => {
                        *recorded_clone.lock().unwrap() = Some(req.clone());
                        ("200 OK", "application/json", view_body.clone())
                    }
                    "/x/player/wbi/playurl" => ("200 OK", "application/json", playurl_body.clone()),
                    _ => (
                        "404 Not Found",
                        "application/json",
                        r#"{"code":-404,"message":"not found"}"#.to_string(),
                    ),
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });

        let plugin = BilibiliVod::with_api_base(base);
        let info = plugin
            .extract(VodRequest {
                client: reqwest::Client::new(),
                url: "https://www.bilibili.com/video/BV1GJ411x7h7".to_string(),
                page: None,
                credentials: VodCredentials::default(),
            })
            .await
            .unwrap();
        assert_eq!(info.id, "BV1GJ411x7h7");
        assert_eq!(info.title, "风控回退测试视频");
        assert_eq!(info.formats[0].height, Some(720));

        let wbi_raw = recorded_wbi_req
            .lock()
            .unwrap()
            .clone()
            .expect("expected fallback request to /x/web-interface/wbi/view");
        let first_line = wbi_raw.lines().next().unwrap_or("");
        assert!(first_line.contains("bvid=BV1GJ411x7h7"));
        assert!(first_line.contains("wts="));
        assert!(first_line.contains("w_rid="));
        let lower_headers = wbi_raw.to_ascii_lowercase();
        assert!(lower_headers.contains("chrome/134.0.0.0"));
        assert!(lower_headers.contains("accept: application/json"));
        assert!(lower_headers.contains("accept-language: zh-cn"));
        assert!(lower_headers.contains("cookie: buvid3="));
        assert!(!info.formats[0].headers.contains_key("Cookie"));
        server_handle.abort();

        // Also verify risk-control JSON code (-352) triggers the same WBI fallback.
        let (risk_base, risk_handle) = spawn_mock_server(vec![
            (
                "/x/web-interface/view".to_string(),
                "200 OK".to_string(),
                r#"{"code":-352,"message":"风控校验失败"}"#.to_string(),
            ),
            (
                "/x/web-interface/nav".to_string(),
                "200 OK".to_string(),
                serde_json::json!({
                    "code": 0,
                    "data": {
                        "wbi_img": {
                            "img_url": "https://i0.hdslb.com/bfs/wbi/7cd084941338484aae1ad9425b84077c.png",
                            "sub_url": "https://i0.hdslb.com/bfs/wbi/4932caff0ff746eab6f01bf08b70ac45.png"
                        }
                    }
                })
                .to_string(),
            ),
            (
                "/x/web-interface/wbi/view".to_string(),
                "200 OK".to_string(),
                serde_json::json!({
                    "code": 0,
                    "data": {
                        "bvid": "BV1GJ411x7h7",
                        "aid": 80433022,
                        "cid": 137649199,
                        "title": "风控码回退成功",
                        "duration": 212,
                        "pages": [{ "cid": 137649199, "page": 1, "part": "主视频", "duration": 212 }]
                    }
                })
                .to_string(),
            ),
            (
                "/x/player/wbi/playurl".to_string(),
                "200 OK".to_string(),
                serde_json::json!({
                    "code": 0,
                    "data": {
                        "quality": 64,
                        "accept_quality": [64],
                        "dash": {
                            "duration": 212,
                            "video": [{
                                "id": 64,
                                "baseUrl": "https://upos.bilivideo.com/risk-720.m4s",
                                "bandwidth": 1_800_000,
                                "codecs": "avc1.64001f",
                                "width": 1280,
                                "height": 720
                            }],
                            "audio": [{
                                "id": 30280,
                                "baseUrl": "https://upos.bilivideo.com/risk-audio.m4s",
                                "bandwidth": 128_000,
                                "codecs": "mp4a.40.2"
                            }]
                        }
                    }
                })
                .to_string(),
            ),
        ])
        .await;
        let risk_plugin = BilibiliVod::with_api_base(risk_base);
        let risk_info = risk_plugin
            .extract(VodRequest {
                client: reqwest::Client::new(),
                url: "https://www.bilibili.com/video/BV1GJ411x7h7".to_string(),
                page: None,
                credentials: VodCredentials::default(),
            })
            .await
            .unwrap();
        assert_eq!(risk_info.title, "风控码回退成功");
        risk_handle.abort();

        // When both view and wbi/view fail with non-2xx HTML, return a clear HTTP 412 error message.
        let (fail_base, fail_handle) = spawn_mock_server(vec![
            (
                "/x/web-interface/view".to_string(),
                "412 Precondition Failed".to_string(),
                "<html>412</html>".to_string(),
            ),
            (
                "/x/web-interface/nav".to_string(),
                "412 Precondition Failed".to_string(),
                "<html>412</html>".to_string(),
            ),
        ])
        .await;
        let fail_plugin = BilibiliVod::with_api_base(fail_base);
        let err = fail_plugin
            .extract(VodRequest {
                client: reqwest::Client::new(),
                url: "https://www.bilibili.com/video/BV1GJ411x7h7".to_string(),
                page: None,
                credentials: VodCredentials::default(),
            })
            .await
            .unwrap_err();
        let err_msg = err.to_string();
        assert!(
            err_msg.contains("HTTP 412"),
            "expected explicit HTTP 412 error, got: {err_msg}"
        );
        assert!(
            !err_msg.contains("expected value at line 1"),
            "error must not leak opaque serde parse failure: {err_msg}"
        );
        fail_handle.abort();
    }

    #[tokio::test]
    async fn extract_dash_with_duplicate_snake_and_camel_case_keys() {
        let view_body = serde_json::json!({
            "code": 0,
            "data": {
                "bvid": "BV1GJ411x7h7",
                "aid": 80433022,
                "cid": 137649199,
                "title": "双命名DASH测试",
                "duration": 212,
                "owner": { "name": "UP主" },
                "pages": [
                    { "cid": 137649199, "page": 1, "part": "主视频", "duration": 212 }
                ]
            }
        })
        .to_string();

        let playurl_body = serde_json::json!({
            "code": 0,
            "data": {
                "quality": 64,
                "accept_quality": [112, 80, 64, 32, 16],
                "dash": {
                    "duration": 212,
                    "video": [
                        {
                            "id": 80,
                            "base_url": "https://upos.bilivideo.com/1080-snake.m4s",
                            "baseUrl": "https://upos.bilivideo.com/1080-camel.m4s",
                            "backup_url": [
                                "https://bak1.bilivideo.com/1080.m4s",
                                "https://bak2.bilivideo.com/1080.m4s"
                            ],
                            "backupUrl": [
                                "https://bak2.bilivideo.com/1080.m4s",
                                "https://bak3.bilivideo.com/1080.m4s"
                            ],
                            "mime_type": "video/mp4",
                            "mimeType": "video/webm",
                            "bandwidth": 3_000_000,
                            "codecs": "avc1.640032",
                            "width": 1920,
                            "height": 1080,
                            "frame_rate": "60",
                            "frameRate": "24",
                            "codecid": 7
                        },
                        {
                            "id": 64,
                            "base_url": "",
                            "baseUrl": "https://upos.bilivideo.com/720-camel.m4s",
                            "backup_url": [],
                            "backupUrl": ["https://bak.bilivideo.com/720-camel.m4s"],
                            "mime_type": "   ",
                            "mimeType": "video/mp4",
                            "bandwidth": 1_500_000,
                            "codecs": "avc1.64001f",
                            "width": 1280,
                            "height": 720,
                            "frame_rate": "",
                            "frameRate": "30000/1001",
                            "codecid": 7
                        },
                        {
                            "id": 32,
                            "base_url": "https://upos.bilivideo.com/480-snake.m4s",
                            "backup_url": ["https://bak.bilivideo.com/480-snake.m4s"],
                            "mime_type": "video/mp4",
                            "bandwidth": 800_000,
                            "codecs": "avc1.64001e",
                            "width": 852,
                            "height": 480,
                            "frame_rate": "25",
                            "codecid": 7
                        }
                    ],
                    "audio": [
                        {
                            "id": 30280,
                            "base_url": "https://upos.bilivideo.com/audio-192-snake.m4s",
                            "baseUrl": "https://upos.bilivideo.com/audio-192-camel.m4s",
                            "backup_url": ["https://bak1.bilivideo.com/a192.m4s"],
                            "backupUrl": [
                                "https://bak1.bilivideo.com/a192.m4s",
                                "https://bak2.bilivideo.com/a192.m4s"
                            ],
                            "mime_type": "audio/mp4",
                            "mimeType": "audio/webm",
                            "bandwidth": 192_000
                        },
                        {
                            "id": 30232,
                            "base_url": "",
                            "baseUrl": "https://upos.bilivideo.com/audio-132-camel.m4s",
                            "backup_url": ["https://bak.bilivideo.com/a132-snake.m4s"],
                            "backupUrl": ["https://bak.bilivideo.com/a132-camel.m4s"],
                            "mime_type": "",
                            "mimeType": "audio/mp4",
                            "bandwidth": 132_000
                        }
                    ]
                }
            }
        })
        .to_string();

        let (base, handle) = spawn_mock_server(vec![
            ("/x/web-interface/view".to_string(), "200 OK".to_string(), view_body),
            (
                "/x/player/playurl".to_string(),
                "200 OK".to_string(),
                playurl_body,
            ),
        ])
        .await;

        let plugin = BilibiliVod::with_api_base(base);
        let info = plugin
            .extract(VodRequest {
                client: reqwest::Client::new(),
                url: "https://www.bilibili.com/video/BV1GJ411x7h7".to_string(),
                page: None,
                credentials: VodCredentials::default(),
            })
            .await
            .unwrap();

        let video_formats: Vec<&VodFormat> = info.formats.iter().filter(|f| !f.audio_only).collect();
        let audio_formats: Vec<&VodFormat> = info.formats.iter().filter(|f| f.audio_only).collect();
        assert_eq!(video_formats.len(), 3);
        assert_eq!(audio_formats.len(), 2);

        // 1080P prefers non-empty snake_case and merges/deduplicates backup URLs in order
        assert_eq!(video_formats[0].height, Some(1080));
        assert_eq!(video_formats[0].fps, Some(60.0));
        assert_eq!(video_formats[0].acodec.as_deref(), Some("AAC"));
        match &video_formats[0].kind {
            VodStreamKind::Dash {
                video_url,
                video_backup_urls,
                audio_url,
                audio_backup_urls,
            } => {
                assert_eq!(video_url, "https://upos.bilivideo.com/1080-snake.m4s");
                assert_eq!(
                    video_backup_urls,
                    &vec![
                        "https://bak1.bilivideo.com/1080.m4s".to_string(),
                        "https://bak2.bilivideo.com/1080.m4s".to_string(),
                        "https://bak3.bilivideo.com/1080.m4s".to_string(),
                    ]
                );
                assert_eq!(
                    audio_url.as_deref(),
                    Some("https://upos.bilivideo.com/audio-192-snake.m4s")
                );
                assert_eq!(
                    audio_backup_urls,
                    &vec![
                        "https://bak1.bilivideo.com/a192.m4s".to_string(),
                        "https://bak2.bilivideo.com/a192.m4s".to_string(),
                    ]
                );
            }
            other => panic!("expected Dash, got {other:?}"),
        }

        // 720P falls back to camelCase when snake_case values are empty/whitespace
        assert_eq!(video_formats[1].height, Some(720));
        assert!((video_formats[1].fps.unwrap() - 29.97).abs() < 0.05);
        match &video_formats[1].kind {
            VodStreamKind::Dash {
                video_url,
                video_backup_urls,
                ..
            } => {
                assert_eq!(video_url, "https://upos.bilivideo.com/720-camel.m4s");
                assert_eq!(
                    video_backup_urls,
                    &vec!["https://bak.bilivideo.com/720-camel.m4s".to_string()]
                );
            }
            other => panic!("expected Dash, got {other:?}"),
        }

        // 480P works with snake_case only
        assert_eq!(video_formats[2].height, Some(480));
        assert_eq!(video_formats[2].fps, Some(25.0));

        // Audio-only streams resolve AAC via mime_type/mimeType fallback when codecs is absent
        assert_eq!(audio_formats[0].acodec.as_deref(), Some("AAC"));
        assert_eq!(audio_formats[1].acodec.as_deref(), Some("AAC"));
        match &audio_formats[1].kind {
            VodStreamKind::Dash {
                video_url,
                video_backup_urls,
                ..
            } => {
                assert_eq!(video_url, "https://upos.bilivideo.com/audio-132-camel.m4s");
                assert_eq!(
                    video_backup_urls,
                    &vec![
                        "https://bak.bilivideo.com/a132-snake.m4s".to_string(),
                        "https://bak.bilivideo.com/a132-camel.m4s".to_string(),
                    ]
                );
            }
            other => panic!("expected Dash, got {other:?}"),
        }

        // DurlEntry safely accepts both backup_url and backupUrl with deduplication
        let durl_dual = serde_json::json!({
            "code": 0,
            "data": {
                "quality": 32,
                "accept_quality": [32],
                "durl": [
                    {
                        "url": "https://cdn.example/video.flv",
                        "backup_url": ["https://bak1.example/video.flv"],
                        "backupUrl": [
                            "https://bak1.example/video.flv",
                            "https://bak2.example/video.flv"
                        ],
                        "size": 1000,
                        "length": 1000
                    }
                ]
            }
        });
        let durl_data = parse_playurl_envelope(&durl_dual, false).unwrap();
        let durl_formats = build_formats_from_playurl(&durl_data, Some(1.0), true).unwrap();
        match &durl_formats[0].kind {
            VodStreamKind::Progressive { backup_urls, .. } => {
                assert_eq!(
                    backup_urls,
                    &vec![
                        "https://bak1.example/video.flv".to_string(),
                        "https://bak2.example/video.flv".to_string(),
                    ]
                );
            }
            other => panic!("expected Progressive, got {other:?}"),
        }

        handle.abort();
    }
}
