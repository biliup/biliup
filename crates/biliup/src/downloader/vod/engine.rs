use super::muxer::{
    is_isobmff_file, mux_isobmff_tracks_with_segments, normalize_single_fmp4,
};
use super::types::{
    CancelToken, ExternalMuxHook, ProgressCallback, VodDownloadOptions, VodDownloadResult,
    VodError, VodFormat, VodProgress, VodResult, VodStage, VodStreamKind,
    parse_hls_master_qualities, validate_vod_url,
};
use futures::stream::{self, StreamExt};
use reqwest::header::{CONTENT_RANGE, HeaderMap, HeaderName, HeaderValue, RANGE};
use reqwest::{Client, Response, StatusCode};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const COPY_BUF_SIZE: usize = 64 * 1024;
const MAX_PLAYLIST_BYTES: usize = 16 * 1024 * 1024;
const MAX_FORWARD_CONTINUATIONS: usize = 100_000;
const MAX_MIDSTREAM_RESUMES: usize = 64;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(120);
const BASE_RETRY_BACKOFF: Duration = Duration::from_millis(200);
const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(5);

static TMP_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Downloads a selected `VodFormat` (Progressive, DASH with in-process muxing, or HLS)
/// to `options.output_path`.
pub async fn download_format(
    client: &Client,
    format: &VodFormat,
    options: VodDownloadOptions,
) -> VodResult<VodDownloadResult> {
    if options.cancel.is_cancelled() {
        return Err(VodError::Cancelled);
    }

    ensure_parent_dir(&options.output_path).await?;
    let headers = build_header_map(&format.headers);
    let max_retries = options.max_retries.max(1);

    match &format.kind {
        VodStreamKind::Progressive { url, backup_urls } => {
            let candidates = build_candidates(url, backup_urls);
            let part_path = part_path_for(&options.output_path, url);
            let bytes = download_file_resumable(
                client,
                &candidates,
                &headers,
                &part_path,
                VodStage::DownloadingVideo,
                0,
                None,
                &options.cancel,
                options.on_progress.as_ref(),
                max_retries,
            )
            .await?;

            atomic_rename(&part_path, &options.output_path).await?;
            emit_progress(
                options.on_progress.as_ref(),
                VodProgress {
                    stage: VodStage::Completed,
                    downloaded_bytes: bytes,
                    total_bytes: Some(bytes),
                    speed_bytes_per_sec: 0,
                    segments_done: None,
                    segments_total: None,
                },
            );
            Ok(VodDownloadResult {
                output_path: options.output_path,
                bytes_written: bytes,
                muxed_in_process: false,
            })
        }
        VodStreamKind::Dash {
            video_url,
            video_backup_urls,
            audio_url,
            audio_backup_urls,
        } => {
            let video_candidates = build_candidates(video_url, video_backup_urls);
            let Some(aud_url) = audio_url.as_deref() else {
                let part_path = part_path_for(&options.output_path, video_url);
                let bytes = download_file_resumable(
                    client,
                    &video_candidates,
                    &headers,
                    &part_path,
                    VodStage::DownloadingVideo,
                    0,
                    None,
                    &options.cancel,
                    options.on_progress.as_ref(),
                    max_retries,
                )
                .await?;
                atomic_rename(&part_path, &options.output_path).await?;
                emit_progress(
                    options.on_progress.as_ref(),
                    VodProgress {
                        stage: VodStage::Completed,
                        downloaded_bytes: bytes,
                        total_bytes: Some(bytes),
                        speed_bytes_per_sec: 0,
                        segments_done: None,
                        segments_total: None,
                    },
                );
                return Ok(VodDownloadResult {
                    output_path: options.output_path,
                    bytes_written: bytes,
                    muxed_in_process: false,
                });
            };

            let audio_candidates = build_candidates(aud_url, audio_backup_urls);
            let video_part = sibling_part_path(&options.output_path, video_url, "video.part");
            let audio_part = sibling_part_path(&options.output_path, aud_url, "audio.part");

            let video_bytes = match download_file_resumable(
                client,
                &video_candidates,
                &headers,
                &video_part,
                VodStage::DownloadingVideo,
                0,
                None,
                &options.cancel,
                options.on_progress.as_ref(),
                max_retries,
            )
            .await
            {
                Ok(n) => n,
                Err(e) => {
                    if matches!(e, VodError::Cancelled) {
                        cleanup_files(&[&video_part, &audio_part]).await;
                    }
                    return Err(e);
                }
            };

            let audio_bytes = match download_file_resumable(
                client,
                &audio_candidates,
                &headers,
                &audio_part,
                VodStage::DownloadingAudio,
                video_bytes,
                Some(video_bytes),
                &options.cancel,
                options.on_progress.as_ref(),
                max_retries,
            )
            .await
            {
                Ok(n) => n,
                Err(e) => {
                    if matches!(e, VodError::Cancelled) {
                        cleanup_files(&[&video_part, &audio_part]).await;
                    }
                    return Err(e);
                }
            };

            if options.cancel.is_cancelled() {
                cleanup_files(&[&video_part, &audio_part]).await;
                return Err(VodError::Cancelled);
            }

            let total_dl = video_bytes.saturating_add(audio_bytes);
            emit_progress(
                options.on_progress.as_ref(),
                VodProgress {
                    stage: VodStage::Muxing,
                    downloaded_bytes: total_dl,
                    total_bytes: Some(total_dl),
                    speed_bytes_per_sec: 0,
                    segments_done: None,
                    segments_total: None,
                },
            );

            let mux_res = mux_video_and_audio(
                &video_part,
                &audio_part,
                &options.output_path,
                &[],
                &[],
                options.external_mux.as_ref(),
                &options.cancel,
            )
            .await;

            // Always remove intermediate .part files after muxing completes or fatally fails.
            cleanup_files(&[&video_part, &audio_part]).await;

            let muxed_in_process = mux_res?;
            let bytes_written = tokio::fs::metadata(&options.output_path)
                .await
                .map(|m| m.len())
                .unwrap_or(total_dl);
            emit_progress(
                options.on_progress.as_ref(),
                VodProgress {
                    stage: VodStage::Completed,
                    downloaded_bytes: bytes_written,
                    total_bytes: Some(bytes_written),
                    speed_bytes_per_sec: 0,
                    segments_done: None,
                    segments_total: None,
                },
            );
            Ok(VodDownloadResult {
                output_path: options.output_path,
                bytes_written,
                muxed_in_process,
            })
        }
        VodStreamKind::Hls {
            manifest_url,
            audio_manifest_url,
        } => {
            download_hls(
                client,
                manifest_url,
                audio_manifest_url.as_deref(),
                &format.headers,
                &headers,
                &options,
                max_retries,
            )
            .await
        }
    }
}

async fn ensure_parent_dir(path: &Path) -> VodResult<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent).await?;
    }
    Ok(())
}

/// Deterministic 12-hex-char FNV-1a hash of a URL so resumable `.part` paths are stable
/// across retries of the same quality/URL while never colliding or splicing different qualities.
fn short_url_hash(url: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in url.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")[..12].to_string()
}

fn safe_file_name(output_path: &Path) -> &str {
    output_path
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("vod")
}

fn part_path_for(output_path: &Path, primary_url: &str) -> PathBuf {
    let file_name = safe_file_name(output_path);
    let hash = short_url_hash(primary_url);
    let name = format!(".{file_name}.{hash}.part");
    match output_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(name),
        _ => PathBuf::from(name),
    }
}

fn sibling_part_path(output_path: &Path, primary_url: &str, suffix: &str) -> PathBuf {
    let file_name = safe_file_name(output_path);
    let hash = short_url_hash(primary_url);
    let name = format!(".{file_name}.{hash}.{suffix}");
    match output_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(name),
        _ => PathBuf::from(name),
    }
}

fn unique_hls_part_path(output_path: &Path, label: &str) -> PathBuf {
    let seq = TMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name = safe_file_name(output_path);
    let name = format!(".{file_name}.{label}.{pid}.{seq}.hls.part");
    match output_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(name),
        _ => PathBuf::from(name),
    }
}

fn sibling_hls_temp_dir(output_path: &Path, label: &str) -> PathBuf {
    let seq = TMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name = safe_file_name(output_path);
    let name = format!(".vod_hls_{file_name}_{label}_{pid}_{seq}");
    match output_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(name),
        _ => PathBuf::from(name),
    }
}

struct TempDirGuard {
    path: PathBuf,
    active: bool,
}

impl TempDirGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, active: true }
    }

    fn defuse(&mut self) {
        self.active = false;
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

struct TempFilesGuard {
    paths: Vec<PathBuf>,
    active: bool,
}

impl TempFilesGuard {
    fn new(paths: Vec<PathBuf>) -> Self {
        Self {
            paths,
            active: true,
        }
    }

    fn defuse(&mut self) {
        self.active = false;
    }
}

impl Drop for TempFilesGuard {
    fn drop(&mut self) {
        if self.active {
            for p in &self.paths {
                let _ = std::fs::remove_file(p);
            }
        }
    }
}

async fn remove_dir_all_with_retry(dir: &Path) {
    for attempt in 0..6 {
        match tokio::fs::remove_dir_all(dir).await {
            Ok(()) => return,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) if attempt < 5 => {
                tokio::time::sleep(Duration::from_millis(20 * (attempt as u64 + 1))).await;
            }
            Err(_) => return,
        }
    }
}

async fn atomic_rename(from: &Path, to: &Path) -> VodResult<()> {
    tokio::fs::rename(from, to).await?;
    Ok(())
}

async fn cleanup_files(paths: &[&Path]) {
    for p in paths {
        let _ = tokio::fs::remove_file(p).await;
    }
}

fn build_candidates(primary: &str, backups: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(1 + backups.len());
    out.push(primary.to_string());
    for b in backups {
        if !b.is_empty() && !out.contains(b) {
            out.push(b.clone());
        }
    }
    out
}

fn build_header_map(raw: &HashMap<String, String>) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (k, v) in raw {
        let name = k.trim();
        let val = v.trim();
        if name.is_empty() || val.is_empty() {
            continue;
        }
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(val),
        ) {
            map.insert(hn, hv);
        }
    }
    map
}

fn emit_progress(cb: Option<&ProgressCallback>, progress: VodProgress) {
    if let Some(callback) = cb {
        callback(progress);
    }
}

fn retry_backoff(attempt: usize) -> Duration {
    let shift = attempt.min(5) as u32;
    let ms = BASE_RETRY_BACKOFF
        .as_millis()
        .saturating_mul(1u128 << shift);
    Duration::from_millis(ms.min(MAX_RETRY_BACKOFF.as_millis()) as u64)
}

async fn sleep_cancellable(duration: Duration, cancel: &CancelToken) -> VodResult<()> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(VodError::Cancelled),
        _ = tokio::time::sleep(duration) => Ok(()),
    }
}

async fn send_cancellable(
    builder: reqwest::RequestBuilder,
    cancel: &CancelToken,
) -> VodResult<Response> {
    let resp = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(VodError::Cancelled),
        res = builder.send() => res?,
    };
    validate_vod_url(resp.url().as_str())?;
    Ok(resp)
}

struct SpeedMeter {
    last_time: Instant,
    last_bytes: u64,
    smoothed_bps: f64,
    last_emit: Instant,
}

impl SpeedMeter {
    fn new(initial_bytes: u64) -> Self {
        let now = Instant::now();
        Self {
            last_time: now,
            last_bytes: initial_bytes,
            smoothed_bps: 0.0,
            last_emit: now,
        }
    }

    fn record_sample(&mut self, current_bytes: u64, force: bool) {
        let now = Instant::now();
        let dt = now.duration_since(self.last_time).as_secs_f64();
        if dt >= 0.05 || force {
            let db = current_bytes.saturating_sub(self.last_bytes) as f64;
            if dt > 0.001 {
                let inst = db / dt;
                if self.smoothed_bps <= 0.0 {
                    self.smoothed_bps = inst;
                } else {
                    self.smoothed_bps = self.smoothed_bps * 0.7 + inst * 0.3;
                }
            }
            self.last_time = now;
            self.last_bytes = current_bytes;
        }
    }

