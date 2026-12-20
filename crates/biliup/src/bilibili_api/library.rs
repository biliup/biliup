//! 历史记录、稍后再看与收藏夹管理（二.4）及社区模块共用工具。
//!
//! 所有写操作统一接收 [`WriteGate`]：`dry_run = true` 时不发送任何网络写请求，
//! 直接返回 [`WritePreview`]；`dry_run = false && confirmed = false` 时拒绝执行。

use crate::error::{Kind, Result};
use crate::uploader::bilibili::{BiliBili, Vid};
use reqwest::RequestBuilder;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::time::Duration;

pub const DEFAULT_API_HOST: &str = "https://api.bilibili.com";
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);
pub(crate) const MAX_API_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_HISTORY_PAGES: usize = 50;

/// 写操作安全门控：区分预览（`dry_run`）、未确认拦截、以及已确认执行。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteGate {
    pub dry_run: bool,
    pub confirmed: bool,
}

impl Default for WriteGate {
    fn default() -> Self {
        Self::unconfirmed()
    }
}

impl WriteGate {
    pub const fn preview_only() -> Self {
        Self {
            dry_run: true,
            confirmed: false,
        }
    }

    pub const fn confirmed() -> Self {
        Self {
            dry_run: false,
            confirmed: true,
        }
    }

    pub const fn unconfirmed() -> Self {
        Self {
            dry_run: false,
            confirmed: false,
        }
    }

    /// 检查写门控：
    /// - `dry_run == true`：返回 `Ok(Some(preview))`，调用方不得发起写请求。
    /// - `confirmed == false`：返回确认错误。
    /// - 其余情况：返回 `Ok(None)`，允许执行真实写操作。
    pub fn check(
        &self,
        action: &str,
        target: impl Into<String>,
        params: Value,
        effects: Vec<String>,
    ) -> Result<Option<WritePreview>> {
        let target = target.into();
        if self.dry_run {
            return Ok(Some(WritePreview {
                dry_run: true,
                action: action.to_string(),
                target,
                params,
                effects,
            }));
        }
        if !self.confirmed {
            return Err(Kind::Custom(format!(
                "confirmation required for '{action}' on '{target}'; pass --yes to confirm or --dry-run to preview"
            )));
        }
        Ok(None)
    }
}

/// 写操作 `dry_run` 预览结构。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WritePreview {
    pub dry_run: bool,
    pub action: String,
    pub target: String,
    pub params: Value,
    pub effects: Vec<String>,
}

/// 统一写操作返回值：预览或真实执行结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum WriteOutcome<T> {
    Preview(WritePreview),
    Executed(T),
}

impl<T: Serialize> WriteOutcome<T> {
    pub fn is_preview(&self) -> bool {
        matches!(self, Self::Preview(_))
    }

    pub fn into_json(self) -> Result<Value> {
        Ok(serde_json::to_value(self)?)
    }
}

