use super::types::*;
use async_trait::async_trait;
use reqwest::header::{COOKIE, HeaderMap, HeaderValue, REFERER, USER_AGENT};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use url::Url;

const ACFUN_SITE_BASE: &str = "https://www.acfun.cn";
const ACFUN_REFERER: &str = "https://www.acfun.cn/";
const ACFUN_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";

pub struct AcfunVod {
    site_base: String,
}

impl Default for AcfunVod {
    fn default() -> Self {
        Self::new()
    }
}

impl AcfunVod {
    pub fn new() -> Self {
        Self {
            site_base: ACFUN_SITE_BASE.to_string(),
        }
    }

    #[cfg(test)]
    fn with_site_base(site_base: impl Into<String>) -> Self {
        Self {
            site_base: site_base.into().trim_end_matches('/').to_string(),
        }
    }

    fn build_request_headers(cookie: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_static(ACFUN_USER_AGENT));
        headers.insert(REFERER, HeaderValue::from_static(ACFUN_REFERER));
        if let Some(c) = cookie.map(str::trim).filter(|s| !s.is_empty())
            && let Ok(val) = HeaderValue::from_str(c)
        {
            headers.insert(COOKIE, val);
        }
        headers
    }

    fn format_headers() -> HashMap<String, String> {
        HashMap::from([
            ("Referer".to_string(), ACFUN_REFERER.to_string()),
            ("User-Agent".to_string(), ACFUN_USER_AGENT.to_string()),
        ])
    }

    fn target_page_url(&self, target: &AcfunTarget, page: Option<usize>) -> String {
        match target {
            AcfunTarget::Video { ac_id, .. } => match page {
                Some(p) if p > 1 => format!("{}/v/ac{ac_id}_{p}", self.site_base),
                _ => format!("{}/v/ac{ac_id}", self.site_base),
            },
            AcfunTarget::Bangumi {
                aa_id,
                extra_suffix,
                ..
            } => {
                if let Some(suffix) = extra_suffix {
                    format!("{}/bangumi/aa{aa_id}_{suffix}", self.site_base)
                } else {
                    format!("{}/bangumi/aa{aa_id}", self.site_base)
                }
            }
        }
    }

    async fn fetch_html(
        &self,
        client: &reqwest::Client,
        url: &str,
        headers: &HeaderMap,
    ) -> VodResult<String> {
        let resp = client
            .get(url)
            .headers(headers.clone())
            .send()
            .await
            .map_err(|err| VodError::custom(format!("获取 AcFun 页面失败: {err}")))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(match status.as_u16() {
                401 | 403 => VodError::LoginRequired(format!("AcFun 页面返回 HTTP {status}")),
                _ => VodError::custom(format!("AcFun 页面返回 HTTP {status}")),
            });
        }
        read_text_bounded(resp, MAX_VOD_RESPONSE_BYTES)
            .await
            .map_err(|err| VodError::custom(format!("读取 AcFun 页面内容失败: {err}")))
    }
}

#[async_trait]
impl VodPlugin for AcfunVod {
    fn meta(&self) -> VodPlatformMeta {
        VodPlatformMeta {
            id: "acfun",
            name: "AcFun",
            display_name: "AcFun",
            example_urls: &[
                "https://www.acfun.cn/v/ac12345678",
                "https://m.acfun.cn/v/?ac=12345678",
                "https://www.acfun.cn/bangumi/aa12345",
            ],
            supports_quality_selection: true,
            supports_multi_page: true,
        }
    }

    fn matches(&self, url: &str) -> bool {
        if validate_vod_url(url).is_err() {
            return false;
        }
        parse_acfun_target(url).is_some()
    }