    fn update(&mut self, current_bytes: u64, force: bool) -> Option<u64> {
        self.record_sample(current_bytes, force);
        let now = Instant::now();
        if force || now.duration_since(self.last_emit) >= PROGRESS_INTERVAL {
            self.last_emit = now;
            Some(self.smoothed_bps.max(0.0) as u64)
        } else {
            None
        }
    }

    /// Updates smoothed speed and always returns the latest smoothed speed (preserving the
    /// previous speed rather than flickering to `0` when updates arrive `< PROGRESS_INTERVAL` apart).
    fn update_preserving_last(&mut self, current_bytes: u64, force: bool) -> u64 {
        self.record_sample(current_bytes, force);
        self.last_emit = Instant::now();
        self.smoothed_bps.max(0.0) as u64
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParsedContentRange {
    start: Option<u64>,
    end: Option<u64>,
    total: Option<u64>,
}

/// Parses RFC 9110 `Content-Range` with case-insensitive `bytes` unit.
/// Supports `bytes START-END/TOTAL`, `bytes START-END/*`, and `bytes */TOTAL`.
fn parse_content_range(header_val: &str) -> Option<ParsedContentRange> {
    let trimmed = header_val.trim();
    if trimmed.len() < 6 || !trimmed[..5].eq_ignore_ascii_case("bytes") {
        return None;
    }
    let after_unit = &trimmed[5..];
    if !after_unit.starts_with(|c: char| c.is_ascii_whitespace()) {
        return None;
    }
    let rest = after_unit.trim_start();
    let (range_part, total_part) = rest.split_once('/')?;
    let total_trim = total_part.trim();
    let total = if total_trim == "*" {
        None
    } else {
        Some(total_trim.parse::<u64>().ok()?)
    };
    let range_trim = range_part.trim();
    let (start, end) = if range_trim == "*" {
        (None, None)
    } else {
        let (s, e) = range_trim.split_once('-')?;
        let start = s.trim().parse::<u64>().ok()?;
        let end = e.trim().parse::<u64>().ok()?;
        if end < start {
            return None;
        }
        if let Some(t) = total
            && end >= t
        {
            return None;
        }
        (Some(start), Some(end))
    };
    Some(ParsedContentRange { start, end, total })
}

#[allow(clippy::too_many_arguments)]
async fn download_file_resumable(
    client: &Client,
    candidates: &[String],
    headers: &HeaderMap,
    part_path: &Path,
    stage: VodStage,
    progress_offset: u64,
    known_prev_total: Option<u64>,
    cancel: &CancelToken,
    on_progress: Option<&ProgressCallback>,
    max_retries: usize,
) -> VodResult<u64> {
    if candidates.is_empty() {
        return Err(VodError::UnsupportedUrl("下载地址列表为空".into()));
    }

    let initial_len = tokio::fs::metadata(part_path)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    let mut meter = SpeedMeter::new(initial_len);
    let mut last_err: Option<VodError> = None;

    for round in 0..max_retries {
        if cancel.is_cancelled() {
            return Err(VodError::Cancelled);
        }

        let mut any_valid_url = false;

        for url in candidates {
            if cancel.is_cancelled() {
                return Err(VodError::Cancelled);
            }
            if let Err(e) = validate_vod_url(url) {
                last_err = Some(e);
                continue;
            }
            any_valid_url = true;

            let mut same_url_reset_done = false;
            let mut forward_continuations = 0usize;
            let mut midstream_resumes = 0usize;

            loop {
                if cancel.is_cancelled() {
                    return Err(VodError::Cancelled);
                }

                // Always re-sync existing_len from disk before requesting or appending.
                let mut existing_len = tokio::fs::metadata(part_path)
                    .await
                    .map(|m| m.len())
                    .unwrap_or(0);

                let mut req_headers = headers.clone();
                if existing_len > 0 {
                    if let Ok(hv) = HeaderValue::from_str(&format!("bytes={existing_len}-")) {
                        req_headers.insert(RANGE, hv);
                    }
                } else {
                    req_headers.remove(RANGE);
                }
                let req = client.get(url.as_str()).headers(req_headers);

                let resp = match send_cancellable(req, cancel).await {
                    Ok(r) => r,
                    Err(VodError::Cancelled) => return Err(VodError::Cancelled),
                    Err(e) => {
                        last_err = Some(e);
                        break;
                    }
                };

                let status = resp.status();
                let resp_content_len = resp.content_length();
                let content_range = resp
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);

                let (file, total_for_this_file, chunk_expected_len) = match status {
                    StatusCode::PARTIAL_CONTENT if existing_len > 0 => {
                        let parsed_cr = content_range.as_deref().and_then(parse_content_range);
                        match parsed_cr {
                            Some(cr) if cr.start == Some(existing_len) => {
                                let range_len = cr
                                    .end
                                    .and_then(|e| e.checked_sub(existing_len))
                                    .and_then(|d| d.checked_add(1));
                                let total = cr.total.or_else(|| {
                                    resp_content_len.map(|len| existing_len.saturating_add(len))
                                });
                                let file = tokio::fs::OpenOptions::new()
                                    .create(true)
                                    .append(true)
                                    .open(part_path)
                                    .await?;
                                (file, total, range_len.or(resp_content_len))
                            }
                            other => {
                                // Missing, unparseable, or mismatched Content-Range start:
                                // NEVER blindly append! Reset .part and retry same URL once immediately.
                                let _ = tokio::fs::remove_file(part_path).await;
                                meter = SpeedMeter::new(0);
                                last_err = Some(VodError::custom(format!(
                                    "服务器返回了无效或不匹配的 Content-Range（期望起始 {existing_len}，实际 {other:?}）"
                                )));
                                if !same_url_reset_done {
                                    same_url_reset_done = true;
                                    continue;
                                }
                                break;
                            }
                        }
                    }
                    StatusCode::PARTIAL_CONTENT => {
                        // existing_len == 0 but server responded 206 (e.g. capped partial chunk):
                        // require Content-Range start == 0 and use cr.total as overall file length!
                        let parsed_cr = content_range.as_deref().and_then(parse_content_range);
                        match parsed_cr {
                            Some(cr) if cr.start == Some(0) => {
                                let range_len = cr.end.and_then(|e| e.checked_add(1));
                                let total = cr.total.or(resp_content_len);
                                meter = SpeedMeter::new(0);
                                let file = tokio::fs::File::create(part_path).await?;
                                (file, total, range_len.or(resp_content_len))
                            }
                            other => {
                                last_err = Some(VodError::custom(format!(
                                    "首次请求收到无效 206 Content-Range: {other:?}"
                                )));
                                break;
                            }
                        }
                    }
                    StatusCode::OK => {
                        // Server ignored Range or starting fresh.
                        existing_len = 0;
                        meter = SpeedMeter::new(0);
                        let file = tokio::fs::File::create(part_path).await?;
                        (file, resp_content_len, resp_content_len)
                    }
                    StatusCode::RANGE_NOT_SATISFIABLE => {
                        let parsed_cr = content_range.as_deref().and_then(parse_content_range);
                        if let Some(total) = parsed_cr.and_then(|cr| cr.total)
                            && total > 0
                            && existing_len == total
                        {
                            // Already completely downloaded.
                            let combined_total = known_prev_total
                                .map(|p| p.saturating_add(total))
                                .or(if progress_offset == 0 {
                                    Some(total)
                                } else {
                                    None
                                });
                            emit_progress(
                                on_progress,
                                VodProgress {
                                    stage,
                                    downloaded_bytes: progress_offset.saturating_add(existing_len),
                                    total_bytes: combined_total,
                                    speed_bytes_per_sec: 0,
                                    segments_done: None,
                                    segments_total: None,
                                },
                            );
                            return Ok(existing_len);
                        }
                        // Stale/oversized .part file; reset and retry same URL immediately once.
                        let _ = tokio::fs::remove_file(part_path).await;
                        meter = SpeedMeter::new(0);
                        last_err = Some(VodError::custom("Range 请求无效，准备重新下载"));
                        if !same_url_reset_done {
                            same_url_reset_done = true;
                            continue;
                        }
                        break;
                    }
                    code => {
                        last_err = Some(VodError::custom(format!("HTTP 下载失败: {code} ({url})")));
                        break;
                    }
                };

                let mut writer = tokio::io::BufWriter::with_capacity(COPY_BUF_SIZE, file);
                let mut stream = resp.bytes_stream();
                let mut stream_err: Option<VodError> = None;
                let mut bytes_this_resp = 0u64;

                let combined_total = total_for_this_file.and_then(|t| {
                    if progress_offset == 0 {
                        Some(t)
                    } else {
                        known_prev_total.map(|p| p.saturating_add(t))
                    }
                });

                loop {
                    let next_chunk = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            let _ = writer.flush().await;
                            return Err(VodError::Cancelled);
                        }
                        item = stream.next() => item,
                    };
                    match next_chunk {
                        Some(Ok(chunk)) => {
                            writer.write_all(&chunk).await?;
                            let n = chunk.len() as u64;
                            bytes_this_resp = bytes_this_resp.saturating_add(n);
                            existing_len = existing_len.saturating_add(n);
                            if let Some(speed) = meter.update(existing_len, false) {
                                emit_progress(
                                    on_progress,
                                    VodProgress {
                                        stage,
                                        downloaded_bytes: progress_offset
                                            .saturating_add(existing_len),
                                        total_bytes: combined_total,
                                        speed_bytes_per_sec: speed,
                                        segments_done: None,
                                        segments_total: None,
                                    },
                                );
                            }
                        }
                        Some(Err(e)) => {
                            stream_err = Some(VodError::Reqwest(e));
                            break;
                        }
                        None => break,
                    }
                }

                writer.flush().await?;
                drop(writer);

                if let Some(expected_total) = total_for_this_file
                    && existing_len > expected_total
                {
                    // Downloaded more bytes than expected total (corrupt / mismatched size).
                    let _ = tokio::fs::remove_file(part_path).await;
                    meter = SpeedMeter::new(0);
                    last_err = Some(VodError::custom(format!(
                        "下载文件大小超出预期（已写入 {existing_len} / 预期 {expected_total} 字节）"
                    )));
                    break;
                }

                if let Some(err) = stream_err {
                    last_err = Some(err);
                    // If we made forward progress mid-stream, resume on the same URL without burning outer retries.
                    if bytes_this_resp > 0 && midstream_resumes < MAX_MIDSTREAM_RESUMES {
                        midstream_resumes += 1;
                        sleep_cancellable(retry_backoff(midstream_resumes.min(3)), cancel).await?;
                        continue;
                    }
                    break;
                }

                if let Some(chunk_exp) = chunk_expected_len
                    && bytes_this_resp != chunk_exp
                {
                    last_err = Some(VodError::custom(format!(
                        "响应分块长度不匹配（收到 {bytes_this_resp} / 期望 {chunk_exp} 字节）"
                    )));
                    if bytes_this_resp > 0 && midstream_resumes < MAX_MIDSTREAM_RESUMES {
                        midstream_resumes += 1;
                        sleep_cancellable(retry_backoff(midstream_resumes.min(3)), cancel).await?;
                        continue;
                    }
                    break;
                }

                if let Some(expected_total) = total_for_this_file
                    && existing_len < expected_total
                {
                    // Clean EOF on a capped 206 chunk (or short read) with forward progress:
                    // continue fetching the next byte range immediately without burning max_retries.
                    if bytes_this_resp > 0 && forward_continuations < MAX_FORWARD_CONTINUATIONS {
                        forward_continuations += 1;
                        continue;
                    }
                    last_err = Some(VodError::custom(format!(
                        "连接提前结束（已下载 {existing_len} / {expected_total} 字节）"
                    )));
                    break;
                }

                let speed = meter.update(existing_len, true).unwrap_or(0);
                emit_progress(
                    on_progress,
                    VodProgress {
                        stage,
                        downloaded_bytes: progress_offset.saturating_add(existing_len),
                        total_bytes: combined_total
                            .or(Some(progress_offset.saturating_add(existing_len))),
                        speed_bytes_per_sec: speed,
                        segments_done: None,
                        segments_total: None,
                    },
                );
                return Ok(existing_len);
            }
        }

        if !any_valid_url {
            break;
        }