/// Reads a reqwest response body up to `max_bytes`, stripping URLs from any network error.
pub(crate) async fn read_response_bytes_bounded(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    if let Some(len) = resp.content_length()
        && len > max_bytes as u64
    {
        return Err(Kind::Custom(format!(
            "response body too large ({len} bytes > {max_bytes} bytes)"
        )));
    }
    let cap = resp
        .content_length()
        .and_then(|l| usize::try_from(l).ok())
        .unwrap_or(0)
        .min(256 * 1024)
        .min(max_bytes);
    let mut buf = Vec::with_capacity(cap);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| Kind::Reqwest(e.without_url()))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(Kind::Custom(format!(
                "response body exceeded maximum size ({max_bytes} bytes)"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Maps a non-2xx HTTP status into a semantic `[CODE]` error without leaking the request URL.
pub(crate) fn http_status_error(status: reqwest::StatusCode, action: &str) -> Kind {
    match status {
        reqwest::StatusCode::UNAUTHORIZED => {
            Kind::Custom(format!("[AUTH_REQUIRED] {action} failed: HTTP 401 unauthorized"))
        }
        reqwest::StatusCode::FORBIDDEN => {
            Kind::Custom(format!("[PERMISSION_DENIED] {action} failed: HTTP 403 forbidden"))
        }
        reqwest::StatusCode::NOT_FOUND => {
            Kind::Custom(format!("[NOT_FOUND] {action} failed: HTTP 404 not found"))
        }
        reqwest::StatusCode::PRECONDITION_FAILED => Kind::Custom(format!(
            "[RATE_LIMITED] {action} failed: HTTP 412 risk control triggered"
        )),
        reqwest::StatusCode::TOO_MANY_REQUESTS => Kind::Custom(format!(
            "[RATE_LIMITED] {action} failed: HTTP 429 rate limit exceeded"
        )),
        other => Kind::Custom(format!(
            "[UPSTREAM_ERROR] {action} failed: HTTP {}",
            other.as_u16()
        )),
    }
}

/// 执行 B 站 JSON API 请求并校验 `{ code, message|msg, data }`（有界读取、防 URL/CSRF 泄漏、保留 HTTP 412/429 JSON 错误体）。
pub(crate) async fn call_bili(
    request: RequestBuilder,
    timeout: Duration,
    action: &str,
) -> Result<Value> {
    let resp = request
        .timeout(timeout)
        .send()
        .await
        .map_err(|e| Kind::Reqwest(e.without_url()))?;
    let status = resp.status();
    let bytes = read_response_bytes_bounded(resp, MAX_API_RESPONSE_BYTES).await?;
    if let Ok(mut body) = serde_json::from_slice::<Value>(&bytes) {
        if body.get("code").and_then(Value::as_i64).is_some() {
            return check_bili_envelope(&mut body, action);
        }
        if !status.is_success() {
            return Err(http_status_error(status, action));
        }
        return Err(Kind::Custom(format!(
            "{action} failed: response missing numeric code"
        )));
    }
    if !status.is_success() {
        return Err(http_status_error(status, action));
    }
    let _value: Value = serde_json::from_slice(&bytes)?;
    Err(Kind::Custom(format!(
        "{action} failed: response missing numeric code"
    )))
}

/// 校验 B 站响应信封，成功时取出 `data`。
pub(crate) fn check_bili_envelope(body: &mut Value, action: &str) -> Result<Value> {
    let msg = body
        .get("message")
        .or_else(|| body.get("msg"))
        .and_then(Value::as_str)
        .unwrap_or("");
    match body.get("code").and_then(Value::as_i64) {
        Some(0) => Ok(body.get_mut("data").map(Value::take).unwrap_or(Value::Null)),
        Some(-101) => Err(Kind::Custom(format!(
            "[AUTH_REQUIRED] {action} failed: code -101 (account not logged in or session expired)"
        ))),
        Some(-111) => Err(Kind::Custom(format!(
            "[AUTH_EXPIRED] {action} failed: code -111 (csrf/session expired: {msg})"
        ))),
        Some(-403) => Err(Kind::Custom(format!(
            "[PERMISSION_DENIED] {action} failed: code -403 (permission denied: {msg})"
        ))),
        Some(code @ (-404 | 62002)) => Err(Kind::Custom(format!(
            "[NOT_FOUND] {action} failed: code {code} (resource not found)"
        ))),
        Some(code @ (-412 | -352 | -509)) => Err(Kind::Custom(format!(
            "[RATE_LIMITED] {action} failed: code {code} (risk control / rate limit triggered: {msg})"
        ))),
        Some(code) => Err(Kind::Custom(format!(
            "{action} failed: code {code}, message {msg}"
        ))),
        None => Err(Kind::Custom(format!(
            "{action} failed: response missing numeric code"
        ))),
    }
}

/// 获取 `bili_jct` CSRF token。
pub(crate) fn require_csrf(bili: &BiliBili) -> Result<String> {
    bili.get_csrf().map(ToOwned::to_owned)
}

/// 从 `LoginInfo` 读取当前账号 UID（优先 `token_info.mid`，否则查 cookie `DedeUserID`）。
pub(crate) fn current_uid(bili: &BiliBili) -> Option<u64> {
    if bili.login_info.token_info.mid > 0 {
        return Some(bili.login_info.token_info.mid);
    }
    bili.login_info
        .cookie_info
        .get("cookies")
        .and_then(Value::as_array)?
        .iter()
        .find(|c| c.get("name").and_then(Value::as_str) == Some("DedeUserID"))
        .and_then(|c| c.get("value").and_then(Value::as_str))
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|id| *id > 0)
}

/// 解析稿件 `aid`（BV 号自动调 `/x/web-interface/view` 转换）。
pub(crate) async fn resolve_aid(bili: &BiliBili, api_base: &str, vid: &Vid) -> Result<u64> {
    match vid {
        Vid::Aid(aid) => Ok(*aid),
        Vid::Bvid(bvid) => {
            let data = call_bili(
                bili.client
                    .get(format!("{}/x/web-interface/view", api_base.trim_end_matches('/')))
                    .query(&[("bvid", bvid.as_str())]),
                DEFAULT_TIMEOUT,
                "resolve bvid to aid",
            )
            .await?;
            data.get("aid")
                .and_then(Value::as_u64)
                .ok_or_else(|| Kind::Custom(format!("view response for {bvid} missing aid")))
        }
    }
}

/// 获取稿件详情 `/x/web-interface/view`。
pub(crate) async fn fetch_view(bili: &BiliBili, api_base: &str, vid: &Vid) -> Result<Value> {
    let query = match vid {
        Vid::Aid(aid) => ("aid", aid.to_string()),
        Vid::Bvid(bvid) => ("bvid", bvid.clone()),
    };
    call_bili(
        bili.client
            .get(format!("{}/x/web-interface/view", api_base.trim_end_matches('/')))
            .query(&[query]),
        DEFAULT_TIMEOUT,
        "get archive view",
    )
    .await
}

fn resolve_write_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// 原子写入文本文件（Unix 下设为 `0600`）。
pub fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = resolve_write_parent(path);
    std::fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(
        ".tmp-{}-{:016x}",
        std::process::id(),
        rand::random::<u64>()
    ));
    {
        let mut opts = std::fs::OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    replace_file(&tmp, path)
}

fn replace_file(tmp: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(not(windows))]
    {
        if let Err(err) = std::fs::rename(tmp, dst) {
            let _ = std::fs::remove_file(tmp);
            return Err(err);
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        if !dst.exists() {
            if let Err(err) = std::fs::rename(tmp, dst) {
                let _ = std::fs::remove_file(tmp);
                return Err(err);
            }
            return Ok(());
        }
        let parent = resolve_write_parent(dst);
        let backup = parent.join(format!(
            ".bak-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::rename(dst, &backup)?;
        if let Err(err) = std::fs::rename(tmp, dst) {
            let _ = std::fs::rename(&backup, dst);
            let _ = std::fs::remove_file(tmp);
            return Err(err);
        }
        let _ = std::fs::remove_file(backup);
        Ok(())
    }
}

/// 标准 RFC 4180 CSV 字段转义。
pub fn csv_escape(field: &str) -> String {
    if field.contains([',', '"', '\r', '\n']) {
        let mut out = String::with_capacity(field.len() + 2);
        out.push('"');
        for ch in field.chars() {
            if ch == '"' {
                out.push('"');
            }
            out.push(ch);
        }
        out.push('"');
        out
    } else {
        field.to_string()
    }
}

/// 将表头与行数据序列化为 RFC 4180 CSV（`\r\n` 行结束符）。
pub fn to_csv(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut out = String::new();
    for (i, h) in headers.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&csv_escape(h));
    }
    out.push_str("\r\n");
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&csv_escape(cell));
        }
        out.push_str("\r\n");
    }
    out
}

/// 当前 Unix 秒时间戳。
pub(crate) fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ============================================================================
// 历史记录（History）
// ============================================================================

/// 历史记录内容类型筛选。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HistoryKind {
    All,
    Video,
    Live,
    Article,
}

impl HistoryKind {
    pub fn business_param(self) -> &'static str {
        match self {
            Self::All => "",
            Self::Video => "archive",
            Self::Live => "live",
            Self::Article => "article",
        }
    }

    pub fn matches_business(self, business: &str) -> bool {
        match self {
            Self::All => true,
            Self::Video => matches!(business, "archive" | "pgc"),
            Self::Live => business == "live",
            Self::Article => business == "article" || business == "article-list",
        }
    }
}

/// 标准化单条历史记录。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryItem {
    pub title: String,
    pub business: String,
    pub oid: u64,
    pub bvid: String,
    pub author_name: String,
    pub author_mid: u64,
    pub view_at: u64,
    pub progress: i64,
    pub duration: u64,
    pub cover: String,
    pub uri: String,
}

/// 游标分页响应。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryCursorPage {
    pub max: u64,
    pub view_at: u64,
    pub business: String,
    pub items: Vec<HistoryItem>,
    pub has_more: bool,
}

