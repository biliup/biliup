//! 弹幕解析、过滤、历史弹幕拉取、高能密度分析与发送（二.6 Danmaku）。

use super::library::{
    DEFAULT_API_HOST, DEFAULT_TIMEOUT, MAX_API_RESPONSE_BYTES, WriteGate, WriteOutcome, call_bili,
    fetch_view, http_status_error, now_unix_secs, read_response_bytes_bounded, require_csrf,
};
use crate::error::{Kind, Result};
use crate::uploader::bilibili::{BiliBili, Vid};
use chrono::NaiveDate;
use flate2::read::{DeflateDecoder, ZlibDecoder};
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Read;

pub const DEFAULT_COMMENT_HOST: &str = "https://comment.bilibili.com";
const MAX_DENSITY_BUCKETS: usize = 60_480;

/// 弹幕模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DanmakuSendMode {
    Scroll,
    Top,
    Bottom,
}

impl DanmakuSendMode {
    pub fn mode_code(self) -> u8 {
        match self {
            Self::Scroll => 1,
            Self::Top => 5,
            Self::Bottom => 4,
        }
    }
}

pub fn mode_label(mode: u8) -> &'static str {
    match mode {
        1..=3 => "scroll",
        4 => "bottom",
        5 => "top",
        6 => "reverse",
        7 => "special",
        8 => "code",
        _ => "other",
    }
}

/// 解析后的单条弹幕。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VodDanmaku {
    pub time_secs: f64,
    pub mode: u8,
    pub mode_name: String,
    pub font_size: u32,
    pub color: u32,
    pub color_hex: String,
    pub timestamp: u64,
    pub pool: u8,
    pub sender_hash: String,
    pub dmid: String,
    pub text: String,
}

/// 单个时间桶的弹幕密度统计。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DensityBucket {
    pub index: usize,
    pub start_secs: u64,
    pub end_secs: u64,
    pub count: usize,
    pub z_score: f64,
    pub is_peak: bool,
    pub top_samples: Vec<SampleText>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SampleText {
    pub text: String,
    pub count: usize,
}

/// 高能弹幕密度报告。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DensityReport {
    pub bucket_secs: u64,
    pub total_danmaku: usize,
    pub duration_secs: u64,
    pub bucket_count: usize,
    pub mean: f64,
    pub std_dev: f64,
    pub peak_threshold: f64,
    pub peaks: Vec<DensityBucket>,
    pub buckets: Vec<DensityBucket>,
}

fn extract_p_attr(start: &BytesStart<'_>) -> Option<String> {
    for attr in start.attributes().flatten() {
        if attr.key.as_ref() == b"p" {
            return attr.unescape_value().ok().map(|v| v.into_owned());
        }
    }
    None
}

fn parse_p_fields(p: &str, text: String) -> Option<VodDanmaku> {
    let parts: Vec<&str> = p.split(',').collect();
    if parts.len() < 4 {
        return None;
    }
    let time_secs = parts[0].trim().parse::<f64>().ok()?;
    if !time_secs.is_finite() || time_secs < 0.0 || time_secs > 1_000_000_000.0 {
        return None;
    }
    let mode = parts[1].trim().parse::<u8>().unwrap_or(1);
    let font_size = parts[2].trim().parse::<u32>().unwrap_or(25);
    let color = parts[3].trim().parse::<u32>().unwrap_or(0xFF_FF_FF) & 0xFF_FF_FF;
    let timestamp = parts
        .get(4)
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let pool = parts
        .get(5)
        .and_then(|s| s.trim().parse::<u8>().ok())
        .unwrap_or(0);
    let sender_hash = parts.get(6).map(|s| s.trim().to_string()).unwrap_or_default();
    let dmid = parts.get(7).map(|s| s.trim().to_string()).unwrap_or_default();
    Some(VodDanmaku {
        time_secs,
        mode,
        mode_name: mode_label(mode).to_string(),
        font_size,
        color,
        color_hex: format!("#{color:06X}"),
        timestamp,
        pool,
        sender_hash,
        dmid,
        text,
    })
}