    async fn extract(&self, request: VodRequest) -> VodResult<VodInfo> {
        validate_vod_url(&request.url)?;
        let target = parse_acfun_target(&request.url)
            .ok_or_else(|| VodError::UnsupportedUrl(request.url.clone()))?;

        let cookie = request.credentials.cookie_for("acfun");
        let headers = Self::build_request_headers(cookie);

        let requested_page = request.page.or(target.url_page());
        let initial_url = self.target_page_url(&target, requested_page);
        let html = self.fetch_html(&request.client, &initial_url, &headers).await?;

        let mut page_info = extract_acfun_page_info(&html)?;
        let total_pages = page_info.video_list.len().max(1);
        let inferred_page = requested_page.or_else(|| {
            if let AcfunTarget::Bangumi {
                extra_suffix: Some(suffix),
                ..
            } = &target
            {
                let suffix_item = suffix.rsplit('_').next().unwrap_or(suffix.as_str());
                page_info
                    .video_list
                    .iter()
                    .position(|ep| ep.bangumi_item_id() == Some(suffix_item))
                    .map(|i| i + 1)
            } else {
                None
            }
        });
        let selected_idx = validate_page_index(inferred_page, total_pages)?;

        // For multi-P videos & multi-episode Bangumi, fetch the requested part/episode page if
        // the returned currentVideoInfo corresponds to a different part/episode.
        if page_info.video_list.len() > 1 {
            match &target {
                AcfunTarget::Video { ac_id, .. } => {
                    let target_part = &page_info.video_list[selected_idx - 1];
                    let current_id = page_info
                        .current_video_info
                        .as_ref()
                        .and_then(|c| c.id.as_deref());
                    let target_id = target_part.video_id.as_deref().or(target_part.id.as_deref());
                    if let Some(tid) = target_id
                        && current_id != Some(tid)
                    {
                        let part_url = format!("{}/v/ac{ac_id}_{selected_idx}", self.site_base);
                        if let Ok(part_html) =
                            self.fetch_html(&request.client, &part_url, &headers).await
                            && let Ok(part_info) = extract_acfun_page_info(&part_html)
                            && part_info.current_video_info.is_some()
                        {
                            let saved_list = std::mem::take(&mut page_info.video_list);
                            page_info = part_info;
                            if page_info.video_list.is_empty() {
                                page_info.video_list = saved_list;
                            }
                        }
                    }
                }
                AcfunTarget::Bangumi { aa_id, .. } => {
                    let target_ep = &page_info.video_list[selected_idx - 1];
                    let current_vid = page_info
                        .current_video_info
                        .as_ref()
                        .and_then(|c| c.id.as_deref());
                    let target_vid = target_ep.video_id.as_deref();
                    let target_item = target_ep.bangumi_item_id();
                    let already_loaded = (target_item.is_some()
                        && page_info.item_id.as_deref() == target_item)
                        || (target_vid.is_some() && current_vid == target_vid);

                    if !already_loaded && (selected_idx != 1 || page_info.current_video_info.is_none()) {
                        let Some(item_id) = target_item else {
                            return Err(VodError::custom(format!(
                                "AcFun 番剧缺少第 {selected_idx} 集的剧集 itemId"
                            )));
                        };
                        let ep_url =
                            format!("{}/bangumi/aa{aa_id}_36188_{item_id}", self.site_base);
                        let ep_html = self.fetch_html(&request.client, &ep_url, &headers).await?;
                        let mut ep_info = extract_acfun_page_info(&ep_html)?;
                        if ep_info.current_video_info.is_none() {
                            return Err(VodError::custom(format!(
                                "AcFun 番剧第 {selected_idx} 集缺少 currentVideoInfo"
                            )));
                        }
                        if ep_info.video_list.is_empty() {
                            ep_info.video_list = std::mem::take(&mut page_info.video_list);
                        }
                        if ep_info.title.is_none() {
                            ep_info.title = page_info.title.take();
                        }
                        if ep_info.bangumi_title.is_none() {
                            ep_info.bangumi_title = page_info.bangumi_title.take();
                        }
                        page_info = ep_info;
                    }
                }
            }
        }

        let canonical_id = match &target {
            AcfunTarget::Video { ac_id, .. } => format!("ac{ac_id}"),
            AcfunTarget::Bangumi { aa_id, .. } => format!("aa{aa_id}"),
        };

        build_vod_info_from_page_info(&canonical_id, &target, page_info, selected_idx)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AcfunTarget {
    Video {
        ac_id: String,
        url_page: Option<usize>,
    },
    Bangumi {
        aa_id: String,
        extra_suffix: Option<String>,
        url_page: Option<usize>,
    },
}

impl AcfunTarget {
    fn url_page(&self) -> Option<usize> {
        match self {
            AcfunTarget::Video { url_page, .. } | AcfunTarget::Bangumi { url_page, .. } => *url_page,
        }
    }
}

fn parse_acfun_target(raw_url: &str) -> Option<AcfunTarget> {
    let parsed = Url::parse(raw_url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    if !matches!(host.as_str(), "acfun.cn" | "www.acfun.cn" | "m.acfun.cn") {
        return None;
    }

    let query_page = parsed
        .query_pairs()
        .find(|(k, _)| k.eq_ignore_ascii_case("p"))
        .and_then(|(_, v)| v.parse::<usize>().ok());

    let segments: Vec<&str> = parsed
        .path_segments()
        .map(|it| it.filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();

    // Mobile query form: https://m.acfun.cn/v/?ac=12345678
    if host == "m.acfun.cn"
        && segments.len() == 1
        && segments[0].eq_ignore_ascii_case("v")
        && let Some((_, ac_val)) = parsed
            .query_pairs()
            .find(|(k, _)| k.eq_ignore_ascii_case("ac"))
    {
        let digits = strip_prefix_ci(ac_val.trim(), "ac").unwrap_or(ac_val.trim());
        if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
            return Some(AcfunTarget::Video {
                ac_id: digits.to_string(),
                url_page: query_page,
            });
        }
    }

    // Standard video: /v/ac12345678 or /v/ac12345678_2
    if segments.len() >= 2 && segments[0].eq_ignore_ascii_case("v") {
        let id_seg = segments[1];
        if let Some(rest) = strip_prefix_ci(id_seg, "ac") {
            let (digits, page_suffix) = match rest.split_once('_') {
                Some((d, p)) => (d, p.parse::<usize>().ok()),
                None => (rest, None),
            };
            if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
                return Some(AcfunTarget::Video {
                    ac_id: digits.to_string(),
                    url_page: page_suffix.or(query_page),
                });
            }
        }
        return None;
    }

    // Bangumi: /bangumi/aa12345 or /bangumi/aa12345_36188_123456
    if segments.len() >= 2 && segments[0].eq_ignore_ascii_case("bangumi") {
        let id_seg = segments[1];
        if let Some(rest) = strip_prefix_ci(id_seg, "aa") {
            let (digits, suffix) = match rest.split_once('_') {
                Some((d, s))
                    if !s.is_empty()
                        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') =>
                {
                    (d, Some(s.to_string()))
                }
                Some(_) => return None,
                None => (rest, None),
            };
            if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
                return Some(AcfunTarget::Bangumi {
                    aa_id: digits.to_string(),
                    extra_suffix: suffix,
                    url_page: query_page,
                });
            }
        }
        return None;
    }

    None
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let len = prefix.len();
    if s.get(..len)
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    {
        s.get(len..)
    } else {
        None
    }
}

fn validate_page_index(requested: Option<usize>, total: usize) -> VodResult<usize> {
    let page = requested.unwrap_or(1);
    if page == 0 || page > total {
        return Err(VodError::FormatNotFound(format!(
            "分 P {page} 超出范围（共 {total} P）"
        )));
    }
    Ok(page)
}

fn extract_acfun_page_info(html: &str) -> VodResult<AcfunPageInfo> {
    let markers = [
        "window.pageInfo = window.videoInfo",
        "window.pageInfo=window.videoInfo",
        "window.videoInfo",
        "window.bangumiData",
        "window.pageInfo",
    ];
    for marker in markers {
        if let Some(json_str) = extract_assigned_json(html, marker)
            && let Ok(info) = serde_json::from_str::<AcfunPageInfo>(json_str)
                .or_else(|_| serde_json::from_str::<AcfunPageInfo>(&sanitize_js_undefined(json_str)))
            && (info.current_video_info.is_some() || !info.video_list.is_empty())
        {
            return Ok(info);
        }
    }
    Err(VodError::custom("未能从 AcFun 页面提取 videoInfo / ksPlayJson 数据"))
}

/// Finds `marker` followed by `=` and extracts the balanced JSON object `{...}`,
/// respecting string literals and backslash escapes.
fn extract_assigned_json<'a>(html: &'a str, marker: &str) -> Option<&'a str> {
    let mut search_from = 0usize;
    while let Some(rel) = html[search_from..].find(marker) {
        let after_marker = search_from + rel + marker.len();
        let rest = &html[after_marker..];
        let trimmed = rest.trim_start();
        if trimmed.starts_with('=') {
            let ws_skipped = rest.len() - trimmed.len() + 1;
            let val_start = after_marker + ws_skipped;
            let val_rest = &html[val_start..];
            let leading_ws = val_rest.len() - val_rest.trim_start().len();
            let obj_start = val_start + leading_ws;
            if html.as_bytes().get(obj_start) == Some(&b'{')
                && let Some(obj_end) = find_json_object_end(html, obj_start)
            {
                return Some(&html[obj_start..=obj_end]);
            }
        }
        search_from = after_marker;
    }
    None
}