fn parse_history_item(v: &Value) -> HistoryItem {
    let history = v.get("history").unwrap_or(&Value::Null);
    let business = history
        .get("business")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let oid = history.get("oid").and_then(Value::as_u64).unwrap_or(0);
    let bvid = history
        .get("bvid")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let uri = v
        .get("uri")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| match business.as_str() {
            "archive" if !bvid.is_empty() => format!("https://www.bilibili.com/video/{bvid}"),
            "live" if oid > 0 => format!("https://live.bilibili.com/{oid}"),
            "article" if oid > 0 => format!("https://www.bilibili.com/read/cv{oid}"),
            _ => String::new(),
        });
    HistoryItem {
        title: v
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        business,
        oid,
        bvid,
        author_name: v
            .get("author_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        author_mid: v.get("author_mid").and_then(Value::as_u64).unwrap_or(0),
        view_at: v.get("view_at").and_then(Value::as_u64).unwrap_or(0),
        progress: v.get("progress").and_then(Value::as_i64).unwrap_or(0),
        duration: v.get("duration").and_then(Value::as_u64).unwrap_or(0),
        cover: v
            .get("cover")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        uri,
    }
}

/// 历史记录 API 客户端。
pub struct HistoryApi<'a> {
    bili: &'a BiliBili,
    api: &'a str,
}

impl<'a> HistoryApi<'a> {
    pub fn new(bili: &'a BiliBili) -> Self {
        Self::with_host(bili, DEFAULT_API_HOST)
    }

    pub fn with_host(bili: &'a BiliBili, api: &'a str) -> Self {
        Self {
            bili,
            api: api.trim_end_matches('/'),
        }
    }

    /// 请求单页 `/x/web-interface/history/cursor`。
    pub async fn cursor_page(
        &self,
        kind: HistoryKind,
        max: u64,
        view_at: u64,
        business: &str,
        ps: u32,
    ) -> Result<HistoryCursorPage> {
        let mut query = vec![
            ("max", max.to_string()),
            ("view_at", view_at.to_string()),
            ("ps", ps.clamp(1, 30).to_string()),
        ];
        let type_param = kind.business_param();
        if !type_param.is_empty() {
            query.push(("type", type_param.to_string()));
        }
        if !business.is_empty() {
            query.push(("business", business.to_string()));
        }
        let data = call_bili(
            self.bili
                .client
                .get(format!("{}/x/web-interface/history/cursor", self.api))
                .query(&query),
            DEFAULT_TIMEOUT,
            "fetch history cursor",
        )
        .await?;
        let cursor = data.get("cursor").unwrap_or(&Value::Null);
        let list = data
            .get("list")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let items: Vec<HistoryItem> = list.iter().map(parse_history_item).collect();
        let next_max = cursor.get("max").and_then(Value::as_u64).unwrap_or(0);
        let next_view_at = cursor.get("view_at").and_then(Value::as_u64).unwrap_or(0);
        let next_business = cursor
            .get("business")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let has_more = !items.is_empty() && next_view_at > 0;
        Ok(HistoryCursorPage {
            max: next_max,
            view_at: next_view_at,
            business: next_business,
            items,
            has_more,
        })
    }

    /// 游标分页拉取历史记录，支持天数窗口、关键词筛选与最大条数限制。
    pub async fn fetch_history(
        &self,
        kind: HistoryKind,
        days: Option<u32>,
        keyword: Option<&str>,
        max_items: usize,
        now_ts: u64,
    ) -> Result<Vec<HistoryItem>> {
        let cutoff = days.map(|d| now_ts.saturating_sub(u64::from(d) * 86_400));
        let kw = keyword.map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty());
        let mut results = Vec::new();
        let mut max = 0u64;
        let mut view_at = 0u64;
        let mut business = String::new();

        for _ in 0..MAX_HISTORY_PAGES {
            if results.len() >= max_items {
                break;
            }
            let page = self
                .cursor_page(kind, max, view_at, &business, 30)
                .await?;
            if page.items.is_empty() {
                break;
            }
            let mut hit_cutoff = false;
            for item in page.items {
                if let Some(c) = cutoff
                    && item.view_at > 0
                    && item.view_at < c
                {
                    hit_cutoff = true;
                    continue;
                }
                if !kind.matches_business(&item.business) {
                    continue;
                }
                if let Some(ref k) = kw {
                    let hay_title = item.title.to_ascii_lowercase();
                    let hay_author = item.author_name.to_ascii_lowercase();
                    if !hay_title.contains(k) && !hay_author.contains(k) {
                        continue;
                    }
                }
                results.push(item);
                if results.len() >= max_items {
                    break;
                }
            }
            if hit_cutoff || !page.has_more || (page.view_at == view_at && page.max == max) {
                break;
            }
            max = page.max;
            view_at = page.view_at;
            if !page.business.is_empty() {
                business = page.business;
            }
        }
        Ok(results)
    }
}

/// 导出历史记录为 JSON / JSONL / CSV。
pub fn format_history_export(items: &[HistoryItem], format: &str) -> Result<String> {
    match format.to_ascii_lowercase().as_str() {
        "json" => Ok(serde_json::to_string_pretty(items)?),
        "jsonl" => {
            let mut out = String::new();
            for item in items {
                out.push_str(&serde_json::to_string(item)?);
                out.push('\n');
            }
            Ok(out)
        }
        "csv" => {
            let headers = [
                "title",
                "business",
                "oid",
                "bvid",
                "author_name",
                "author_mid",
                "view_at",
                "progress",
                "duration",
                "uri",
            ];
            let rows: Vec<Vec<String>> = items
                .iter()
                .map(|i| {
                    vec![
                        i.title.clone(),
                        i.business.clone(),
                        i.oid.to_string(),
                        i.bvid.clone(),
                        i.author_name.clone(),
                        i.author_mid.to_string(),
                        i.view_at.to_string(),
                        i.progress.to_string(),
                        i.duration.to_string(),
                        i.uri.clone(),
                    ]
                })
                .collect();
            Ok(to_csv(&headers, &rows))
        }
        other => Err(Kind::Custom(format!(
            "unsupported history export format '{other}' (expected json, jsonl, or csv)"
        ))),
    }
}

fn history_dedup_key(item: &HistoryItem) -> String {
    format!("{}:{}:{}:{}", item.business, item.oid, item.bvid, item.view_at)
}