/// 解析 B 站弹幕 XML（支持标准投稿 XML 与直播录制 XML，按视频内秒数升序返回）。
pub fn parse_danmaku_xml(xml: &str) -> Result<Vec<VodDanmaku>> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut items = Vec::new();
    let mut active_p: Option<String> = None;
    let mut active_text = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) if e.name().as_ref() == b"d" => {
                active_p = extract_p_attr(e);
                active_text.clear();
            }
            Ok(Event::Empty(ref e)) if e.name().as_ref() == b"d" => {
                if let Some(p) = extract_p_attr(e)
                    && let Some(item) = parse_p_fields(&p, String::new())
                {
                    items.push(item);
                }
            }
            Ok(Event::Text(e)) if active_p.is_some() => {
                let unescaped = e
                    .unescape()
                    .map_err(|err| Kind::Custom(format!("danmaku XML unescape error: {err}")))?;
                active_text.push_str(&unescaped);
            }
            Ok(Event::CData(e)) if active_p.is_some() => {
                let decoded = std::str::from_utf8(e.as_ref())
                    .map_err(|err| Kind::Custom(format!("danmaku XML CDATA error: {err}")))?;
                active_text.push_str(decoded);
            }
            Ok(Event::End(ref e)) if e.name().as_ref() == b"d" => {
                if let Some(p) = active_p.take()
                    && let Some(item) = parse_p_fields(&p, std::mem::take(&mut active_text))
                {
                    items.push(item);
                }
            }
            Ok(Event::Eof) => break,
            Err(_) if !items.is_empty() => {
                // 直播录制截断的尾部 XML：保留已解析弹幕
                break;
            }
            Err(err) => {
                return Err(Kind::Custom(format!("invalid danmaku XML: {err}")));
            }
            _ => {}
        }
        buf.clear();
    }

    items.sort_by(|a, b| a.time_secs.total_cmp(&b.time_secs));
    Ok(items)
}

/// 按时间范围与关键词筛选弹幕。
pub fn filter_danmaku(
    items: &[VodDanmaku],
    from_secs: Option<f64>,
    to_secs: Option<f64>,
    keyword: Option<&str>,
) -> Vec<VodDanmaku> {
    let kw = keyword
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    items
        .iter()
        .filter(|d| {
            if let Some(from) = from_secs
                && d.time_secs < from
            {
                return false;
            }
            if let Some(to) = to_secs
                && d.time_secs > to
            {
                return false;
            }
            if let Some(ref k) = kw
                && !d.text.to_ascii_lowercase().contains(k)
            {
                return false;
            }
            true
        })
        .cloned()
        .collect()
}

fn xml_escape_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if c.is_control() && c != '\n' && c != '\r' && c != '\t' => {}
            c => out.push(c),
        }
    }
    out
}

/// 将已解析弹幕重新归一化为标准 B 站 `<i>...</i>` XML，供 `danmaku_factory` 直接转换。
pub fn to_normalized_xml(items: &[VodDanmaku]) -> String {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><i><chatserver>chat.bilibili.com</chatserver><chatid>0</chatid><mission>0</mission><maxlimit>0</maxlimit><state>0</state><real_name>0</real_name><source>k-v</source>",
    );
    for d in items {
        let sender = if d.sender_hash.is_empty() {
            "0"
        } else {
            &d.sender_hash
        };
        let dmid = if d.dmid.is_empty() { "0" } else { &d.dmid };
        let p = format!(
            "{:.3},{},{},{},{},{},{},{}",
            d.time_secs, d.mode, d.font_size, d.color, d.timestamp, d.pool, sender, dmid
        );
        out.push_str("<d p=\"");
        out.push_str(&xml_escape_text(&p));
        out.push_str("\">");
        out.push_str(&xml_escape_text(&d.text));
        out.push_str("</d>");
    }
    out.push_str("</i>");
    out
}

fn strip_bom_and_leading_ws(raw: &[u8]) -> &[u8] {
    let without_bom = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(raw);
    without_bom
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map(|i| &without_bom[i..])
        .unwrap_or(&[])
}

/// 解压 B 站弹幕响应体（明文 XML、RFC 1951 raw deflate 或 zlib），并施加 16 MiB 防炸弹上限。
pub fn decompress_danmaku_bytes(raw: &[u8]) -> Result<String> {
    let trimmed = strip_bom_and_leading_ws(raw);
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.first() == Some(&b'<') {
        let xml = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(raw);
        return String::from_utf8(xml.to_vec())
            .map_err(|e| Kind::Custom(format!("invalid UTF-8 in danmaku XML: {e}")));
    }
    let limit = (MAX_API_RESPONSE_BYTES as u64).saturating_add(1);
    let mut out = Vec::new();
    if DeflateDecoder::new(raw)
        .take(limit)
        .read_to_end(&mut out)
        .is_ok()
    {
        if out.len() > MAX_API_RESPONSE_BYTES {
            return Err(Kind::Custom(format!(
                "decompressed danmaku XML exceeded maximum size ({MAX_API_RESPONSE_BYTES} bytes)"
            )));
        }
        if let Ok(text) = String::from_utf8(out)
            && !text.is_empty()
        {
            return Ok(text);
        }
    }
    let mut zout = Vec::new();
    ZlibDecoder::new(raw)
        .take(limit)
        .read_to_end(&mut zout)
        .map_err(|e| Kind::Custom(format!("failed to decompress danmaku XML (deflate/zlib): {e}")))?;
    if zout.len() > MAX_API_RESPONSE_BYTES {
        return Err(Kind::Custom(format!(
            "decompressed danmaku XML exceeded maximum size ({MAX_API_RESPONSE_BYTES} bytes)"
        )));
    }
    String::from_utf8(zout)
        .map_err(|e| Kind::Custom(format!("invalid UTF-8 in decompressed danmaku XML: {e}")))
}