        if round + 1 < max_retries {
            sleep_cancellable(retry_backoff(round), cancel).await?;
        }
    }

    Err(last_err.unwrap_or_else(|| VodError::custom("下载失败：已达到最大重试次数")))
}

async fn mux_video_and_audio(
    video_part: &Path,
    audio_part: &Path,
    output_path: &Path,
    video_seg_offsets: &[u64],
    audio_seg_offsets: &[u64],
    external_mux: Option<&ExternalMuxHook>,
    cancel: &CancelToken,
) -> VodResult<bool> {
    if cancel.is_cancelled() {
        return Err(VodError::Cancelled);
    }
    let v_check = video_part.to_path_buf();
    let a_check = audio_part.to_path_buf();
    let both_isobmff = tokio::task::spawn_blocking(move || {
        is_isobmff_file(&v_check) && is_isobmff_file(&a_check)
    })
    .await
    .map_err(|e| VodError::Mux(format!("检测容器格式任务失败: {e}")))?;

    if both_isobmff {
        let v_path = video_part.to_path_buf();
        let a_path = audio_part.to_path_buf();
        let o_path = output_path.to_path_buf();
        let v_offs = video_seg_offsets.to_vec();
        let a_offs = audio_seg_offsets.to_vec();
        let cancel_clone = cancel.clone();
        let pure_res = tokio::task::spawn_blocking(move || {
            mux_isobmff_tracks_with_segments(
                &v_path,
                &a_path,
                &o_path,
                &v_offs,
                &a_offs,
                &cancel_clone,
            )
        })
        .await
        .map_err(|e| VodError::Mux(format!("本地 MP4 封装线程异常: {e}")))?;

        match pure_res {
            Ok(()) => return Ok(true),
            Err(VodError::Cancelled) => return Err(VodError::Cancelled),
            Err(mux_err) => {
                if cancel.is_cancelled() {
                    return Err(VodError::Cancelled);
                }
                if let Some(hook) = external_mux {
                    hook(
                        video_part.to_path_buf(),
                        Some(audio_part.to_path_buf()),
                        output_path.to_path_buf(),
                    )
                    .await?;
                    return Ok(false);
                }
                return Err(mux_err);
            }
        }
    }

    if let Some(hook) = external_mux {
        if cancel.is_cancelled() {
            return Err(VodError::Cancelled);
        }
        hook(
            video_part.to_path_buf(),
            Some(audio_part.to_path_buf()),
            output_path.to_path_buf(),
        )
        .await?;
        return Ok(false);
    }

    Err(VodError::Mux(
        "当前视频/音频并非 ISO-BMFF (MP4/fMP4) 容器（例如 WebM VP9+Opus），无法在无 FFmpeg 环境下本地封装，请选择 MP4/AVC/HEVC 清晰度或安装 FFmpeg".into(),
    ))
}

// ============================================================================
// HLS Download & Assembly
// ============================================================================

#[derive(Debug, Clone)]
struct HlsSegment {
    url: String,
    byte_range: Option<(u64, u64)>, // (start, end inclusive)
}

#[derive(Debug, Clone)]
struct HlsMediaPlaylist {
    init_segment: Option<HlsSegment>,
    segments: Vec<HlsSegment>,
}

async fn download_hls(
    client: &Client,
    manifest_url: &str,
    audio_manifest_url: Option<&str>,
    raw_headers: &HashMap<String, String>,
    headers: &HeaderMap,
    options: &VodDownloadOptions,
    max_retries: usize,
) -> VodResult<VodDownloadResult> {
    let (video_playlist_url, video_manifest_text) =
        fetch_text_cancellable(client, manifest_url, headers, &options.cancel, max_retries).await?;

    let is_master_playlist = video_manifest_text
        .lines()
        .any(|l| l.trim_start().starts_with("#EXT-X-STREAM-INF:"));

    let (resolved_video_url, resolved_video_text, resolved_audio_url) = if is_master_playlist {
        let variants = parse_hls_master_qualities(
            &video_playlist_url,
            &video_manifest_text,
            raw_headers,
        );
        let best = variants
            .into_iter()
            .next()
            .ok_or_else(|| VodError::custom("HLS 主播放列表不包含任何可用清晰度"))?;
        let (v_url, v_aud) = match best.kind {
            VodStreamKind::Hls {
                manifest_url,
                audio_manifest_url,
            } => (manifest_url, audio_manifest_url),
            _ => {
                return Err(VodError::custom("HLS 主播放列表解析出非 HLS 条目"));
            }
        };
        let (final_url, text) =
            fetch_text_cancellable(client, &v_url, headers, &options.cancel, max_retries).await?;
        let final_aud = audio_manifest_url.map(str::to_string).or(v_aud);
        (final_url, text, final_aud)
    } else {
        (
            video_playlist_url,
            video_manifest_text,
            audio_manifest_url.map(str::to_string),
        )
    };

    let video_pl = parse_hls_media_playlist(&resolved_video_url, &resolved_video_text)?;
    let video_part = unique_hls_part_path(&options.output_path, "video");
    let audio_part = unique_hls_part_path(&options.output_path, "audio");
    let video_seg_dir = sibling_hls_temp_dir(&options.output_path, "video");
    let audio_seg_dir = sibling_hls_temp_dir(&options.output_path, "audio");

    // RAII guard ensures intermediate HLS part files are NEVER leaked on any error/cancel/panic.
    let mut parts_guard = TempFilesGuard::new(vec![video_part.clone(), audio_part.clone()]);

    let (video_bytes, video_seg_offsets) = download_hls_playlist_to_file(
        client,
        &video_pl,
        headers,
        &video_seg_dir,
        &video_part,
        0,
        options,
        max_retries,
    )
    .await?;

    if let Some(aud_url) = resolved_audio_url {
        let (final_aud_url, aud_text) =
            fetch_text_cancellable(client, &aud_url, headers, &options.cancel, max_retries).await?;
        let audio_pl = parse_hls_media_playlist(&final_aud_url, &aud_text)?;
        let (audio_bytes, audio_seg_offsets) = download_hls_playlist_to_file(
            client,
            &audio_pl,
            headers,
            &audio_seg_dir,
            &audio_part,
            video_bytes,
            options,
            max_retries,
        )
        .await?;

        if options.cancel.is_cancelled() {
            return Err(VodError::Cancelled);
        }

        let total_dl = video_bytes.saturating_add(audio_bytes);
        emit_progress(
            options.on_progress.as_ref(),
            VodProgress {
                stage: VodStage::Muxing,
                downloaded_bytes: total_dl,
                total_bytes: Some(total_dl),
                speed_bytes_per_sec: 0,
                segments_done: None,
                segments_total: None,
            },
        );

        let muxed_in_process = mux_video_and_audio(
            &video_part,
            &audio_part,
            &options.output_path,
            &video_seg_offsets,
            &audio_seg_offsets,
            options.external_mux.as_ref(),
            &options.cancel,
        )
        .await?;

        cleanup_files(&[&video_part, &audio_part]).await;
        parts_guard.defuse();

        let bytes_written = tokio::fs::metadata(&options.output_path)
            .await
            .map(|m| m.len())
            .unwrap_or(total_dl);
        emit_progress(
            options.on_progress.as_ref(),
            VodProgress {
                stage: VodStage::Completed,
                downloaded_bytes: bytes_written,
                total_bytes: Some(bytes_written),
                speed_bytes_per_sec: 0,
                segments_done: None,
                segments_total: None,
            },
        );
        return Ok(VodDownloadResult {
            output_path: options.output_path.clone(),
            bytes_written,
            muxed_in_process,
        });
    }

    if options.cancel.is_cancelled() {
        return Err(VodError::Cancelled);
    }

    // Single HLS stream (either MPEG-TS or fMP4).
    let check_path = video_part.clone();
    let (is_ts, is_isobmff) = tokio::task::spawn_blocking(move || {
        let ts = is_mpegts_file(&check_path);
        let iso = if ts { false } else { is_isobmff_file(&check_path) };
        (ts, iso)
    })
    .await
    .map_err(|e| VodError::Mux(format!("检测 HLS 容器格式失败: {e}")))?;

    let wants_mp4 = options
        .output_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("mp4"));

    if is_ts {
        if wants_mp4
            && let Some(hook) = options.external_mux.as_ref()
        {
            emit_progress(
                options.on_progress.as_ref(),
                VodProgress {
                    stage: VodStage::Muxing,
                    downloaded_bytes: video_bytes,
                    total_bytes: Some(video_bytes),
                    speed_bytes_per_sec: 0,
                    segments_done: None,
                    segments_total: None,
                },
            );
            hook(video_part.clone(), None, options.output_path.clone()).await?;
            cleanup_files(&[&video_part]).await;
            parts_guard.defuse();
            let bytes_written = tokio::fs::metadata(&options.output_path)
                .await
                .map(|m| m.len())
                .unwrap_or(video_bytes);
            emit_progress(
                options.on_progress.as_ref(),
                VodProgress {
                    stage: VodStage::Completed,
                    downloaded_bytes: bytes_written,
                    total_bytes: Some(bytes_written),
                    speed_bytes_per_sec: 0,
                    segments_done: None,
                    segments_total: None,
                },
            );
            return Ok(VodDownloadResult {
                output_path: options.output_path.clone(),
                bytes_written,
                muxed_in_process: false,
            });
        }

        // P0 #5: NEVER disguise raw MPEG-TS bytes as `.mp4` when no external remuxer is available.
        let final_path = if wants_mp4 {
            options.output_path.with_extension("ts")
        } else {
            options.output_path.clone()
        };
        atomic_rename(&video_part, &final_path).await?;
        parts_guard.defuse();
        emit_progress(
            options.on_progress.as_ref(),
            VodProgress {
                stage: VodStage::Completed,
                downloaded_bytes: video_bytes,
                total_bytes: Some(video_bytes),
                speed_bytes_per_sec: 0,
                segments_done: None,
                segments_total: None,
            },
        );
        return Ok(VodDownloadResult {
            output_path: final_path,
            bytes_written: video_bytes,
            muxed_in_process: false,
        });
    }

    if is_isobmff {
        emit_progress(
            options.on_progress.as_ref(),
            VodProgress {
                stage: VodStage::Muxing,
                downloaded_bytes: video_bytes,
                total_bytes: Some(video_bytes),
                speed_bytes_per_sec: 0,
                segments_done: None,
                segments_total: None,
            },
        );
        let in_path = video_part.clone();
        let out_path = options.output_path.clone();
        let cancel_clone = options.cancel.clone();
        let normalized = tokio::task::spawn_blocking(move || {
            normalize_single_fmp4(&in_path, &out_path, &video_seg_offsets, &cancel_clone)
        })
        .await
        .map_err(|e| VodError::Mux(format!("本地 fMP4 规范化线程异常: {e}")))??;

        if normalized {
            cleanup_files(&[&video_part]).await;
            parts_guard.defuse();
            let bytes_written = tokio::fs::metadata(&options.output_path)
                .await
                .map(|m| m.len())
                .unwrap_or(video_bytes);
            emit_progress(
                options.on_progress.as_ref(),
                VodProgress {
                    stage: VodStage::Completed,
                    downloaded_bytes: bytes_written,
                    total_bytes: Some(bytes_written),
                    speed_bytes_per_sec: 0,
                    segments_done: None,
                    segments_total: None,
                },
            );
            return Ok(VodDownloadResult {
                output_path: options.output_path.clone(),
                bytes_written,
                muxed_in_process: true,
            });
        }
    }

    atomic_rename(&video_part, &options.output_path).await?;
    parts_guard.defuse();
    emit_progress(
        options.on_progress.as_ref(),
        VodProgress {
            stage: VodStage::Completed,
            downloaded_bytes: video_bytes,
            total_bytes: Some(video_bytes),
            speed_bytes_per_sec: 0,
            segments_done: None,
            segments_total: None,
        },
    );
    Ok(VodDownloadResult {
        output_path: options.output_path.clone(),
        bytes_written: video_bytes,
        muxed_in_process: false,
    })
}