fn find_json_object_end(s: &str, start: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (offset, &b) in bytes[start..].iter().enumerate() {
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
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(start + offset);
                }
            }
            _ => {}
        }
    }
    None
}

fn build_vod_info_from_page_info(
    canonical_id: &str,
    target: &AcfunTarget,
    page_info: AcfunPageInfo,
    selected_idx: usize,
) -> VodResult<VodInfo> {
    let current = page_info
        .current_video_info
        .ok_or_else(|| VodError::custom("AcFun 页面缺少 currentVideoInfo 字段"))?;

    let ks_play_value = current
        .ks_play_json
        .ok_or_else(|| VodError::custom("AcFun 视频缺少 ksPlayJson 播放信息"))?;
    let ks_play: KsPlayJson = match ks_play_value {
        Value::String(s) => serde_json::from_str(&s)
            .map_err(|err| VodError::custom(format!("解析 AcFun ksPlayJson 失败: {err}")))?,
        Value::Object(_) => serde_json::from_value(ks_play_value)
            .map_err(|err| VodError::custom(format!("解析 AcFun ksPlayJson 对象失败: {err}")))?,
        _ => return Err(VodError::custom("AcFun ksPlayJson 格式无效")),
    };

    let mut formats = parse_ks_play_formats(&ks_play)?;
    sort_formats(&mut formats);

    let pages: Vec<VodPage> = if page_info.video_list.is_empty() {
        let single_url = match target {
            AcfunTarget::Video { ac_id, .. } => format!("https://www.acfun.cn/v/ac{ac_id}"),
            AcfunTarget::Bangumi {
                aa_id,
                extra_suffix,
                ..
            } => match extra_suffix {
                Some(s) => format!("https://www.acfun.cn/bangumi/aa{aa_id}_{s}"),
                None => format!("https://www.acfun.cn/bangumi/aa{aa_id}"),
            },
        };
        vec![VodPage {
            index: 1,
            title: current
                .title
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "P1".to_string()),
            duration_secs: current
                .duration_millis
                .or(page_info.duration_millis)
                .map(|ms| ms as f64 / 1000.0),
            url: Some(single_url),
        }]
    } else {
        page_info
            .video_list
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let idx = i + 1;
                let page_url = match target {
                    AcfunTarget::Video { ac_id, .. } => {
                        if idx == 1 {
                            format!("https://www.acfun.cn/v/ac{ac_id}")
                        } else {
                            format!("https://www.acfun.cn/v/ac{ac_id}_{idx}")
                        }
                    }
                    AcfunTarget::Bangumi { aa_id, .. } => match p.bangumi_item_id() {
                        Some(item_id) => {
                            format!("https://www.acfun.cn/bangumi/aa{aa_id}_36188_{item_id}")
                        }
                        None => format!("https://www.acfun.cn/bangumi/aa{aa_id}"),
                    },
                };
                VodPage {
                    index: idx,
                    title: p
                        .display_title()
                        .unwrap_or_else(|| format!("P{idx}")),
                    duration_secs: p.duration_millis.map(|ms| ms as f64 / 1000.0),
                    url: Some(page_url),
                }
            })
            .collect()
    };

    let selected_page = pages.get(selected_idx - 1);
    let base_title = page_info
        .title
        .or(page_info.bangumi_title)
        .or(page_info.caption)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| canonical_id.to_string());

    let title = if pages.len() > 1
        && let Some(p) = selected_page
        && !p.title.trim().is_empty()
        && p.title.trim() != base_title
    {
        format!("{base_title} - P{selected_idx} {}", p.title.trim())
    } else {
        base_title
    };

    let duration_secs = current
        .duration_millis
        .or_else(|| {
            page_info
                .video_list
                .get(selected_idx - 1)
                .and_then(|p| p.duration_millis)
        })
        .or(page_info.duration_millis)
        .map(|ms| ms as f64 / 1000.0);

    let cover_url = page_info
        .cover_url
        .or(page_info.cover_url_h)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.starts_with("//") {
                format!("https:{s}")
            } else {
                s
            }
        })
        .filter(|u| validate_vod_url(u).is_ok());

    let webpage_url = selected_page
        .and_then(|p| p.url.clone())
        .filter(|u| validate_vod_url(u).is_ok())
        .unwrap_or_else(|| format!("https://www.acfun.cn/v/{canonical_id}"));
    validate_vod_url(&webpage_url)?;

    Ok(VodInfo {
        platform: "acfun".to_string(),
        id: canonical_id.to_string(),
        title,
        uploader: page_info
            .user
            .and_then(|u| u.name)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        duration_secs,
        cover_url,
        webpage_url,
        description: page_info
            .description
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        current_page: Some(selected_idx),
        pages,
        formats,
    })
}

