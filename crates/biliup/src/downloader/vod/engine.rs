use super::muxer::{is_isobmff_file, mux_isobmff_tracks};
use super::types::{
    CancelToken, ExternalMuxHook, ProgressCallback, VodDownloadOptions, VodDownloadResult,
    VodError, VodFormat, VodProgress, VodResult, VodStage, VodStreamKind,
    parse_hls_master_qualities, validate_vod_url,
};
use futures::stream::{FuturesUnordered, StreamExt};
use reqwest::header::{CONTENT_RANGE, HeaderMap, HeaderName, HeaderValue, RANGE};
use reqwest::{Client, Response, StatusCode};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Mutex, Semaphore};

const COPY_BUF_SIZE: usize = 64 * 1024;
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
            let part_path = part_path_for(&options.output_path);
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
                let part_path = part_path_for(&options.output_path);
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
            let video_part = sibling_part_path(&options.output_path, "video.part");
            let audio_part = sibling_part_path(&options.output_path, "audio.part");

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
                options.external_mux.as_ref(),
            )
            .await;

            match mux_res {
                Ok(muxed_in_process) => {
                    cleanup_files(&[&video_part, &audio_part]).await;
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
                Err(e) => {
                    if matches!(e, VodError::Cancelled) {
                        cleanup_files(&[&video_part, &audio_part]).await;
                    }
                    Err(e)
                }
            }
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

fn part_path_for(output_path: &Path) -> PathBuf {
    let mut os = output_path.as_os_str().to_os_string();
    os.push(".part");
    PathBuf::from(os)
}

fn sibling_part_path(output_path: &Path, suffix: &str) -> PathBuf {
    let stem = output_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("vod");
    let name = format!("{stem}.{suffix}");
    match output_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(name),
        _ => PathBuf::from(name),
    }
}

fn sibling_hls_temp_dir(output_path: &Path, label: &str) -> PathBuf {
    let seq = TMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let stem = output_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("vod");
    let name = format!(".vod_hls_{stem}_{label}_{pid}_{seq}");
    match output_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(name),
        _ => PathBuf::from(name),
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

    fn update(&mut self, current_bytes: u64, force: bool) -> Option<u64> {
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
        if force || now.duration_since(self.last_emit) >= PROGRESS_INTERVAL {
            self.last_emit = now;
            Some(self.smoothed_bps.max(0.0) as u64)
        } else {
            None
        }
    }
}