fn read_varint(buf: &[u8], pos: &mut usize) -> Result<u64> {
    let mut result = 0u64;
    let mut shift = 0u32;
    for _ in 0..10 {
        let &byte = buf
            .get(*pos)
            .ok_or_else(|| Kind::Custom("truncated protobuf varint".into()))?;
        *pos += 1;
        result |= u64::from(byte & 0x7F) << shift;
        if (byte & 0x80) == 0 {
            return Ok(result);
        }
        shift += 7;
    }
    Err(Kind::Custom("protobuf varint overflow".into()))
}

fn read_len_delimited<'a>(buf: &'a [u8], pos: &mut usize) -> Result<&'a [u8]> {
    let len_u64 = read_varint(buf, pos)?;
    let len = usize::try_from(len_u64)
        .map_err(|_| Kind::Custom("protobuf field length exceeds address space".into()))?;
    let end = pos
        .checked_add(len)
        .filter(|&e| e <= buf.len())
        .ok_or_else(|| Kind::Custom("truncated protobuf length-delimited field".into()))?;
    let slice = &buf[*pos..end];
    *pos = end;
    Ok(slice)
}

fn skip_pb_field(buf: &[u8], pos: &mut usize, wire_type: u64) -> Result<()> {
    match wire_type {
        0 => {
            let _ = read_varint(buf, pos)?;
            Ok(())
        }
        1 => {
            let end = pos
                .checked_add(8)
                .filter(|&e| e <= buf.len())
                .ok_or_else(|| Kind::Custom("truncated protobuf 64-bit field".into()))?;
            *pos = end;
            Ok(())
        }
        2 => {
            let _ = read_len_delimited(buf, pos)?;
            Ok(())
        }
        5 => {
            let end = pos
                .checked_add(4)
                .filter(|&e| e <= buf.len())
                .ok_or_else(|| Kind::Custom("truncated protobuf 32-bit field".into()))?;
            *pos = end;
            Ok(())
        }
        other => Err(Kind::Custom(format!(
            "unsupported protobuf wire type {other}"
        ))),
    }
}

fn parse_danmaku_elem(buf: &[u8]) -> Result<VodDanmaku> {
    let mut pos = 0usize;
    let mut id = 0i64;
    let mut progress_ms = 0i32;
    let mut mode = 1u8;
    let mut font_size = 25u32;
    let mut color = 0xFF_FF_FFu32;
    let mut sender_hash = String::new();
    let mut text = String::new();
    let mut timestamp = 0u64;
    let mut pool = 0u8;
    let mut id_str = String::new();

    while pos < buf.len() {
        let tag = read_varint(buf, &mut pos)?;
        let field = tag >> 3;
        let wire_type = tag & 0x07;
        match (field, wire_type) {
            (1, 0) => id = read_varint(buf, &mut pos)? as i64,
            (2, 0) => progress_ms = (read_varint(buf, &mut pos)? as i64).clamp(0, i32::MAX as i64) as i32,
            (3, 0) => mode = (read_varint(buf, &mut pos)? as u32).min(u8::MAX as u32) as u8,
            (4, 0) => font_size = read_varint(buf, &mut pos)? as u32,
            (5, 0) => color = (read_varint(buf, &mut pos)? as u32) & 0xFF_FF_FF,
            (6, 2) => {
                let s = read_len_delimited(buf, &mut pos)?;
                sender_hash = String::from_utf8_lossy(s).into_owned();
            }
            (7, 2) => {
                let s = read_len_delimited(buf, &mut pos)?;
                text = String::from_utf8_lossy(s).into_owned();
            }
            (8, 0) => timestamp = read_varint(buf, &mut pos)?,
            (11, 0) => pool = (read_varint(buf, &mut pos)? as u32).min(u8::MAX as u32) as u8,
            (12, 2) => {
                let s = read_len_delimited(buf, &mut pos)?;
                id_str = String::from_utf8_lossy(s).into_owned();
            }
            _ => skip_pb_field(buf, &mut pos, wire_type)?,
        }
    }

    let dmid = if !id_str.is_empty() {
        id_str
    } else if id != 0 {
        id.to_string()
    } else {
        String::new()
    };
    Ok(VodDanmaku {
        time_secs: f64::from(progress_ms.max(0)) / 1000.0,
        mode,
        mode_name: mode_label(mode).to_string(),
        font_size,
        color,
        color_hex: format!("#{color:06X}"),
        timestamp,
        pool,
        sender_hash,
        dmid,
        text,
    })
}