fn parse_ks_play_formats(ks_play: &KsPlayJson) -> VodResult<Vec<VodFormat>> {
    let headers = AcfunVod::format_headers();
    let mut formats = Vec::new();
    let mut used_ids = HashSet::new();

    for set in &ks_play.adaptation_set {
        for (idx, rep) in set.representation.iter().enumerate() {
            let url = rep.url.trim();
            if url.is_empty() || validate_vod_url(url).is_err() {
                continue;
            }
            let backup_urls: Vec<String> = rep
                .backup_url
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty() && validate_vod_url(s).is_ok())
                .map(str::to_string)
                .collect();

            let fps = sanitize_fps(rep.parsed_fps().or_else(|| {
                let qt = rep.quality_type.as_deref().unwrap_or("");
                let ql = rep.quality_label.as_deref().unwrap_or("");
                if qt.contains("60") || ql.contains("60") {
                    Some(60.0)
                } else {
                    None
                }
            }));
            let vcodec = rep
                .codecs
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(normalize_codec);
            let bitrate_kbps = rep
                .avg_bitrate
                .or_else(|| rep.bandwidth.map(|b| u32::try_from(b / 1000).unwrap_or(u32::MAX)));
            let height = rep.height.or_else(|| infer_height_from_label(rep.quality_label.as_deref()));
            let eff_h = effective_height(rep.width, height);

            let is_hls = is_hls_m3u8_url(url)
                || url.to_ascii_lowercase().contains("m3u8");
            let ext = if is_hls {
                "mp4".to_string()
            } else {
                detect_media_ext(url)
            };
            let kind = if is_hls {
                VodStreamKind::Hls {
                    manifest_url: url.to_string(),
                    audio_manifest_url: None,
                }
            } else {
                VodStreamKind::Progressive {
                    url: url.to_string(),
                    backup_urls,
                }
            };

            let base_id = rep
                .id
                .as_ref()
                .and_then(value_to_slug)
                .or_else(|| {
                    rep.quality_type
                        .as_deref()
                        .map(|s| s.trim().to_ascii_lowercase())
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_else(|| match eff_h {
                    Some(h) => format!("acfun-{h}p"),
                    None => format!("acfun-fmt-{idx}"),
                });
            let format_id = ensure_unique_id(base_id, idx, &mut used_ids);

            let label = if eff_h.is_some() {
                format_quality_label(eff_h, fps, vcodec.as_deref(), false, bitrate_kbps)
            } else if let Some(ql) = rep
                .quality_label
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                match vcodec.as_deref() {
                    Some(vc) => format!("{ql} · {vc}"),
                    None => ql.to_string(),
                }
            } else {
                format_quality_label(None, fps, vcodec.as_deref(), false, bitrate_kbps)
            };

            let quality_rank = eff_h
                .unwrap_or(0)
                .saturating_mul(100)
                .saturating_add(fps.map(|f| if f >= 50.0 { 50 } else { 0 }).unwrap_or(0))
                .saturating_add(bitrate_kbps.map(|b| (b / 200).min(45)).unwrap_or(0))
                .saturating_add(video_codec_rank_bonus(vcodec.as_deref()));

            formats.push(VodFormat {
                format_id,
                label,
                quality_rank,
                width: rep.width,
                height,
                fps,
                vcodec,
                acodec: Some("AAC".to_string()),
                bitrate_kbps,
                filesize: None,
                ext,
                kind,
                headers: headers.clone(),
                requires_login: false,
                audio_only: false,
            });
        }
    }

    if formats.is_empty() {
        return Err(VodError::FormatNotFound("AcFun 未返回任何可用视频流".into()));
    }

    Ok(formats)
}