/// 将历史记录去重追加到本地 JSONL 索引文件（`0600` 原子写入）。返回 `(added, total)`。
pub fn sync_history_jsonl(path: &Path, new_items: &[HistoryItem]) -> Result<(usize, usize)> {
    let mut existing = read_history_jsonl(path)?;
    let mut seen: HashSet<String> = existing.iter().map(history_dedup_key).collect();
    let mut added = 0usize;
    for item in new_items {
        if seen.insert(history_dedup_key(item)) {
            existing.push(item.clone());
            added += 1;
        }
    }
    existing.sort_by(|a, b| b.view_at.cmp(&a.view_at));
    let mut buf = String::new();
    for item in &existing {
        buf.push_str(&serde_json::to_string(item)?);
        buf.push('\n');
    }
    write_private_file(path, buf.as_bytes())?;
    Ok((added, existing.len()))
}

/// 读取本地历史 JSONL 索引。
pub fn read_history_jsonl(path: &Path) -> Result<Vec<HistoryItem>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let file = std::fs::File::open(path)?;
    let reader = BufReader::new(file);
    let mut items = Vec::new();
    for line in reader.lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(item) = serde_json::from_str::<HistoryItem>(trimmed) {
            items.push(item);
        }
    }
    Ok(items)
}

/// 在本地历史 JSONL 索引中按关键词做全文检索（匹配标题、UP主、BV 号、链接）。
pub fn search_history_jsonl(path: &Path, query: &str, limit: usize) -> Result<Vec<HistoryItem>> {
    let q = query.trim().to_ascii_lowercase();
    let items = read_history_jsonl(path)?;
    let matched: Vec<HistoryItem> = items
        .into_iter()
        .filter(|i| {
            if q.is_empty() {
                return true;
            }
            i.title.to_ascii_lowercase().contains(&q)
                || i.author_name.to_ascii_lowercase().contains(&q)
                || i.bvid.to_ascii_lowercase().contains(&q)
                || i.uri.to_ascii_lowercase().contains(&q)
        })
        .take(limit)
        .collect();
    Ok(matched)
}

// ============================================================================
// 稍后再看（Watchlater）
// ============================================================================

/// 稍后再看条目。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WatchlaterItem {
    pub aid: u64,
    pub bvid: String,
    pub title: String,
    pub author_name: String,
    pub duration: u64,
    pub progress: i64,
    pub add_at: u64,
}

/// 稍后再看 API 客户端。
pub struct WatchlaterApi<'a> {
    bili: &'a BiliBili,
    api: &'a str,
}

impl<'a> WatchlaterApi<'a> {
    pub fn new(bili: &'a BiliBili) -> Self {
        Self::with_host(bili, DEFAULT_API_HOST)
    }

    pub fn with_host(bili: &'a BiliBili, api: &'a str) -> Self {
        Self {
            bili,
            api: api.trim_end_matches('/'),
        }
    }

    pub async fn list(&self) -> Result<Vec<WatchlaterItem>> {
        let data = call_bili(
            self.bili
                .client
                .get(format!("{}/x/v2/history/toview/web", self.api)),
            DEFAULT_TIMEOUT,
            "list watchlater",
        )
        .await?;
        let list = data
            .get("list")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(list
            .iter()
            .map(|v| WatchlaterItem {
                aid: v.get("aid").and_then(Value::as_u64).unwrap_or(0),
                bvid: v
                    .get("bvid")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                title: v
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                author_name: v
                    .pointer("/owner/name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                duration: v.get("duration").and_then(Value::as_u64).unwrap_or(0),
                progress: v.get("progress").and_then(Value::as_i64).unwrap_or(0),
                add_at: v.get("add_at").and_then(Value::as_u64).unwrap_or(0),
            })
            .collect())
    }

    pub async fn add(&self, vid: &Vid, gate: WriteGate) -> Result<WriteOutcome<Value>> {
        if let Some(preview) = gate.check(
            "watchlater.add",
            vid.to_string(),
            json!({ "vid": vid.to_string() }),
            vec!["Adds video to Bilibili Watch Later list".to_string()],
        )? {
            return Ok(WriteOutcome::Preview(preview));
        }
        let csrf = require_csrf(self.bili)?;
        let form = match vid {
            Vid::Aid(aid) => vec![("aid", aid.to_string()), ("csrf", csrf)],
            Vid::Bvid(bvid) => vec![("bvid", bvid.clone()), ("csrf", csrf)],
        };
        call_bili(
            self.bili
                .client
                .post(format!("{}/x/v2/history/toview/add", self.api))
                .form(&form),
            DEFAULT_TIMEOUT,
            "add to watchlater",
        )
        .await?;
        Ok(WriteOutcome::Executed(
            json!({ "added": true, "vid": vid.to_string() }),
        ))
    }

    pub async fn remove(&self, vid: &Vid, gate: WriteGate) -> Result<WriteOutcome<Value>> {
        if let Some(preview) = gate.check(
            "watchlater.remove",
            vid.to_string(),
            json!({ "vid": vid.to_string() }),
            vec!["Removes video from Bilibili Watch Later list".to_string()],
        )? {
            return Ok(WriteOutcome::Preview(preview));
        }
        let aid = resolve_aid(self.bili, self.api, vid).await?;
        let csrf = require_csrf(self.bili)?;
        call_bili(
            self.bili
                .client
                .post(format!("{}/x/v2/history/toview/del", self.api))
                .form(&[("aid", aid.to_string()), ("csrf", csrf)]),
            DEFAULT_TIMEOUT,
            "remove from watchlater",
        )
        .await?;
        Ok(WriteOutcome::Executed(
            json!({ "removed": true, "aid": aid, "vid": vid.to_string() }),
        ))
    }

    pub async fn clear_viewed(&self, gate: WriteGate) -> Result<WriteOutcome<Value>> {
        if let Some(preview) = gate.check(
            "watchlater.clear_viewed",
            "toview",
            json!({ "viewed": true }),
            vec!["Removes all viewed videos from Bilibili Watch Later list".to_string()],
        )? {
            return Ok(WriteOutcome::Preview(preview));
        }
        let csrf = require_csrf(self.bili)?;
        call_bili(
            self.bili
                .client
                .post(format!("{}/x/v2/history/toview/del", self.api))
                .form(&[("viewed", "true".to_string()), ("csrf", csrf)]),
            DEFAULT_TIMEOUT,
            "clear viewed watchlater",
        )
        .await?;
        Ok(WriteOutcome::Executed(
            json!({ "cleared_viewed": true }),
        ))
    }
}

// ============================================================================
// 收藏夹（Favorite）
// ============================================================================

/// 收藏夹元信息。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FavoriteFolder {
    pub id: u64,
    pub fid: u64,
    pub mid: u64,
    pub title: String,
    pub media_count: u64,
    pub attr: u64,
}