/// 解析 B 站历史弹幕 Protobuf `DmSegMobileReply` 二进制响应体。
pub fn parse_dm_seg_mobile_reply(buf: &[u8]) -> Result<Vec<VodDanmaku>> {
    let mut pos = 0usize;
    let mut items = Vec::new();
    while pos < buf.len() {
        let tag = read_varint(buf, &mut pos)?;
        let field = tag >> 3;
        let wire_type = tag & 0x07;
        if field == 1 && wire_type == 2 {
            let elem_bytes = read_len_delimited(buf, &mut pos)?;
            items.push(parse_danmaku_elem(elem_bytes)?);
        } else {
            skip_pb_field(buf, &mut pos, wire_type)?;
        }
    }
    items.sort_by(|a, b| a.time_secs.total_cmp(&b.time_secs));
    Ok(items)
}

/// 分析弹幕密度曲线与高能峰值区间（均值、总体标准差、z-score 与 top 峰值桶）。
pub fn analyze_density(items: &[VodDanmaku], bucket_secs: u64, top_n: usize) -> DensityReport {
    let bucket_secs = bucket_secs.max(1);
    if items.is_empty() {
        return DensityReport {
            bucket_secs,
            total_danmaku: 0,
            duration_secs: 0,
            bucket_count: 0,
            mean: 0.0,
            std_dev: 0.0,
            peak_threshold: 0.0,
            peaks: Vec::new(),
            buckets: Vec::new(),
        };
    }

    let max_time = items
        .iter()
        .map(|d| d.time_secs)
        .fold(0.0_f64, f64::max)
        .max(0.0);
    let duration_secs = max_time.ceil() as u64;
    let bucket_count = (duration_secs / bucket_secs)
        .saturating_add(1)
        .clamp(1, MAX_DENSITY_BUCKETS as u64) as usize;

    let mut counts = vec![0usize; bucket_count];
    let mut freq: Vec<HashMap<&str, usize>> = vec![HashMap::new(); bucket_count];
    for d in items {
        let idx = ((d.time_secs.max(0.0) / bucket_secs as f64).floor() as u64)
            .min((bucket_count - 1) as u64) as usize;
        counts[idx] += 1;
        let trimmed = d.text.trim();
        if !trimmed.is_empty() {
            *freq[idx].entry(trimmed).or_insert(0) += 1;
        }
    }

    let mean = counts.iter().sum::<usize>() as f64 / bucket_count as f64;
    let variance = counts
        .iter()
        .map(|&c| {
            let diff = c as f64 - mean;
            diff * diff
        })
        .sum::<f64>()
        / bucket_count as f64;
    let std_dev = variance.sqrt();
    let peak_threshold = (mean + 1.5 * std_dev).max(mean * 2.0).max(2.0);

    let buckets: Vec<DensityBucket> = counts
        .iter()
        .enumerate()
        .map(|(index, &count)| {
            let z_score = if std_dev > f64::EPSILON {
                (count as f64 - mean) / std_dev
            } else {
                0.0
            };
            let mut samples: Vec<SampleText> = freq[index]
                .iter()
                .map(|(t, c)| SampleText {
                    text: (*t).to_string(),
                    count: *c,
                })
                .collect();
            samples.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.text.cmp(&b.text)));
            samples.truncate(5);
            DensityBucket {
                index,
                start_secs: index as u64 * bucket_secs,
                end_secs: (index as u64 + 1) * bucket_secs,
                count,
                z_score,
                is_peak: count as f64 >= peak_threshold,
                top_samples: samples,
            }
        })
        .collect();

    let mut ranked = buckets.clone();
    ranked.retain(|b| b.count > 0);
    ranked.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.start_secs.cmp(&b.start_secs)));
    ranked.truncate(top_n.max(1));

    DensityReport {
        bucket_secs,
        total_danmaku: items.len(),
        duration_secs,
        bucket_count,
        mean,
        std_dev,
        peak_threshold,
        peaks: ranked,
        buckets,
    }
}

/// 校验 `YYYY-MM-DD` 日期格式及真实日历日期合法性。
pub fn validate_history_date(date: &str) -> Result<()> {
    let bytes = date.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes
            .iter()
            .enumerate()
            .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
        || NaiveDate::parse_from_str(date, "%Y-%m-%d").is_err()
    {
        return Err(Kind::Custom(format!(
            "invalid history date '{date}', expected valid YYYY-MM-DD"
        )));
    }
    Ok(())
}