fn value_to_slug(v: &Value) -> Option<String> {
    match v {
        Value::Number(n) => Some(format!("acfun-{n}")),
        Value::String(s) if !s.trim().is_empty() => Some(format!("acfun-{}", s.trim())),
        _ => None,
    }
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

fn infer_height_from_label(label: Option<&str>) -> Option<u32> {
    let s = label?.trim().to_ascii_lowercase();
    for (needle, h) in [
        ("2160", 2160),
        ("4k", 2160),
        ("1440", 1440),
        ("2k", 1440),
        ("1080", 1080),
        ("720", 720),
        ("540", 540),
        ("480", 480),
        ("360", 360),
    ] {
        if s.contains(needle) {
            return Some(h);
        }
    }
    None
}

fn detect_media_ext(raw_url: &str) -> String {
    if let Ok(parsed) = Url::parse(raw_url)
        && let Some(seg) = parsed.path_segments().and_then(|mut s| s.next_back())
        && let Some((_, ext)) = seg.rsplit_once('.')
    {
        let lower = ext.to_ascii_lowercase();
        if matches!(lower.as_str(), "mp4" | "flv" | "ts" | "webm") {
            return lower;
        }
    }
    "mp4".to_string()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AcfunPageInfo {
    #[serde(default, deserialize_with = "deserialize_opt_string_or_number")]
    item_id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    bangumi_title: Option<String>,
    #[serde(default)]
    caption: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    cover_url: Option<String>,
    #[serde(default)]
    cover_url_h: Option<String>,
    #[serde(default)]
    duration_millis: Option<u64>,
    #[serde(default)]
    user: Option<AcfunUser>,
    #[serde(default, alias = "items", alias = "episodeList")]
    video_list: Vec<AcfunVideoPart>,
    #[serde(default)]
    current_video_info: Option<AcfunCurrentVideoInfo>,
}

#[derive(Debug, Deserialize)]
struct AcfunUser {
    #[serde(default)]
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AcfunVideoPart {
    #[serde(default, deserialize_with = "deserialize_opt_string_or_number")]
    id: Option<String>,
    #[serde(
        default,
        alias = "episodeId",
        deserialize_with = "deserialize_opt_string_or_number"
    )]
    item_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_string_or_number")]
    video_id: Option<String>,
    #[serde(default, alias = "partTitle")]
    title: Option<String>,
    #[serde(default)]
    episode_name: Option<String>,
    #[serde(default)]
    duration_millis: Option<u64>,
}

impl AcfunVideoPart {
    fn bangumi_item_id(&self) -> Option<&str> {
        self.item_id
            .as_deref()
            .or(self.id.as_deref())
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
    }

    fn display_title(&self) -> Option<String> {
        let ep = self.episode_name.as_deref().map(str::trim).unwrap_or("");
        let t = self.title.as_deref().map(str::trim).unwrap_or("");
        match (ep.is_empty(), t.is_empty()) {
            (false, false) if ep != t => Some(format!("{ep} {t}")),
            (false, _) => Some(ep.to_string()),
            (true, false) => Some(t.to_string()),
            (true, true) => None,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AcfunCurrentVideoInfo {
    #[serde(default, deserialize_with = "deserialize_opt_string_or_number")]
    id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    duration_millis: Option<u64>,
    #[serde(default)]
    ks_play_json: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct KsPlayJson {
    #[serde(default)]
    adaptation_set: Vec<KsAdaptationSet>,
}

#[derive(Debug, Deserialize)]
struct KsAdaptationSet {
    #[serde(default)]
    representation: Vec<KsRepresentation>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct KsRepresentation {
    #[serde(default)]
    id: Option<Value>,
    #[serde(default)]
    url: String,
    #[serde(default)]
    backup_url: Option<Vec<String>>,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
    #[serde(default)]
    frame_rate: Option<Value>,
    #[serde(default)]
    avg_bitrate: Option<u32>,
    #[serde(default)]
    bandwidth: Option<u64>,
    #[serde(default)]
    quality_label: Option<String>,
    #[serde(default)]
    quality_type: Option<String>,
    #[serde(default)]
    codecs: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    m3u8_slice: Option<String>,
}

    impl KsRepresentation {
        fn parsed_fps(&self) -> Option<f32> {
            match self.frame_rate.as_ref()? {
                Value::Number(n) => sanitize_fps(n.as_f64().map(|v| v as f32)),
                Value::String(s) => sanitize_fps(s.trim().parse::<f32>().ok()),
                _ => None,
            }
        }
    }

fn deserialize_opt_string_or_number<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<Value>::deserialize(deserializer)?;
    Ok(match opt {
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_html_server(
        routes: Vec<(String, String)>,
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
                let matched = routes.iter().find(|(p, _)| p == path_only);
                let response = match matched {
                    Some((_, body)) => format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    ),
                    None => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string(),
                };
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        (base, handle)
    }

    #[test]
    fn matches_acfun_vod_urls_and_rejects_live_and_embedded() {
        let plugin = AcfunVod::new();

        assert!(plugin.matches("https://www.acfun.cn/v/ac12345678"));
        assert!(plugin.matches("https://acfun.cn/v/ac12345678_2"));
        assert!(plugin.matches("https://m.acfun.cn/v/?ac=12345678"));
        assert!(plugin.matches("https://www.acfun.cn/bangumi/aa6001234"));
        assert!(plugin.matches("https://www.acfun.cn/bangumi/aa6001234_36188_123"));

        assert!(!plugin.matches("https://live.acfun.cn/live/12345"));
        assert!(!plugin.matches("https://www.acfun.cn/live/12345"));
        assert!(!plugin.matches("https://evil.example/?u=acfun.cn/v/ac12345678"));
        assert!(!plugin.matches("https://www.acfun.cn/v/"));
        assert!(!plugin.matches("ftp://www.acfun.cn/v/ac12345678"));
    }

    #[test]
    fn parses_ks_play_json_hls_and_progressive_multi_quality() {
        let ks = serde_json::json!({
            "adaptationSet": [
                {
                    "representation": [
                        {
                            "id": 1,
                            "url": "https://tx-safety-video.acfun.cn/720p.m3u8?pkey=abc",
                            "backupUrl": ["https://ali-safety-video.acfun.cn/720p.m3u8?pkey=abc"],
                            "width": 1280,
                            "height": 720,
                            "frameRate": 30,
                            "avgBitrate": 1200,
                            "qualityLabel": "720P",
                            "qualityType": "720p",
                            "codecs": "avc1.64001f"
                        },
                        {
                            "id": 2,
                            "url": "https://tx-safety-video.acfun.cn/1080p60.m3u8?pkey=xyz",
                            "backupUrl": ["https://ali-safety-video.acfun.cn/1080p60.m3u8?pkey=xyz"],
                            "width": 1920,
                            "height": 1080,
                            "frameRate": "60",
                            "avgBitrate": 4500,
                            "qualityLabel": "1080P60",
                            "qualityType": "1080p60",
                            "codecs": "hev1.1.6.L120.90",
                            "m3u8Slice": "#EXTM3U..."
                        },
                        {
                            "id": 3,
                            "url": "https://tx-safety-video.acfun.cn/360p.mp4?pkey=mp4",
                            "width": 640,
                            "height": 360,
                            "avgBitrate": 500,
                            "qualityLabel": "360P",
                            "codecs": "avc1.4d401e"
                        }
                    ]
                }
            ]
        });

        let page_info_json = serde_json::json!({
            "title": "AcFun 测试视频; 含分号与 {花括号}",
            "description": "描述信息",
            "coverUrl": "//cdn.acfun.cn/cover.jpg",
            "durationMillis": 95000,
            "user": { "name": "AcUP" },
            "videoList": [
                { "id": 101, "title": "第一P", "durationMillis": 95000 }
            ],
            "currentVideoInfo": {
                "id": 101,
                "durationMillis": 95000,
                "ksPlayJson": ks.to_string()
            }
        });

        let html = format!(
            "<html><head><script>window.pageInfo = window.videoInfo = {};</script></head></html>",
            page_info_json
        );
        let parsed = extract_acfun_page_info(&html).unwrap();
        let target = parse_acfun_target("https://www.acfun.cn/v/ac42").unwrap();
        let info = build_vod_info_from_page_info("ac42", &target, parsed, 1).unwrap();

        assert_eq!(info.platform, "acfun");
        assert_eq!(info.id, "ac42");
        assert_eq!(info.title, "AcFun 测试视频; 含分号与 {花括号}");
        assert_eq!(info.uploader.as_deref(), Some("AcUP"));
        assert_eq!(info.cover_url.as_deref(), Some("https://cdn.acfun.cn/cover.jpg"));
        assert_eq!(info.duration_secs, Some(95.0));
        assert_eq!(info.formats.len(), 3);

        // Best quality first: 1080p60 HLS
        assert_eq!(info.formats[0].height, Some(1080));
        assert_eq!(info.formats[0].fps, Some(60.0));
        assert_eq!(info.formats[0].vcodec.as_deref(), Some("HEVC"));
        assert_eq!(
            info.formats[0].headers.get("Referer").map(String::as_str),
            Some("https://www.acfun.cn/")
        );
        assert!(matches!(info.formats[0].kind, VodStreamKind::Hls { .. }));

        // 720p HLS
        assert_eq!(info.formats[1].height, Some(720));
        assert!(matches!(info.formats[1].kind, VodStreamKind::Hls { .. }));

        // 360p progressive MP4
        assert_eq!(info.formats[2].height, Some(360));
        assert!(matches!(
            info.formats[2].kind,
            VodStreamKind::Progressive { .. }
        ));
    }

    #[tokio::test]
    async fn extract_multi_page_acfun_video_via_mock_http() {
        let p1_ks = serde_json::json!({
            "adaptationSet": [{
                "representation": [{
                    "id": 1,
                    "url": "https://cdn.acfun.cn/p1.m3u8",
                    "width": 1280,
                    "height": 720,
                    "avgBitrate": 1000,
                    "qualityLabel": "720P",
                    "codecs": "avc1.64001f"
                }]
            }]
        })
        .to_string();
        let p2_ks = serde_json::json!({
            "adaptationSet": [{
                "representation": [{
                    "id": 2,
                    "url": "https://cdn.acfun.cn/p2.m3u8",
                    "width": 1920,
                    "height": 1080,
                    "avgBitrate": 2800,
                    "qualityLabel": "1080P",
                    "codecs": "avc1.640032"
                }]
            }]
        })
        .to_string();

        let p1_html = format!(
            "<script>window.videoInfo = {};</script>",
            serde_json::json!({
                "title": "多P测试",
                "user": { "name": "UP" },
                "videoList": [
                    { "id": 10, "title": "上篇", "durationMillis": 60000 },
                    { "id": 20, "title": "下篇", "durationMillis": 120000 }
                ],
                "currentVideoInfo": {
                    "id": 10,
                    "durationMillis": 60000,
                    "ksPlayJson": p1_ks
                }
            })
        );
        let p2_html = format!(
            "<script>window.videoInfo = {};</script>",
            serde_json::json!({
                "title": "多P测试",
                "user": { "name": "UP" },
                "videoList": [
                    { "id": 10, "title": "上篇", "durationMillis": 60000 },
                    { "id": 20, "title": "下篇", "durationMillis": 120000 }
                ],
                "currentVideoInfo": {
                    "id": 20,
                    "durationMillis": 120000,
                    "ksPlayJson": p2_ks
                }
            })
        );

        let (base, handle) = spawn_html_server(vec![
            ("/v/ac999".to_string(), p1_html),
            ("/v/ac999_2".to_string(), p2_html),
        ])
        .await;

        let plugin = AcfunVod::with_site_base(base);
        let req = VodRequest {
            client: reqwest::Client::new(),
            url: "https://www.acfun.cn/v/ac999".to_string(),
            page: Some(2),
            credentials: VodCredentials::default(),
        };

        let info = plugin.extract(req).await.unwrap();
        assert_eq!(info.current_page, Some(2));
        assert_eq!(info.pages.len(), 2);
        assert_eq!(info.duration_secs, Some(120.0));
        assert_eq!(info.title, "多P测试 - P2 下篇");
        assert_eq!(info.formats[0].height, Some(1080));
        match &info.formats[0].kind {
            VodStreamKind::Hls { manifest_url, .. } => {
                assert_eq!(manifest_url, "https://cdn.acfun.cn/p2.m3u8");
            }
            other => panic!("expected HLS, got {other:?}"),
        }

        handle.abort();
    }

    #[test]
    fn non_ascii_query_and_path_never_panic_in_matches_or_target_parser() {
        let plugin = AcfunVod::new();
        for url in [
            "https://m.acfun.cn/v/?ac=中",
            "https://m.acfun.cn/v/?ac=%E4%B8%AD",
            "https://www.acfun.cn/v/中",
            "https://www.acfun.cn/bangumi/中",
            "https://m.acfun.cn/v/?ac=😊",
        ] {
            assert!(!plugin.matches(url), "expected false without panic for {url}");
            assert!(parse_acfun_target(url).is_none());
        }
    }

    #[tokio::test]
    async fn extract_multi_episode_bangumi_fetches_selected_episode_and_sanitizes_undefined() {
        let ep1_ks = serde_json::json!({
            "adaptationSet": [{
                "representation": [{
                    "id": 1,
                    "url": "https://cdn.acfun.cn/ep1.m3u8",
                    "width": 1920,
                    "height": 1080,
                    "avgBitrate": 2500,
                    "codecs": "avc1.640028"
                }]
            }]
        })
        .to_string();
        let ep2_ks = serde_json::json!({
            "adaptationSet": [{
                "representation": [{
                    "id": 2,
                    "url": "https://cdn.acfun.cn/ep2.m3u8",
                    "width": 1920,
                    "height": 1080,
                    "avgBitrate": 3200,
                    "codecs": "avc1.640028"
                }]
            }]
        })
        .to_string();

        let ep1_html = format!(
            r#"<script>window.bangumiData = {{"bangumiTitle":"测试番剧","extra":undefined,"itemId":1001,"items":[{{"itemId":1001,"videoId":501,"episodeName":"第1话","title":"相遇","durationMillis":1400000}},{{"itemId":1002,"videoId":502,"episodeName":"第2话","title":"启程","durationMillis":1420000}}],"currentVideoInfo":{{"id":501,"durationMillis":1400000,"ksPlayJson":{}}}}};</script>"#,
            serde_json::to_string(&ep1_ks).unwrap()
        );
        let ep2_html = format!(
            r#"<script>window.bangumiData = {{"bangumiTitle":"测试番剧","extra":undefined,"itemId":1002,"currentVideoInfo":{{"id":502,"durationMillis":1420000,"ksPlayJson":{}}}}};</script>"#,
            serde_json::to_string(&ep2_ks).unwrap()
        );

        let (base, handle) = spawn_html_server(vec![
            ("/bangumi/aa6001".to_string(), ep1_html),
            ("/bangumi/aa6001_36188_1002".to_string(), ep2_html),
        ])
        .await;

        let plugin = AcfunVod::with_site_base(base);
        let info = plugin
            .extract(VodRequest {
                client: reqwest::Client::new(),
                url: "https://www.acfun.cn/bangumi/aa6001".to_string(),
                page: Some(2),
                credentials: VodCredentials::default(),
            })
            .await
            .unwrap();

        assert_eq!(info.id, "aa6001");
        assert_eq!(info.current_page, Some(2));
        assert_eq!(info.pages.len(), 2);
        assert_eq!(
            info.pages[0].url.as_deref(),
            Some("https://www.acfun.cn/bangumi/aa6001_36188_1001")
        );
        assert_eq!(
            info.pages[1].url.as_deref(),
            Some("https://www.acfun.cn/bangumi/aa6001_36188_1002")
        );
        assert_eq!(
            info.webpage_url,
            "https://www.acfun.cn/bangumi/aa6001_36188_1002"
        );
        match &info.formats[0].kind {
            VodStreamKind::Hls { manifest_url, .. } => {
                assert_eq!(manifest_url, "https://cdn.acfun.cn/ep2.m3u8");
            }
            other => panic!("expected HLS, got {other:?}"),
        }

        handle.abort();
    }
}