fn read_up_to(file: &mut std::fs::File, buf: &mut [u8]) -> usize {
    use std::io::Read;
    let mut total = 0;
    while total < buf.len() {
        match file.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    total
}

fn is_mpegts_file(path: &Path) -> bool {
    use std::io::{Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };

    // Skip up to 4 leading ID3v2 tags (common on Apple HLS MPEG-TS segments).
    let mut offset = 0u64;
    for _ in 0..4 {
        if f.seek(SeekFrom::Start(offset)).is_err() {
            return false;
        }
        let mut hdr = [0u8; 10];
        if read_up_to(&mut f, &mut hdr) < 10 {
            break;
        }
        if &hdr[0..3] == b"ID3"
            && hdr[6] < 0x80
            && hdr[7] < 0x80
            && hdr[8] < 0x80
            && hdr[9] < 0x80
        {
            let tag_size = ((u64::from(hdr[6])) << 21)
                | ((u64::from(hdr[7])) << 14)
                | ((u64::from(hdr[8])) << 7)
                | u64::from(hdr[9]);
            let footer = if (hdr[5] & 0x10) != 0 { 10u64 } else { 0u64 };
            let Some(next) = offset
                .checked_add(10)
                .and_then(|v| v.checked_add(tag_size))
                .and_then(|v| v.checked_add(footer))
            else {
                return false;
            };
            offset = next;
        } else {
            break;
        }
    }

    if f.seek(SeekFrom::Start(offset)).is_err() {
        return false;
    }
    let mut buf = [0u8; 377];
    let n = read_up_to(&mut f, &mut buf);
    if n >= 377 {
        buf[0] == 0x47 && buf[188] == 0x47 && buf[376] == 0x47
    } else if n >= 189 {
        buf[0] == 0x47 && buf[188] == 0x47
    } else {
        false
    }
}

async fn fetch_text_cancellable(
    client: &Client,
    url: &str,
    headers: &HeaderMap,
    cancel: &CancelToken,
    max_retries: usize,
) -> VodResult<(String, String)> {
    validate_vod_url(url)?;
    let mut last_err = None;
    for attempt in 0..max_retries {
        if cancel.is_cancelled() {
            return Err(VodError::Cancelled);
        }
        let req = client.get(url).headers(headers.clone());
        match send_cancellable(req, cancel).await {
            Ok(resp) => {
                if !resp.status().is_success() {
                    last_err = Some(VodError::custom(format!(
                        "获取 HLS 播放列表失败: HTTP {} ({url})",
                        resp.status()
                    )));
                } else {
                    if let Some(cl) = resp.content_length()
                        && cl > MAX_PLAYLIST_BYTES as u64
                    {
                        return Err(VodError::custom(format!(
                            "HLS 播放列表体积 ({cl} 字节) 超过 16 MiB 上限"
                        )));
                    }
                    let final_url = resp.url().to_string();
                    let mut stream = resp.bytes_stream();
                    let mut body = Vec::new();
                    let mut read_err: Option<VodError> = None;
                    loop {
                        let next_chunk = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return Err(VodError::Cancelled),
                            item = stream.next() => item,
                        };
                        match next_chunk {
                            Some(Ok(chunk)) => {
                                if body.len().saturating_add(chunk.len()) > MAX_PLAYLIST_BYTES {
                                    return Err(VodError::custom(
                                        "HLS 播放列表体积超过 16 MiB 上限",
                                    ));
                                }
                                body.extend_from_slice(&chunk);
                            }
                            Some(Err(e)) => {
                                read_err = Some(VodError::Reqwest(e));
                                break;
                            }
                            None => break,
                        }
                    }
                    if let Some(err) = read_err {
                        last_err = Some(err);
                    } else {
                        let text = String::from_utf8(body)
                            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
                        return Ok((final_url, text));
                    }
                }
            }
            Err(VodError::Cancelled) => return Err(VodError::Cancelled),
            Err(e) => last_err = Some(e),
        }
        if attempt + 1 < max_retries {
            sleep_cancellable(retry_backoff(attempt), cancel).await?;
        }
    }
    Err(last_err.unwrap_or_else(|| VodError::custom(format!("获取播放列表失败: {url}"))))
}

fn parse_hls_media_playlist(base_url: &str, text: &str) -> VodResult<HlsMediaPlaylist> {
    let base = url::Url::parse(base_url)?;
    let mut init_segment: Option<HlsSegment> = None;
    let mut segments = Vec::new();
    let mut pending_byterange: Option<(u64, Option<u64>)> = None;
    // RFC 8216 §4.3.2.2: implicit BYTERANGE offset applies only when the immediately preceding
    // media segment was a sub-range of the SAME URI.
    let mut last_range_for_uri: Option<(String, u64)> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(attrs_raw) = line.strip_prefix("#EXT-X-KEY:") {
            let attrs = parse_m3u8_attrs(attrs_raw);
            let method = attrs
                .get("METHOD")
                .map(|s| s.trim().to_ascii_uppercase())
                .unwrap_or_else(|| "NONE".to_string());
            if method == "NONE" {
                continue;
            }
            if method.starts_with("SAMPLE-AES") {
                return Err(VodError::Mux(format!(
                    "不支持受 DRM 保护的 HLS 加密方式 ({method})"
                )));
            }
            return Err(VodError::Mux(format!(
                "当前纯 Rust HLS 下载器不支持 {method} 加密分片"
            )));
        } else if let Some(attrs_raw) = line.strip_prefix("#EXT-X-MAP:") {
            let attrs = parse_m3u8_attrs(attrs_raw);
            let uri = attrs
                .get("URI")
                .ok_or_else(|| VodError::custom("#EXT-X-MAP 缺少 URI 属性"))?;
            let resolved = resolve_hls_url(&base, uri)?;
            validate_vod_url(&resolved)?;
            let byte_range = match attrs.get("BYTERANGE") {
                Some(br_s) => {
                    let (len, off) = parse_byterange(br_s)?;
                    let start = off.unwrap_or(0);
                    let end = start
                        .checked_add(len - 1)
                        .ok_or_else(|| VodError::custom(format!("HLS MAP BYTERANGE 溢出: {br_s}")))?;
                    Some((start, end))
                }
                None => None,
            };
            let candidate = HlsSegment {
                url: resolved,
                byte_range,
            };
            if let Some(ref existing) = init_segment {
                if existing.url != candidate.url || existing.byte_range != candidate.byte_range {
                    return Err(VodError::Mux(
                        "HLS 播放列表包含多个不同的 #EXT-X-MAP 初始化分片（例如多编码不连续流），暂不支持纯拼接".into(),
                    ));
                }
            } else {
                init_segment = Some(candidate);
            }
        } else if let Some(br_raw) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            pending_byterange = Some(parse_byterange(br_raw)?);
        } else if line.starts_with('#') {
            continue;
        } else {
            let resolved = resolve_hls_url(&base, line)?;
            validate_vod_url(&resolved)?;
            let byte_range = if let Some((len, off)) = pending_byterange.take() {
                let start = match off {
                    Some(explicit) => explicit,
                    None => match last_range_for_uri.as_ref() {
                        Some((prev_uri, next_off)) if prev_uri == &resolved => *next_off,
                        _ => {
                            return Err(VodError::custom(
                                "HLS #EXT-X-BYTERANGE 缺少起始偏移，且前一个分片不是同一 URI 的字节范围",
                            ));
                        }
                    },
                };
                let end = start
                    .checked_add(len - 1)
                    .ok_or_else(|| VodError::custom("HLS BYTERANGE 结束偏移溢出"))?;
                let next_off = end
                    .checked_add(1)
                    .ok_or_else(|| VodError::custom("HLS BYTERANGE 后续偏移溢出"))?;
                last_range_for_uri = Some((resolved.clone(), next_off));
                Some((start, end))
            } else {
                last_range_for_uri = None;
                None
            };
            segments.push(HlsSegment {
                url: resolved,
                byte_range,
            });
        }
    }

    if segments.is_empty() {
        return Err(VodError::custom("HLS 播放列表中没有找到任何媒体分片"));
    }

    Ok(HlsMediaPlaylist {
        init_segment,
        segments,
    })
}

fn resolve_hls_url(base: &url::Url, uri: &str) -> VodResult<String> {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        return Err(VodError::UnsupportedUrl("HLS 分片 URI 为空".into()));
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return Ok(trimmed.to_string());
    }
    Ok(base.join(trimmed)?.to_string())
}

fn parse_byterange(raw: &str) -> VodResult<(u64, Option<u64>)> {
    let trimmed = raw.trim().trim_matches('"');
    let parsed = if let Some((len_s, off_s)) = trimmed.split_once('@') {
        let len = len_s
            .trim()
            .parse::<u64>()
            .map_err(|_| VodError::custom(format!("无效的 HLS BYTERANGE 长度: {raw}")))?;
        let off = off_s
            .trim()
            .parse::<u64>()
            .map_err(|_| VodError::custom(format!("无效的 HLS BYTERANGE 偏移: {raw}")))?;
        (len, Some(off))
    } else {
        let len = trimmed
            .parse::<u64>()
            .map_err(|_| VodError::custom(format!("无效的 HLS BYTERANGE: {raw}")))?;
        (len, None)
    };
    if parsed.0 == 0 {
        return Err(VodError::custom(format!("HLS BYTERANGE 长度不能为 0: {raw}")));
    }
    Ok(parsed)
}

fn parse_m3u8_attrs(raw: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i] == b',' || bytes[i].is_ascii_whitespace()) {
            i += 1;
        }
        let key_start = i;
        while i < bytes.len() && bytes[i] != b'=' && bytes[i] != b',' {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            break;
        }
        let key = raw[key_start..i].trim().to_ascii_uppercase();
        i += 1;
        let val = if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let val_start = i;
            while i < bytes.len() && bytes[i] != b'"' {
                i += 1;
            }
            let s = raw[val_start..i].to_string();
            if i < bytes.len() {
                i += 1;
            }
            s
        } else {
            let val_start = i;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            raw[val_start..i].trim().to_string()
        };
        if !key.is_empty() {
            out.insert(key, val);
        }
    }
    out
}

struct HlsProgressState {
    bytes_done: u64,
    segments_done: usize,
    meter: SpeedMeter,
}