fn parse_content_range_start_total(header_val: &str) -> (Option<u64>, Option<u64>) {
    let Some(rest) = header_val
        .trim()
        .strip_prefix("bytes ")
        .or_else(|| header_val.trim().strip_prefix("BYTES "))
    else {
        return (None, None);
    };
    let Some((range_part, total_part)) = rest.split_once('/') else {
        return (None, None);
    };
    let total = if total_part.trim() == "*" {
        None
    } else {
        total_part.trim().parse::<u64>().ok()
    };
    let start = if range_part.trim() == "*" {
        None
    } else {
        range_part
            .split_once('-')
            .and_then(|(s, _)| s.trim().parse::<u64>().ok())
    };
    (start, total)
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
    for url in candidates {
        validate_vod_url(url)?;
    }

    let mut existing_len = tokio::fs::metadata(part_path)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    let mut meter = SpeedMeter::new(existing_len);
    let mut last_err: Option<VodError> = None;

    for round in 0..max_retries {
        if cancel.is_cancelled() {
            return Err(VodError::Cancelled);
        }

        for url in candidates {
            if cancel.is_cancelled() {
                return Err(VodError::Cancelled);
            }

            let mut req = client.get(url.as_str()).headers(headers.clone());
            if existing_len > 0 {
                req = req.header(RANGE, format!("bytes={existing_len}-"));
            }

            let resp = match send_cancellable(req, cancel).await {
                Ok(r) => r,
                Err(VodError::Cancelled) => return Err(VodError::Cancelled),
                Err(e) => {
                    last_err = Some(e);
                    continue;
                }
            };

            let status = resp.status();
            let content_range = resp
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);

            let (file, total_for_this_file) = match status {
                StatusCode::PARTIAL_CONTENT if existing_len > 0 => {
                    let (cr_start, cr_total) = content_range
                        .as_deref()
                        .map(parse_content_range_start_total)
                        .unwrap_or((None, None));
                    if let Some(start) = cr_start
                        && start != existing_len
                    {
                        // Unexpected range start; reset and fall back to a fresh request.
                        let expected = existing_len;
                        existing_len = 0;
                        let _ = tokio::fs::remove_file(part_path).await;
                        last_err = Some(VodError::custom(format!(
                            "服务器返回了不匹配的 Range 起始偏移: 期望 {expected}，实际 {start}"
                        )));
                        continue;
                    }
                    let total = cr_total
                        .or_else(|| resp.content_length().map(|len| existing_len.saturating_add(len)));
                    let file = tokio::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(part_path)
                        .await?;
                    (file, total)
                }
                StatusCode::OK | StatusCode::PARTIAL_CONTENT => {
                    // Server ignored Range or starting fresh.
                    existing_len = 0;
                    meter = SpeedMeter::new(0);
                    let total = resp.content_length();
                    let file = tokio::fs::File::create(part_path).await?;
                    (file, total)
                }
                StatusCode::RANGE_NOT_SATISFIABLE => {
                    let (_, cr_total) = content_range
                        .as_deref()
                        .map(parse_content_range_start_total)
                        .unwrap_or((None, None));
                    if let Some(total) = cr_total
                        && total > 0
                        && existing_len == total
                    {
                        // Already completely downloaded.
                        let combined_total = known_prev_total
                            .map(|p| p.saturating_add(total))
                            .or(if progress_offset == 0 { Some(total) } else { None });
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
                    // Stale/oversized .part file; restart from 0.
                    existing_len = 0;
                    let _ = tokio::fs::remove_file(part_path).await;
                    last_err = Some(VodError::custom("Range 请求无效，准备重新下载"));
                    continue;
                }
                code => {
                    last_err = Some(VodError::custom(format!("HTTP 下载失败: {code} ({url})")));
                    continue;
                }
            };

            let mut writer = tokio::io::BufWriter::with_capacity(COPY_BUF_SIZE, file);
            let mut stream = resp.bytes_stream();
            let mut stream_err: Option<VodError> = None;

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
                        existing_len = existing_len.saturating_add(chunk.len() as u64);
                        if let Some(speed) = meter.update(existing_len, false) {
                            emit_progress(
                                on_progress,
                                VodProgress {
                                    stage,
                                    downloaded_bytes: progress_offset.saturating_add(existing_len),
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

            if let Some(err) = stream_err {
                last_err = Some(err);
                continue;
            }

            if let Some(expected_total) = total_for_this_file
                && existing_len < expected_total
            {
                last_err = Some(VodError::custom(format!(
                    "连接提前结束（已下载 {existing_len} / {expected_total} 字节）"
                )));
                continue;
            }

            let speed = meter.update(existing_len, true).unwrap_or(0);
            emit_progress(
                on_progress,
                VodProgress {
                    stage,
                    downloaded_bytes: progress_offset.saturating_add(existing_len),
                    total_bytes: combined_total.or(Some(progress_offset.saturating_add(existing_len))),
                    speed_bytes_per_sec: speed,
                    segments_done: None,
                    segments_total: None,
                },
            );
            return Ok(existing_len);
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
    external_mux: Option<&ExternalMuxHook>,
) -> VodResult<bool> {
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
        let pure_res = tokio::task::spawn_blocking(move || {
            mux_isobmff_tracks(&v_path, &a_path, &o_path)
        })
        .await
        .map_err(|e| VodError::Mux(format!("本地 MP4 封装线程异常: {e}")))?;

        match pure_res {
            Ok(()) => return Ok(true),
            Err(mux_err) => {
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

    let (resolved_video_url, resolved_video_text, resolved_audio_url) =
        if video_manifest_text.contains("#EXT-X-STREAM-INF:") {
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
                fetch_text_cancellable(client, &v_url, headers, &options.cancel, max_retries)
                    .await?;
            let final_aud = audio_manifest_url
                .map(str::to_string)
                .or(v_aud);
            (final_url, text, final_aud)
        } else {
            (
                video_playlist_url,
                video_manifest_text,
                audio_manifest_url.map(str::to_string),
            )
        };

    let video_pl = parse_hls_media_playlist(&resolved_video_url, &resolved_video_text)?;
    let video_part = sibling_part_path(&options.output_path, "video.part");
    let audio_part = sibling_part_path(&options.output_path, "audio.part");
    let video_seg_dir = sibling_hls_temp_dir(&options.output_path, "video");
    let audio_seg_dir = sibling_hls_temp_dir(&options.output_path, "audio");

    let video_bytes = match download_hls_playlist_to_file(
        client,
        &video_pl,
        headers,
        &video_seg_dir,
        &video_part,
        0,
        options,
        max_retries,
    )
    .await
    {
        Ok(n) => n,
        Err(e) => {
            let _ = tokio::fs::remove_dir_all(&video_seg_dir).await;
            if matches!(e, VodError::Cancelled) {
                cleanup_files(&[&video_part, &audio_part]).await;
            }
            return Err(e);
        }
    };
    let _ = tokio::fs::remove_dir_all(&video_seg_dir).await;

    if let Some(aud_url) = resolved_audio_url {
        let (final_aud_url, aud_text) = match fetch_text_cancellable(
            client,
            &aud_url,
            headers,
            &options.cancel,
            max_retries,
        )
        .await
        {
            Ok(pair) => pair,
            Err(e) => {
                if matches!(e, VodError::Cancelled) {
                    cleanup_files(&[&video_part, &audio_part]).await;
                }
                return Err(e);
            }
        };

        let audio_pl = parse_hls_media_playlist(&final_aud_url, &aud_text)?;
        let audio_bytes = match download_hls_playlist_to_file(
            client,
            &audio_pl,
            headers,
            &audio_seg_dir,
            &audio_part,
            video_bytes,
            options,
            max_retries,
        )
        .await
        {
            Ok(n) => n,
            Err(e) => {
                let _ = tokio::fs::remove_dir_all(&audio_seg_dir).await;
                if matches!(e, VodError::Cancelled) {
                    cleanup_files(&[&video_part, &audio_part]).await;
                }
                return Err(e);
            }
        };
        let _ = tokio::fs::remove_dir_all(&audio_seg_dir).await;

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

        let muxed_in_process = match mux_video_and_audio(
            &video_part,
            &audio_part,
            &options.output_path,
            options.external_mux.as_ref(),
        )
        .await
        {
            Ok(m) => m,
            Err(e) => {
                if matches!(e, VodError::Cancelled) {
                    cleanup_files(&[&video_part, &audio_part]).await;
                }
                return Err(e);
            }
        };

        cleanup_files(&[&video_part, &audio_part]).await;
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

    // Single HLS stream (either fMP4 or MPEG-TS).
    let wants_mp4 = options
        .output_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("mp4"));
    if wants_mp4
        && let Some(hook) = options.external_mux.as_ref()
    {
        let check_path = video_part.clone();
        let is_ts = tokio::task::spawn_blocking(move || is_mpegts_file(&check_path))
            .await
            .unwrap_or(false);
        if is_ts {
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
    }

    atomic_rename(&video_part, &options.output_path).await?;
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

fn is_mpegts_file(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 377];
    let n = f.read(&mut buf).unwrap_or(0);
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
                    let final_url = resp.url().to_string();
                    let text = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(VodError::Cancelled),
                        res = resp.text() => res?,
                    };
                    return Ok((final_url, text));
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
    let mut init_segment = None;
    let mut segments = Vec::new();
    let mut pending_byterange: Option<(u64, Option<u64>)> = None;
    let mut last_range_end: u64 = 0;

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
            let byte_range = attrs
                .get("BYTERANGE")
                .and_then(|s| parse_byterange(s))
                .map(|(len, off)| {
                    let start = off.unwrap_or(0);
                    (start, start.saturating_add(len).saturating_sub(1))
                });
            init_segment = Some(HlsSegment {
                url: resolved,
                byte_range,
            });
        } else if let Some(br_raw) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            pending_byterange = parse_byterange(br_raw);
        } else if line.starts_with('#') {
            continue;
        } else {
            let resolved = resolve_hls_url(&base, line)?;
            validate_vod_url(&resolved)?;
            let byte_range = pending_byterange.take().map(|(len, off)| {
                let start = off.unwrap_or(last_range_end);
                let end = start.saturating_add(len).saturating_sub(1);
                last_range_end = end.saturating_add(1);
                (start, end)
            });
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

fn parse_byterange(raw: &str) -> Option<(u64, Option<u64>)> {
    let trimmed = raw.trim().trim_matches('"');
    if let Some((len_s, off_s)) = trimmed.split_once('@') {
        let len = len_s.trim().parse::<u64>().ok()?;
        let off = off_s.trim().parse::<u64>().ok()?;
        if len == 0 {
            return None;
        }
        Some((len, Some(off)))
    } else {
        let len = trimmed.parse::<u64>().ok()?;
        if len == 0 {
            return None;
        }
        Some((len, None))
    }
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
) -> VodResult<u64> {
    tokio::fs::create_dir_all(seg_dir).await?;

    let mut tasks_spec: Vec<(PathBuf, HlsSegment)> = Vec::with_capacity(
        playlist.segments.len() + usize::from(playlist.init_segment.is_some()),
    );
    if let Some(init) = &playlist.init_segment {
        tasks_spec.push((seg_dir.join("init.seg"), init.clone()));
    }
    for (idx, seg) in playlist.segments.iter().enumerate() {
        tasks_spec.push((seg_dir.join(format!("seg_{idx:08}.seg")), seg.clone()));
    }

    let total_segments = tasks_spec.len();
    let concurrency = options.hls_concurrency.clamp(1, 8);
    let sem = Arc::new(Semaphore::new(concurrency));
    let done_count = Arc::new(AtomicUsize::new(0));
    let bytes_count = Arc::new(AtomicU64::new(0));
    let meter = Arc::new(Mutex::new(SpeedMeter::new(0)));

    let mut futs = FuturesUnordered::new();
    for (seg_path, seg) in &tasks_spec {
        let client = client.clone();
        let headers = headers.clone();
        let cancel = options.cancel.clone();
        let on_progress = options.on_progress.clone();
        let sem = Arc::clone(&sem);
        let done_count = Arc::clone(&done_count);
        let bytes_count = Arc::clone(&bytes_count);
        let meter = Arc::clone(&meter);
        let seg_path = seg_path.clone();
        let seg = seg.clone();

        futs.push(async move {
            let _permit = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(VodError::Cancelled),
                res = sem.acquire_owned() => res.map_err(|_| VodError::Cancelled)?,
            };
            let n = download_single_segment(
                &client,
                &seg,
                &headers,
                &seg_path,
                &cancel,
                max_retries,
            )
            .await?;
            let cur_bytes = bytes_count.fetch_add(n, Ordering::Relaxed) + n;
            let cur_done = done_count.fetch_add(1, Ordering::Relaxed) + 1;
            let speed = meter
                .lock()
                .await
                .update(cur_bytes, cur_done == total_segments)
                .unwrap_or(0);
            emit_progress(
                on_progress.as_ref(),
                VodProgress {
                    stage: VodStage::DownloadingSegments,
                    downloaded_bytes: progress_offset.saturating_add(cur_bytes),
                    total_bytes: None,
                    speed_bytes_per_sec: speed,
                    segments_done: Some(cur_done),
                    segments_total: Some(total_segments),
                },
            );
            Ok(())
        });
    }

    while let Some(res) = futs.next().await {
        res?;
    }

    if options.cancel.is_cancelled() {
        return Err(VodError::Cancelled);
    }

    // Assemble segments in exact sequence order (init segment first if present).
    let out_file = tokio::fs::File::create(output_part).await?;
    let mut writer = tokio::io::BufWriter::with_capacity(COPY_BUF_SIZE, out_file);
    let mut buf = vec![0u8; COPY_BUF_SIZE];
    let mut assembled_bytes = 0u64;

    for (seg_path, _) in &tasks_spec {
        if options.cancel.is_cancelled() {
            return Err(VodError::Cancelled);
        }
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

    Ok(assembled_bytes)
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
        let mut req = client.get(&seg.url).headers(headers.clone());
        if let Some((start, end)) = seg.byte_range {
            req = req.header(RANGE, format!("bytes={start}-{end}"));
        }
        match send_cancellable(req, cancel).await {
            Ok(resp) => {
                if !resp.status().is_success() {
                    last_err = Some(VodError::custom(format!(
                        "下载 HLS 分片失败: HTTP {} ({})",
                        resp.status(),
                        seg.url
                    )));
                } else {
                    let mut file = tokio::fs::File::create(dst_path).await?;
                    let mut stream = resp.bytes_stream();
                    let mut written = 0u64;
                    let mut failed = None;
                    loop {
                        let chunk = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return Err(VodError::Cancelled),
                            item = stream.next() => item,
                        };
                        match chunk {
                            Some(Ok(bytes)) => {
                                file.write_all(&bytes).await?;
                                written = written.saturating_add(bytes.len() as u64);
                            }
                            Some(Err(e)) => {
                                failed = Some(VodError::Reqwest(e));
                                break;
                            }
                            None => break,
                        }
                    }
                    file.flush().await?;
                    if let Some(err) = failed {
                        last_err = Some(err);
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
        let part_path = part_path_for(&out_path);
        let url = format!("http://{addr}/video.mp4");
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
        let part_resume = part_path_for(&out_resume);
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
        let fmt = make_test_format(VodStreamKind::Dash {
            video_url: format!("http://{addr}/video.m4s"),
            video_backup_urls: vec![],
            audio_url: Some(format!("http://{addr}/audio.m4s")),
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
        assert!(!sibling_part_path(&out_path, "video.part").exists());
        assert!(!sibling_part_path(&out_path, "audio.part").exists());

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
}