/// 解析 RGB 颜色字符串（支持 `FFFFFF` / `#FFFFFF` / `0xFFFFFF` / 十进制）。
pub fn parse_color_rgb(raw: &str) -> Result<u32> {
    let s = raw.trim();
    let value = if let Some(hex) = s.strip_prefix('#') {
        u32::from_str_radix(hex, 16)
            .map_err(|_| Kind::Custom(format!("invalid RGB hex color '{raw}'")))?
    } else if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16)
            .map_err(|_| Kind::Custom(format!("invalid RGB hex color '{raw}'")))?
    } else if s.len() == 6 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        u32::from_str_radix(s, 16)
            .map_err(|_| Kind::Custom(format!("invalid RGB hex color '{raw}'")))?
    } else {
        s.parse::<u32>()
            .map_err(|_| Kind::Custom(format!("invalid RGB color '{raw}'")))?
    };
    if value > 0xFF_FF_FF {
        return Err(Kind::Custom(format!(
            "RGB color '{raw}' exceeds 0xFFFFFF"
        )));
    }
    Ok(value)
}

/// 弹幕 API 客户端。
pub struct DanmakuApi<'a> {
    bili: &'a BiliBili,
    api: &'a str,
    comment_host: &'a str,
}

impl<'a> DanmakuApi<'a> {
    pub fn new(bili: &'a BiliBili) -> Self {
        Self::with_hosts(bili, DEFAULT_API_HOST, DEFAULT_COMMENT_HOST)
    }

    pub fn with_hosts(bili: &'a BiliBili, api: &'a str, comment_host: &'a str) -> Self {
        Self {
            bili,
            api: api.trim_end_matches('/'),
            comment_host: comment_host.trim_end_matches('/'),
        }
    }

    /// 解析稿件指定分 P（1-based）的 `(aid, bvid, cid)`。
    pub async fn resolve_cid(&self, vid: &Vid, page: usize) -> Result<(u64, String, u64)> {
        let view = fetch_view(self.bili, self.api, vid).await?;
        let aid = view.get("aid").and_then(Value::as_u64).unwrap_or(0);
        let bvid = view
            .get("bvid")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let page_idx = page.saturating_sub(1);
        let cid = view
            .get("pages")
            .and_then(Value::as_array)
            .and_then(|pages| pages.get(page_idx))
            .and_then(|p| p.get("cid").and_then(Value::as_u64))
            .or_else(|| {
                if page_idx == 0 {
                    view.get("cid").and_then(Value::as_u64)
                } else {
                    None
                }
            })
            .ok_or_else(|| Kind::Custom(format!("page {page} not found for {vid}")))?;
        Ok((aid, bvid, cid))
    }