#[allow(clippy::too_many_arguments)]
async fn download_hls_playlist_to_file(
    client: &Client,
    playlist: &HlsMediaPlaylist,
    headers: &HeaderMap,
    seg_dir: &Path,
    output_part: &Path,
    progress_offset: u64,
    options: &VodDownloadOptions,
    max_retries: usize,
) -> VodResult<(u64, Vec<u64>)> {
    tokio::fs::create_dir_all(seg_dir).await?;
    let mut dir_guard = TempDirGuard::new(seg_dir.to_path_buf());

    let mut tasks_spec: Vec<(PathBuf, HlsSegment)> = Vec::with_capacity(
        playlist.segments.len() + usize::from(playlist.init_segment.is_some()),
    );
    if let Some(init) = &playlist.init_segment {
        tasks_spec.push((seg_dir.join("init.seg"), init.clone()));
    }
    for (idx, seg) in playlist.segments.iter().enumerate() {
        tasks_spec.push((seg_dir.join(format!("seg_{idx:08}.seg")), seg.clone()));
    }

    let segment_paths: Vec<PathBuf> = tasks_spec.iter().map(|(p, _)| p.clone()).collect();
    let total_segments = tasks_spec.len();
    let concurrency = options.hls_concurrency.clamp(1, 8);
    let progress_state = Arc::new(std::sync::Mutex::new(HlsProgressState {
        bytes_done: 0,
        segments_done: 0,
        meter: SpeedMeter::new(0),
    }));

    let download_res: VodResult<()> = {
        let client_owned = client.clone();
        let headers_owned = Arc::new(headers.clone());
        let cancel_owned = options.cancel.clone();
        let on_progress_owned = options.on_progress.clone();
        let mut download_stream = stream::iter(tasks_spec)
            .map(move |(seg_path, seg)| {
                let client = client_owned.clone();
                let headers = Arc::clone(&headers_owned);
                let cancel = cancel_owned.clone();
                let on_progress = on_progress_owned.clone();
                let progress_state = Arc::clone(&progress_state);
                async move {
                    if cancel.is_cancelled() {
                        return Err(VodError::Cancelled);
                    }
                    let n = download_single_segment(
                        &client,
                        &seg,
                        &headers,
                        &seg_path,
                        &cancel,
                        max_retries,
                    )
                    .await?;
                    // Update counters, SpeedMeter, and emit callback under one lock so progress
                    // is strictly monotonic and never flickers speed to 0.
                    let mut st = progress_state.lock().unwrap_or_else(|e| e.into_inner());
                    st.bytes_done = st.bytes_done.saturating_add(n);
                    st.segments_done += 1;
                    let bytes_done = st.bytes_done;
                    let segments_done = st.segments_done;
                    let is_last = segments_done == total_segments;
                    let speed = st.meter.update_preserving_last(bytes_done, is_last);
                    emit_progress(
                        on_progress.as_ref(),
                        VodProgress {
                            stage: VodStage::DownloadingSegments,
                            downloaded_bytes: progress_offset.saturating_add(bytes_done),
                            total_bytes: None,
                            speed_bytes_per_sec: speed,
                            segments_done: Some(segments_done),
                            segments_total: Some(total_segments),
                        },
                    );
                    Ok(())
                }
            })
            .buffer_unordered(concurrency);

        let mut res = Ok(());
        while let Some(item_res) = download_stream.next().await {
            if let Err(e) = item_res {
                res = Err(e);
                break;
            }
        }
        // Explicitly drop the stream before directory cleanup so in-flight segment futures cancel.
        drop(download_stream);
        res
    };

    if let Err(e) = download_res {
        remove_dir_all_with_retry(seg_dir).await;
        dir_guard.defuse();
        return Err(e);
    }

    if options.cancel.is_cancelled() {
        remove_dir_all_with_retry(seg_dir).await;
        dir_guard.defuse();
        return Err(VodError::Cancelled);
    }

    // Assemble segments in exact sequence order (init segment first if present),
    // recording each segment's start offset for per-segment fMP4 base_data_offset resolution.
    let assemble_res: VodResult<(u64, Vec<u64>)> = async {
        let out_file = tokio::fs::File::create(output_part).await?;
        let mut writer = tokio::io::BufWriter::with_capacity(COPY_BUF_SIZE, out_file);
        let mut buf = vec![0u8; COPY_BUF_SIZE];
        let mut assembled_bytes = 0u64;
        let mut seg_offsets = Vec::with_capacity(segment_paths.len());

        for seg_path in &segment_paths {
            if options.cancel.is_cancelled() {
                return Err(VodError::Cancelled);
            }
            seg_offsets.push(assembled_bytes);
            let mut seg_file = tokio::fs::File::open(seg_path).await?;
            loop {
                let n = seg_file.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                writer.write_all(&buf[..n]).await?;
                assembled_bytes = assembled_bytes.saturating_add(n as u64);
            }
        }
        writer.flush().await?;
        drop(writer);
        Ok((assembled_bytes, seg_offsets))
    }
    .await;

    remove_dir_all_with_retry(seg_dir).await;
    dir_guard.defuse();
    assemble_res
}