/// 收藏夹内单个资源条目。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FavoriteItem {
    pub id: u64,
    pub bvid: String,
    pub title: String,
    pub intro: String,
    pub duration: u64,
    pub upper_name: String,
    pub upper_mid: u64,
    pub fav_time: u64,
    pub attr: u64,
}

/// 收藏夹内容页。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FavoriteItemsPage {
    pub media_id: u64,
    pub title: String,
    pub total: u64,
    pub has_more: bool,
    pub items: Vec<FavoriteItem>,
}

/// 收藏夹 API 客户端。
pub struct FavoriteApi<'a> {
    bili: &'a BiliBili,
    api: &'a str,
}

impl<'a> FavoriteApi<'a> {
    pub fn new(bili: &'a BiliBili) -> Self {
        Self::with_host(bili, DEFAULT_API_HOST)
    }

    pub fn with_host(bili: &'a BiliBili, api: &'a str) -> Self {
        Self {
            bili,
            api: api.trim_end_matches('/'),
        }
    }

    pub async fn list_folders(&self, up_mid: Option<u64>) -> Result<Vec<FavoriteFolder>> {
        let mid = match up_mid.or_else(|| current_uid(self.bili)) {
            Some(m) => m,
            None => {
                // 回退从 /x/web-interface/nav 获取当前账号 mid
                let nav = call_bili(
                    self.bili
                        .client
                        .get(format!("{}/x/web-interface/nav", self.api)),
                    DEFAULT_TIMEOUT,
                    "fetch nav mid for favorite folders",
                )
                .await?;
                nav.get("mid")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| Kind::Custom("could not determine user mid; pass --uid".into()))?
            }
        };
        let data = call_bili(
            self.bili
                .client
                .get(format!("{}/x/v3/fav/folder/created/list-all", self.api))
                .query(&[("up_mid", mid.to_string())]),
            DEFAULT_TIMEOUT,
            "list favorite folders",
        )
        .await?;
        let list = data
            .get("list")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(list
            .iter()
            .map(|v| FavoriteFolder {
                id: v.get("id").and_then(Value::as_u64).unwrap_or(0),
                fid: v.get("fid").and_then(Value::as_u64).unwrap_or(0),
                mid: v.get("mid").and_then(Value::as_u64).unwrap_or(mid),
                title: v
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                media_count: v.get("media_count").and_then(Value::as_u64).unwrap_or(0),
                attr: v.get("attr").and_then(Value::as_u64).unwrap_or(0),
            })
            .collect())
    }

    pub async fn list_items(
        &self,
        media_id: u64,
        keyword: Option<&str>,
        pn: u32,
        ps: u32,
    ) -> Result<FavoriteItemsPage> {
        let mut query = vec![
            ("media_id", media_id.to_string()),
            ("pn", pn.max(1).to_string()),
            ("ps", ps.clamp(1, 20).to_string()),
            ("platform", "web".to_string()),
        ];
        if let Some(kw) = keyword.map(str::trim).filter(|s| !s.is_empty()) {
            query.push(("keyword", kw.to_string()));
        }
        let data = call_bili(
            self.bili
                .client
                .get(format!("{}/x/v3/fav/resource/list", self.api))
                .query(&query),
            DEFAULT_TIMEOUT,
            "list favorite items",
        )
        .await?;
        let info = data.get("info").unwrap_or(&Value::Null);
        let medias = data
            .get("medias")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let items = medias
            .iter()
            .map(|v| FavoriteItem {
                id: v.get("id").and_then(Value::as_u64).unwrap_or(0),
                bvid: v
                    .get("bvid")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                title: v
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                intro: v
                    .get("intro")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                duration: v.get("duration").and_then(Value::as_u64).unwrap_or(0),
                upper_name: v
                    .pointer("/upper/name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                upper_mid: v
                    .pointer("/upper/mid")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                fav_time: v.get("fav_time").and_then(Value::as_u64).unwrap_or(0),
                attr: v.get("attr").and_then(Value::as_u64).unwrap_or(0),
            })
            .collect();
        Ok(FavoriteItemsPage {
            media_id,
            title: info
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            total: info
                .get("media_count")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            has_more: data
                .get("has_more")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            items,
        })
    }

    pub async fn create_folder(
        &self,
        title: &str,
        intro: &str,
        private: bool,
        gate: WriteGate,
    ) -> Result<WriteOutcome<Value>> {
        let privacy = if private { 1 } else { 0 };
        if let Some(preview) = gate.check(
            "favorite.create",
            title,
            json!({ "title": title, "intro": intro, "privacy": privacy }),
            vec!["Creates a new Bilibili favorite folder".to_string()],
        )? {
            return Ok(WriteOutcome::Preview(preview));
        }
        let csrf = require_csrf(self.bili)?;
        let data = call_bili(
            self.bili
                .client
                .post(format!("{}/x/v3/fav/folder/add", self.api))
                .form(&[
                    ("title", title.to_string()),
                    ("intro", intro.to_string()),
                    ("privacy", privacy.to_string()),
                    ("csrf", csrf),
                ]),
            DEFAULT_TIMEOUT,
            "create favorite folder",
        )
        .await?;
        Ok(WriteOutcome::Executed(data))
    }

    pub async fn edit_folder(
        &self,
        media_id: u64,
        title: &str,
        intro: &str,
        private: bool,
        gate: WriteGate,
    ) -> Result<WriteOutcome<Value>> {
        let privacy = if private { 1 } else { 0 };
        if let Some(preview) = gate.check(
            "favorite.edit",
            media_id.to_string(),
            json!({ "media_id": media_id, "title": title, "intro": intro, "privacy": privacy }),
            vec!["Updates Bilibili favorite folder metadata".to_string()],
        )? {
            return Ok(WriteOutcome::Preview(preview));
        }
        let csrf = require_csrf(self.bili)?;
        let data = call_bili(
            self.bili
                .client
                .post(format!("{}/x/v3/fav/folder/edit", self.api))
                .form(&[
                    ("media_id", media_id.to_string()),
                    ("title", title.to_string()),
                    ("intro", intro.to_string()),
                    ("privacy", privacy.to_string()),
                    ("csrf", csrf),
                ]),
            DEFAULT_TIMEOUT,
            "edit favorite folder",
        )
        .await?;
        Ok(WriteOutcome::Executed(data))
    }

    pub async fn delete_folder(
        &self,
        media_id: u64,
        gate: WriteGate,
    ) -> Result<WriteOutcome<Value>> {
        if let Some(preview) = gate.check(
            "favorite.delete",
            media_id.to_string(),
            json!({ "media_ids": media_id }),
            vec!["Permanently deletes favorite folder and removes its organization".to_string()],
        )? {
            return Ok(WriteOutcome::Preview(preview));
        }
        let csrf = require_csrf(self.bili)?;
        call_bili(
            self.bili
                .client
                .post(format!("{}/x/v3/fav/folder/del", self.api))
                .form(&[("media_ids", media_id.to_string()), ("csrf", csrf)]),
            DEFAULT_TIMEOUT,
            "delete favorite folder",
        )
        .await?;
        Ok(WriteOutcome::Executed(
            json!({ "deleted": true, "media_id": media_id }),
        ))
    }

    pub async fn deal_item(
        &self,
        vid: &Vid,
        add_media_ids: &[u64],
        del_media_ids: &[u64],
        gate: WriteGate,
    ) -> Result<WriteOutcome<Value>> {
        let add_str = join_ids(add_media_ids);
        let del_str = join_ids(del_media_ids);
        let action = if !add_media_ids.is_empty() && del_media_ids.is_empty() {
            "favorite.add"
        } else if add_media_ids.is_empty() && !del_media_ids.is_empty() {
            "favorite.remove"
        } else {
            "favorite.deal"
        };
        if let Some(preview) = gate.check(
            action,
            vid.to_string(),
            json!({
                "vid": vid.to_string(),
                "add_media_ids": add_media_ids,
                "del_media_ids": del_media_ids,
            }),
            vec!["Updates favorite folder memberships for video".to_string()],
        )? {
            return Ok(WriteOutcome::Preview(preview));
        }
        let aid = resolve_aid(self.bili, self.api, vid).await?;
        let csrf = require_csrf(self.bili)?;
        let data = call_bili(
            self.bili
                .client
                .post(format!("{}/x/v3/fav/resource/deal", self.api))
                .form(&[
                    ("rid", aid.to_string()),
                    ("type", "2".to_string()),
                    ("add_media_ids", add_str),
                    ("del_media_ids", del_str),
                    ("csrf", csrf),
                ]),
            DEFAULT_TIMEOUT,
            action,
        )
        .await?;
        Ok(WriteOutcome::Executed(
            json!({ "aid": aid, "result": data, "add_media_ids": add_media_ids, "del_media_ids": del_media_ids }),
        ))
    }

    pub async fn move_items(
        &self,
        src_media_id: u64,
        tar_media_id: u64,
        vids: &[Vid],
        gate: WriteGate,
    ) -> Result<WriteOutcome<Value>> {
        if let Some(preview) = gate.check(
            "favorite.move",
            format!("{src_media_id}->{tar_media_id}"),
            json!({
                "src_media_id": src_media_id,
                "tar_media_id": tar_media_id,
                "vids": vids.iter().map(ToString::to_string).collect::<Vec<_>>(),
            }),
            vec![format!(
                "Moves {} video(s) from folder {src_media_id} to {tar_media_id}",
                vids.len()
            )],
        )? {
            return Ok(WriteOutcome::Preview(preview));
        }
        let mut resources = Vec::with_capacity(vids.len());
        for vid in vids {
            let aid = resolve_aid(self.bili, self.api, vid).await?;
            resources.push(format!("{aid}:2"));
        }
        let csrf = require_csrf(self.bili)?;
        call_bili(
            self.bili
                .client
                .post(format!("{}/x/v3/fav/resource/move", self.api))
                .form(&[
                    ("src_media_id", src_media_id.to_string()),
                    ("tar_media_id", tar_media_id.to_string()),
                    ("resources", resources.join(",")),
                    ("platform", "web".to_string()),
                    ("csrf", csrf),
                ]),
            DEFAULT_TIMEOUT,
            "move favorite items",
        )
        .await?;
        Ok(WriteOutcome::Executed(json!({
            "moved": true,
            "src_media_id": src_media_id,
            "tar_media_id": tar_media_id,
            "resources": resources,
        })))
    }

    pub async fn clean_invalid(
        &self,
        media_id: u64,
        gate: WriteGate,
    ) -> Result<WriteOutcome<Value>> {
        if let Some(preview) = gate.check(
            "favorite.clean",
            media_id.to_string(),
            json!({ "media_id": media_id }),
            vec!["Removes invalid/deleted videos from favorite folder".to_string()],
        )? {
            return Ok(WriteOutcome::Preview(preview));
        }
        let csrf = require_csrf(self.bili)?;
        call_bili(
            self.bili
                .client
                .post(format!("{}/x/v3/fav/resource/clean", self.api))
                .form(&[("media_id", media_id.to_string()), ("csrf", csrf)]),
            DEFAULT_TIMEOUT,
            "clean invalid favorite items",
        )
        .await?;
        Ok(WriteOutcome::Executed(
            json!({ "cleaned": true, "media_id": media_id }),
        ))
    }
}