    /// 下载 `comment.bilibili.com/{cid}.xml` 原始弹幕 XML（支持明文、raw deflate 与 zlib 解压）。
    pub async fn fetch_xml_by_cid(&self, cid: u64) -> Result<String> {
        let resp = self
            .bili
            .client
            .get(format!("{}/{cid}.xml", self.comment_host))
            .timeout(DEFAULT_TIMEOUT)
            .send()
            .await
            .map_err(|e| Kind::Reqwest(e.without_url()))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(http_status_error(status, "fetch danmaku xml"));
        }
        let bytes = read_response_bytes_bounded(resp, MAX_API_RESPONSE_BYTES).await?;
        decompress_danmaku_bytes(&bytes)
    }

    /// 下载历史弹幕（需要登录 Cookie）：优先解码 Protobuf `DmSegMobileReply`，兼容 JSON 错误码与 XML。
    pub async fn fetch_history(&self, cid: u64, date: &str) -> Result<Vec<VodDanmaku>> {
        validate_history_date(date)?;
        let resp = self
            .bili
            .client
            .get(format!("{}/x/v2/dm/history", self.api))
            .query(&[
                ("type", "1".to_string()),
                ("oid", cid.to_string()),
                ("date", date.to_string()),
            ])
            .timeout(DEFAULT_TIMEOUT)
            .send()
            .await
            .map_err(|e| Kind::Reqwest(e.without_url()))?;
        let status = resp.status();
        let bytes = read_response_bytes_bounded(resp, MAX_API_RESPONSE_BYTES).await?;
        let trimmed = strip_bom_and_leading_ws(&bytes);
        // 历史接口未登录或日期/风控异常时会返回 JSON `{code: ...}`
        if trimmed.first() == Some(&b'{')
            && let Ok(mut json_err) = serde_json::from_slice::<Value>(trimmed)
        {
            super::library::check_bili_envelope(&mut json_err, "fetch history danmaku")?;
        }
        if !status.is_success() {
            return Err(http_status_error(status, "fetch history danmaku"));
        }
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        if trimmed.first() == Some(&b'<') {
            let xml = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
            let text = String::from_utf8(xml.to_vec())
                .map_err(|e| Kind::Custom(format!("invalid UTF-8 in history danmaku XML: {e}")))?;
            return parse_danmaku_xml(&text);
        }
        parse_dm_seg_mobile_reply(&bytes)
    }

    /// 下载历史弹幕并归一化为 XML 字符串（需要登录 Cookie）。
    pub async fn fetch_history_xml(&self, cid: u64, date: &str) -> Result<String> {
        let items = self.fetch_history(cid, date).await?;
        Ok(to_normalized_xml(&items))
    }

    /// 发送弹幕（受 `WriteGate` 保护）。
    #[allow(clippy::too_many_arguments)]
    pub async fn send(
        &self,
        vid: &Vid,
        page: usize,
        text: &str,
        at_secs: f64,
        color_rgb: u32,
        mode: DanmakuSendMode,
        gate: WriteGate,
    ) -> Result<WriteOutcome<Value>> {
        if text.trim().is_empty() {
            return Err(Kind::Custom("danmaku text must not be empty".into()));
        }
        if !at_secs.is_finite() || at_secs < 0.0 {
            return Err(Kind::Custom("danmaku timestamp must be >= 0".into()));
        }
        if color_rgb > 0xFF_FF_FF {
            return Err(Kind::Custom("danmaku color exceeds 0xFFFFFF".into()));
        }
        let progress_ms = (at_secs * 1000.0).round() as u64;
        if let Some(preview) = gate.check(
            "danmaku.send",
            format!("{vid}#p{page}@{at_secs:.2}s"),
            json!({
                "vid": vid.to_string(),
                "page": page,
                "msg": text,
                "progress_ms": progress_ms,
                "color": format!("#{color_rgb:06X}"),
                "mode": mode.mode_code(),
            }),
            vec!["Posts a public danmaku comment onto the video timeline".to_string()],
        )? {
            return Ok(WriteOutcome::Preview(preview));
        }
        let (aid, bvid, cid) = self.resolve_cid(vid, page).await?;
        let csrf = require_csrf(self.bili)?;
        let rnd = (now_unix_secs() * 1_000_000).to_string();
        let mut form = vec![
            ("type", "1".to_string()),
            ("oid", cid.to_string()),
            ("msg", text.to_string()),
            ("aid", aid.to_string()),
            ("progress", progress_ms.to_string()),
            ("color", color_rgb.to_string()),
            ("fontsize", "25".to_string()),
            ("pool", "0".to_string()),
            ("mode", mode.mode_code().to_string()),
            ("rnd", rnd),
            ("csrf", csrf),
        ];
        if !bvid.is_empty() {
            form.push(("bvid", bvid));
        }
        let data = call_bili(
            self.bili
                .client
                .post(format!("{}/x/v2/dm/post", self.api))
                .form(&form),
            DEFAULT_TIMEOUT,
            "send danmaku",
        )
        .await?;
        Ok(WriteOutcome::Executed(data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Bytes;
    use axum::extract::State;
    use axum::http::{Method, Uri};
    use std::sync::{Arc, Mutex};

    const SAMPLE_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?><i>
<d p="12.500,1,25,16777215,1700000012,0,abc123,9001">前方高能 &amp; 好看</d>
<d p="2.000,5,25,16711680,1700000002,0,def456,9002">顶部弹幕</d>
<d p="65.250,4,25,255,1700000065,0,ghi789,9003">666</d>
<d p="66.100,1,25,16777215,1700000066,0,ghi790,9004">666</d>
<d p="67.000,1,25,16777215,1700000067,0,ghi791,9005">666</d>
<d p="68.500,1,25,16777215,1700000068,0,ghi792,9006">太强了</d>
<d p="69.000,1,25,16777215,1700000069,0,ghi793,9007">666</d>
</i>"#;

    #[test]
    fn parses_and_sorts_danmaku_xml_with_entities() {
        let items = parse_danmaku_xml(SAMPLE_XML).unwrap();
        assert_eq!(items.len(), 7);
        assert_eq!(items[0].time_secs, 2.0);
        assert_eq!(items[0].mode_name, "top");
        assert_eq!(items[0].color_hex, "#FF0000");
        assert_eq!(items[1].text, "前方高能 & 好看");
        assert_eq!(items[1].sender_hash, "abc123");
        assert_eq!(items[1].dmid, "9001");
    }

    #[test]
    fn filters_danmaku_by_time_and_keyword() {
        let items = parse_danmaku_xml(SAMPLE_XML).unwrap();
        let filtered = filter_danmaku(&items, Some(10.0), Some(67.0), Some("666"));
        assert_eq!(filtered.len(), 3);
        assert_eq!(filtered[0].time_secs, 65.25);
        assert_eq!(filtered[1].time_secs, 66.1);
        assert_eq!(filtered[2].time_secs, 67.0);
    }

    #[test]
    fn analyzes_density_peaks_mean_and_stddev() {
        let items = parse_danmaku_xml(SAMPLE_XML).unwrap();
        let report = analyze_density(&items, 30, 3);
        assert_eq!(report.total_danmaku, 7);
        assert_eq!(report.bucket_count, 3);
        assert!(report.mean > 2.0 && report.mean < 2.5);
        assert!(report.std_dev > 1.5);
        assert_eq!(report.peaks[0].start_secs, 60);
        assert_eq!(report.peaks[0].count, 5);
        assert_eq!(report.peaks[0].top_samples[0].text, "666");
        assert_eq!(report.peaks[0].top_samples[0].count, 4);
    }

    #[test]
    fn normalized_xml_round_trips_and_validates_date_and_color() {
        let items = parse_danmaku_xml(SAMPLE_XML).unwrap();
        let normalized = to_normalized_xml(&items);
        let reparsed = parse_danmaku_xml(&normalized).unwrap();
        assert_eq!(reparsed.len(), items.len());
        assert_eq!(reparsed[1].text, "前方高能 & 好看");

        assert!(validate_history_date("2026-12-20").is_ok());
        assert!(validate_history_date("20261220").is_err());
        assert!(validate_history_date("2026-99-99").is_err());
        assert!(validate_history_date("2026-02-30").is_err());
        assert_eq!(parse_color_rgb("#ff8800").unwrap(), 0xFF8800);
        assert_eq!(parse_color_rgb("00FF00").unwrap(), 0x00FF00);
        assert!(parse_color_rgb("16777216").is_err());
    }

    #[tokio::test]
    async fn danmaku_api_fetches_xml_history_and_gates_send() {
        #[derive(Clone)]
        struct St(Arc<Mutex<Vec<(Method, String, String, String)>>>);
        async fn h(State(s): State<St>, m: Method, u: Uri, b: Bytes) -> String {
            let p = u.path().to_string();
            s.0.lock().unwrap().push((
                m,
                p.clone(),
                u.query().unwrap_or("").to_string(),
                String::from_utf8_lossy(&b).to_string(),
            ));
            match p.as_str() {
                "/x/web-interface/view" => json!({"code": 0, "data": {"aid": 11, "bvid": "BV11", "pages": [{"cid": 2222}]}}).to_string(),
                "/2222.xml" => SAMPLE_XML.to_string(),
                "/x/v2/dm/history" => r#"{"code": -101, "message": "未登录"}"#.to_string(),
                "/x/v2/dm/post" => json!({"code": 0, "data": {"dmid": 999}}).to_string(),
                _ => json!({"code": -404}).to_string(),
            }
        }
        let log = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new().fallback(h).with_state(St(log.clone()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let bili = BiliBili {
            client: reqwest::Client::new(),
            login_info: serde_json::from_value(json!({
                "cookie_info": {"cookies": [{"name": "bili_jct", "value": "dm-csrf"}]},
                "sso": [],
                "token_info": {"access_token": "", "expires_in": 0, "mid": 1, "refresh_token": ""},
                "platform": null
            }))
            .unwrap(),
        };
        let api = DanmakuApi::with_hosts(&bili, &base, &base);
        let (_, _, cid) = api.resolve_cid(&Vid::Bvid("BV11".into()), 1).await.unwrap();
        assert_eq!(cid, 2222);
        let xml = api.fetch_xml_by_cid(cid).await.unwrap();
        assert_eq!(parse_danmaku_xml(&xml).unwrap().len(), 7);
        assert!(api.fetch_history_xml(cid, "2026-12-20").await.is_err());

        let before = log.lock().unwrap().len();
        let preview = api
            .send(&Vid::Bvid("BV11".into()), 1, "hello", 12.5, 0xFFFFFF, DanmakuSendMode::Top, WriteGate::preview_only())
            .await
            .unwrap();
        assert!(preview.is_preview());
        assert_eq!(log.lock().unwrap().len(), before);

        api.send(&Vid::Bvid("BV11".into()), 1, "hello", 12.5, 0xFFFFFF, DanmakuSendMode::Top, WriteGate::confirmed())
            .await
            .unwrap();
        let post = log.lock().unwrap().last().unwrap().clone();
        assert_eq!(post.1, "/x/v2/dm/post");
        assert!(post.3.contains("progress=12500"));
        assert!(post.3.contains("mode=5"));
        assert!(post.3.contains("csrf=dm-csrf"));
    }

    #[test]
    fn handles_empty_and_truncated_live_recording_xml() {
        let empty = analyze_density(&[], 30, 5);
        assert_eq!(empty.total_danmaku, 0);
        assert!(empty.peaks.is_empty());

        let truncated = r#"<?xml version="1.0" encoding="utf-8"?><i><d p="5.0,1,25,16777215,1700000005,0,a,1">完整</d><d p="6.0,1,25,16777215"#;
        let parsed = parse_danmaku_xml(truncated).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].text, "完整");
    }

    fn pb_varint(out: &mut Vec<u8>, mut val: u64) {
        loop {
            let byte = (val & 0x7F) as u8;
            val >>= 7;
            if val == 0 {
                out.push(byte);
                break;
            }
            out.push(byte | 0x80);
        }
    }

    fn pb_bytes(out: &mut Vec<u8>, field: u64, data: &[u8]) {
        pb_varint(out, (field << 3) | 2);
        pb_varint(out, data.len() as u64);
        out.extend_from_slice(data);
    }

    fn pb_uint(out: &mut Vec<u8>, field: u64, val: u64) {
        pb_varint(out, field << 3);
        pb_varint(out, val);
    }

    fn encode_test_dm_reply() -> Vec<u8> {
        let mut e1 = Vec::new();
        pb_uint(&mut e1, 1, 9001);
        pb_uint(&mut e1, 2, 12_500);
        pb_uint(&mut e1, 3, 5);
        pb_uint(&mut e1, 4, 25);
        pb_uint(&mut e1, 5, 0xFF0000);
        pb_bytes(&mut e1, 6, b"abc123");
        pb_bytes(&mut e1, 7, "历史高能".as_bytes());
        pb_uint(&mut e1, 8, 1_700_000_012);
        // Unknown fixed64 field (9) & varint field (10) to verify skipping.
        pb_varint(&mut e1, (9 << 3) | 1);
        e1.extend_from_slice(&0x0102_0304_0506_0708u64.to_le_bytes());
        pb_uint(&mut e1, 10, 42);
        pb_uint(&mut e1, 11, 1);
        pb_bytes(&mut e1, 12, b"9001000");

        let mut e2 = Vec::new();
        pb_uint(&mut e2, 1, 9002);
        pb_uint(&mut e2, 2, 2_000);
        pb_uint(&mut e2, 3, 1);
        pb_uint(&mut e2, 4, 25);
        pb_uint(&mut e2, 5, 0xFFFFFF);
        pb_bytes(&mut e2, 6, b"def456");
        pb_bytes(&mut e2, 7, "先出现的弹幕".as_bytes());
        pb_uint(&mut e2, 8, 1_700_000_002);

        let mut reply = Vec::new();
        pb_bytes(&mut reply, 1, &e1);
        pb_bytes(&mut reply, 1, &e2);
        reply
    }

    #[tokio::test]
    async fn fetches_raw_deflate_and_zlib_xml_and_decodes_protobuf_history() {
        use flate2::Compression;
        use flate2::write::{DeflateEncoder, ZlibEncoder};
        use std::io::Write;

        let mut deflate_enc = DeflateEncoder::new(Vec::new(), Compression::default());
        deflate_enc.write_all(SAMPLE_XML.as_bytes()).unwrap();
        let raw_deflate = deflate_enc.finish().unwrap();

        let mut zlib_enc = ZlibEncoder::new(Vec::new(), Compression::default());
        zlib_enc.write_all(SAMPLE_XML.as_bytes()).unwrap();
        let zlib_bytes = zlib_enc.finish().unwrap();

        let pb_reply = encode_test_dm_reply();

        async fn h(
            State((deflate_b, zlib_b, pb_b)): State<(Vec<u8>, Vec<u8>, Vec<u8>)>,
            u: Uri,
        ) -> Vec<u8> {
            match u.path() {
                "/1001.xml" => deflate_b,
                "/1002.xml" => zlib_b,
                "/x/v2/dm/history" => pb_b,
                _ => br#"{"code":-404}"#.to_vec(),
            }
        }
        let app = Router::new()
            .fallback(h)
            .with_state((raw_deflate, zlib_bytes, pb_reply));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let bili = BiliBili {
            client: reqwest::Client::new(),
            login_info: serde_json::from_value(json!({
                "cookie_info": {"cookies": []},
                "sso": [],
                "token_info": {"access_token": "", "expires_in": 0, "mid": 0, "refresh_token": ""},
                "platform": null
            }))
            .unwrap(),
        };
        let api = DanmakuApi::with_hosts(&bili, &base, &base);

        let xml_deflate = api.fetch_xml_by_cid(1001).await.unwrap();
        assert_eq!(parse_danmaku_xml(&xml_deflate).unwrap().len(), 7);

        let xml_zlib = api.fetch_xml_by_cid(1002).await.unwrap();
        assert_eq!(parse_danmaku_xml(&xml_zlib).unwrap().len(), 7);

        let history = api.fetch_history(1001, "2026-12-20").await.unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].time_secs, 2.0);
        assert_eq!(history[0].text, "先出现的弹幕");
        assert_eq!(history[0].dmid, "9002");
        assert_eq!(history[1].time_secs, 12.5);
        assert_eq!(history[1].mode_name, "top");
        assert_eq!(history[1].color_hex, "#FF0000");
        assert_eq!(history[1].sender_hash, "abc123");
        assert_eq!(history[1].text, "历史高能");
        assert_eq!(history[1].pool, 1);
        assert_eq!(history[1].dmid, "9001000");

        // Truncated protobuf must return Err.
        assert!(parse_dm_seg_mobile_reply(&[0x0A, 0x10, 0x01]).is_err());
    }
}