async fn download_single_segment(
    client: &Client,
    seg: &HlsSegment,
    headers: &HeaderMap,
    dst_path: &Path,
    cancel: &CancelToken,
    max_retries: usize,
) -> VodResult<u64> {
    validate_vod_url(&seg.url)?;
    let mut last_err = None;

    for attempt in 0..max_retries {
        if cancel.is_cancelled() {
            return Err(VodError::Cancelled);
        }
        let mut req_headers = headers.clone();
        if let Some((start, end)) = seg.byte_range {
            if let Ok(hv) = HeaderValue::from_str(&format!("bytes={start}-{end}")) {
                req_headers.insert(RANGE, hv);
            }
        } else {
            req_headers.remove(RANGE);
        }
        let req = client.get(&seg.url).headers(req_headers);

        match send_cancellable(req, cancel).await {
            Ok(resp) => {
                let status = resp.status();
                let resp_cl = resp.content_length();
                let content_range = resp
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);

                if let Some((start, end)) = seg.byte_range {
                    let expected_len = end
                        .checked_sub(start)
                        .and_then(|d| d.checked_add(1))
                        .ok_or_else(|| VodError::custom("HLS 分片字节范围非法"))?;

                    enum RangeReadMode {
                        Direct206,
                        Slice200,
                    }

                    let mode = match status {
                        StatusCode::PARTIAL_CONTENT => {
                            let parsed_cr =
                                content_range.as_deref().and_then(parse_content_range);
                            match parsed_cr {
                                Some(cr) if cr.start == Some(start) && cr.end == Some(end) => {
                                    if let Some(cl) = resp_cl
                                        && cl != expected_len
                                    {
                                        last_err = Some(VodError::custom(format!(
                                            "HLS 206 分片 Content-Length ({cl}) 与字节范围长度 ({expected_len}) 不符"
                                        )));
                                        None
                                    } else {
                                        Some(RangeReadMode::Direct206)
                                    }
                                }
                                other => {
                                    last_err = Some(VodError::custom(format!(
                                        "HLS BYTERANGE 206 响应 Content-Range 不匹配（期望 {start}-{end}，实际 {other:?}）"
                                    )));
                                    None
                                }
                            }
                        }
                        StatusCode::OK => {
                            // Server ignored Range and returned full monolithic resource; safely stream-slice [start..=end].
                            if let Some(cl) = resp_cl
                                && cl <= end
                            {
                                last_err = Some(VodError::custom(format!(
                                    "HLS BYTERANGE 200 响应长度 ({cl}) 小于请求结束偏移 ({end})"
                                )));
                                None
                            } else {
                                Some(RangeReadMode::Slice200)
                            }
                        }
                        code => {
                            last_err = Some(VodError::custom(format!(
                                "下载 HLS BYTERANGE 分片失败: HTTP {code} ({})",
                                seg.url
                            )));
                            None
                        }
                    };

                    if let Some(mode) = mode {
                        let file = tokio::fs::File::create(dst_path).await?;
                        let mut writer = tokio::io::BufWriter::with_capacity(COPY_BUF_SIZE, file);
                        let mut stream = resp.bytes_stream();
                        let mut written = 0u64;
                        let mut seen = 0u64;
                        let mut failed: Option<VodError> = None;

                        loop {
                            let chunk = tokio::select! {
                                biased;
                                _ = cancel.cancelled() => return Err(VodError::Cancelled),
                                item = stream.next() => item,
                            };
                            match chunk {
                                Some(Ok(bytes)) => match mode {
                                    RangeReadMode::Direct206 => {
                                        writer.write_all(&bytes).await?;
                                        written = written.saturating_add(bytes.len() as u64);
                                        if written > expected_len {
                                            failed = Some(VodError::custom(format!(
                                                "HLS 206 分片响应超过预期长度 ({written} > {expected_len})"
                                            )));
                                            break;
                                        }
                                    }
                                    RangeReadMode::Slice200 => {
                                        let chunk_start = seen;
                                        let chunk_end = seen.saturating_add(bytes.len() as u64);
                                        let range_end_excl = end.saturating_add(1);
                                        let lo = start.max(chunk_start);
                                        let hi = range_end_excl.min(chunk_end);
                                        if lo < hi {
                                            let a = (lo - chunk_start) as usize;
                                            let b = (hi - chunk_start) as usize;
                                            writer.write_all(&bytes[a..b]).await?;
                                            written = written.saturating_add(hi - lo);
                                        }
                                        seen = chunk_end;
                                        if seen >= range_end_excl {
                                            break;
                                        }
                                    }
                                },
                                Some(Err(e)) => {
                                    failed = Some(VodError::Reqwest(e));
                                    break;
                                }
                                None => break,
                            }
                        }
                        writer.flush().await?;
                        drop(writer);

                        if let Some(err) = failed {
                            last_err = Some(err);
                        } else if written != expected_len {
                            last_err = Some(VodError::custom(format!(
                                "HLS BYTERANGE 分片截断（收到 {written} / 期望 {expected_len} 字节）"
                            )));
                        } else {
                            return Ok(written);
                        }
                    }
                } else if !status.is_success() {
                    last_err = Some(VodError::custom(format!(
                        "下载 HLS 分片失败: HTTP {status} ({})",
                        seg.url
                    )));
                } else {
                    let file = tokio::fs::File::create(dst_path).await?;
                    let mut writer = tokio::io::BufWriter::with_capacity(COPY_BUF_SIZE, file);
                    let mut stream = resp.bytes_stream();
                    let mut written = 0u64;
                    let mut failed: Option<VodError> = None;
                    loop {
                        let chunk = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return Err(VodError::Cancelled),
                            item = stream.next() => item,
                        };
                        match chunk {
                            Some(Ok(bytes)) => {
                                writer.write_all(&bytes).await?;
                                written = written.saturating_add(bytes.len() as u64);
                            }
                            Some(Err(e)) => {
                                failed = Some(VodError::Reqwest(e));
                                break;
                            }
                            None => break,
                        }
                    }
                    writer.flush().await?;
                    drop(writer);
                    if let Some(err) = failed {
                        last_err = Some(err);
                    } else if let Some(exp) = resp_cl
                        && written != exp
                    {
                        last_err = Some(VodError::custom(format!(
                            "HLS 分片下载截断（已下载 {written} / {exp} 字节）"
                        )));
                    } else {
                        return Ok(written);
                    }
                }
            }
            Err(VodError::Cancelled) => return Err(VodError::Cancelled),
            Err(e) => last_err = Some(e),
        }

        if attempt + 1 < max_retries {
            sleep_cancellable(retry_backoff(attempt), cancel).await?;
        }
    }

    Err(last_err.unwrap_or_else(|| VodError::custom(format!("分片下载失败: {}", seg.url))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn make_test_format(kind: VodStreamKind) -> VodFormat {
        VodFormat {
            format_id: "test".into(),
            label: "1080P".into(),
            quality_rank: 1080,
            width: Some(1920),
            height: Some(1080),
            fps: Some(30.0),
            vcodec: Some("AVC".into()),
            acodec: Some("AAC".into()),
            bitrate_kbps: Some(4000),
            filesize: None,
            ext: "mp4".into(),
            kind,
            headers: HashMap::new(),
            requires_login: false,
            audio_only: false,
        }
    }

    async fn read_http_request(stream: &mut tokio::net::TcpStream) -> String {
        let mut buf = vec![0u8; 8192];
        let mut total = 0;
        loop {
            let n = stream.read(&mut buf[total..]).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            total += n;
            if total >= 4 && buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
            if total == buf.len() {
                break;
            }
        }
        String::from_utf8_lossy(&buf[..total]).to_string()
    }

    async fn write_http_response(
        stream: &mut tokio::net::TcpStream,
        status: &str,
        extra_headers: &[(&str, String)],
        body: &[u8],
    ) {
        let mut resp = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n", body.len());
        for (k, v) in extra_headers {
            resp.push_str(&format!("{k}: {v}\r\n"));
        }
        resp.push_str("\r\n");
        let _ = stream.write_all(resp.as_bytes()).await;
        let _ = stream.write_all(body).await;
        let _ = stream.flush().await;
    }

    fn parse_request_path_and_range(req: &str) -> (String, Option<u64>) {
        let first_line = req.lines().next().unwrap_or("");
        let path = first_line
            .split_whitespace()
            .nth(1)
            .unwrap_or("/")
            .to_string();
        let range_start = req.lines().find_map(|line| {
            let (k, v) = line.split_once(':')?;
            if k.trim().eq_ignore_ascii_case("range") {
                let s = v.trim().strip_prefix("bytes=")?;
                let (start_s, _) = s.split_once('-')?;
                start_s.parse::<u64>().ok()
            } else {
                None
            }
        });
        (path, range_start)
    }

    fn mk_box(tag: [u8; 4], payload: &[u8]) -> Vec<u8> {
        let len = (payload.len() + 8) as u32;
        let mut out = Vec::with_capacity(len as usize);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&tag);
        out.extend_from_slice(payload);
        out
    }

    fn build_min_fmp4(track_id: u32, handler: [u8; 4], timescale: u32, data: &[u8]) -> Vec<u8> {
        let mut ftyp_p = Vec::new();
        ftyp_p.extend_from_slice(b"iso5");
        ftyp_p.extend_from_slice(&512u32.to_be_bytes());
        ftyp_p.extend_from_slice(b"isomiso5dash");
        let ftyp = mk_box(*b"ftyp", &ftyp_p);

        let mut mvhd_p = vec![0u8; 100];
        mvhd_p[12..16].copy_from_slice(&timescale.to_be_bytes());
        mvhd_p[16..20].copy_from_slice(&timescale.to_be_bytes());
        mvhd_p[96..100].copy_from_slice(&(track_id + 1).to_be_bytes());
        let mvhd = mk_box(*b"mvhd", &mvhd_p);

        let mut tkhd_p = vec![0u8; 84];
        tkhd_p[12..16].copy_from_slice(&track_id.to_be_bytes());
        tkhd_p[20..24].copy_from_slice(&timescale.to_be_bytes());
        let tkhd = mk_box(*b"tkhd", &tkhd_p);

        let mut mdhd_p = vec![0u8; 24];
        mdhd_p[12..16].copy_from_slice(&timescale.to_be_bytes());
        mdhd_p[16..20].copy_from_slice(&timescale.to_be_bytes());
        let mdhd = mk_box(*b"mdhd", &mdhd_p);

        let mut hdlr_p = vec![0u8; 25];
        hdlr_p[8..12].copy_from_slice(&handler);
        let hdlr = mk_box(*b"hdlr", &hdlr_p);

        let stbl = mk_box(*b"stbl", &mk_box(*b"stsd", &[0u8; 8]));
        let minf = mk_box(*b"minf", &stbl);
        let mut mdia_p = mdhd;
        mdia_p.extend_from_slice(&hdlr);
        mdia_p.extend_from_slice(&minf);
        let mut trak_p = tkhd;
        trak_p.extend_from_slice(&mk_box(*b"mdia", &mdia_p));
        let trak = mk_box(*b"trak", &trak_p);

        let mut trex_p = [0u8; 24];
        trex_p[4..8].copy_from_slice(&track_id.to_be_bytes());
        trex_p[8..12].copy_from_slice(&1u32.to_be_bytes());
        let mvex = mk_box(*b"mvex", &mk_box(*b"trex", &trex_p));

        let mut moov_p = mvhd;
        moov_p.extend_from_slice(&trak);
        moov_p.extend_from_slice(&mvex);
        let moov = mk_box(*b"moov", &moov_p);

        let mut mfhd_p = [0u8; 8];
        mfhd_p[4..8].copy_from_slice(&1u32.to_be_bytes());
        let mfhd = mk_box(*b"mfhd", &mfhd_p);

        let mut tfhd_p = [0u8; 8];
        tfhd_p[1..4].copy_from_slice(&0x020000u32.to_be_bytes()[1..4]);
        tfhd_p[4..8].copy_from_slice(&track_id.to_be_bytes());
        let tfhd = mk_box(*b"tfhd", &tfhd_p);

        let mut tfdt_p = [0u8; 12];
        tfdt_p[0] = 1;
        let tfdt = mk_box(*b"tfdt", &tfdt_p);

        let build_moof = |off: i32| {
            let mut trun_p = Vec::new();
            trun_p.extend_from_slice(&0x000001u32.to_be_bytes());
            trun_p.extend_from_slice(&1u32.to_be_bytes());
            trun_p.extend_from_slice(&off.to_be_bytes());
            let mut traf_p = tfhd.clone();
            traf_p.extend_from_slice(&tfdt);
            traf_p.extend_from_slice(&mk_box(*b"trun", &trun_p));
            let mut moof_p = mfhd.clone();
            moof_p.extend_from_slice(&mk_box(*b"traf", &traf_p));
            mk_box(*b"moof", &moof_p)
        };
        let dummy = build_moof(0);
        let moof = build_moof((dummy.len() + 8) as i32);
        let mdat = mk_box(*b"mdat", data);

        let mut out = Vec::new();
        out.extend_from_slice(&ftyp);
        out.extend_from_slice(&moov);
        out.extend_from_slice(&moof);
        out.extend_from_slice(&mdat);
        out
    }

    #[tokio::test]
    async fn progressive_download_and_range_resume() {
        let payload = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ".to_vec();
        let payload_srv = payload.clone();
        let seen_range = Arc::new(AtomicUsize::new(0));
        let seen_range_srv = Arc::clone(&seen_range);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let req = read_http_request(&mut stream).await;
                let (_, range_start) = parse_request_path_and_range(&req);
                if let Some(start) = range_start {
                    seen_range_srv.fetch_add(1, Ordering::SeqCst);
                    let start = start as usize;
                    let slice = &payload_srv[start..];
                    let cr = format!("bytes {}-{}/{}", start, payload_srv.len() - 1, payload_srv.len());
                    write_http_response(&mut stream, "206 Partial Content", &[("Content-Range", cr)], slice).await;
                } else {
                    write_http_response(&mut stream, "200 OK", &[], &payload_srv).await;
                }
            }
        });

        let dir = tempdir().unwrap();
        let out_path = dir.path().join("video.mp4");
        let url = format!("http://{addr}/video.mp4");
        let part_path = part_path_for(&out_path, &url);
        let fmt = make_test_format(VodStreamKind::Progressive {
            url: url.clone(),
            backup_urls: vec![],
        });
        let client = Client::new();

        // 1. Fresh download
        let stages = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stages_cb = Arc::clone(&stages);
        let mut opts = VodDownloadOptions::new(out_path.clone());
        opts.on_progress = Some(Arc::new(move |p| {
            stages_cb.lock().unwrap().push(p.stage);
        }));
        let res = download_format(&client, &fmt, opts).await.unwrap();
        assert_eq!(res.bytes_written, payload.len() as u64);
        assert!(!res.muxed_in_process);
        assert_eq!(tokio::fs::read(&out_path).await.unwrap(), payload);
        assert!(!part_path.exists());
        assert!(stages.lock().unwrap().contains(&VodStage::Completed));

        // 2. Range resume from half-written .part file
        let out_resume = dir.path().join("resume.mp4");
        let part_resume = part_path_for(&out_resume, &url);
        tokio::fs::write(&part_resume, &payload[..20]).await.unwrap();
        let opts2 = VodDownloadOptions::new(out_resume.clone());
        let res2 = download_format(&client, &fmt, opts2).await.unwrap();
        assert_eq!(res2.bytes_written, payload.len() as u64);
        assert_eq!(tokio::fs::read(&out_resume).await.unwrap(), payload);
        assert_eq!(seen_range.load(Ordering::SeqCst), 1);

        server.await.unwrap();
    }

    #[tokio::test]
    async fn progressive_backup_url_failover() {
        let body = b"hello from backup cdn".to_vec();
        let body_srv = body.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let req = read_http_request(&mut stream).await;
                let (path, _) = parse_request_path_and_range(&req);
                if path == "/primary.mp4" {
                    write_http_response(&mut stream, "500 Internal Server Error", &[], b"boom").await;
                } else {
                    write_http_response(&mut stream, "200 OK", &[], &body_srv).await;
                    break;
                }
            }
        });

        let dir = tempdir().unwrap();
        let out_path = dir.path().join("failover.mp4");
        let fmt = make_test_format(VodStreamKind::Progressive {
            url: format!("http://{addr}/primary.mp4"),
            backup_urls: vec![format!("http://{addr}/backup.mp4")],
        });
        let res = download_format(&Client::new(), &fmt, VodDownloadOptions::new(out_path.clone()))
            .await
            .unwrap();
        assert_eq!(res.bytes_written, body.len() as u64);
        assert_eq!(tokio::fs::read(&out_path).await.unwrap(), body);

        server.await.unwrap();
    }

    #[tokio::test]
    async fn progressive_cancellation_aborts_download() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let _server = tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let _ = read_http_request(&mut stream).await;
                let hdr = "HTTP/1.1 200 OK\r\nContent-Length: 10000000\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(hdr.as_bytes()).await;
                let chunk = vec![0x41u8; 1024];
                for _ in 0..1000 {
                    if stream.write_all(&chunk).await.is_err() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        });

        let dir = tempdir().unwrap();
        let out_path = dir.path().join("cancel.mp4");
        let mut opts = VodDownloadOptions::new(out_path.clone());
        let cancel = opts.cancel.clone();
        opts.max_retries = 1;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            cancel.cancel();
        });

        let fmt = make_test_format(VodStreamKind::Progressive {
            url: format!("http://{addr}/slow.mp4"),
            backup_urls: vec![],
        });
        let err = download_format(&Client::new(), &fmt, opts).await.unwrap_err();
        assert!(matches!(err, VodError::Cancelled));
        assert!(!out_path.exists());
    }

    #[tokio::test]
    async fn dash_downloads_and_muxes_fmp4_in_process() {
        let video_bytes = build_min_fmp4(5, *b"vide", 1000, b"VIDEO_PAYLOAD_123");
        let audio_bytes = build_min_fmp4(9, *b"soun", 48000, b"AUDIO_PAYLOAD_456");
        let v_srv = video_bytes.clone();
        let a_srv = audio_bytes.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let req = read_http_request(&mut stream).await;
                let (path, _) = parse_request_path_and_range(&req);
                if path == "/video.m4s" {
                    write_http_response(&mut stream, "200 OK", &[], &v_srv).await;
                } else {
                    write_http_response(&mut stream, "200 OK", &[], &a_srv).await;
                }
            }
        });

        let dir = tempdir().unwrap();
        let out_path = dir.path().join("dash_out.mp4");
        let v_url = format!("http://{addr}/video.m4s");
        let a_url = format!("http://{addr}/audio.m4s");
        let fmt = make_test_format(VodStreamKind::Dash {
            video_url: v_url.clone(),
            video_backup_urls: vec![],
            audio_url: Some(a_url.clone()),
            audio_backup_urls: vec![],
        });
        let res = download_format(&Client::new(), &fmt, VodDownloadOptions::new(out_path.clone()))
            .await
            .unwrap();
        assert!(res.muxed_in_process);
        assert!(is_isobmff_file(&out_path));
        let out_bytes = tokio::fs::read(&out_path).await.unwrap();
        assert!(out_bytes.windows(17).any(|w| w == b"VIDEO_PAYLOAD_123"));
        assert!(out_bytes.windows(17).any(|w| w == b"AUDIO_PAYLOAD_456"));
        assert!(!sibling_part_path(&out_path, &v_url, "video.part").exists());
        assert!(!sibling_part_path(&out_path, &a_url, "audio.part").exists());

        server.await.unwrap();
    }

    #[tokio::test]
    async fn hls_downloads_init_and_segments_in_order() {
        let m3u8 = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:2.0,\nseg0.m4s\n#EXTINF:2.0,\nseg1.m4s\n#EXTINF:2.0,\nseg2.m4s\n#EXT-X-ENDLIST\n";
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            for _ in 0..5 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let req = read_http_request(&mut stream).await;
                let (path, _) = parse_request_path_and_range(&req);
                tokio::spawn(async move {
                    match path.as_str() {
                        "/media.m3u8" => {
                            write_http_response(&mut stream, "200 OK", &[], m3u8.as_bytes()).await;
                        }
                        "/init.mp4" => {
                            write_http_response(&mut stream, "200 OK", &[], b"[INIT]").await;
                        }
                        "/seg0.m4s" => {
                            tokio::time::sleep(Duration::from_millis(60)).await;
                            write_http_response(&mut stream, "200 OK", &[], b"[SEG0]").await;
                        }
                        "/seg1.m4s" => {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                            write_http_response(&mut stream, "200 OK", &[], b"[SEG1]").await;
                        }
                        "/seg2.m4s" => {
                            write_http_response(&mut stream, "200 OK", &[], b"[SEG2]").await;
                        }
                        _ => {
                            write_http_response(&mut stream, "404 Not Found", &[], b"").await;
                        }
                    }
                });
            }
        });

        let dir = tempdir().unwrap();
        let out_path = dir.path().join("hls_out.mp4");
        let fmt = make_test_format(VodStreamKind::Hls {
            manifest_url: format!("http://{addr}/media.m3u8"),
            audio_manifest_url: None,
        });
        let mut opts = VodDownloadOptions::new(out_path.clone());
        opts.hls_concurrency = 4;
        let res = download_format(&Client::new(), &fmt, opts).await.unwrap();
        assert_eq!(
            tokio::fs::read(&out_path).await.unwrap(),
            b"[INIT][SEG0][SEG1][SEG2]"
        );
        assert_eq!(res.bytes_written, 24);

        server.await.unwrap();
    }

    #[test]
    fn hls_parser_rejects_encrypted_keys() {
        let drm = "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://k\"\n#EXTINF:2.0,\ns.ts\n";
        assert!(parse_hls_media_playlist("https://example.invalid/p.m3u8", drm).is_err());

        let aes = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"https://example.invalid/k\"\n#EXTINF:2.0,\ns.ts\n";
        assert!(parse_hls_media_playlist("https://example.invalid/p.m3u8", aes).is_err());

        let none = "#EXTM3U\n#EXT-X-KEY:METHOD=NONE\n#EXTINF:2.0,\ns.ts\n";
        let pl = parse_hls_media_playlist("https://example.invalid/dir/p.m3u8", none).unwrap();
        assert_eq!(pl.segments.len(), 1);
        assert_eq!(pl.segments[0].url, "https://example.invalid/dir/s.ts");
    }

    #[tokio::test]
    async fn rejects_non_http_urls() {
        let dir = tempdir().unwrap();
        let out_path = dir.path().join("bad.mp4");
        let fmt = make_test_format(VodStreamKind::Progressive {
            url: "file:///etc/passwd".into(),
            backup_urls: vec![],
        });
        let err = download_format(&Client::new(), &fmt, VodDownloadOptions::new(out_path))
            .await
            .unwrap_err();
        assert!(matches!(err, VodError::UnsupportedUrl(_)));
    }

    #[test]
    fn content_range_parsing_is_case_insensitive_and_strict() {
        assert_eq!(
            parse_content_range("Bytes 10-19/100"),
            Some(ParsedContentRange {
                start: Some(10),
                end: Some(19),
                total: Some(100),
            })
        );
        assert_eq!(
            parse_content_range("bytes 0-9/*"),
            Some(ParsedContentRange {
                start: Some(0),
                end: Some(9),
                total: None,
            })
        );
        assert_eq!(
            parse_content_range("BYTES */512"),
            Some(ParsedContentRange {
                start: None,
                end: None,
                total: Some(512),
            })
        );
        assert_eq!(parse_content_range("items 0-9/10"), None);
        assert_eq!(parse_content_range("bytes 20-10/100"), None);
        assert_eq!(parse_content_range("bytes 0-100/100"), None);
    }

    #[tokio::test]
    async fn resumable_handles_capped_206_missing_cr_416_reset_and_no_duplicate_range() {
        let payload = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ".to_vec();

        // 1. Capped 206 chunks starting from existing_len == 0 (max_retries == 1!) + caller Range header dedup
        {
            let payload_srv = payload.clone();
            let dup_range_seen = Arc::new(AtomicUsize::new(0));
            let dup_srv = Arc::clone(&dup_range_seen);
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();

            let server = tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let req = read_http_request(&mut stream).await;
                    let range_hdr_count = req
                        .lines()
                        .filter(|l| {
                            l.split_once(':')
                                .is_some_and(|(k, _)| k.trim().eq_ignore_ascii_case("range"))
                        })
                        .count();
                    if range_hdr_count > 1 {
                        dup_srv.fetch_add(1, Ordering::SeqCst);
                    }
                    let (_, range_start) = parse_request_path_and_range(&req);
                    let start = range_start.unwrap_or(0) as usize;
                    let end = (start + 19).min(payload_srv.len() - 1);
                    let slice = &payload_srv[start..=end];
                    // Intentionally use mixed-case "Bytes" per RFC 9110!
                    let cr = format!("Bytes {}-{}/{}", start, end, payload_srv.len());
                    write_http_response(
                        &mut stream,
                        "206 Partial Content",
                        &[("Content-Range", cr)],
                        slice,
                    )
                    .await;
                    if end + 1 >= payload_srv.len() {
                        break;
                    }
                }
            });

            let dir = tempdir().unwrap();
            let out_path = dir.path().join("capped.mp4");
            let mut fmt = make_test_format(VodStreamKind::Progressive {
                url: format!("http://{addr}/capped.mp4"),
                backup_urls: vec![],
            });
            // Inject a stale caller Range header to prove we never send duplicate Range headers.
            fmt.headers.insert("Range".into(), "bytes=0-1".into());
            let mut opts = VodDownloadOptions::new(out_path.clone());
            opts.max_retries = 1;
            let res = download_format(&Client::new(), &fmt, opts).await.unwrap();
            assert_eq!(res.bytes_written, payload.len() as u64);
            assert_eq!(tokio::fs::read(&out_path).await.unwrap(), payload);
            assert_eq!(dup_range_seen.load(Ordering::SeqCst), 0);
            server.await.unwrap();
        }

        // 2. Missing Content-Range on 206 during resume MUST NOT blindly append; resets & retries immediately even with max_retries == 1.
        {
            let payload_srv = payload.clone();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                // Request 1: has Range -> reply 206 WITHOUT Content-Range!
                let (mut s1, _) = listener.accept().await.unwrap();
                let req1 = read_http_request(&mut s1).await;
                assert!(parse_request_path_and_range(&req1).1.is_some());
                write_http_response(&mut s1, "206 Partial Content", &[], b"GARBAGE").await;

                // Request 2: immediate reset retry without Range -> reply 200 OK full payload
                let (mut s2, _) = listener.accept().await.unwrap();
                let req2 = read_http_request(&mut s2).await;
                assert!(parse_request_path_and_range(&req2).1.is_none());
                write_http_response(&mut s2, "200 OK", &[], &payload_srv).await;
            });

            let dir = tempdir().unwrap();
            let out_path = dir.path().join("bad206.mp4");
            let url = format!("http://{addr}/bad206.mp4");
            tokio::fs::write(part_path_for(&out_path, &url), &payload[..15])
                .await
                .unwrap();
            let fmt = make_test_format(VodStreamKind::Progressive {
                url,
                backup_urls: vec![],
            });
            let mut opts = VodDownloadOptions::new(out_path.clone());
            opts.max_retries = 1;
            let res = download_format(&Client::new(), &fmt, opts).await.unwrap();
            assert_eq!(res.bytes_written, payload.len() as u64);
            assert_eq!(tokio::fs::read(&out_path).await.unwrap(), payload);
            server.await.unwrap();
        }

        // 3. Stale oversized .part getting 416 resets & retries same URL immediately with max_retries == 1.
        {
            let payload_srv = payload.clone();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut s1, _) = listener.accept().await.unwrap();
                let _ = read_http_request(&mut s1).await;
                let cr = format!("bytes */{}", payload_srv.len());
                write_http_response(&mut s1, "416 Range Not Satisfiable", &[("Content-Range", cr)], b"").await;

                let (mut s2, _) = listener.accept().await.unwrap();
                let req2 = read_http_request(&mut s2).await;
                assert!(parse_request_path_and_range(&req2).1.is_none());
                write_http_response(&mut s2, "200 OK", &[], &payload_srv).await;
            });

            let dir = tempdir().unwrap();
            let out_path = dir.path().join("stale416.mp4");
            let url = format!("http://{addr}/stale416.mp4");
            tokio::fs::write(part_path_for(&out_path, &url), vec![0u8; 200])
                .await
                .unwrap();
            let fmt = make_test_format(VodStreamKind::Progressive {
                url,
                backup_urls: vec![],
            });
            let mut opts = VodDownloadOptions::new(out_path.clone());
            opts.max_retries = 1;
            let res = download_format(&Client::new(), &fmt, opts).await.unwrap();
            assert_eq!(res.bytes_written, payload.len() as u64);
            assert_eq!(tokio::fs::read(&out_path).await.unwrap(), payload);
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn invalid_backup_url_does_not_abort_valid_primary_and_playlist_retries_and_caps_size() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            // 1. Valid primary download
            let (mut s1, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s1).await;
            write_http_response(&mut s1, "200 OK", &[], b"PRIMARY_OK").await;

            // 2. Playlist mid-body truncation on attempt 1, full text on attempt 2
            let (mut s2, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s2).await;
            let _ = s2
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 500\r\nConnection: close\r\n\r\n#EXTM3U\n")
                .await;
            drop(s2);

            let (mut s3, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s3).await;
            write_http_response(&mut s3, "200 OK", &[], b"#EXTM3U\n#EXTINF:2,\nseg.ts\n").await;

            // 3. Oversized playlist > 16 MiB rejected immediately
            let (mut s4, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s4).await;
            let _ = s4
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 20000000\r\nConnection: close\r\n\r\n")
                .await;
        });

        let dir = tempdir().unwrap();
        let out_path = dir.path().join("ok.mp4");
        let fmt = make_test_format(VodStreamKind::Progressive {
            url: format!("http://{addr}/primary.mp4"),
            backup_urls: vec!["file:///etc/passwd".into()],
        });
        let client = Client::new();
        let res = download_format(&client, &fmt, VodDownloadOptions::new(out_path.clone()))
            .await
            .unwrap();
        assert_eq!(res.bytes_written, 10);
        assert_eq!(tokio::fs::read(&out_path).await.unwrap(), b"PRIMARY_OK");

        let (_, pl_text) = fetch_text_cancellable(
            &client,
            &format!("http://{addr}/retry.m3u8"),
            &HeaderMap::new(),
            &CancelToken::new(),
            3,
        )
        .await
        .unwrap();
        assert!(pl_text.contains("seg.ts"));

        let huge_err = fetch_text_cancellable(
            &client,
            &format!("http://{addr}/huge.m3u8"),
            &HeaderMap::new(),
            &CancelToken::new(),
            2,
        )
        .await
        .unwrap_err();
        assert!(huge_err.to_string().contains("16 MiB"));

        server.await.unwrap();
    }

    #[test]
    fn part_paths_and_hls_playlist_edge_cases() {
        let dir = tempdir().unwrap();
        let mp4 = dir.path().join("video.mp4");
        let mkv = dir.path().join("video.mkv");
        assert_ne!(
            part_path_for(&mp4, "https://cdn.example/1080.mp4"),
            part_path_for(&mkv, "https://cdn.example/1080.mp4")
        );
        assert_ne!(
            part_path_for(&mp4, "https://cdn.example/1080.mp4"),
            part_path_for(&mp4, "https://cdn.example/720.mp4")
        );
        assert_ne!(
            sibling_part_path(&mp4, "https://cdn.example/v1080.m4s", "video.part"),
            sibling_part_path(&mkv, "https://cdn.example/v1080.m4s", "video.part")
        );
        assert_ne!(
            unique_hls_part_path(&mp4, "video"),
            unique_hls_part_path(&mp4, "video")
        );

        // Zero / malformed BYTERANGE rejected
        assert!(
            parse_hls_media_playlist(
                "https://example.invalid/p.m3u8",
                "#EXTM3U\n#EXT-X-BYTERANGE:0@0\ns.mp4\n"
            )
            .is_err()
        );
        assert!(
            parse_hls_media_playlist(
                "https://example.invalid/p.m3u8",
                "#EXTM3U\n#EXT-X-BYTERANGE:bad\ns.mp4\n"
            )
            .is_err()
        );
        assert!(
            parse_hls_media_playlist(
                "https://example.invalid/p.m3u8",
                "#EXTM3U\n#EXT-X-MAP:URI=\"i.mp4\",BYTERANGE=\"0@0\"\ns.mp4\n"
            )
            .is_err()
        );
        // Implicit offset across different URIs rejected (RFC 8216 §4.3.2.2)
        assert!(
            parse_hls_media_playlist(
                "https://example.invalid/p.m3u8",
                "#EXTM3U\n#EXT-X-BYTERANGE:10@0\na.mp4\n#EXT-X-BYTERANGE:10\nb.mp4\n"
            )
            .is_err()
        );
        // Implicit offset on SAME URI succeeds
        let ok_br = parse_hls_media_playlist(
            "https://example.invalid/p.m3u8",
            "#EXTM3U\n#EXT-X-BYTERANGE:10@0\na.mp4\n#EXT-X-BYTERANGE:5\na.mp4\n",
        )
        .unwrap();
        assert_eq!(ok_br.segments[0].byte_range, Some((0, 9)));
        assert_eq!(ok_br.segments[1].byte_range, Some((10, 14)));

        // Multiple distinct #EXT-X-MAP rejected, identical repeated #EXT-X-MAP accepted
        assert!(
            parse_hls_media_playlist(
                "https://example.invalid/p.m3u8",
                "#EXTM3U\n#EXT-X-MAP:URI=\"init1.mp4\"\ns1.m4s\n#EXT-X-MAP:URI=\"init2.mp4\"\ns2.m4s\n"
            )
            .is_err()
        );
        let dup_map = parse_hls_media_playlist(
            "https://example.invalid/p.m3u8",
            "#EXTM3U\n#EXT-X-MAP:URI=\"init1.mp4\"\ns1.m4s\n#EXT-X-MAP:URI=\"init1.mp4\"\ns2.m4s\n",
        )
        .unwrap();
        assert_eq!(dup_map.segments.len(), 2);
    }

    #[tokio::test]
    async fn hls_segment_validates_content_length_and_byterange_206_and_200_slicing() {
        let monolithic = b"AAAABBBBBBCCCCCCCCCC".to_vec(); // len 20: [0..4]=AAAA, [4..10]=BBBBBB, [10..20]=CCCCCCCCCC
        let mono_srv = monolithic.clone();
        let seg0_hits = Arc::new(AtomicUsize::new(0));
        let seg0_hits_srv = Arc::clone(&seg0_hits);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let m3u8 = "#EXTM3U\n\
            #EXTINF:2.0,\nseg0.bin\n\
            #EXT-X-BYTERANGE:6@4\n#EXTINF:2.0,\nmono206.bin\n\
            #EXT-X-BYTERANGE:10@10\n#EXTINF:2.0,\nmono200.bin\n\
            #EXT-X-ENDLIST\n";

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let req = read_http_request(&mut stream).await;
                let (path, _) = parse_request_path_and_range(&req);
                let mono = mono_srv.clone();
                let seg0_counter = Arc::clone(&seg0_hits_srv);
                tokio::spawn(async move {
                    match path.as_str() {
                        "/p.m3u8" => {
                            write_http_response(&mut stream, "200 OK", &[], m3u8.as_bytes()).await;
                        }
                        "/seg0.bin" => {
                            let hit = seg0_counter.fetch_add(1, Ordering::SeqCst);
                            if hit == 0 {
                                // Truncated response: claims Content-Length: 4 but closes after 2 bytes!
                                let _ = stream
                                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nAA")
                                    .await;
                            } else {
                                write_http_response(&mut stream, "200 OK", &[], b"AAAA").await;
                            }
                        }
                        "/mono206.bin" => {
                            write_http_response(
                                &mut stream,
                                "206 Partial Content",
                                &[("Content-Range", "Bytes 4-9/20".into())],
                                &mono[4..=9],
                            )
                            .await;
                        }
                        "/mono200.bin" => {
                            // Server ignores Range and returns full 20-byte file with 200 OK;
                            // engine must safely slice [10..=19] instead of duplicating all 20 bytes!
                            write_http_response(&mut stream, "200 OK", &[], &mono).await;
                        }
                        _ => {
                            write_http_response(&mut stream, "404 Not Found", &[], b"").await;
                        }
                    }
                });
            }
        });

        let dir = tempdir().unwrap();
        let out_path = dir.path().join("br_out.bin");
        let fmt = make_test_format(VodStreamKind::Hls {
            manifest_url: format!("http://{addr}/p.m3u8"),
            audio_manifest_url: None,
        });
        let mut opts = VodDownloadOptions::new(out_path.clone());
        opts.hls_concurrency = 2;
        opts.max_retries = 3;
        let res = download_format(&Client::new(), &fmt, opts).await.unwrap();
        assert_eq!(seg0_hits.load(Ordering::SeqCst), 2);
        assert_eq!(tokio::fs::read(&out_path).await.unwrap(), monolithic);
        assert_eq!(res.bytes_written, monolithic.len() as u64);

        server.abort();
    }

    #[tokio::test]
    async fn single_stream_hls_mpegts_without_external_mux_rewrites_ext_to_ts() {
        // Construct an ID3-prefixed 2-packet MPEG-TS segment (2 * 188 bytes with 0x47 sync bytes).
        let mut ts_seg = Vec::new();
        ts_seg.extend_from_slice(b"ID3\x04\x00\x00\x00\x00\x00\x04DATA"); // 14-byte ID3v2 tag
        let mut pkt = [0u8; 188];
        pkt[0] = 0x47;
        ts_seg.extend_from_slice(&pkt);
        ts_seg.extend_from_slice(&pkt);
        let ts_srv = ts_seg.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let m3u8 = "#EXTM3U\n#EXTINF:2.0,\nseg0.ts\n#EXT-X-ENDLIST\n";

        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let req = read_http_request(&mut stream).await;
                let (path, _) = parse_request_path_and_range(&req);
                if path == "/ts.m3u8" {
                    write_http_response(&mut stream, "200 OK", &[], m3u8.as_bytes()).await;
                } else {
                    write_http_response(&mut stream, "200 OK", &[], &ts_srv).await;
                }
            }
        });

        let dir = tempdir().unwrap();
        let requested_mp4 = dir.path().join("clip.mp4");
        let expected_ts = dir.path().join("clip.ts");
        let fmt = make_test_format(VodStreamKind::Hls {
            manifest_url: format!("http://{addr}/ts.m3u8"),
            audio_manifest_url: None,
        });
        let res = download_format(&Client::new(), &fmt, VodDownloadOptions::new(requested_mp4.clone()))
            .await
            .unwrap();
        assert_eq!(res.output_path, expected_ts);
        assert!(!requested_mp4.exists());
        assert!(expected_ts.exists());
        assert_eq!(tokio::fs::read(&expected_ts).await.unwrap(), ts_seg);
        assert!(is_mpegts_file(&expected_ts));

        server.await.unwrap();
    }

    #[tokio::test]
    async fn single_stream_hls_fmp4_normalizes_in_process_with_sidx_and_monotonic_progress() {
        // Build init.mp4 (mvhd.dur=0, no mehd) + 2 standalone .m4s segments (each with seq=1 & segment-relative bdo).
        let init = {
            let mut ftyp_p = Vec::new();
            ftyp_p.extend_from_slice(b"dash\x00\x00\x02\x00isomdash");
            let mut mvhd_p = vec![0u8; 100];
            mvhd_p[12..16].copy_from_slice(&1000u32.to_be_bytes());
            mvhd_p[96..100].copy_from_slice(&2u32.to_be_bytes());
            let mut tkhd_p = vec![0u8; 84];
            tkhd_p[12..16].copy_from_slice(&1u32.to_be_bytes());
            let mut mdhd_p = vec![0u8; 24];
            mdhd_p[12..16].copy_from_slice(&1000u32.to_be_bytes());
            let mut hdlr_p = vec![0u8; 25];
            hdlr_p[8..12].copy_from_slice(b"vide");
            let mdia = mk_box(
                *b"mdia",
                &[
                    mk_box(*b"mdhd", &mdhd_p),
                    mk_box(*b"hdlr", &hdlr_p),
                    mk_box(*b"minf", &mk_box(*b"stbl", &mk_box(*b"stsd", &[0u8; 8]))),
                ]
                .concat(),
            );
            let trak = mk_box(*b"trak", &[mk_box(*b"tkhd", &tkhd_p), mdia].concat());
            let mut trex_p = [0u8; 24];
            trex_p[4..8].copy_from_slice(&1u32.to_be_bytes());
            trex_p[8..12].copy_from_slice(&1u32.to_be_bytes());
            let mvex = mk_box(*b"mvex", &mk_box(*b"trex", &trex_p));
            let moov = mk_box(*b"moov", &[mk_box(*b"mvhd", &mvhd_p), trak, mvex].concat());
            [mk_box(*b"ftyp", &ftyp_p), moov].concat()
        };

        let make_m4s = |dts: u64, payload: &[u8]| {
            let mfhd = mk_box(*b"mfhd", &[0, 0, 0, 0, 0, 0, 0, 1]); // duplicate seq=1
            let mut tfhd_p = Vec::new();
            tfhd_p.extend_from_slice(&0x000001u32.to_be_bytes());
            tfhd_p.extend_from_slice(&1u32.to_be_bytes());
            tfhd_p.extend_from_slice(&0u64.to_be_bytes()); // offset 0 of this segment!
            let tfhd = mk_box(*b"tfhd", &tfhd_p);
            let mut tfdt_p = [0u8; 12];
            tfdt_p[0] = 1;
            tfdt_p[4..12].copy_from_slice(&dts.to_be_bytes());
            let tfdt = mk_box(*b"tfdt", &tfdt_p);
            let build = |off: i32| {
                let mut trun_p = Vec::new();
                trun_p.extend_from_slice(&0x000301u32.to_be_bytes());
                trun_p.extend_from_slice(&1u32.to_be_bytes());
                trun_p.extend_from_slice(&off.to_be_bytes());
                trun_p.extend_from_slice(&2000u32.to_be_bytes());
                trun_p.extend_from_slice(&(payload.len() as u32).to_be_bytes());
                let traf = mk_box(*b"traf", &[tfhd.clone(), tfdt.clone(), mk_box(*b"trun", &trun_p)].concat());
                mk_box(*b"moof", &[mfhd.clone(), traf].concat())
            };
            let dummy = build(0);
            [build((dummy.len() + 8) as i32), mk_box(*b"mdat", payload)].concat()
        };

        let seg0 = make_m4s(0, b"FMP4_HLS_0");
        let seg1 = make_m4s(2000, b"FMP4_HLS_1");
        let m3u8 = "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:2.0,\ns0.m4s\n#EXTINF:2.0,\ns1.m4s\n#EXT-X-ENDLIST\n";

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let req = read_http_request(&mut stream).await;
                let (path, _) = parse_request_path_and_range(&req);
                match path.as_str() {
                    "/fmp4.m3u8" => write_http_response(&mut stream, "200 OK", &[], m3u8.as_bytes()).await,
                    "/init.mp4" => write_http_response(&mut stream, "200 OK", &[], &init).await,
                    "/s0.m4s" => write_http_response(&mut stream, "200 OK", &[], &seg0).await,
                    "/s1.m4s" => write_http_response(&mut stream, "200 OK", &[], &seg1).await,
                    _ => write_http_response(&mut stream, "404 Not Found", &[], b"").await,
                }
            }
        });

        let dir = tempdir().unwrap();
        let out_path = dir.path().join("hls_fmp4.mp4");
        let fmt = make_test_format(VodStreamKind::Hls {
            manifest_url: format!("http://{addr}/fmp4.m3u8"),
            audio_manifest_url: None,
        });
        let seg_events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seg_events_cb = Arc::clone(&seg_events);
        let mut opts = VodDownloadOptions::new(out_path.clone());
        opts.on_progress = Some(Arc::new(move |p| {
            if p.stage == VodStage::DownloadingSegments {
                seg_events_cb
                    .lock()
                    .unwrap()
                    .push((p.segments_done.unwrap(), p.downloaded_bytes));
            }
        }));

        let res = download_format(&Client::new(), &fmt, opts).await.unwrap();
        assert_eq!(res.output_path, out_path);
        assert!(res.muxed_in_process);

        // Verify strictly monotonic segment progress callbacks
        let evs = seg_events.lock().unwrap();
        assert_eq!(evs.len(), 3);
        assert_eq!(evs.iter().map(|(d, _)| *d).collect::<Vec<_>>(), vec![1, 2, 3]);
        assert!(evs.windows(2).all(|w| w[0].1 <= w[1].1));

        // Verify normalized fMP4 contains sidx, mehd, and both payloads cleanly
        let out_bytes = tokio::fs::read(&out_path).await.unwrap();
        assert!(out_bytes.windows(4).any(|w| w == b"sidx"));
        assert!(out_bytes.windows(4).any(|w| w == b"mehd"));
        assert!(out_bytes.windows(10).any(|w| w == b"FMP4_HLS_0"));
        assert!(out_bytes.windows(10).any(|w| w == b"FMP4_HLS_1"));

        // Verify zero leftover temp files/dirs in directory
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(entries, vec!["hls_fmp4.mp4".to_string()]);

        server.await.unwrap();
    }
}