fn join_ids(ids: &[u64]) -> String {
    ids.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Bytes;
    use axum::extract::State;
    use axum::http::{Method, Uri};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    fn test_bili() -> BiliBili {
        BiliBili {
            client: reqwest::Client::new(),
            login_info: serde_json::from_value(json!({
                "cookie_info": {"cookies": [
                    {"name": "SESSDATA", "value": "sess"},
                    {"name": "bili_jct", "value": "csrf-123"},
                    {"name": "DedeUserID", "value": "42"}
                ]},
                "sso": [],
                "token_info": {
                    "access_token": "",
                    "expires_in": 0,
                    "mid": 42,
                    "refresh_token": ""
                },
                "platform": null
            }))
            .unwrap(),
        }
    }

    #[derive(Clone)]
    struct MockState {
        routes: Arc<HashMap<String, Value>>,
        hits: Arc<Mutex<Vec<(Method, String, String, String)>>>,
    }

    async fn mock_server(routes: Vec<(&str, Value)>) -> (String, Arc<Mutex<Vec<(Method, String, String, String)>>>) {
        async fn handler(
            State(st): State<MockState>,
            method: Method,
            uri: Uri,
            body: Bytes,
        ) -> axum::Json<Value> {
            let path = uri.path().to_string();
            let query = uri.query().unwrap_or("").to_string();
            let body_s = String::from_utf8_lossy(&body).to_string();
            st.hits.lock().unwrap().push((method, path.clone(), query, body_s));
            let resp = st
                .routes
                .get(&path)
                .cloned()
                .unwrap_or_else(|| json!({"code": -404, "message": "not found"}));
            axum::Json(resp)
        }
        let hits = Arc::new(Mutex::new(Vec::new()));
        let state = MockState {
            routes: Arc::new(routes.into_iter().map(|(k, v)| (k.to_string(), v)).collect()),
            hits: hits.clone(),
        };
        let app = Router::new().fallback(handler).with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (addr, hits)
    }

    #[test]
    fn csv_escape_handles_rfc4180_specials() {
        assert_eq!(csv_escape("plain"), "plain");
        assert_eq!(csv_escape("a,b"), "\"a,b\"");
        assert_eq!(csv_escape("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(csv_escape("line1\nline2"), "\"line1\nline2\"");
        let csv = to_csv(&["title", "note"], &[vec!["a,b".into(), "x\"y".into()]]);
        assert_eq!(csv, "title,note\r\n\"a,b\",\"x\"\"y\"\r\n");
    }

    #[test]
    fn write_gate_enforces_dry_run_and_confirmation() {
        let preview = WriteGate::preview_only()
            .check("favorite.delete", "123", json!({"id": 123}), vec!["del".into()])
            .unwrap()
            .unwrap();
        assert!(preview.dry_run);
        assert_eq!(preview.action, "favorite.delete");

        let err = WriteGate::unconfirmed()
            .check("favorite.delete", "123", json!({}), vec![])
            .unwrap_err();
        assert!(err.to_string().contains("--yes"));

        assert!(
            WriteGate::confirmed()
                .check("favorite.delete", "123", json!({}), vec![])
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn history_cursor_filters_and_local_jsonl_sync_search() {
        let (base, hits) = mock_server(vec![(
            "/x/web-interface/history/cursor",
            json!({
                "code": 0,
                "data": {
                    "cursor": { "max": 0, "view_at": 0, "business": "archive" },
                    "list": [
                        {
                            "title": "Rust 异步实战",
                            "author_name": "Alice",
                            "author_mid": 100,
                            "view_at": 1_700_000_000,
                            "progress": 120,
                            "duration": 600,
                            "history": { "business": "archive", "oid": 111, "bvid": "BV1aa" }
                        },
                        {
                            "title": "旧视频",
                            "author_name": "Bob",
                            "author_mid": 200,
                            "view_at": 1_600_000_000,
                            "progress": 10,
                            "duration": 200,
                            "history": { "business": "archive", "oid": 222, "bvid": "BV1bb" }
                        }
                    ]
                }
            }),
        )])
        .await;
        let bili = test_bili();
        let api = HistoryApi::with_host(&bili, &base);
        let items = api
            .fetch_history(HistoryKind::Video, Some(7), Some("rust"), 20, 1_700_086_400)
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].bvid, "BV1aa");
        assert_eq!(hits.lock().unwrap().len(), 1);

        let dir = tempfile::tempdir().unwrap();
        let idx = dir.path().join("library").join("history.jsonl");
        let (added1, total1) = sync_history_jsonl(&idx, &items).unwrap();
        assert_eq!((added1, total1), (1, 1));
        let (added2, total2) = sync_history_jsonl(&idx, &items).unwrap();
        assert_eq!((added2, total2), (0, 1));
        let found = search_history_jsonl(&idx, "alice", 10).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].title, "Rust 异步实战");
    }

    #[tokio::test]
    async fn watchlater_and_favorite_respect_dry_run_and_csrf() {
        let (base, hits) = mock_server(vec![
            ("/x/v2/history/toview/web", json!({"code": 0, "data": {"list": [{"aid": 7, "bvid": "BV17", "title": "Later", "owner": {"name": "UP"}, "duration": 30, "progress": 5, "add_at": 99}]}})),
            ("/x/v2/history/toview/add", json!({"code": 0, "data": null})),
            ("/x/v2/history/toview/del", json!({"code": 0, "data": null})),
            ("/x/v3/fav/folder/created/list-all", json!({"code": 0, "data": {"list": [{"id": 10, "fid": 1, "mid": 42, "title": "默认收藏夹", "media_count": 3, "attr": 0}]}})),
            ("/x/v3/fav/resource/move", json!({"code": 0, "data": null})),
            ("/x/web-interface/view", json!({"code": 0, "data": {"aid": 555, "bvid": "BV555"}})),
        ])
        .await;
        let bili = test_bili();
        let wl = WatchlaterApi::with_host(&bili, &base);
        let list = wl.list().await.unwrap();
        assert_eq!(list.len(), 1);

        let before = hits.lock().unwrap().len();
        let preview = wl.add(&Vid::Bvid("BV555".into()), WriteGate::preview_only()).await.unwrap();
        assert!(preview.is_preview());
        assert_eq!(hits.lock().unwrap().len(), before, "dry_run must not send network request");

        wl.clear_viewed(WriteGate::confirmed()).await.unwrap();
        let last = hits.lock().unwrap().last().unwrap().clone();
        assert_eq!(last.0, Method::POST);
        assert!(last.3.contains("viewed=true"));
        assert!(last.3.contains("csrf=csrf-123"));

        let fav = FavoriteApi::with_host(&bili, &base);
        let folders = fav.list_folders(None).await.unwrap();
        assert_eq!(folders[0].id, 10);
        fav.move_items(10, 20, &[Vid::Bvid("BV555".into())], WriteGate::confirmed())
            .await
            .unwrap();
        let mv = hits.lock().unwrap().last().unwrap().clone();
        assert_eq!(mv.1, "/x/v3/fav/resource/move");
        assert!(mv.3.contains("resources=555%3A2"));
        assert!(mv.3.contains("csrf=csrf-123"));
    }

    #[test]
    fn check_bili_envelope_maps_error_codes() {
        let mut v = json!({"code": -101, "message": "账号未登录"});
        let e101 = check_bili_envelope(&mut v, "op").unwrap_err().to_string();
        assert!(e101.starts_with("[AUTH_REQUIRED]"), "{e101}");
        assert!(e101.contains("-101"));
        let mut v = json!({"code": -111, "msg": "csrf expired"});
        let e111 = check_bili_envelope(&mut v, "op").unwrap_err().to_string();
        assert!(e111.starts_with("[AUTH_EXPIRED]"), "{e111}");
        let mut v = json!({"code": -403, "msg": "denied"});
        let e403 = check_bili_envelope(&mut v, "op").unwrap_err().to_string();
        assert!(e403.starts_with("[PERMISSION_DENIED]"), "{e403}");
        let mut v = json!({"code": -412, "message": "risk"});
        let e412 = check_bili_envelope(&mut v, "op").unwrap_err().to_string();
        assert!(e412.starts_with("[RATE_LIMITED]"), "{e412}");
        assert!(e412.contains("risk control"));
        let mut v = json!({"code": -509, "msg": "too fast"});
        let e509 = check_bili_envelope(&mut v, "op").unwrap_err().to_string();
        assert!(e509.starts_with("[RATE_LIMITED]"), "{e509}");
        let mut v = json!({"code": -404, "message": "missing"});
        let e404 = check_bili_envelope(&mut v, "op").unwrap_err().to_string();
        assert!(e404.starts_with("[NOT_FOUND]"), "{e404}");
        assert!(e404.contains("not found"));
        let mut v = json!({"code": 62002, "msg": "invisible"});
        let e62002 = check_bili_envelope(&mut v, "op").unwrap_err().to_string();
        assert!(e62002.starts_with("[NOT_FOUND]"), "{e62002}");
    }

    #[test]
    fn resolve_write_parent_handles_bare_filenames() {
        assert_eq!(resolve_write_parent(Path::new("out.json")), Path::new("."));
        assert_eq!(resolve_write_parent(Path::new("./out.json")), Path::new("."));
        assert_eq!(
            resolve_write_parent(Path::new("nested/dir/out.json")),
            Path::new("nested/dir")
        );
        // Also ensure write_private_file works directly on a subdir file and nested file.
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("plain.json");
        write_private_file(&target, b"{\"ok\":true}").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "{\"ok\":true}");
    }

    #[tokio::test]
    async fn call_bili_preserves_http_412_json_body_and_never_leaks_csrf_query() {
        async fn h() -> (axum::http::StatusCode, axum::Json<Value>) {
            (
                axum::http::StatusCode::PRECONDITION_FAILED,
                axum::Json(json!({"code": -412, "message": "request was banned"})),
            )
        }
        let app = Router::new().fallback(h);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let client = reqwest::Client::new();
        let err = call_bili(
            client
                .post(format!("{base}/x/dynamic/feed/create/dyn"))
                .query(&[("csrf", "SUPER_SECRET_JCT_TOKEN")]),
            DEFAULT_TIMEOUT,
            "post dynamic",
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.starts_with("[RATE_LIMITED]"), "{msg}");
        assert!(msg.contains("-412"), "{msg}");
        assert!(msg.contains("request was banned"), "{msg}");
        assert!(!msg.contains("SUPER_SECRET_JCT_TOKEN"), "CSRF leaked: {msg}");

        // Plain non-JSON 429 must still map to [RATE_LIMITED] without leaking URL query.
        async fn h429() -> (axum::http::StatusCode, &'static str) {
            (axum::http::StatusCode::TOO_MANY_REQUESTS, "slow down")
        }
        let app2 = Router::new().fallback(h429);
        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base2 = format!("http://{}", listener2.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener2, app2).await.unwrap() });
        let err2 = call_bili(
            client
                .post(format!("{base2}/x/dynamic/feed/operate/remove"))
                .query(&[("csrf", "ANOTHER_SECRET_JCT")]),
            DEFAULT_TIMEOUT,
            "delete dynamic",
        )
        .await
        .unwrap_err();
        let msg2 = err2.to_string();
        assert!(msg2.starts_with("[RATE_LIMITED]"), "{msg2}");
        assert!(msg2.contains("429"), "{msg2}");
        assert!(!msg2.contains("ANOTHER_SECRET_JCT"), "CSRF leaked: {msg2}");
    }

    #[tokio::test]
    async fn favorite_create_edit_delete_clean_and_items_keyword() {
        let (base, hits) = mock_server(vec![
            ("/x/v3/fav/resource/list", json!({
                "code": 0,
                "data": {
                    "info": {"title": "收藏夹A", "media_count": 1},
                    "has_more": false,
                    "medias": [{"id": 9, "bvid": "BV9", "title": "学习", "intro": "", "duration": 60, "upper": {"name": "T", "mid": 5}, "fav_time": 100, "attr": 0}]
                }
            })),
            ("/x/v3/fav/folder/add", json!({"code": 0, "data": {"id": 88}})),
            ("/x/v3/fav/folder/edit", json!({"code": 0, "data": {"id": 88}})),
            ("/x/v3/fav/folder/del", json!({"code": 0, "data": null})),
            ("/x/v3/fav/resource/clean", json!({"code": 0, "data": null})),
        ]).await;
        let bili = test_bili();
        let fav = FavoriteApi::with_host(&bili, &base);
        let page = fav.list_items(88, Some("学习"), 1, 20).await.unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.title, "收藏夹A");

        assert!(fav.delete_folder(88, WriteGate::preview_only()).await.unwrap().is_preview());
        fav.create_folder("新夹", "说明", true, WriteGate::confirmed()).await.unwrap();
        fav.edit_folder(88, "改名", "新说明", false, WriteGate::confirmed()).await.unwrap();
        fav.clean_invalid(88, WriteGate::confirmed()).await.unwrap();
        fav.delete_folder(88, WriteGate::confirmed()).await.unwrap();
        let paths: Vec<_> = hits.lock().unwrap().iter().map(|h| h.1.clone()).collect();
        assert!(paths.contains(&"/x/v3/fav/folder/add".to_string()));
        assert!(paths.contains(&"/x/v3/fav/folder/edit".to_string()));
        assert!(paths.contains(&"/x/v3/fav/resource/clean".to_string()));
        assert!(paths.contains(&"/x/v3/fav/folder/del".to_string()));
    }

    #[test]
    fn history_export_formats_csv_jsonl_json_and_rejects_unknown() {
        let items = vec![HistoryItem {
            title: "标题, \"引号\"".into(),
            business: "archive".into(),
            oid: 1,
            bvid: "BV1".into(),
            author_name: "UP".into(),
            author_mid: 2,
            view_at: 10,
            progress: 5,
            duration: 100,
            cover: String::new(),
            uri: "https://www.bilibili.com/video/BV1".into(),
        }];
        assert!(format_history_export(&items, "json").unwrap().contains("BV1"));
        assert_eq!(format_history_export(&items, "jsonl").unwrap().lines().count(), 1);
        assert!(format_history_export(&items, "csv").unwrap().contains("\"标题, \"\"引号\"\"\""));
        assert!(format_history_export(&items, "yaml").is_err());
    }
}
