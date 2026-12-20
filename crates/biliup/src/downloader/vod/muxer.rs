use super::types::{CancelToken, VodError, VodResult};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Maximum size we allow for in-memory metadata boxes (`moov`, `moof`, `ftyp`)
/// to guard against malformed or adversarial files causing OOM on mobile devices.
const MAX_METADATA_BOX_BYTES: u64 = 128 * 1024 * 1024;
const MAX_MOOF_BOX_BYTES: u64 = 64 * 1024 * 1024;
const COPY_BUF_SIZE: usize = 64 * 1024;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Returns `true` when `path` begins with a valid ISO-BMFF box header
/// (`ftyp`, `styp`, `moov`, `sidx`, `moof`, `free`, `wide`, `skip`, or `mdat`).
pub fn is_isobmff_file(path: &Path) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let Ok(file_len) = file.metadata().map(|m| m.len()) else {
        return false;
    };
    let Ok(Some((box_type, _))) = read_box_header(&mut file, 0, file_len) else {
        return false;
    };
    matches!(
        &box_type,
        b"ftyp" | b"styp" | b"moov" | b"sidx" | b"moof" | b"free" | b"wide" | b"skip" | b"mdat"
    )
}

/// Pure-Rust ISO-BMFF (MP4/fMP4) two-track muxer (video + audio -> single `.mp4`).
///
/// Supports both:
/// - Fragmented MP4 (fMP4 / DASH `.m4s` / `.mp4` with `moov` + `moof`/`mdat` pairs)
/// - Standard non-fragmented MP4 (`ftyp` + `moov` + `mdat` with `stco`/`co64`)
///
/// Streams `mdat` payloads directly from disk using a fixed buffer so large 4K files
/// consume minimal memory on mobile devices. Writes to a sibling temp file and
/// atomically renames to `output_path` on success.
pub fn mux_isobmff_tracks(
    video_path: &Path,
    audio_path: &Path,
    output_path: &Path,
) -> VodResult<()> {
    mux_isobmff_tracks_cancellable(video_path, audio_path, output_path, &CancelToken::new())
}

/// Cancellable variant of [`mux_isobmff_tracks`].
pub fn mux_isobmff_tracks_cancellable(
    video_path: &Path,
    audio_path: &Path,
    output_path: &Path,
    cancel: &CancelToken,
) -> VodResult<()> {
    mux_isobmff_tracks_with_segments(video_path, audio_path, output_path, &[], &[], cancel)
}

/// Internal entry point that also accepts per-segment start offsets for assembled HLS inputs.
pub(crate) fn mux_isobmff_tracks_with_segments(
    video_path: &Path,
    audio_path: &Path,
    output_path: &Path,
    video_seg_offsets: &[u64],
    audio_seg_offsets: &[u64],
    cancel: &CancelToken,
) -> VodResult<()> {
    check_cancelled(cancel)?;

    let mut video_file = File::open(video_path)
        .map_err(|e| VodError::Mux(format!("无法打开视频文件 {}: {e}", video_path.display())))?;
    let mut audio_file = File::open(audio_path)
        .map_err(|e| VodError::Mux(format!("无法打开音频文件 {}: {e}", audio_path.display())))?;

    let video_len = video_file
        .metadata()
        .map_err(|e| VodError::Mux(format!("无法读取视频文件大小: {e}")))?
        .len();
    let audio_len = audio_file
        .metadata()
        .map_err(|e| VodError::Mux(format!("无法读取音频文件大小: {e}")))?
        .len();

    let video_scan = scan_top_level(&mut video_file, video_len, "视频", cancel)?;
    let audio_scan = scan_top_level(&mut audio_file, audio_len, "音频", cancel)?;

    let video_moov_loc = video_scan
        .moov
        .ok_or_else(|| VodError::Mux("视频文件缺少 moov box".into()))?;
    let audio_moov_loc = audio_scan
        .moov
        .ok_or_else(|| VodError::Mux("音频文件缺少 moov box".into()))?;

    let video_moov = read_box_payload(
        &mut video_file,
        video_moov_loc,
        MAX_METADATA_BOX_BYTES,
        "视频 moov",
    )?;
    let audio_moov = read_box_payload(
        &mut audio_file,
        audio_moov_loc,
        MAX_METADATA_BOX_BYTES,
        "音频 moov",
    )?;

    let video_ftyp = match video_scan.ftyp {
        Some(loc) => Some(read_box_payload(&mut video_file, loc, 1024 * 1024, "视频 ftyp")?),
        None => None,
    };
    let audio_ftyp = match audio_scan.ftyp {
        Some(loc) => Some(read_box_payload(&mut audio_file, loc, 1024 * 1024, "音频 ftyp")?),
        None => None,
    };

    let video_is_frag = !video_scan.fragments.is_empty();
    let audio_is_frag = !audio_scan.fragments.is_empty();

    if video_is_frag != audio_is_frag {
        return Err(VodError::Mux(
            "视频与音频容器格式不匹配（一个为分段 fMP4，另一个为非分段 MP4）".into(),
        ));
    }

    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| VodError::Mux(format!("无法创建输出目录 {}: {e}", parent.display())))?;
    }

    let tmp_path = sibling_temp_path(output_path);
    let mut temp_guard = TempFileGuard::new(tmp_path.clone());

    let result: VodResult<()> = {
        let out_file = File::create(&tmp_path)
            .map_err(|e| VodError::Mux(format!("无法创建临时输出文件: {e}")))?;
        let mut writer = BufWriter::with_capacity(COPY_BUF_SIZE, out_file);

        if video_is_frag {
            mux_fragmented(
                &mut video_file,
                &mut audio_file,
                video_ftyp.as_deref(),
                audio_ftyp.as_deref(),
                &video_moov,
                &audio_moov,
                &video_scan.fragments,
                &audio_scan.fragments,
                video_seg_offsets,
                audio_seg_offsets,
                &mut writer,
                cancel,
            )?;
        } else {
            mux_progressive(
                &mut video_file,
                &mut audio_file,
                video_ftyp.as_deref(),
                audio_ftyp.as_deref(),
                &video_moov,
                &audio_moov,
                &video_scan.mdats,
                &audio_scan.mdats,
                &mut writer,
                cancel,
            )?;
        }

        check_cancelled(cancel)?;
        writer
            .flush()
            .map_err(|e| VodError::Mux(format!("写入临时文件失败: {e}")))?;
        let out_file = writer
            .into_inner()
            .map_err(|e| VodError::Mux(format!("刷新缓冲区失败: {}", e.error())))?;
        drop(out_file);
        Ok(())
    };

    result?;

    fs::rename(&tmp_path, output_path).map_err(|e| {
        VodError::Mux(format!(
            "重命名临时文件到 {} 失败: {e}",
            output_path.display()
        ))
    })?;
    temp_guard.defuse();
    Ok(())
}

/// Normalizes a single-stream concatenated fMP4 file (e.g. single-variant HLS fMP4):
/// - Normalizes `ftyp` brands (`dash`/`msdh`/`msix` -> `iso5`, adds `mp42`).
/// - Rewrites `mfhd.sequence_number` monotonically (`1, 2, ...`).
/// - Resolves per-segment `tfhd.base_data_offset`, strips it when safe (`default-base-is-moof`),
///   and rewrites `trun.data_offset` with strict bounds checks.
/// - Scans `moof`s to compute real duration (`mehd`, `mvhd`, `tkhd` when 0) and emits a valid
///   top-level `sidx` before the first `moof`.
///
/// Returns `Ok(true)` if the file was fragmented and normalized into `output_path`,
/// or `Ok(false)` if the file was non-fragmented (caller may simply rename `input_path`).
pub(crate) fn normalize_single_fmp4(
    input_path: &Path,
    output_path: &Path,
    seg_offsets: &[u64],
    cancel: &CancelToken,
) -> VodResult<bool> {
    check_cancelled(cancel)?;

    let mut in_file = File::open(input_path)
        .map_err(|e| VodError::Mux(format!("无法打开 fMP4 文件 {}: {e}", input_path.display())))?;
    let in_len = in_file
        .metadata()
        .map_err(|e| VodError::Mux(format!("无法读取 fMP4 文件大小: {e}")))?
        .len();

    let scan = scan_top_level(&mut in_file, in_len, "fMP4", cancel)?;
    if scan.fragments.is_empty() {
        return Ok(false);
    }
    let moov_loc = scan
        .moov
        .ok_or_else(|| VodError::Mux("fMP4 文件缺少 moov box".into()))?;
    let moov_payload = read_box_payload(&mut in_file, moov_loc, MAX_METADATA_BOX_BYTES, "fMP4 moov")?;
    let ftyp_payload = match scan.ftyp {
        Some(loc) => Some(read_box_payload(&mut in_file, loc, 1024 * 1024, "fMP4 ftyp")?),
        None => None,
    };

    let parsed = parse_moov(&moov_payload, "fMP4")?;
    let (orig_mvhd_ts, orig_mvhd_dur) = parse_mvhd_timing(parsed.mvhd)?;
    let trex_map = parse_trex_map(parsed.mvex)?;

    struct SingleTrackMeta<'a> {
        trak_payload: &'a [u8],
        track_id: u32,
        handler: Option<[u8; 4]>,
        mdhd_timescale: u32,
    }

    let mut tracks = Vec::with_capacity(parsed.traks.len());
    let mut max_track_id = 0u32;
    let mut track_id_map: HashMap<u32, u32> = HashMap::new();
    for t in &parsed.traks {
        let tid = extract_trak_id(t)?;
        max_track_id = max_track_id.max(tid);
        track_id_map.insert(tid, tid);
        tracks.push(SingleTrackMeta {
            trak_payload: t,
            track_id: tid,
            handler: find_track_handler_type(t),
            mdhd_timescale: extract_mdhd_timescale(t).unwrap_or(0),
        });
    }

    // Reference track for sidx: prefer video track, else first track.
    let ref_idx = tracks
        .iter()
        .position(|t| t.handler == Some(*b"vide"))
        .unwrap_or(0);
    let ref_track_id = tracks[ref_idx].track_id;
    let out_movie_ts = resolve_movie_timescale(
        orig_mvhd_ts,
        tracks[ref_idx].mdhd_timescale,
    );
    let ref_timescale = if tracks[ref_idx].mdhd_timescale > 0 {
        tracks[ref_idx].mdhd_timescale
    } else {
        out_movie_ts
    };

    // Pre-scan all fragments to compute real per-track durations, sidx entries, and exact moof sizes.
    let mut track_timing: HashMap<u32, TrackTimingAccum> = HashMap::new();
    struct NormFragInfo {
        loc: FragmentLoc,
        seg_base: Option<u64>,
        rewritten_moof_size: u64,
        mdat_total_size: u64,
        has_ref_track: bool,
        ref_tfdt: Option<u64>,
        ref_first_cto: i64,
        ref_duration: u64,
        ref_starts_with_sap: bool,
    }
    let mut frags_info = Vec::with_capacity(scan.fragments.len());

    for loc in &scan.fragments {
        check_cancelled(cancel)?;
        let seg_base = resolve_seg_base(loc, seg_offsets);
        let moof_payload = read_box_payload(&mut in_file, loc.moof, MAX_MOOF_BOX_BYTES, "fMP4 moof")?;
        let pass1 = build_moof_pass1(
            &moof_payload,
            loc,
            seg_base,
            1,
            &track_id_map,
            &trex_map,
        )?;
        let Some(pass1) = pass1 else {
            continue;
        };

        let mut has_ref = false;
        let mut ref_tfdt = None;
        let mut ref_first_cto = 0i64;
        let mut ref_dur = 0u64;
        let mut ref_sap = false;

        for info in &pass1.kept_traf_infos {
            let acc = track_timing.entry(info.orig_track_id).or_default();
            acc.record(info.tfdt, info.duration);
            if info.orig_track_id == ref_track_id {
                if !has_ref {
                    has_ref = true;
                    ref_tfdt = info.tfdt;
                    ref_first_cto = info.first_cto;
                    ref_sap = info.starts_with_sap;
                }
                ref_dur = ref_dur.saturating_add(info.duration);
            }
        }

        let mdat_payload_sum: u64 = loc.mdats.iter().map(|m| m.payload_size).sum();
        let mdat_total_size = if pass1.total_samples == 0 && loc.mdats.is_empty() {
            0
        } else {
            box_header_size_for_payload(mdat_payload_sum)?
                .checked_add(mdat_payload_sum)
                .ok_or_else(|| VodError::Mux("mdat 长度溢出".into()))?
        };

        frags_info.push(NormFragInfo {
            loc: loc.clone(),
            seg_base,
            rewritten_moof_size: pass1.new_moof_size,
            mdat_total_size,
            has_ref_track: has_ref,
            ref_tfdt,
            ref_first_cto,
            ref_duration: ref_dur,
            ref_starts_with_sap: ref_sap,
        });
    }

    if frags_info.is_empty() {
        return Err(VodError::Mux("fMP4 文件中未找到任何匹配轨道的有效 moof 片段".into()));
    }

    // Compute per-track durations in movie timescale and overall movie duration.
    let mut track_dur_in_movie_ts: HashMap<u32, u64> = HashMap::new();
    let mut computed_movie_dur = 0u64;
    for t in &tracks {
        let dur_in_mdhd = track_timing
            .get(&t.track_id)
            .map(TrackTimingAccum::total_duration)
            .unwrap_or(0);
        let ts = if t.mdhd_timescale > 0 {
            t.mdhd_timescale
        } else {
            out_movie_ts
        };
        let dur_movie = scale_duration(dur_in_mdhd, ts, out_movie_ts);
        track_dur_in_movie_ts.insert(t.track_id, dur_movie);
        computed_movie_dur = computed_movie_dur.max(dur_movie);
    }

    let existing_mehd = parsed
        .mvex
        .and_then(parse_mehd_duration)
        .map(|d| {
            if orig_mvhd_ts > 0 && orig_mvhd_ts != out_movie_ts {
                scale_duration(d, orig_mvhd_ts, out_movie_ts)
            } else {
                d
            }
        });
    let final_mehd_dur = existing_mehd
        .unwrap_or(0)
        .max(computed_movie_dur);

    let mvhd_existing_dur = if orig_mvhd_ts > 0 {
        orig_mvhd_dur.filter(|&d| d > 0)
    } else {
        None
    };
    let final_mvhd_dur = mvhd_existing_dur
        .map(|d| d.max(final_mehd_dur))
        .unwrap_or(final_mehd_dur);

    let ftyp_box = build_combined_ftyp(ftyp_payload.as_deref(), None, true)?;
    let next_track_id = max_track_id.saturating_add(1).max(2);
    let mvhd_box = build_mvhd_box(parsed.mvhd, out_movie_ts, final_mvhd_dur, next_track_id)?;

    // Check if any video and audio track share a non-zero alternate_group.
    let mut video_alt_groups = Vec::new();
    let mut audio_alt_groups = Vec::new();
    for t in &tracks {
        if let Some(ag) = extract_tkhd_alternate_group(t.trak_payload)
            && ag != 0
        {
            if t.handler == Some(*b"vide") {
                video_alt_groups.push(ag);
            } else if t.handler == Some(*b"soun") {
                audio_alt_groups.push(ag);
            }
        }
    }
    let clear_alt_group = video_alt_groups
        .iter()
        .any(|g| audio_alt_groups.contains(g));

    let mut moov_payload = Vec::with_capacity(moov_payload.len() + 64);
    moov_payload.extend_from_slice(&mvhd_box);
    for t in &tracks {
        let fallback_dur = track_dur_in_movie_ts
            .get(&t.track_id)
            .copied()
            .filter(|&d| d > 0);
        let rewritten_trak = rewrite_trak(
            t.trak_payload,
            t.track_id,
            orig_mvhd_ts,
            out_movie_ts,
            fallback_dur,
            false, // keep tref in single-stream unless track IDs changed (they did not)
            clear_alt_group,
        )?;
        moov_payload.extend_from_slice(&make_box(*b"trak", &rewritten_trak)?);
    }

    // Build updated mvex with mehd + all trex entries.
    let mut mvex_payload = Vec::new();
    if final_mehd_dur > 0 {
        mvex_payload.extend_from_slice(&build_mehd_box(final_mehd_dur)?);
    }
    for t in &tracks {
        mvex_payload.extend_from_slice(&extract_and_rewrite_trex(
            parsed.mvex,
            t.track_id,
            t.track_id,
        )?);
    }
    moov_payload.extend_from_slice(&make_box(*b"mvex", &mvex_payload)?);
    let moov_box = make_box(*b"moov", &moov_payload)?;

    // Build combined top-level sidx box before first moof.
    let ref_total_dur_in_ref_ts = scale_duration(final_mehd_dur, out_movie_ts, ref_timescale);
    let sidx_items: Vec<SidxFragSpec> = frags_info
        .iter()
        .map(|f| SidxFragSpec {
            is_ref: f.has_ref_track,
            byte_size: f.rewritten_moof_size.saturating_add(f.mdat_total_size),
            tfdt: f.ref_tfdt,
            first_cto: f.ref_first_cto,
            duration: f.ref_duration,
            starts_with_sap: f.ref_starts_with_sap,
        })
        .collect();
    let sidx_box = build_sidx_box(ref_track_id, ref_timescale, &sidx_items, ref_total_dur_in_ref_ts)?;

    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| VodError::Mux(format!("无法创建输出目录 {}: {e}", parent.display())))?;
    }

    let tmp_path = sibling_temp_path(output_path);
    let mut temp_guard = TempFileGuard::new(tmp_path.clone());

    let result: VodResult<()> = {
        let out_file = File::create(&tmp_path)
            .map_err(|e| VodError::Mux(format!("无法创建临时输出文件: {e}")))?;
        let mut writer = BufWriter::with_capacity(COPY_BUF_SIZE, out_file);

        writer
            .write_all(&ftyp_box)
            .map_err(|e| VodError::Mux(format!("写入 ftyp 失败: {e}")))?;
        writer
            .write_all(&moov_box)
            .map_err(|e| VodError::Mux(format!("写入 moov 失败: {e}")))?;
        if let Some(ref sidx) = sidx_box {
            writer
                .write_all(sidx)
                .map_err(|e| VodError::Mux(format!("写入 sidx 失败: {e}")))?;
        }

        let mut current_offset = (ftyp_box.len() as u64)
            .checked_add(moov_box.len() as u64)
            .and_then(|o| o.checked_add(sidx_box.as_ref().map_or(0, |s| s.len() as u64)))
            .ok_or_else(|| VodError::Mux("输出 fMP4 偏移溢出".into()))?;

        let mut copy_buf = vec![0u8; COPY_BUF_SIZE];
        for (seq_idx, item) in frags_info.iter().enumerate() {
            check_cancelled(cancel)?;
            let seq_number = u32::try_from(seq_idx + 1)
                .map_err(|_| VodError::Mux("fragment sequence_number 溢出".into()))?;
            let moof_payload =
                read_box_payload(&mut in_file, item.loc.moof, MAX_MOOF_BOX_BYTES, "fMP4 moof")?;
            let pass1 = build_moof_pass1(
                &moof_payload,
                &item.loc,
                item.seg_base,
                seq_number,
                &track_id_map,
                &trex_map,
            )?
            .ok_or_else(|| VodError::Mux("fMP4 moof 重写异常".into()))?;

            let mdat_payload_sum: u64 = item.loc.mdats.iter().map(|m| m.payload_size).sum();
            let emit_mdat = !(pass1.total_samples == 0 && item.loc.mdats.is_empty());
            let new_mdat_header_size = if emit_mdat {
                box_header_size_for_payload(mdat_payload_sum)?
            } else {
                0
            };
            let new_moof_box = finalize_moof_pass2(
                pass1,
                &item.loc,
                current_offset,
                new_mdat_header_size,
            )?;

            writer
                .write_all(&new_moof_box)
                .map_err(|e| VodError::Mux(format!("写入 moof 失败: {e}")))?;

            if emit_mdat {
                write_box_header(&mut writer, *b"mdat", mdat_payload_sum)?;
                for m in &item.loc.mdats {
                    copy_range(
                        &mut in_file,
                        m.payload_offset,
                        m.payload_size,
                        &mut writer,
                        &mut copy_buf,
                        cancel,
                    )?;
                }
            }

            current_offset = current_offset
                .checked_add(new_moof_box.len() as u64)
                .and_then(|o| o.checked_add(new_mdat_header_size))
                .and_then(|o| o.checked_add(mdat_payload_sum))
                .ok_or_else(|| VodError::Mux("输出 fMP4 偏移溢出".into()))?;
        }

        check_cancelled(cancel)?;
        writer
            .flush()
            .map_err(|e| VodError::Mux(format!("写入临时文件失败: {e}")))?;
        let out_file = writer
            .into_inner()
            .map_err(|e| VodError::Mux(format!("刷新缓冲区失败: {}", e.error())))?;
        drop(out_file);
        Ok(())
    };

    result?;

    fs::rename(&tmp_path, output_path).map_err(|e| {
        VodError::Mux(format!(
            "重命名临时文件到 {} 失败: {e}",
            output_path.display()
        ))
    })?;
    temp_guard.defuse();
    Ok(true)
}

fn check_cancelled(cancel: &CancelToken) -> VodResult<()> {
    if cancel.is_cancelled() {
        Err(VodError::Cancelled)
    } else {
        Ok(())
    }
}

struct TempFileGuard {
    path: PathBuf,
    active: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, active: true }
    }

    fn defuse(&mut self) {
        self.active = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn sibling_temp_path(output_path: &Path) -> PathBuf {
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name = output_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("output.mp4");
    let tmp_name = format!(".{file_name}.{pid}.{seq}.mux.tmp");
    match output_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    }
}

#[derive(Debug, Clone, Copy)]
struct BoxLoc {
    offset: u64,
    payload_offset: u64,
    payload_size: u64,
    total_size: u64,
}

#[derive(Debug, Clone)]
struct FragmentLoc {
    moof: BoxLoc,
    mdats: Vec<BoxLoc>,
    styp_offset: Option<u64>,
}

#[derive(Debug, Default)]
struct TopLevelScan {
    ftyp: Option<BoxLoc>,
    moov: Option<BoxLoc>,
    fragments: Vec<FragmentLoc>,
    mdats: Vec<BoxLoc>,
}

#[derive(Debug, Clone, Copy)]
struct BoxSlice {
    box_type: [u8; 4],
    header_len: usize,
    start: usize,
    end: usize,
}

impl BoxSlice {
    fn payload<'a>(&self, data: &'a [u8]) -> &'a [u8] {
        &data[self.start + self.header_len..self.end]
    }

    fn raw<'a>(&self, data: &'a [u8]) -> &'a [u8] {
        &data[self.start..self.end]
    }
}

fn read_box_header(file: &mut File, offset: u64, file_len: u64) -> VodResult<Option<([u8; 4], BoxLoc)>> {
    if offset >= file_len {
        return Ok(None);
    }
    let remaining = file_len - offset;
    if remaining < 8 {
        return Err(VodError::Mux(format!(
            "截断的 ISO-BMFF box 头（偏移 {offset}，剩余 {remaining} 字节）"
        )));
    }
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| VodError::Mux(format!("文件寻址失败: {e}")))?;
    let mut hdr = [0u8; 8];
    file.read_exact(&mut hdr)
        .map_err(|e| VodError::Mux(format!("读取 box 头失败: {e}")))?;

    let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    let box_type = [hdr[4], hdr[5], hdr[6], hdr[7]];

    let (header_size, total_size) = match size32 {
        0 => (8u64, remaining),
        1 => {
            if remaining < 16 {
                return Err(VodError::Mux(format!(
                    "截断的扩展 ISO-BMFF box 头（偏移 {offset}）"
                )));
            }
            let mut ext = [0u8; 8];
            file.read_exact(&mut ext)
                .map_err(|e| VodError::Mux(format!("读取扩展 box 大小失败: {e}")))?;
            let large = u64::from_be_bytes(ext);
            if large < 16 {
                return Err(VodError::Mux(format!(
                    "非法的扩展 box 大小 {large}（偏移 {offset}）"
                )));
            }
            (16u64, large)
        }
        2..=7 => {
            return Err(VodError::Mux(format!(
                "非法的 box 大小 {size32}（偏移 {offset}）"
            )));
        }
        n => (8u64, u64::from(n)),
    };

    let end = offset
        .checked_add(total_size)
        .ok_or_else(|| VodError::Mux(format!("box 偏移溢出（偏移 {offset}，大小 {total_size}）")))?;
    if end > file_len {
        return Err(VodError::Mux(format!(
            "ISO-BMFF box 越界（{}，偏移 {offset}，结束 {end}，文件长度 {file_len}）",
            fourcc_str(box_type)
        )));
    }

    let payload_offset = offset
        .checked_add(header_size)
        .ok_or_else(|| VodError::Mux("box payload 偏移溢出".into()))?;
    let payload_size = total_size - header_size;

    if &box_type == b"uuid" && payload_size < 16 {
        return Err(VodError::Mux(format!(
            "uuid box 缺少 16 字节 usertype（偏移 {offset}，payload {payload_size} 字节）"
        )));
    }

    Ok(Some((
        box_type,
        BoxLoc {
            offset,
            payload_offset,
            payload_size,
            total_size,
        },
    )))
}

fn scan_top_level(
    file: &mut File,
    file_len: u64,
    label: &str,
    cancel: &CancelToken,
) -> VodResult<TopLevelScan> {
    if file_len == 0 {
        return Err(VodError::Mux(format!("{label}文件为空")));
    }
    let mut scan = TopLevelScan::default();
    let mut offset = 0u64;
    let mut pending_moof: Option<FragmentLoc> = None;
    let mut last_styp_offset: Option<u64> = None;

    while let Some((box_type, loc)) = read_box_header(file, offset, file_len)? {
        check_cancelled(cancel)?;
        match &box_type {
            b"ftyp" => {
                if scan.ftyp.is_none() {
                    scan.ftyp = Some(loc);
                }
            }
            b"styp" => {
                if let Some(prev) = pending_moof.take() {
                    scan.fragments.push(prev);
                }
                last_styp_offset = Some(loc.offset);
            }
            b"moov" => {
                if let Some(prev) = pending_moof.take() {
                    scan.fragments.push(prev);
                }
                if scan.moov.is_none() {
                    scan.moov = Some(loc);
                }
            }
            b"moof" => {
                if let Some(prev) = pending_moof.take() {
                    scan.fragments.push(prev);
                }
                pending_moof = Some(FragmentLoc {
                    moof: loc,
                    mdats: Vec::new(),
                    styp_offset: last_styp_offset,
                });
            }
            b"mdat" => {
                if let Some(ref mut frag) = pending_moof {
                    frag.mdats.push(loc);
                } else {
                    scan.mdats.push(loc);
                }
            }
            _ => {
                // Ignore sidx, free, skip, prft, emsg, uuid, pdin, meta, etc.
            }
        }
        offset = loc
            .offset
            .checked_add(loc.total_size)
            .ok_or_else(|| VodError::Mux(format!("{label}文件偏移溢出")))?;
    }

    if let Some(last) = pending_moof.take() {
        scan.fragments.push(last);
    }

    Ok(scan)
}

fn read_box_payload(file: &mut File, loc: BoxLoc, max_bytes: u64, label: &str) -> VodResult<Vec<u8>> {
    if loc.payload_size > max_bytes {
        return Err(VodError::Mux(format!(
            "{label} 大小超过限制（{} 字节）",
            loc.payload_size
        )));
    }
    let size = usize::try_from(loc.payload_size)
        .map_err(|_| VodError::Mux(format!("{label} 大小超出内存寻址范围")))?;
    let mut buf = vec![0u8; size];
    file.seek(SeekFrom::Start(loc.payload_offset))
        .map_err(|e| VodError::Mux(format!("读取 {label} 寻址失败: {e}")))?;
    file.read_exact(&mut buf)
        .map_err(|e| VodError::Mux(format!("读取 {label} 内容失败: {e}")))?;
    Ok(buf)
}

fn iter_boxes(data: &[u8]) -> VodResult<Vec<BoxSlice>> {
    let mut boxes = Vec::new();
    let mut offset = 0usize;
    let total_len = data.len();

    while offset < total_len {
        let remaining = total_len - offset;
        if remaining < 8 {
            return Err(VodError::Mux(format!(
                "截断的子 box 头（偏移 {offset}，剩余 {remaining} 字节）"
            )));
        }
        let size32 = u32::from_be_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]);
        let box_type = [
            data[offset + 4],
            data[offset + 5],
            data[offset + 6],
            data[offset + 7],
        ];
        let (header_len, box_len) = match size32 {
            0 => (8usize, remaining),
            1 => {
                if remaining < 16 {
                    return Err(VodError::Mux(format!("截断的扩展子 box 头（偏移 {offset}）")));
                }
                let large = u64::from_be_bytes([
                    data[offset + 8],
                    data[offset + 9],
                    data[offset + 10],
                    data[offset + 11],
                    data[offset + 12],
                    data[offset + 13],
                    data[offset + 14],
                    data[offset + 15],
                ]);
                if large < 16 {
                    return Err(VodError::Mux(format!("非法的扩展子 box 大小 {large}")));
                }
                let box_len = usize::try_from(large)
                    .map_err(|_| VodError::Mux(format!("子 box 大小溢出: {large}")))?;
                (16usize, box_len)
            }
            2..=7 => {
                return Err(VodError::Mux(format!("非法的子 box 大小 {size32}")));
            }
            n => (8usize, n as usize),
        };
        let end = offset
            .checked_add(box_len)
            .ok_or_else(|| VodError::Mux("子 box 结束偏移溢出".into()))?;
        if end > total_len {
            return Err(VodError::Mux(format!(
                "子 box 越界（{}，偏移 {offset}，长度 {box_len}，容器长度 {total_len}）",
                fourcc_str(box_type)
            )));
        }
        if &box_type == b"uuid" && (box_len - header_len) < 16 {
            return Err(VodError::Mux(format!(
                "子 uuid box 缺少 16 字节 usertype（偏移 {offset}）"
            )));
        }
        boxes.push(BoxSlice {
            box_type,
            header_len,
            start: offset,
            end,
        });
        offset = end;
    }

    Ok(boxes)
}

fn make_box(box_type: [u8; 4], payload: &[u8]) -> VodResult<Vec<u8>> {
    let payload_len = payload.len() as u64;
    let total_small = payload_len
        .checked_add(8)
        .ok_or_else(|| VodError::Mux("box 长度溢出".into()))?;
    if total_small <= u32::MAX as u64 {
        let mut out = Vec::with_capacity(total_small as usize);
        out.extend_from_slice(&(total_small as u32).to_be_bytes());
        out.extend_from_slice(&box_type);
        out.extend_from_slice(payload);
        Ok(out)
    } else {
        let total_large = payload_len
            .checked_add(16)
            .ok_or_else(|| VodError::Mux("扩展 box 长度溢出".into()))?;
        let mut out = Vec::with_capacity(total_large as usize);
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(&box_type);
        out.extend_from_slice(&total_large.to_be_bytes());
        out.extend_from_slice(payload);
        Ok(out)
    }
}

fn box_header_size_for_payload(payload_size: u64) -> VodResult<u64> {
    let total_small = payload_size
        .checked_add(8)
        .ok_or_else(|| VodError::Mux("box 长度溢出".into()))?;
    if total_small <= u32::MAX as u64 {
        Ok(8)
    } else {
        Ok(16)
    }
}

fn write_box_header(writer: &mut impl Write, box_type: [u8; 4], payload_size: u64) -> VodResult<()> {
    let total_small = payload_size
        .checked_add(8)
        .ok_or_else(|| VodError::Mux("box 长度溢出".into()))?;
    if total_small <= u32::MAX as u64 {
        writer
            .write_all(&(total_small as u32).to_be_bytes())
            .map_err(|e| VodError::Mux(format!("写入 box 大小失败: {e}")))?;
        writer
            .write_all(&box_type)
            .map_err(|e| VodError::Mux(format!("写入 box 类型失败: {e}")))?;
    } else {
        let total_large = payload_size
            .checked_add(16)
            .ok_or_else(|| VodError::Mux("扩展 box 长度溢出".into()))?;
        writer
            .write_all(&1u32.to_be_bytes())
            .map_err(|e| VodError::Mux(format!("写入扩展 box 标记失败: {e}")))?;
        writer
            .write_all(&box_type)
            .map_err(|e| VodError::Mux(format!("写入 box 类型失败: {e}")))?;
        writer
            .write_all(&total_large.to_be_bytes())
            .map_err(|e| VodError::Mux(format!("写入扩展 box 大小失败: {e}")))?;
    }
    Ok(())
}

fn copy_range(
    src: &mut File,
    src_offset: u64,
    len: u64,
    dst: &mut impl Write,
    buf: &mut [u8],
    cancel: &CancelToken,
) -> VodResult<()> {
    src.seek(SeekFrom::Start(src_offset))
        .map_err(|e| VodError::Mux(format!("读取源 mdat 寻址失败: {e}")))?;
    let mut remaining = len;
    while remaining > 0 {
        check_cancelled(cancel)?;
        let to_read = remaining.min(buf.len() as u64) as usize;
        src.read_exact(&mut buf[..to_read])
            .map_err(|e| VodError::Mux(format!("读取源 mdat 数据失败: {e}")))?;
        dst.write_all(&buf[..to_read])
            .map_err(|e| VodError::Mux(format!("写入目标 mdat 数据失败: {e}")))?;
        remaining -= to_read as u64;
    }
    Ok(())
}

fn fourcc_str(code: [u8; 4]) -> String {
    let mut s = String::with_capacity(4);
    for b in code {
        if b.is_ascii_graphic() || b == b' ' {
            s.push(b as char);
        } else {
            s.push('.');
        }
    }
    s
}

fn read_u32_be(data: &[u8], offset: usize) -> VodResult<u32> {
    let slice = data
        .get(offset..offset + 4)
        .ok_or_else(|| VodError::Mux(format!("读取 u32 越界（偏移 {offset}）")))?;
    Ok(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_i32_be(data: &[u8], offset: usize) -> VodResult<i32> {
    let slice = data
        .get(offset..offset + 4)
        .ok_or_else(|| VodError::Mux(format!("读取 i32 越界（偏移 {offset}）")))?;
    Ok(i32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u64_be(data: &[u8], offset: usize) -> VodResult<u64> {
    let slice = data
        .get(offset..offset + 8)
        .ok_or_else(|| VodError::Mux(format!("读取 u64 越界（偏移 {offset}）")))?;
    Ok(u64::from_be_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn read_i64_be(data: &[u8], offset: usize) -> VodResult<i64> {
    let slice = data
        .get(offset..offset + 8)
        .ok_or_else(|| VodError::Mux(format!("读取 i64 越界（偏移 {offset}）")))?;
    Ok(i64::from_be_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn write_u16_be(data: &mut [u8], offset: usize, val: u16) -> VodResult<()> {
    let slice = data
        .get_mut(offset..offset + 2)
        .ok_or_else(|| VodError::Mux(format!("写入 u16 越界（偏移 {offset}）")))?;
    slice.copy_from_slice(&val.to_be_bytes());
    Ok(())
}

fn write_u32_be(data: &mut [u8], offset: usize, val: u32) -> VodResult<()> {
    let slice = data
        .get_mut(offset..offset + 4)
        .ok_or_else(|| VodError::Mux(format!("写入 u32 越界（偏移 {offset}）")))?;
    slice.copy_from_slice(&val.to_be_bytes());
    Ok(())
}

fn write_i32_be(data: &mut [u8], offset: usize, val: i32) -> VodResult<()> {
    let slice = data
        .get_mut(offset..offset + 4)
        .ok_or_else(|| VodError::Mux(format!("写入 i32 越界（偏移 {offset}）")))?;
    slice.copy_from_slice(&val.to_be_bytes());
    Ok(())
}

fn write_u64_be(data: &mut [u8], offset: usize, val: u64) -> VodResult<()> {
    let slice = data
        .get_mut(offset..offset + 8)
        .ok_or_else(|| VodError::Mux(format!("写入 u64 越界（偏移 {offset}）")))?;
    slice.copy_from_slice(&val.to_be_bytes());
    Ok(())
}

fn is_segment_only_brand(brand: [u8; 4]) -> bool {
    matches!(
        &brand,
        b"dash" | b"msdh" | b"msix" | b"cmfs" | b"lmsg" | b"sidx"
    )
}

fn build_combined_ftyp(
    video_ftyp: Option<&[u8]>,
    audio_ftyp: Option<&[u8]>,
    fragmented: bool,
) -> VodResult<Vec<u8>> {
    let default_major = if fragmented { *b"iso5" } else { *b"mp42" };
    let mut major_brand = default_major;
    let mut minor_version = 0x200u32;
    let mut brands: Vec<[u8; 4]> = Vec::new();

    if let Some(ftyp) = video_ftyp
        && ftyp.len() >= 8
    {
        major_brand.copy_from_slice(&ftyp[0..4]);
        minor_version = read_u32_be(ftyp, 4)?;
        if major_brand == [0, 0, 0, 0] || is_segment_only_brand(major_brand) {
            major_brand = default_major;
        }
        let mut i = 8;
        while i + 4 <= ftyp.len() {
            let b = [ftyp[i], ftyp[i + 1], ftyp[i + 2], ftyp[i + 3]];
            if b != [0, 0, 0, 0] && !brands.contains(&b) {
                brands.push(b);
            }
            i += 4;
        }
    }

    if let Some(aftyp) = audio_ftyp
        && aftyp.len() >= 8
    {
        let a_major = [aftyp[0], aftyp[1], aftyp[2], aftyp[3]];
        if a_major != [0, 0, 0, 0] && !is_segment_only_brand(a_major) && !brands.contains(&a_major) {
            brands.push(a_major);
        }
        let mut i = 8;
        while i + 4 <= aftyp.len() {
            let b = [aftyp[i], aftyp[i + 1], aftyp[i + 2], aftyp[i + 3]];
            if b != [0, 0, 0, 0] && !brands.contains(&b) {
                brands.push(b);
            }
            i += 4;
        }
    }

    if !brands.contains(&major_brand) {
        brands.insert(0, major_brand);
    }

    let required: &[[u8; 4]] = if fragmented {
        &[*b"isom", *b"iso5", *b"mp41", *b"mp42", *b"dash"]
    } else {
        &[*b"isom", *b"iso2", *b"mp41", *b"mp42"]
    };

    for req in required {
        if !brands.contains(req) {
            brands.push(*req);
        }
    }

    let mut payload = Vec::with_capacity(8 + brands.len() * 4);
    payload.extend_from_slice(&major_brand);
    payload.extend_from_slice(&minor_version.to_be_bytes());
    for b in brands {
        payload.extend_from_slice(&b);
    }
    make_box(*b"ftyp", &payload)
}

struct ParsedMoov<'a> {
    mvhd: &'a [u8],
    traks: Vec<&'a [u8]>,
    mvex: Option<&'a [u8]>,
}

fn parse_moov<'a>(moov_payload: &'a [u8], label: &str) -> VodResult<ParsedMoov<'a>> {
    let boxes = iter_boxes(moov_payload)?;
    let mut mvhd = None;
    let mut traks = Vec::new();
    let mut mvex = None;

    for b in boxes {
        match &b.box_type {
            b"mvhd" => mvhd = Some(b.payload(moov_payload)),
            b"trak" => traks.push(b.payload(moov_payload)),
            b"mvex" => mvex = Some(b.payload(moov_payload)),
            _ => {}
        }
    }

    let mvhd = mvhd.ok_or_else(|| VodError::Mux(format!("{label} moov 缺少 mvhd box")))?;
    if traks.is_empty() {
        return Err(VodError::Mux(format!("{label} moov 缺少 trak box")));
    }

    Ok(ParsedMoov { mvhd, traks, mvex })
}

fn find_track_handler_type(trak_payload: &[u8]) -> Option<[u8; 4]> {
    let trak_children = iter_boxes(trak_payload).ok()?;
    let mdia = trak_children.into_iter().find(|b| &b.box_type == b"mdia")?;
    let mdia_payload = mdia.payload(trak_payload);
    let mdia_children = iter_boxes(mdia_payload).ok()?;
    let hdlr = mdia_children.into_iter().find(|b| &b.box_type == b"hdlr")?;
    let hdlr_payload = hdlr.payload(mdia_payload);
    if hdlr_payload.len() >= 12 {
        Some([
            hdlr_payload[8],
            hdlr_payload[9],
            hdlr_payload[10],
            hdlr_payload[11],
        ])
    } else {
        None
    }
}

fn pick_trak<'a>(traks: &[&'a [u8]], preferred_handler: [u8; 4]) -> &'a [u8] {
    traks
        .iter()
        .copied()
        .find(|t| find_track_handler_type(t) == Some(preferred_handler))
        .unwrap_or(traks[0])
}

fn extract_trak_id(trak_payload: &[u8]) -> VodResult<u32> {
    for b in iter_boxes(trak_payload)? {
        if &b.box_type == b"tkhd" {
            let p = b.payload(trak_payload);
            if p.is_empty() {
                return Err(VodError::Mux("空的 tkhd box".into()));
            }
            return match p[0] {
                0 => read_u32_be(p, 12),
                1 => read_u32_be(p, 20),
                v => Err(VodError::Mux(format!("不支持的 tkhd 版本 {v}"))),
            };
        }
    }
    Err(VodError::Mux("trak 缺少 tkhd box".into()))
}

fn extract_mdhd_timescale(trak_payload: &[u8]) -> Option<u32> {
    let trak_children = iter_boxes(trak_payload).ok()?;
    let mdia = trak_children.into_iter().find(|b| &b.box_type == b"mdia")?;
    let mdia_payload = mdia.payload(trak_payload);
    let mdia_children = iter_boxes(mdia_payload).ok()?;
    let mdhd = mdia_children.into_iter().find(|b| &b.box_type == b"mdhd")?;
    let p = mdhd.payload(mdia_payload);
    match p.first()? {
        0 => read_u32_be(p, 12).ok(),
        1 => read_u32_be(p, 20).ok(),
        _ => None,
    }
}

fn extract_tkhd_alternate_group(trak_payload: &[u8]) -> Option<u16> {
    let children = iter_boxes(trak_payload).ok()?;
    let tkhd = children.into_iter().find(|b| &b.box_type == b"tkhd")?;
    let p = tkhd.payload(trak_payload);
    let off = match *p.first()? {
        0 if p.len() >= 84 => 34,
        1 if p.len() >= 96 => 46,
        _ => return None,
    };
    Some(u16::from_be_bytes([p[off], p[off + 1]]))
}

/// Parses `(timescale, duration)` from `mvhd`. All-1s unknown-duration sentinels
/// (`u32::MAX` for v0, `u64::MAX` for v1) are mapped to `None`.
fn parse_mvhd_timing(mvhd: &[u8]) -> VodResult<(u32, Option<u64>)> {
    if mvhd.is_empty() {
        return Err(VodError::Mux("空的 mvhd box".into()));
    }
    match mvhd[0] {
        0 => {
            if mvhd.len() < 100 {
                return Err(VodError::Mux(format!("mvhd v0 长度不足: {}", mvhd.len())));
            }
            let ts = read_u32_be(mvhd, 12)?;
            let raw_dur = read_u32_be(mvhd, 16)?;
            let dur = if raw_dur == u32::MAX {
                None
            } else {
                Some(u64::from(raw_dur))
            };
            Ok((ts, dur))
        }
        1 => {
            if mvhd.len() < 112 {
                return Err(VodError::Mux(format!("mvhd v1 长度不足: {}", mvhd.len())));
            }
            let ts = read_u32_be(mvhd, 20)?;
            let raw_dur = read_u64_be(mvhd, 24)?;
            let dur = if raw_dur == u64::MAX {
                None
            } else {
                Some(raw_dur)
            };
            Ok((ts, dur))
        }
        v => Err(VodError::Mux(format!("不支持的 mvhd 版本 {v}"))),
    }
}

fn resolve_movie_timescale(primary_ts: u32, fallback_ts: u32) -> u32 {
    if primary_ts > 0 {
        primary_ts
    } else if fallback_ts > 0 {
        fallback_ts
    } else {
        1000
    }
}

fn scale_duration(duration: u64, from_timescale: u32, to_timescale: u32) -> u64 {
    if from_timescale == 0 || to_timescale == 0 || duration == 0 {
        return 0;
    }
    if from_timescale == to_timescale {
        return duration;
    }
    let num = u128::from(duration) * u128::from(to_timescale) + u128::from(from_timescale) / 2;
    let scaled = num / u128::from(from_timescale);
    scaled.min(u64::MAX as u128) as u64
}

/// Scales a strictly non-zero duration (clamping tiny positive values to at least 1 so
/// explicit edits in `elst` never collapse into the `0` "infinite/implicit" sentinel).
fn scale_nonzero_duration(duration: u64, from_timescale: u32, to_timescale: u32) -> u64 {
    if duration == 0 || from_timescale == 0 || to_timescale == 0 {
        return duration;
    }
    if from_timescale == to_timescale {
        return duration;
    }
    scale_duration(duration, from_timescale, to_timescale).max(1)
}

fn build_mvhd_box(
    template_mvhd: &[u8],
    out_timescale: u32,
    out_duration: u64,
    next_track_id: u32,
) -> VodResult<Vec<u8>> {
    let _ = parse_mvhd_timing(template_mvhd)?;

    let mut payload = if template_mvhd[0] == 0 && out_duration > u32::MAX as u64 {
        // Upgrade mvhd v0 -> v1 to avoid truncating duration > 2^32 - 1.
        let mut up = Vec::with_capacity(template_mvhd.len() + 12);
        up.push(1u8); // version 1
        up.extend_from_slice(&template_mvhd[1..4]); // flags
        up.extend_from_slice(&u64::from(read_u32_be(template_mvhd, 4)?).to_be_bytes()); // creation_time
        up.extend_from_slice(&u64::from(read_u32_be(template_mvhd, 8)?).to_be_bytes()); // modification_time
        up.extend_from_slice(&out_timescale.to_be_bytes()); // timescale
        up.extend_from_slice(&out_duration.to_be_bytes()); // duration
        up.extend_from_slice(&template_mvhd[20..]); // rate .. next_track_ID (+ any trailing padding)
        up
    } else {
        let mut copy = template_mvhd.to_vec();
        if copy[0] == 0 {
            write_u32_be(&mut copy, 12, out_timescale)?;
            write_u32_be(&mut copy, 16, out_duration as u32)?;
        } else {
            write_u32_be(&mut copy, 20, out_timescale)?;
            write_u64_be(&mut copy, 24, out_duration)?;
        }
        copy
    };

    // ISO/IEC 14496-12 §8.2.2.2: next_track_ID is at fixed offset 96 (v0) or 108 (v1).
    let next_id_off = if payload[0] == 0 { 96 } else { 108 };
    write_u32_be(&mut payload, next_id_off, next_track_id)?;
    make_box(*b"mvhd", &payload)
}

fn build_combined_mvhd(
    video_mvhd: &[u8],
    audio_mvhd: &[u8],
    computed_duration_in_movie_ts: Option<u64>,
) -> VodResult<(Vec<u8>, u32, u32, u32)> {
    let (vid_ts, vid_dur) = parse_mvhd_timing(video_mvhd)?;
    let (aud_ts, aud_dur) = parse_mvhd_timing(audio_mvhd)?;
    let out_ts = resolve_movie_timescale(vid_ts, aud_ts);

    let vid_in_out = if vid_ts > 0 {
        vid_dur.filter(|&d| d > 0)
    } else {
        None
    };
    let aud_in_out = if aud_ts > 0 {
        aud_dur
            .filter(|&d| d > 0)
            .map(|d| scale_duration(d, aud_ts, out_ts))
    } else {
        None
    };

    let existing_max = match (vid_in_out, aud_in_out) {
        (Some(v), Some(a)) => Some(v.max(a)),
        (Some(v), None) => Some(v),
        (None, Some(a)) => Some(a),
        (None, None) => None,
    };

    let max_dur = match (existing_max, computed_duration_in_movie_ts.filter(|&d| d > 0)) {
        (Some(e), Some(c)) => e.max(c),
        (Some(e), None) => e,
        (None, Some(c)) => c,
        (None, None) => 0,
    };

    let mvhd_box = build_mvhd_box(video_mvhd, out_ts, max_dur, 3)?;
    Ok((mvhd_box, vid_ts, aud_ts, out_ts))
}

/// Rewrites a `trak` payload:
/// - Updates `tkhd.track_ID`.
/// - Rescales `tkhd.duration` from `from_movie_ts` to `to_movie_ts` (preserving `0` and all-1s
///   sentinels; populating `0` with `fallback_duration` when provided; upgrading v0->v1 if needed).
/// - Normalizes `tkhd.alternate_group` (at v0@34 / v1@46) to `0` when `clear_alternate_group` is set.
/// - Rescales `edts`/`elst` `segment_duration` from `from_movie_ts` to `to_movie_ts` (preserving `0`
///   and all-1s sentinels; upgrading v0->v1 if needed while keeping `media_time` in `mdhd.timescale`).
/// - Strips `tref` boxes when `strip_tref` is set to prevent track-ID aliasing.
fn rewrite_trak(
    trak_payload: &[u8],
    new_track_id: u32,
    from_movie_ts: u32,
    to_movie_ts: u32,
    fallback_duration: Option<u64>,
    strip_tref: bool,
    clear_alternate_group: bool,
) -> VodResult<Vec<u8>> {
    let children = iter_boxes(trak_payload)?;
    let mut out = Vec::with_capacity(trak_payload.len() + 16);
    let mut found_tkhd = false;
    let should_rescale = from_movie_ts > 0 && to_movie_ts > 0 && from_movie_ts != to_movie_ts;

    for b in children {
        match &b.box_type {
            b"tkhd" => {
                let rewritten = rewrite_tkhd_payload(
                    b.payload(trak_payload),
                    new_track_id,
                    if should_rescale { Some((from_movie_ts, to_movie_ts)) } else { None },
                    fallback_duration,
                    clear_alternate_group,
                )?;
                out.extend_from_slice(&make_box(*b"tkhd", &rewritten)?);
                found_tkhd = true;
            }
            b"edts" if should_rescale => {
                let rewritten_edts = rewrite_edts_payload(
                    b.payload(trak_payload),
                    from_movie_ts,
                    to_movie_ts,
                )?;
                out.extend_from_slice(&make_box(*b"edts", &rewritten_edts)?);
            }
            b"tref" if strip_tref => {
                // Strip track references to prevent stale track-ID aliasing after remapping to 1/2.
            }
            _ => {
                out.extend_from_slice(b.raw(trak_payload));
            }
        }
    }
    if !found_tkhd {
        return Err(VodError::Mux("trak 缺少 tkhd box".into()));
    }
    Ok(out)
}

fn rewrite_tkhd_payload(
    p: &[u8],
    new_track_id: u32,
    rescale: Option<(u32, u32)>,
    fallback_duration: Option<u64>,
    clear_alternate_group: bool,
) -> VodResult<Vec<u8>> {
    if p.is_empty() {
        return Err(VodError::Mux("空的 tkhd box".into()));
    }
    let version = p[0];
    let (orig_dur, is_sentinel) = match version {
        0 => {
            if p.len() < 84 {
                return Err(VodError::Mux(format!("tkhd v0 长度不足: {}", p.len())));
            }
            let d = read_u32_be(p, 20)?;
            (u64::from(d), d == u32::MAX)
        }
        1 => {
            if p.len() < 96 {
                return Err(VodError::Mux(format!("tkhd v1 长度不足: {}", p.len())));
            }
            let d = read_u64_be(p, 28)?;
            (d, d == u64::MAX)
        }
        v => return Err(VodError::Mux(format!("不支持的 tkhd 版本 {v}"))),
    };

    let new_dur = if is_sentinel {
        orig_dur
    } else if orig_dur == 0 {
        fallback_duration.unwrap_or(0)
    } else if let Some((from_ts, to_ts)) = rescale {
        scale_nonzero_duration(orig_dur, from_ts, to_ts)
    } else {
        orig_dur
    };

    let mut out = if version == 0 && !is_sentinel && new_dur > u32::MAX as u64 {
        // Upgrade tkhd v0 -> v1 (ISO/IEC 14496-12 §8.3.2.2).
        let mut up = Vec::with_capacity(p.len() + 12);
        up.push(1u8);
        up.extend_from_slice(&p[1..4]); // flags
        up.extend_from_slice(&u64::from(read_u32_be(p, 4)?).to_be_bytes()); // creation_time
        up.extend_from_slice(&u64::from(read_u32_be(p, 8)?).to_be_bytes()); // modification_time
        up.extend_from_slice(&new_track_id.to_be_bytes()); // track_ID
        up.extend_from_slice(&p[16..20]); // reserved
        up.extend_from_slice(&new_dur.to_be_bytes()); // duration
        up.extend_from_slice(&p[24..]); // reserved[2], layer, alternate_group, volume, ...
        up
    } else {
        let mut copy = p.to_vec();
        if version == 0 {
            write_u32_be(&mut copy, 12, new_track_id)?;
            if !is_sentinel {
                write_u32_be(&mut copy, 20, new_dur as u32)?;
            }
        } else {
            write_u32_be(&mut copy, 20, new_track_id)?;
            if !is_sentinel {
                write_u64_be(&mut copy, 28, new_dur)?;
            }
        }
        copy
    };

    if clear_alternate_group {
        // ISO/IEC 14496-12 §8.3.2.2: alternate_group is int(16) at v0@34..36 / v1@46..48
        // (volume follows immediately at v0@36..38 / v1@48..50 and MUST remain untouched).
        let alt_off = if out[0] == 0 { 34 } else { 46 };
        write_u16_be(&mut out, alt_off, 0)?;
    }

    Ok(out)
}

fn rewrite_edts_payload(edts_payload: &[u8], from_ts: u32, to_ts: u32) -> VodResult<Vec<u8>> {
    let children = iter_boxes(edts_payload)?;
    let mut out = Vec::with_capacity(edts_payload.len());
    for b in children {
        if &b.box_type == b"elst" {
            let rewritten = rewrite_elst_payload(b.payload(edts_payload), from_ts, to_ts)?;
            out.extend_from_slice(&make_box(*b"elst", &rewritten)?);
        } else {
            out.extend_from_slice(b.raw(edts_payload));
        }
    }
    Ok(out)
}

fn rewrite_elst_payload(p: &[u8], from_ts: u32, to_ts: u32) -> VodResult<Vec<u8>> {
    if p.len() < 8 {
        return Err(VodError::Mux(format!("elst 长度不足: {}", p.len())));
    }
    let version = p[0];
    let entry_count = read_u32_be(p, 4)? as usize;
    let entry_size = match version {
        0 => 12usize,
        1 => 20usize,
        v => return Err(VodError::Mux(format!("不支持的 elst 版本 {v}"))),
    };
    let expected = 8usize
        .checked_add(
            entry_count
                .checked_mul(entry_size)
                .ok_or_else(|| VodError::Mux("elst 项数溢出".into()))?,
        )
        .ok_or_else(|| VodError::Mux("elst 长度溢出".into()))?;
    if p.len() < expected {
        return Err(VodError::Mux("elst 数据截断".into()));
    }

    struct ElstEntry {
        seg_dur: u64,
        is_sentinel: bool,
        media_time: i64,
        rate_bytes: [u8; 4],
    }

    let mut entries = Vec::with_capacity(entry_count);
    let mut needs_v1 = version == 1;

    for i in 0..entry_count {
        let base = 8 + i * entry_size;
        let (orig_dur, is_sentinel, media_time, rate_off) = if version == 0 {
            let d = read_u32_be(p, base)?;
            let mt = read_i32_be(p, base + 4)?;
            (u64::from(d), d == u32::MAX, i64::from(mt), base + 8)
        } else {
            let d = read_u64_be(p, base)?;
            let mt = read_i64_be(p, base + 8)?;
            (d, d == u64::MAX, mt, base + 16)
        };
        let seg_dur = if is_sentinel || orig_dur == 0 {
            orig_dur
        } else {
            scale_nonzero_duration(orig_dur, from_ts, to_ts)
        };
        if !is_sentinel && seg_dur > u32::MAX as u64 {
            needs_v1 = true;
        }
        let rate_bytes = [p[rate_off], p[rate_off + 1], p[rate_off + 2], p[rate_off + 3]];
        entries.push(ElstEntry {
            seg_dur,
            is_sentinel,
            media_time,
            rate_bytes,
        });
    }

    if needs_v1 {
        let mut out = Vec::with_capacity(8 + entry_count * 20);
        out.push(1u8);
        out.extend_from_slice(&p[1..4]); // flags
        out.extend_from_slice(&(entry_count as u32).to_be_bytes());
        for e in entries {
            let dur_v1 = if e.is_sentinel { u64::MAX } else { e.seg_dur };
            out.extend_from_slice(&dur_v1.to_be_bytes());
            out.extend_from_slice(&e.media_time.to_be_bytes());
            out.extend_from_slice(&e.rate_bytes);
        }
        Ok(out)
    } else {
        let mut out = Vec::with_capacity(8 + entry_count * 12);
        out.push(0u8);
        out.extend_from_slice(&p[1..4]); // flags
        out.extend_from_slice(&(entry_count as u32).to_be_bytes());
        for e in entries {
            let dur_v0 = if e.is_sentinel { u32::MAX } else { e.seg_dur as u32 };
            out.extend_from_slice(&dur_v0.to_be_bytes());
            out.extend_from_slice(&(e.media_time as i32).to_be_bytes());
            out.extend_from_slice(&e.rate_bytes);
        }
        Ok(out)
    }
}

fn parse_mehd_duration(mvex_payload: &[u8]) -> Option<u64> {
    let children = iter_boxes(mvex_payload).ok()?;
    let mehd = children.into_iter().find(|b| &b.box_type == b"mehd")?;
    let p = mehd.payload(mvex_payload);
    match p.first()? {
        0 => {
            let d = read_u32_be(p, 4).ok()?;
            if d == 0 || d == u32::MAX {
                None
            } else {
                Some(u64::from(d))
            }
        }
        1 => {
            let d = read_u64_be(p, 4).ok()?;
            if d == 0 || d == u64::MAX {
                None
            } else {
                Some(d)
            }
        }
        _ => None,
    }
}

fn build_mehd_box(duration: u64) -> VodResult<Vec<u8>> {
    if duration <= u32::MAX as u64 {
        let mut p = [0u8; 8];
        p[0] = 0;
        p[4..8].copy_from_slice(&(duration as u32).to_be_bytes());
        make_box(*b"mehd", &p)
    } else {
        let mut p = [0u8; 12];
        p[0] = 1;
        p[4..12].copy_from_slice(&duration.to_be_bytes());
        make_box(*b"mehd", &p)
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct TrexDefaults {
    default_sample_duration: u32,
    default_sample_size: u32,
    default_sample_flags: u32,
}

fn parse_trex_map(mvex_payload: Option<&[u8]>) -> VodResult<HashMap<u32, TrexDefaults>> {
    let mut map = HashMap::new();
    let Some(mvex) = mvex_payload else {
        return Ok(map);
    };
    for b in iter_boxes(mvex)? {
        if &b.box_type == b"trex" {
            let p = b.payload(mvex);
            if p.len() >= 24 {
                let tid = read_u32_be(p, 4)?;
                map.insert(
                    tid,
                    TrexDefaults {
                        default_sample_duration: read_u32_be(p, 12)?,
                        default_sample_size: read_u32_be(p, 16)?,
                        default_sample_flags: read_u32_be(p, 20)?,
                    },
                );
            }
        }
    }
    Ok(map)
}

fn extract_and_rewrite_trex(
    mvex_payload: Option<&[u8]>,
    orig_track_id: u32,
    new_track_id: u32,
) -> VodResult<Vec<u8>> {
    if let Some(mvex) = mvex_payload {
        let children = iter_boxes(mvex)?;
        let trexs: Vec<&[u8]> = children
            .into_iter()
            .filter(|b| &b.box_type == b"trex")
            .map(|b| b.payload(mvex))
            .collect();
        let chosen = trexs
            .iter()
            .copied()
            .find(|p| p.len() >= 24 && read_u32_be(p, 4).ok() == Some(orig_track_id))
            .or_else(|| trexs.first().copied());
        if let Some(p) = chosen {
            if p.len() < 24 {
                return Err(VodError::Mux(format!("trex 长度不足: {}", p.len())));
            }
            let mut copy = p.to_vec();
            write_u32_be(&mut copy, 4, new_track_id)?;
            return make_box(*b"trex", &copy);
        }
    }

    // Synthesize standard default trex when missing.
    let mut payload = vec![0u8; 24];
    write_u32_be(&mut payload, 4, new_track_id)?;
    write_u32_be(&mut payload, 8, 1)?; // default_sample_description_index
    make_box(*b"trex", &payload)
}

#[allow(clippy::too_many_arguments)]
fn build_combined_mvex(
    video_mvex: Option<&[u8]>,
    audio_mvex: Option<&[u8]>,
    vid_ts: u32,
    aud_ts: u32,
    out_ts: u32,
    computed_movie_dur: u64,
    orig_vid_id: u32,
    orig_aud_id: u32,
) -> VodResult<(Vec<u8>, u64)> {
    let mut payload = Vec::new();

    let vid_mehd = if vid_ts > 0 {
        video_mvex
            .and_then(parse_mehd_duration)
            .map(|d| scale_duration(d, vid_ts, out_ts))
    } else {
        None
    };
    let aud_mehd = if aud_ts > 0 {
        audio_mvex
            .and_then(parse_mehd_duration)
            .map(|d| scale_duration(d, aud_ts, out_ts))
    } else {
        None
    };

    let max_mehd = vid_mehd
        .unwrap_or(0)
        .max(aud_mehd.unwrap_or(0))
        .max(computed_movie_dur);
    if max_mehd > 0 {
        payload.extend_from_slice(&build_mehd_box(max_mehd)?);
    }

    payload.extend_from_slice(&extract_and_rewrite_trex(video_mvex, orig_vid_id, 1)?);
    payload.extend_from_slice(&extract_and_rewrite_trex(audio_mvex, orig_aud_id, 2)?);
    Ok((make_box(*b"mvex", &payload)?, max_mehd))
}

#[derive(Debug, Default)]
struct TrackTimingAccum {
    first_tfdt: Option<u64>,
    max_end: u64,
    sum_dur: u64,
}

impl TrackTimingAccum {
    fn record(&mut self, tfdt: Option<u64>, dur: u64) {
        self.sum_dur = self.sum_dur.saturating_add(dur);
        if let Some(t) = tfdt {
            self.first_tfdt = Some(self.first_tfdt.map_or(t, |cur| cur.min(t)));
            self.max_end = self.max_end.max(t.saturating_add(dur));
        }
    }

    fn total_duration(&self) -> u64 {
        if let Some(first) = self.first_tfdt {
            self.max_end.saturating_sub(first).max(self.sum_dur)
        } else {
            self.sum_dur
        }
    }
}

struct SidxFragSpec {
    is_ref: bool,
    byte_size: u64,
    tfdt: Option<u64>,
    first_cto: i64,
    duration: u64,
    starts_with_sap: bool,
}

/// Builds a combined top-level `sidx` (ISO/IEC 14496-12 §8.16.3) before the first `moof`.
/// Interleaved non-reference (audio) fragments between reference (video) fragments are folded
/// into the preceding reference subsegment's `referenced_size` so all offsets land on exact
/// reference `moof` boundaries and summed durations equal the exact movie duration.
fn build_sidx_box(
    reference_id: u32,
    timescale: u32,
    frags: &[SidxFragSpec],
    known_total_duration: u64,
) -> VodResult<Option<Vec<u8>>> {
    if timescale == 0 || frags.is_empty() {
        return Ok(None);
    }

    let Some(first_ref_idx) = frags.iter().position(|f| f.is_ref) else {
        return Ok(None);
    };

    // Leading non-reference fragments before the first reference fragment are skipped via first_offset.
    let first_offset: u64 = frags[..first_ref_idx]
        .iter()
        .try_fold(0u64, |acc, f| acc.checked_add(f.byte_size))
        .ok_or_else(|| VodError::Mux("sidx first_offset 溢出".into()))?;

    struct Subseg {
        size: u64,
        tfdt: Option<u64>,
        first_cto: i64,
        duration: u64,
        starts_with_sap: bool,
    }

    let mut subsegs: Vec<Subseg> = Vec::new();
    for f in &frags[first_ref_idx..] {
        if f.is_ref {
            subsegs.push(Subseg {
                size: f.byte_size,
                tfdt: f.tfdt,
                first_cto: f.first_cto,
                duration: f.duration,
                starts_with_sap: f.starts_with_sap,
            });
        } else if let Some(last) = subsegs.last_mut() {
            last.size = last
                .size
                .checked_add(f.byte_size)
                .ok_or_else(|| VodError::Mux("sidx referenced_size 溢出".into()))?;
        }
    }

    if subsegs.is_empty() {
        return Ok(None);
    }

    // Fill missing per-subsegment durations (e.g. fragments without trun/tfhd/trex sample durations)
    // using adjacent tfdt deltas or known total duration.
    for i in 0..subsegs.len() {
        if subsegs[i].duration == 0 {
            if i + 1 < subsegs.len()
                && let (Some(t0), Some(t1)) = (subsegs[i].tfdt, subsegs[i + 1].tfdt)
                && t1 > t0
            {
                subsegs[i].duration = t1 - t0;
            } else if i + 1 == subsegs.len() {
                let sum_so_far: u64 = subsegs[..i].iter().map(|s| s.duration).sum();
                if known_total_duration > sum_so_far {
                    subsegs[i].duration = known_total_duration - sum_so_far;
                } else if i > 0 {
                    subsegs[i].duration = subsegs[i - 1].duration;
                }
            }
        }
    }

    // Coalesce if there are more than u16::MAX (65535) subsegments.
    if subsegs.len() > u16::MAX as usize {
        let group = subsegs.len().div_ceil(u16::MAX as usize);
        let mut merged = Vec::with_capacity(subsegs.len().div_ceil(group));
        for chunk in subsegs.chunks(group) {
            let mut size = 0u64;
            let mut duration = 0u64;
            for s in chunk {
                size = size.saturating_add(s.size);
                duration = duration.saturating_add(s.duration);
            }
            merged.push(Subseg {
                size,
                tfdt: chunk[0].tfdt,
                first_cto: chunk[0].first_cto,
                duration,
                starts_with_sap: chunk[0].starts_with_sap,
            });
        }
        subsegs = merged;
    }

    // Verify all entries fit within ISO 14496-12 §8.16.3 bit widths (31-bit size, 32-bit duration).
    if subsegs.len() > u16::MAX as usize
        || subsegs
            .iter()
            .any(|s| s.size > 0x7FFF_FFFF || s.duration > u32::MAX as u64)
    {
        return Ok(None);
    }

    let ept_i128 = i128::from(subsegs[0].tfdt.unwrap_or(0)) + i128::from(subsegs[0].first_cto);
    let ept = u64::try_from(ept_i128.max(0)).unwrap_or(0);
    let use_v1 = ept > u32::MAX as u64 || first_offset > u32::MAX as u64;

    let mut payload = Vec::with_capacity((if use_v1 { 32 } else { 24 }) + subsegs.len() * 12);
    payload.push(if use_v1 { 1 } else { 0 }); // version
    payload.extend_from_slice(&[0u8; 3]); // flags
    payload.extend_from_slice(&reference_id.to_be_bytes());
    payload.extend_from_slice(&timescale.to_be_bytes());
    if use_v1 {
        payload.extend_from_slice(&ept.to_be_bytes());
        payload.extend_from_slice(&first_offset.to_be_bytes());
    } else {
        payload.extend_from_slice(&(ept as u32).to_be_bytes());
        payload.extend_from_slice(&(first_offset as u32).to_be_bytes());
    }
    payload.extend_from_slice(&0u16.to_be_bytes()); // reserved
    payload.extend_from_slice(&(subsegs.len() as u16).to_be_bytes());

    for s in subsegs {
        let ref_word = (s.size as u32) & 0x7FFF_FFFF; // reference_type = 0
        let sap_word: u32 = if s.starts_with_sap {
            (1u32 << 31) | (1u32 << 28) // starts_with_SAP=1, SAP_type=1, SAP_delta_time=0
        } else {
            0
        };
        payload.extend_from_slice(&ref_word.to_be_bytes());
        payload.extend_from_slice(&(s.duration as u32).to_be_bytes());
        payload.extend_from_slice(&sap_word.to_be_bytes());
    }

    Ok(Some(make_box(*b"sidx", &payload)?))
}

fn resolve_seg_base(loc: &FragmentLoc, seg_offsets: &[u64]) -> Option<u64> {
    if !seg_offsets.is_empty() {
        let idx = seg_offsets.partition_point(|&off| off <= loc.moof.offset);
        if idx > 0 {
            return Some(seg_offsets[idx - 1]);
        }
    }
    loc.styp_offset
}

#[derive(Debug)]
struct FragmentItem {
    is_audio: bool,
    orig_index: usize,
    decode_time_secs: Option<f64>,
    tfdt: Option<u64>,
    first_cto: i64,
    duration: u64,
    starts_with_sap: bool,
    rewritten_moof_size: u64,
    mdat_total_size: u64,
    seg_base: Option<u64>,
    loc: FragmentLoc,
}

#[allow(clippy::too_many_arguments)]
fn mux_fragmented(
    video_file: &mut File,
    audio_file: &mut File,
    video_ftyp: Option<&[u8]>,
    audio_ftyp: Option<&[u8]>,
    video_moov: &[u8],
    audio_moov: &[u8],
    video_frags: &[FragmentLoc],
    audio_frags: &[FragmentLoc],
    video_seg_offsets: &[u64],
    audio_seg_offsets: &[u64],
    writer: &mut impl Write,
    cancel: &CancelToken,
) -> VodResult<()> {
    let v_parsed = parse_moov(video_moov, "视频")?;
    let a_parsed = parse_moov(audio_moov, "音频")?;

    let v_trak = pick_trak(&v_parsed.traks, *b"vide");
    let a_trak = pick_trak(&a_parsed.traks, *b"soun");

    let orig_vid_id = extract_trak_id(v_trak)?;
    let orig_aud_id = extract_trak_id(a_trak)?;

    let v_timescale = extract_mdhd_timescale(v_trak).unwrap_or(0);
    let a_timescale = extract_mdhd_timescale(a_trak).unwrap_or(0);

    let v_trex_map = parse_trex_map(v_parsed.mvex)?;
    let a_trex_map = parse_trex_map(a_parsed.mvex)?;

    let mut v_id_map = HashMap::new();
    v_id_map.insert(orig_vid_id, 1u32);
    let mut a_id_map = HashMap::new();
    a_id_map.insert(orig_aud_id, 2u32);

    // Pre-scan all moofs BEFORE writing moov so we can:
    // 1. Filter out moofs whose trafs belong to other tracks (P0 #2).
    // 2. Compute exact track & movie durations for mehd / mvhd / tkhd (P1 #6).
    // 3. Measure exact rewritten moof + mdat sizes for combined top-level sidx (P1 #6).
    let mut items = Vec::with_capacity(video_frags.len() + audio_frags.len());
    let mut all_have_tfdt = true;
    let mut v_timing = TrackTimingAccum::default();
    let mut a_timing = TrackTimingAccum::default();

    for (idx, loc) in video_frags.iter().enumerate() {
        check_cancelled(cancel)?;
        let seg_base = resolve_seg_base(loc, video_seg_offsets);
        let moof_payload = read_box_payload(video_file, loc.moof, MAX_MOOF_BOX_BYTES, "视频 moof")?;
        let Some(pass1) = build_moof_pass1(&moof_payload, loc, seg_base, 1, &v_id_map, &v_trex_map)?
        else {
            continue;
        };

        let first_info = &pass1.kept_traf_infos[0];
        let frag_dur: u64 = pass1.kept_traf_infos.iter().map(|i| i.duration).sum();
        v_timing.record(first_info.tfdt, frag_dur);

        let dts = first_info.tfdt.and_then(|t| {
            if v_timescale > 0 {
                Some(t as f64 / v_timescale as f64)
            } else {
                None
            }
        });
        if dts.is_none() {
            all_have_tfdt = false;
        }

        let mdat_payload_sum: u64 = loc.mdats.iter().map(|m| m.payload_size).sum();
        let mdat_total_size = if pass1.total_samples == 0 && loc.mdats.is_empty() {
            0
        } else {
            box_header_size_for_payload(mdat_payload_sum)?
                .checked_add(mdat_payload_sum)
                .ok_or_else(|| VodError::Mux("视频 mdat 长度溢出".into()))?
        };

        items.push(FragmentItem {
            is_audio: false,
            orig_index: idx,
            decode_time_secs: dts,
            tfdt: first_info.tfdt,
            first_cto: first_info.first_cto,
            duration: frag_dur,
            starts_with_sap: first_info.starts_with_sap,
            rewritten_moof_size: pass1.new_moof_size,
            mdat_total_size,
            seg_base,
            loc: loc.clone(),
        });
    }

    for (idx, loc) in audio_frags.iter().enumerate() {
        check_cancelled(cancel)?;
        let seg_base = resolve_seg_base(loc, audio_seg_offsets);
        let moof_payload = read_box_payload(audio_file, loc.moof, MAX_MOOF_BOX_BYTES, "音频 moof")?;
        let Some(pass1) = build_moof_pass1(&moof_payload, loc, seg_base, 1, &a_id_map, &a_trex_map)?
        else {
            continue;
        };

        let first_info = &pass1.kept_traf_infos[0];
        let frag_dur: u64 = pass1.kept_traf_infos.iter().map(|i| i.duration).sum();
        a_timing.record(first_info.tfdt, frag_dur);

        let dts = first_info.tfdt.and_then(|t| {
            if a_timescale > 0 {
                Some(t as f64 / a_timescale as f64)
            } else {
                None
            }
        });
        if dts.is_none() {
            all_have_tfdt = false;
        }

        let mdat_payload_sum: u64 = loc.mdats.iter().map(|m| m.payload_size).sum();
        let mdat_total_size = if pass1.total_samples == 0 && loc.mdats.is_empty() {
            0
        } else {
            box_header_size_for_payload(mdat_payload_sum)?
                .checked_add(mdat_payload_sum)
                .ok_or_else(|| VodError::Mux("音频 mdat 长度溢出".into()))?
        };

        items.push(FragmentItem {
            is_audio: true,
            orig_index: idx,
            decode_time_secs: dts,
            tfdt: first_info.tfdt,
            first_cto: first_info.first_cto,
            duration: frag_dur,
            starts_with_sap: first_info.starts_with_sap,
            rewritten_moof_size: pass1.new_moof_size,
            mdat_total_size,
            seg_base,
            loc: loc.clone(),
        });
    }

    if !items.iter().any(|it| !it.is_audio) {
        return Err(VodError::Mux("视频文件中未找到匹配主轨道的有效 moof 片段".into()));
    }
    if !items.iter().any(|it| it.is_audio) {
        return Err(VodError::Mux("音频文件中未找到匹配主轨道的有效 moof 片段".into()));
    }

    let ordered_items: Vec<FragmentItem> = if all_have_tfdt {
        items.sort_by(|a, b| {
            let ta = a.decode_time_secs.unwrap_or(0.0);
            let tb = b.decode_time_secs.unwrap_or(0.0);
            ta.total_cmp(&tb)
                .then_with(|| a.is_audio.cmp(&b.is_audio))
                .then_with(|| a.orig_index.cmp(&b.orig_index))
        });
        items
    } else {
        let (v_items, a_items): (Vec<_>, Vec<_>) = items.into_iter().partition(|it| !it.is_audio);
        let mut interleaved = Vec::with_capacity(v_items.len() + a_items.len());
        let mut vi = v_items.into_iter();
        let mut ai = a_items.into_iter();
        loop {
            let v_next = vi.next();
            let a_next = ai.next();
            if v_next.is_none() && a_next.is_none() {
                break;
            }
            if let Some(v) = v_next {
                interleaved.push(v);
            }
            if let Some(a) = a_next {
                interleaved.push(a);
            }
        }
        interleaved
    };

    // Determine output movie timescale and computed durations.
    let (vid_mvhd_ts, _) = parse_mvhd_timing(v_parsed.mvhd)?;
    let (aud_mvhd_ts, _) = parse_mvhd_timing(a_parsed.mvhd)?;
    let out_movie_ts = resolve_movie_timescale(vid_mvhd_ts, aud_mvhd_ts);

    let v_dur_movie = scale_duration(
        v_timing.total_duration(),
        if v_timescale > 0 { v_timescale } else { out_movie_ts },
        out_movie_ts,
    );
    let a_dur_movie = scale_duration(
        a_timing.total_duration(),
        if a_timescale > 0 { a_timescale } else { out_movie_ts },
        out_movie_ts,
    );
    let computed_movie_dur = v_dur_movie.max(a_dur_movie);

    let ftyp_box = build_combined_ftyp(video_ftyp, audio_ftyp, true)?;
    let (mvex_box, final_mehd_dur) = build_combined_mvex(
        v_parsed.mvex,
        a_parsed.mvex,
        vid_mvhd_ts,
        aud_mvhd_ts,
        out_movie_ts,
        computed_movie_dur,
        orig_vid_id,
        orig_aud_id,
    )?;
    let (mvhd_box, _, _, _) = build_combined_mvhd(
        v_parsed.mvhd,
        a_parsed.mvhd,
        Some(final_mehd_dur),
    )?;
    let v_trak_box = make_box(
        *b"trak",
        &rewrite_trak(
            v_trak,
            1,
            vid_mvhd_ts,
            out_movie_ts,
            (v_dur_movie > 0).then_some(v_dur_movie),
            true,
            true,
        )?,
    )?;
    let a_trak_box = make_box(
        *b"trak",
        &rewrite_trak(
            a_trak,
            2,
            aud_mvhd_ts,
            out_movie_ts,
            (a_dur_movie > 0).then_some(a_dur_movie),
            true,
            true,
        )?,
    )?;

    let mut moov_payload =
        Vec::with_capacity(mvhd_box.len() + v_trak_box.len() + a_trak_box.len() + mvex_box.len());
    moov_payload.extend_from_slice(&mvhd_box);
    moov_payload.extend_from_slice(&v_trak_box);
    moov_payload.extend_from_slice(&a_trak_box);
    moov_payload.extend_from_slice(&mvex_box);
    let moov_box = make_box(*b"moov", &moov_payload)?;

    // Build combined top-level sidx box indexing video track (ID 1) subsegments.
    let sidx_timescale = if v_timescale > 0 { v_timescale } else { out_movie_ts };
    let known_total_in_sidx_ts = scale_duration(final_mehd_dur, out_movie_ts, sidx_timescale);
    let sidx_specs: Vec<SidxFragSpec> = ordered_items
        .iter()
        .map(|it| SidxFragSpec {
            is_ref: !it.is_audio,
            byte_size: it.rewritten_moof_size.saturating_add(it.mdat_total_size),
            tfdt: it.tfdt,
            first_cto: it.first_cto,
            duration: it.duration,
            starts_with_sap: it.starts_with_sap,
        })
        .collect();
    let sidx_box = build_sidx_box(1, sidx_timescale, &sidx_specs, known_total_in_sidx_ts)?;

    writer
        .write_all(&ftyp_box)
        .map_err(|e| VodError::Mux(format!("写入 ftyp 失败: {e}")))?;
    writer
        .write_all(&moov_box)
        .map_err(|e| VodError::Mux(format!("写入 moov 失败: {e}")))?;
    if let Some(ref sidx) = sidx_box {
        writer
            .write_all(sidx)
            .map_err(|e| VodError::Mux(format!("写入 sidx 失败: {e}")))?;
    }

    let mut current_offset = (ftyp_box.len() as u64)
        .checked_add(moov_box.len() as u64)
        .and_then(|o| o.checked_add(sidx_box.as_ref().map_or(0, |s| s.len() as u64)))
        .ok_or_else(|| VodError::Mux("输出文件偏移溢出".into()))?;

    let mut copy_buf = vec![0u8; COPY_BUF_SIZE];
    for (seq_idx, item) in ordered_items.into_iter().enumerate() {
        check_cancelled(cancel)?;
        let seq_number = u32::try_from(seq_idx + 1)
            .map_err(|_| VodError::Mux("fragment sequence_number 溢出".into()))?;
        let (src_file, id_map, trex_map, label) = if item.is_audio {
            (&mut *audio_file, &a_id_map, &a_trex_map, "音频 moof")
        } else {
            (&mut *video_file, &v_id_map, &v_trex_map, "视频 moof")
        };

        let moof_payload = read_box_payload(src_file, item.loc.moof, MAX_MOOF_BOX_BYTES, label)?;
        let pass1 = build_moof_pass1(
            &moof_payload,
            &item.loc,
            item.seg_base,
            seq_number,
            id_map,
            trex_map,
        )?
        .ok_or_else(|| VodError::Mux("moof 重写时缺少匹配轨道".into()))?;

        let mdat_payload_sum: u64 = item.loc.mdats.iter().map(|m| m.payload_size).sum();
        let emit_mdat = !(pass1.total_samples == 0 && item.loc.mdats.is_empty());
        let new_mdat_header_size = if emit_mdat {
            box_header_size_for_payload(mdat_payload_sum)?
        } else {
            0
        };
        let new_moof_box = finalize_moof_pass2(
            pass1,
            &item.loc,
            current_offset,
            new_mdat_header_size,
        )?;

        writer
            .write_all(&new_moof_box)
            .map_err(|e| VodError::Mux(format!("写入 moof 失败: {e}")))?;
        if emit_mdat {
            write_box_header(writer, *b"mdat", mdat_payload_sum)?;
            for m in &item.loc.mdats {
                copy_range(
                    src_file,
                    m.payload_offset,
                    m.payload_size,
                    writer,
                    &mut copy_buf,
                    cancel,
                )?;
            }
        }

        current_offset = current_offset
            .checked_add(new_moof_box.len() as u64)
            .and_then(|o| o.checked_add(new_mdat_header_size))
            .and_then(|o| o.checked_add(mdat_payload_sum))
            .ok_or_else(|| VodError::Mux("输出 fMP4 偏移溢出".into()))?;
    }

    Ok(())
}

struct ParsedTfhd {
    track_id: u32,
    flags: u32,
    base_data_offset: Option<u64>,
    default_sample_duration: Option<u32>,
    default_sample_size: Option<u32>,
    default_sample_flags: Option<u32>,
}

fn parse_tfhd(p: &[u8]) -> VodResult<ParsedTfhd> {
    if p.len() < 8 {
        return Err(VodError::Mux(format!("tfhd 长度不足: {}", p.len())));
    }
    let flags = u32::from_be_bytes([0, p[1], p[2], p[3]]);
    let track_id = read_u32_be(p, 4)?;
    let mut cur = 8usize;
    let base_data_offset = if (flags & 0x000001) != 0 {
        let v = read_u64_be(p, cur)?;
        cur += 8;
        Some(v)
    } else {
        None
    };
    if (flags & 0x000002) != 0 {
        let _ = read_u32_be(p, cur)?;
        cur += 4;
    }
    let default_sample_duration = if (flags & 0x000008) != 0 {
        let v = read_u32_be(p, cur)?;
        cur += 4;
        Some(v)
    } else {
        None
    };
    let default_sample_size = if (flags & 0x000010) != 0 {
        let v = read_u32_be(p, cur)?;
        cur += 4;
        Some(v)
    } else {
        None
    };
    let default_sample_flags = if (flags & 0x000020) != 0 {
        let v = read_u32_be(p, cur)?;
        Some(v)
    } else {
        None
    };
    Ok(ParsedTfhd {
        track_id,
        flags,
        base_data_offset,
        default_sample_duration,
        default_sample_size,
        default_sample_flags,
    })
}

struct ParsedTrunSummary {
    sample_count: u32,
    data_offset: Option<i32>,
    duration: u64,
    total_bytes: Option<u64>,
    first_cto: i64,
    starts_with_sap: Option<bool>,
}

fn parse_trun_summary(
    p: &[u8],
    eff_default_dur: u32,
    eff_default_size: u32,
    eff_default_flags: u32,
) -> VodResult<ParsedTrunSummary> {
    if p.len() < 8 {
        return Err(VodError::Mux(format!("trun 长度不足: {}", p.len())));
    }
    let version = p[0];
    let flags = u32::from_be_bytes([0, p[1], p[2], p[3]]);
    let sample_count = read_u32_be(p, 4)?;
    let mut cur = 8usize;

    let data_offset = if (flags & 0x000001) != 0 {
        let v = read_i32_be(p, cur)?;
        cur += 4;
        Some(v)
    } else {
        None
    };
    let first_sample_flags = if (flags & 0x000004) != 0 {
        let v = read_u32_be(p, cur)?;
        cur += 4;
        Some(v)
    } else {
        None
    };

    let has_dur = (flags & 0x000100) != 0;
    let has_size = (flags & 0x000200) != 0;
    let has_flags = (flags & 0x000400) != 0;
    let has_cto = (flags & 0x000800) != 0;

    let stride = (usize::from(has_dur)
        + usize::from(has_size)
        + usize::from(has_flags)
        + usize::from(has_cto))
        * 4;
    let needed = cur
        .checked_add(
            (sample_count as usize)
                .checked_mul(stride)
                .ok_or_else(|| VodError::Mux("trun 样本表溢出".into()))?,
        )
        .ok_or_else(|| VodError::Mux("trun 长度溢出".into()))?;
    if p.len() < needed {
        return Err(VodError::Mux("trun 样本表截断".into()));
    }

    let mut duration = 0u64;
    let mut size_sum = 0u64;
    let mut first_entry_flags = None;
    let mut first_cto = 0i64;

    if stride > 0 {
        for i in 0..sample_count as usize {
            let mut off = cur + i * stride;
            if has_dur {
                duration = duration.saturating_add(u64::from(read_u32_be(p, off)?));
                off += 4;
            }
            if has_size {
                size_sum = size_sum.saturating_add(u64::from(read_u32_be(p, off)?));
                off += 4;
            }
            if has_flags {
                let sf = read_u32_be(p, off)?;
                if i == 0 {
                    first_entry_flags = Some(sf);
                }
                off += 4;
            }
            if has_cto {
                if i == 0 {
                    first_cto = if version == 0 {
                        i64::from(read_u32_be(p, off)?)
                    } else {
                        i64::from(read_i32_be(p, off)?)
                    };
                }
            }
        }
    }

    if !has_dur {
        duration = u64::from(sample_count).saturating_mul(u64::from(eff_default_dur));
    }

    let total_bytes = if has_size {
        Some(size_sum)
    } else if sample_count == 0 {
        Some(0)
    } else if eff_default_size > 0 {
        Some(u64::from(sample_count).saturating_mul(u64::from(eff_default_size)))
    } else {
        None
    };

    let starts_with_sap = if sample_count > 0 {
        let f = first_sample_flags
            .or(first_entry_flags)
            .unwrap_or(eff_default_flags);
        // ISO/IEC 14496-12 §8.8.3.1: bit 16 (0x00010000) is sample_is_non_sync_sample.
        Some((f & 0x00010000) == 0)
    } else {
        None
    };

    Ok(ParsedTrunSummary {
        sample_count,
        data_offset,
        duration,
        total_bytes,
        first_cto,
        starts_with_sap,
    })
}

fn find_in_mdats(abs_pos: i128, bytes_len: Option<u64>, mdats: &[BoxLoc]) -> Option<u64> {
    let mut combined_cursor = 0u64;
    for m in mdats {
        let m_start = i128::from(m.payload_offset);
        let m_end = i128::from(m.payload_offset) + i128::from(m.payload_size);
        if abs_pos >= m_start && abs_pos <= m_end {
            let rel = (abs_pos - m_start) as u64;
            if let Some(len) = bytes_len
                && rel.checked_add(len).is_none_or(|e| e > m.payload_size)
            {
                return None;
            }
            return combined_cursor.checked_add(rel);
        }
        combined_cursor = combined_cursor.checked_add(m.payload_size)?;
    }
    None
}

struct KeptTrafInfo {
    orig_track_id: u32,
    tfdt: Option<u64>,
    first_cto: i64,
    duration: u64,
    starts_with_sap: bool,
}

struct TrafPass1 {
    payload: Vec<u8>,
    orig_base_offset: u64,
    kept_bdo_field: bool,
    trun_byte_sizes: Vec<Option<u64>>,
    trun_sample_counts: Vec<u32>,
    total_samples: u64,
}

enum MoofPiece {
    Raw(Vec<u8>),
    Traf(usize),
}

struct MoofPass1 {
    pieces: Vec<MoofPiece>,
    traf_entries: Vec<TrafPass1>,
    kept_traf_infos: Vec<KeptTrafInfo>,
    total_samples: u64,
    new_moof_size: u64,
}

/// Pass 1 over `moof`:
/// - Requires `mfhd` box and updates `sequence_number`.
/// - Filters `traf` boxes to those whose `tfhd.track_ID` exists in `track_id_map` (returns `Ok(None)` if none match).
/// - Tracks `prev_traf_end` across all original `traf`s per ISO/IEC 14496-12 §8.8.7.2.
/// - Only strips `tfhd.base_data_offset` when there are no non-empty `trun`s or the FIRST `trun` has `0x000001` (P0 #3).
/// - Resolves per-segment `base_data_offset` (relative to segment start) for concatenated HLS inputs (P0 #5).
/// - Computes exact `new_moof_size` so callers can build `sidx` before streaming fragments.
fn build_moof_pass1(
    moof_payload: &[u8],
    orig_loc: &FragmentLoc,
    seg_base: Option<u64>,
    seq_number: u32,
    track_id_map: &HashMap<u32, u32>,
    trex_map: &HashMap<u32, TrexDefaults>,
) -> VodResult<Option<MoofPass1>> {
    let children = iter_boxes(moof_payload)?;
    let mut traf_entries: Vec<TrafPass1> = Vec::new();
    let mut kept_traf_infos: Vec<KeptTrafInfo> = Vec::new();
    let mut pieces: Vec<MoofPiece> = Vec::with_capacity(children.len());
    let mut found_mfhd = false;
    let mut total_samples = 0u64;
    let mut orig_traf_index = 0usize;
    let mut prev_traf_end: Option<u64> = None;

    for b in children {
        match &b.box_type {
            b"mfhd" => {
                let mut p = b.payload(moof_payload).to_vec();
                if p.len() < 8 {
                    return Err(VodError::Mux(format!("mfhd 长度不足: {}", p.len())));
                }
                write_u32_be(&mut p, 4, seq_number)?;
                pieces.push(MoofPiece::Raw(make_box(*b"mfhd", &p)?));
                found_mfhd = true;
            }
            b"traf" => {
                let traf_payload = b.payload(moof_payload);
                let traf_children = iter_boxes(traf_payload)?;
                let tfhd_box = traf_children
                    .iter()
                    .find(|c| &c.box_type == b"tfhd")
                    .ok_or_else(|| VodError::Mux("traf 缺少 tfhd box".into()))?;
                let tfhd = parse_tfhd(tfhd_box.payload(traf_payload))?;
                let trex = trex_map.get(&tfhd.track_id).copied().unwrap_or_default();
                let eff_dur = tfhd
                    .default_sample_duration
                    .unwrap_or(trex.default_sample_duration);
                let eff_size = tfhd.default_sample_size.unwrap_or(trex.default_sample_size);
                let eff_flags = tfhd
                    .default_sample_flags
                    .unwrap_or(trex.default_sample_flags);

                // Parse tfdt and all trun summaries in this traf (needed for prev_traf_end and duration).
                let mut tfdt_val = None;
                let mut trun_summaries = Vec::new();
                for c in &traf_children {
                    if &c.box_type == b"tfdt" {
                        let p = c.payload(traf_payload);
                        tfdt_val = match p.first() {
                            Some(0) => Some(u64::from(read_u32_be(p, 4)?)),
                            Some(1) => Some(read_u64_be(p, 4)?),
                            Some(v) => {
                                return Err(VodError::Mux(format!("不支持的 tfdt 版本 {v}")));
                            }
                            None => return Err(VodError::Mux("空的 tfdt box".into())),
                        };
                    } else if &c.box_type == b"trun" {
                        trun_summaries.push(parse_trun_summary(
                            c.payload(traf_payload),
                            eff_dur,
                            eff_size,
                            eff_flags,
                        )?);
                    }
                }

                // Determine original base_data_offset per ISO/IEC 14496-12 §8.8.7.2.
                let first_trun_offset = trun_summaries
                    .first()
                    .and_then(|t| t.data_offset)
                    .map(i128::from)
                    .unwrap_or(0);
                let first_trun_bytes = trun_summaries.first().and_then(|t| t.total_bytes);

                let resolved_base: Option<u64> = if let Some(raw_bdo) = tfhd.base_data_offset {
                    // Check file-absolute first, then segment-relative (concatenated HLS .m4s).
                    if orig_loc.mdats.is_empty()
                        || find_in_mdats(
                            i128::from(raw_bdo) + first_trun_offset,
                            first_trun_bytes,
                            &orig_loc.mdats,
                        )
                        .is_some()
                    {
                        Some(raw_bdo)
                    } else if let Some(sb) = seg_base
                        && let Some(shifted) = sb.checked_add(raw_bdo)
                        && find_in_mdats(
                            i128::from(shifted) + first_trun_offset,
                            first_trun_bytes,
                            &orig_loc.mdats,
                        )
                        .is_some()
                    {
                        Some(shifted)
                    } else if seg_base.is_none()
                        && raw_bdo == 0
                        && find_in_mdats(
                            i128::from(orig_loc.moof.offset) + first_trun_offset,
                            first_trun_bytes,
                            &orig_loc.mdats,
                        )
                        .is_some()
                    {
                        Some(orig_loc.moof.offset)
                    } else {
                        Some(raw_bdo)
                    }
                } else if (tfhd.flags & 0x020000) != 0 || orig_traf_index == 0 {
                    Some(orig_loc.moof.offset)
                } else {
                    // Non-first traf without 0x000001 and without 0x020000:
                    // base is end of preceding traf's sample data.
                    prev_traf_end
                };

                // Compute end of this traf for any following traf that relies on implicit base.
                let this_traf_end = resolved_base.and_then(|base| {
                    let mut cursor = i128::from(base);
                    for ts in &trun_summaries {
                        if let Some(doff) = ts.data_offset {
                            cursor = i128::from(base) + i128::from(doff);
                        }
                        let sz = ts.total_bytes?;
                        cursor += i128::from(sz);
                    }
                    u64::try_from(cursor).ok()
                });
                prev_traf_end = this_traf_end;
                orig_traf_index += 1;

                let Some(&new_track_id) = track_id_map.get(&tfhd.track_id) else {
                    // Drop traf belonging to an unselected track (P0 #2).
                    continue;
                };

                let orig_base = resolved_base.ok_or_else(|| {
                    VodError::Mux(
                        "不支持多 traf 片段中非首个 traf 省略 base_data_offset 且未设置 default-base-is-moof（前序 traf 样本长度未知）"
                            .into(),
                    )
                })?;

                let traf_samples: u64 = trun_summaries.iter().map(|t| u64::from(t.sample_count)).sum();
                total_samples = total_samples.saturating_add(traf_samples);

                // P0 #3: Only strip tfhd.base_data_offset when there are no samples OR the FIRST trun
                // has data_offset_present (0x000001).
                let first_trun_has_data_offset = trun_summaries
                    .first()
                    .is_some_and(|t| t.data_offset.is_some());
                let can_use_moof_base = traf_samples == 0 || first_trun_has_data_offset;

                let mut new_traf_payload = Vec::with_capacity(traf_payload.len() + 8);
                let mut kept_bdo_field = false;

                for c in traf_children {
                    if &c.box_type == b"tfhd" {
                        let p = c.payload(traf_payload);
                        let version = p[0];
                        let has_bdo = (tfhd.flags & 0x000001) != 0;
                        if can_use_moof_base {
                            let new_flags = (tfhd.flags & !0x000001) | 0x020000;
                            let mut new_tfhd =
                                Vec::with_capacity(if has_bdo { p.len() - 8 } else { p.len() });
                            new_tfhd.push(version);
                            new_tfhd.extend_from_slice(&new_flags.to_be_bytes()[1..4]);
                            new_tfhd.extend_from_slice(&new_track_id.to_be_bytes());
                            if has_bdo {
                                new_tfhd.extend_from_slice(&p[16..]);
                            } else {
                                new_tfhd.extend_from_slice(&p[8..]);
                            }
                            new_traf_payload.extend_from_slice(&make_box(*b"tfhd", &new_tfhd)?);
                        } else if has_bdo {
                            // Keep 8-byte base_data_offset and clear default-base-is-moof; pass 2 updates it.
                            let new_flags = (tfhd.flags | 0x000001) & !0x020000;
                            let mut new_tfhd = p.to_vec();
                            new_tfhd[1..4].copy_from_slice(&new_flags.to_be_bytes()[1..4]);
                            write_u32_be(&mut new_tfhd, 4, new_track_id)?;
                            new_traf_payload.extend_from_slice(&make_box(*b"tfhd", &new_tfhd)?);
                            kept_bdo_field = true;
                        } else {
                            // Non-first traf with implicit base (prev_traf_end) whose trun #1 lacks 0x000001:
                            // inject base_data_offset (8 bytes) so pass 2 relocates it cleanly.
                            let new_flags = (tfhd.flags | 0x000001) & !0x020000;
                            let mut new_tfhd = Vec::with_capacity(p.len() + 8);
                            new_tfhd.push(version);
                            new_tfhd.extend_from_slice(&new_flags.to_be_bytes()[1..4]);
                            new_tfhd.extend_from_slice(&new_track_id.to_be_bytes());
                            new_tfhd.extend_from_slice(&orig_base.to_be_bytes());
                            new_tfhd.extend_from_slice(&p[8..]);
                            new_traf_payload.extend_from_slice(&make_box(*b"tfhd", &new_tfhd)?);
                            kept_bdo_field = true;
                        }
                    } else {
                        new_traf_payload.extend_from_slice(c.raw(traf_payload));
                    }
                }

                let traf_dur: u64 = trun_summaries.iter().map(|t| t.duration).sum();
                let first_cto = trun_summaries.first().map_or(0, |t| t.first_cto);
                let starts_with_sap = trun_summaries
                    .iter()
                    .find_map(|t| t.starts_with_sap)
                    .unwrap_or(false);

                let idx = traf_entries.len();
                traf_entries.push(TrafPass1 {
                    payload: new_traf_payload,
                    orig_base_offset: orig_base,
                    kept_bdo_field,
                    trun_byte_sizes: trun_summaries.iter().map(|t| t.total_bytes).collect(),
                    trun_sample_counts: trun_summaries.iter().map(|t| t.sample_count).collect(),
                    total_samples: traf_samples,
                });
                kept_traf_infos.push(KeptTrafInfo {
                    orig_track_id: tfhd.track_id,
                    tfdt: tfdt_val,
                    first_cto,
                    duration: traf_dur,
                    starts_with_sap,
                });
                pieces.push(MoofPiece::Traf(idx));
            }
            _ => {
                pieces.push(MoofPiece::Raw(b.raw(moof_payload).to_vec()));
            }
        }
    }

    if !found_mfhd {
        return Err(VodError::Mux("moof 缺少 mfhd box".into()));
    }
    if traf_entries.is_empty() {
        return Ok(None);
    }
    if total_samples > 0 && orig_loc.mdats.is_empty() {
        return Err(VodError::Mux("moof 包含媒体样本但缺少对应 mdat box".into()));
    }

    let mut payload_size = 0u64;
    for piece in &pieces {
        match piece {
            MoofPiece::Raw(raw) => payload_size += raw.len() as u64,
            MoofPiece::Traf(idx) => {
                let tp_len = traf_entries[*idx].payload.len() as u64;
                payload_size += box_header_size_for_payload(tp_len)? + tp_len;
            }
        }
    }
    let new_moof_header_size = box_header_size_for_payload(payload_size)?;
    let new_moof_size = new_moof_header_size
        .checked_add(payload_size)
        .ok_or_else(|| VodError::Mux("new moof size overflow".into()))?;

    Ok(Some(MoofPass1 {
        pieces,
        traf_entries,
        kept_traf_infos,
        total_samples,
        new_moof_size,
    }))
}

fn finalize_moof_pass2(
    mut pass1: MoofPass1,
    orig_loc: &FragmentLoc,
    new_moof_offset: u64,
    new_mdat_header_size: u64,
) -> VodResult<Vec<u8>> {
    let new_mdat_payload_offset = new_moof_offset
        .checked_add(pass1.new_moof_size)
        .and_then(|o| o.checked_add(new_mdat_header_size))
        .ok_or_else(|| VodError::Mux("new mdat payload offset overflow".into()))?;

    for traf in &mut pass1.traf_entries {
        rewrite_traf_pass2(
            traf,
            orig_loc,
            pass1.new_moof_size,
            new_mdat_header_size,
            new_mdat_payload_offset,
        )?;
    }

    let mut new_moof_payload = Vec::with_capacity(pass1.new_moof_size as usize);
    for piece in pass1.pieces {
        match piece {
            MoofPiece::Raw(raw) => new_moof_payload.extend_from_slice(&raw),
            MoofPiece::Traf(idx) => {
                new_moof_payload
                    .extend_from_slice(&make_box(*b"traf", &pass1.traf_entries[idx].payload)?);
            }
        }
    }

    make_box(*b"moof", &new_moof_payload)
}

fn rewrite_traf_pass2(
    traf: &mut TrafPass1,
    orig_loc: &FragmentLoc,
    new_moof_size: u64,
    new_mdat_header_size: u64,
    new_mdat_payload_offset: u64,
) -> VodResult<()> {
    let children = iter_boxes(&traf.payload)?;
    let orig_base = traf.orig_base_offset;
    let mut new_bdo_u64 = 0u64;
    let mut trun_idx = 0usize;

    // First locate tfhd if kept_bdo_field so trun #2.. can compute offsets relative to new_bdo_u64.
    if traf.kept_bdo_field {
        let first_trun_bytes = traf.trun_byte_sizes.first().copied().flatten();
        let delta_bdo = find_in_mdats(i128::from(orig_base), first_trun_bytes, &orig_loc.mdats)
            .ok_or_else(|| {
                VodError::Mux(format!(
                    "tfhd base_data_offset ({orig_base}) 越出 mdat 有效载荷范围"
                ))
            })?;
        new_bdo_u64 = new_mdat_payload_offset
            .checked_add(delta_bdo)
            .ok_or_else(|| VodError::Mux("重写 base_data_offset 溢出".into()))?;
    }

    for b in children {
        let payload_start = b.start + b.header_len;
        let payload_end = b.end;
        let p = &mut traf.payload[payload_start..payload_end];

        if &b.box_type == b"tfhd" && traf.kept_bdo_field {
            if p.len() < 16 {
                return Err(VodError::Mux("tfhd base_data_offset 截断".into()));
            }
            write_u64_be(p, 8, new_bdo_u64)?;
        } else if &b.box_type == b"trun" {
            let cur_trun_idx = trun_idx;
            trun_idx += 1;
            if p.len() < 8 {
                return Err(VodError::Mux(format!("trun 长度不足: {}", p.len())));
            }
            let flags = u32::from_be_bytes([0, p[1], p[2], p[3]]);
            let sample_count = traf
                .trun_sample_counts
                .get(cur_trun_idx)
                .copied()
                .unwrap_or(0);
            let trun_bytes = traf
                .trun_byte_sizes
                .get(cur_trun_idx)
                .copied()
                .flatten();

            if (flags & 0x000001) != 0 {
                if p.len() < 12 {
                    return Err(VodError::Mux("trun data_offset 截断".into()));
                }
                if sample_count == 0 {
                    write_i32_be(p, 8, 0)?;
                    continue;
                }
                let orig_data_offset = read_i32_be(p, 8)?;
                let orig_data_abs = i128::from(orig_base) + i128::from(orig_data_offset);
                let delta_in_mdat = find_in_mdats(
                    orig_data_abs,
                    trun_bytes,
                    &orig_loc.mdats,
                )
                .ok_or_else(|| {
                    VodError::Mux(format!(
                        "trun data_offset ({orig_data_offset}) 指向 mdat 范围之外 (abs={orig_data_abs})"
                    ))
                })?;

                let new_data_offset = if traf.kept_bdo_field {
                    // Relative to updated base_data_offset (exact even across merged multi-mdat).
                    let new_abs = i128::from(new_mdat_payload_offset) + i128::from(delta_in_mdat);
                    new_abs - i128::from(new_bdo_u64)
                } else {
                    // Relative to new_moof_offset (default-base-is-moof).
                    i128::from(new_moof_size)
                        + i128::from(new_mdat_header_size)
                        + i128::from(delta_in_mdat)
                };
                let new_data_offset_i32 = i32::try_from(new_data_offset).map_err(|_| {
                    VodError::Mux(format!("trun data_offset 超出 i32 范围: {new_data_offset}"))
                })?;
                write_i32_be(p, 8, new_data_offset_i32)?;
            } else if traf.total_samples > 0 && cur_trun_idx == 0 && !traf.kept_bdo_field {
                return Err(VodError::Mux("首个非空 trun 缺少 data_offset 且无有效 base_data_offset".into()));
            }
        }
    }

    Ok(())
}

// ============================================================================
// Standard Non-Fragmented MP4 Muxing
// ============================================================================

#[derive(Debug, Clone, Copy)]
struct MdatMapping {
    orig_payload_start: u64,
    orig_payload_end: u64,
    new_payload_start: u64,
}

fn map_chunk_offset(orig_offset: u64, mappings: &[MdatMapping], label: &str) -> VodResult<u64> {
    for m in mappings {
        if orig_offset >= m.orig_payload_start && orig_offset <= m.orig_payload_end {
            return Ok(m.new_payload_start + (orig_offset - m.orig_payload_start));
        }
    }
    Err(VodError::Mux(format!(
        "{label} chunk offset {orig_offset} 不在任何 mdat 数据范围内"
    )))
}

fn check_stco_needs_co64(trak_payload: &[u8], mappings: &[MdatMapping], label: &str) -> VodResult<bool> {
    let mut needs = false;
    check_stco_recursive(trak_payload, mappings, label, &mut needs)?;
    Ok(needs)
}

fn check_stco_recursive(
    data: &[u8],
    mappings: &[MdatMapping],
    label: &str,
    needs: &mut bool,
) -> VodResult<()> {
    for b in iter_boxes(data)? {
        if *needs {
            return Ok(());
        }
        match &b.box_type {
            b"mdia" | b"minf" | b"stbl" => {
                check_stco_recursive(b.payload(data), mappings, label, needs)?;
            }
            b"stco" => {
                let p = b.payload(data);
                if p.len() < 8 {
                    return Err(VodError::Mux(format!("{label} stco 长度不足: {}", p.len())));
                }
                let count = read_u32_be(p, 4)? as usize;
                let expected = 8usize
                    .checked_add(
                        count
                            .checked_mul(4)
                            .ok_or_else(|| VodError::Mux(format!("{label} stco 项数溢出")))?,
                    )
                    .ok_or_else(|| VodError::Mux(format!("{label} stco 长度溢出")))?;
                if p.len() < expected {
                    return Err(VodError::Mux(format!("{label} stco 数据截断")));
                }
                for i in 0..count {
                    let orig = u64::from(read_u32_be(p, 8 + i * 4)?);
                    let mapped = map_chunk_offset(orig, mappings, label)?;
                    if mapped > u32::MAX as u64 {
                        *needs = true;
                        return Ok(());
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn rewrite_trak_chunk_offsets(
    trak_payload: &[u8],
    mappings: &[MdatMapping],
    promote_stco: bool,
    label: &str,
) -> VodResult<Vec<u8>> {
    rewrite_offsets_recursive(trak_payload, mappings, promote_stco, label)
}

fn rewrite_offsets_recursive(
    data: &[u8],
    mappings: &[MdatMapping],
    promote_stco: bool,
    label: &str,
) -> VodResult<Vec<u8>> {
    let mut out = Vec::with_capacity(data.len());
    for b in iter_boxes(data)? {
        match &b.box_type {
            b"mdia" | b"minf" | b"stbl" => {
                let inner =
                    rewrite_offsets_recursive(b.payload(data), mappings, promote_stco, label)?;
                out.extend_from_slice(&make_box(b.box_type, &inner)?);
            }
            b"stco" => {
                let p = b.payload(data);
                if p.len() < 8 {
                    return Err(VodError::Mux(format!("{label} stco 长度不足: {}", p.len())));
                }
                let count = read_u32_be(p, 4)? as usize;
                let expected = 8usize
                    .checked_add(
                        count
                            .checked_mul(4)
                            .ok_or_else(|| VodError::Mux(format!("{label} stco 项数溢出")))?,
                    )
                    .ok_or_else(|| VodError::Mux(format!("{label} stco 长度溢出")))?;
                if p.len() < expected {
                    return Err(VodError::Mux(format!("{label} stco 数据截断")));
                }
                if promote_stco {
                    let mut new_p = Vec::with_capacity(8 + count * 8);
                    new_p.extend_from_slice(&p[0..8]); // version, flags, entry_count
                    for i in 0..count {
                        let orig = u64::from(read_u32_be(p, 8 + i * 4)?);
                        let mapped = map_chunk_offset(orig, mappings, label)?;
                        new_p.extend_from_slice(&mapped.to_be_bytes());
                    }
                    out.extend_from_slice(&make_box(*b"co64", &new_p)?);
                } else {
                    let mut new_p = p.to_vec();
                    for i in 0..count {
                        let orig = u64::from(read_u32_be(p, 8 + i * 4)?);
                        let mapped = map_chunk_offset(orig, mappings, label)?;
                        let mapped_u32 = u32::try_from(mapped).map_err(|_| {
                            VodError::Mux(format!("{label} stco 偏移超过 u32::MAX"))
                        })?;
                        write_u32_be(&mut new_p, 8 + i * 4, mapped_u32)?;
                    }
                    out.extend_from_slice(&make_box(*b"stco", &new_p)?);
                }
            }
            b"co64" => {
                let p = b.payload(data);
                if p.len() < 8 {
                    return Err(VodError::Mux(format!("{label} co64 长度不足: {}", p.len())));
                }
                let count = read_u32_be(p, 4)? as usize;
                let expected = 8usize
                    .checked_add(
                        count
                            .checked_mul(8)
                            .ok_or_else(|| VodError::Mux(format!("{label} co64 项数溢出")))?,
                    )
                    .ok_or_else(|| VodError::Mux(format!("{label} co64 长度溢出")))?;
                if p.len() < expected {
                    return Err(VodError::Mux(format!("{label} co64 数据截断")));
                }
                let mut new_p = p.to_vec();
                for i in 0..count {
                    let orig = read_u64_be(p, 8 + i * 8)?;
                    let mapped = map_chunk_offset(orig, mappings, label)?;
                    write_u64_be(&mut new_p, 8 + i * 8, mapped)?;
                }
                out.extend_from_slice(&make_box(*b"co64", &new_p)?);
            }
            _ => {
                out.extend_from_slice(b.raw(data));
            }
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn mux_progressive(
    video_file: &mut File,
    audio_file: &mut File,
    video_ftyp: Option<&[u8]>,
    audio_ftyp: Option<&[u8]>,
    video_moov: &[u8],
    audio_moov: &[u8],
    video_mdats: &[BoxLoc],
    audio_mdats: &[BoxLoc],
    writer: &mut impl Write,
    cancel: &CancelToken,
) -> VodResult<()> {
    check_cancelled(cancel)?;
    if video_mdats.is_empty() {
        return Err(VodError::Mux("视频文件缺少 mdat box".into()));
    }
    if audio_mdats.is_empty() {
        return Err(VodError::Mux("音频文件缺少 mdat box".into()));
    }

    let v_parsed = parse_moov(video_moov, "视频")?;
    let a_parsed = parse_moov(audio_moov, "音频")?;

    let v_trak = pick_trak(&v_parsed.traks, *b"vide");
    let a_trak = pick_trak(&a_parsed.traks, *b"soun");

    let ftyp_box = build_combined_ftyp(video_ftyp, audio_ftyp, false)?;
    let (mvhd_box, vid_ts, aud_ts, out_ts) =
        build_combined_mvhd(v_parsed.mvhd, a_parsed.mvhd, None)?;
    let v_trak_id_patched = rewrite_trak(v_trak, 1, vid_ts, out_ts, None, true, true)?;
    let a_trak_id_patched = rewrite_trak(a_trak, 2, aud_ts, out_ts, None, true, true)?;

    let video_total_payload: u64 = video_mdats.iter().map(|m| m.payload_size).sum();
    let audio_total_payload: u64 = audio_mdats.iter().map(|m| m.payload_size).sum();
    let video_mdat_hdr_size = box_header_size_for_payload(video_total_payload)?;
    let audio_mdat_hdr_size = box_header_size_for_payload(audio_total_payload)?;

    let mut promote_v = false;
    let mut promote_a = false;

    let final_moov = {
        let mut built = None;
        for _ in 0..4 {
            // Identity-ish dummy mappings just to measure exact moov size for current promote flags.
            let dummy_v: Vec<MdatMapping> = video_mdats
                .iter()
                .map(|m| MdatMapping {
                    orig_payload_start: m.payload_offset,
                    orig_payload_end: m.payload_offset + m.payload_size,
                    new_payload_start: 0,
                })
                .collect();
            let dummy_a: Vec<MdatMapping> = audio_mdats
                .iter()
                .map(|m| MdatMapping {
                    orig_payload_start: m.payload_offset,
                    orig_payload_end: m.payload_offset + m.payload_size,
                    new_payload_start: 0,
                })
                .collect();

            let v_sized = make_box(
                *b"trak",
                &rewrite_trak_chunk_offsets(&v_trak_id_patched, &dummy_v, promote_v, "视频")?,
            )?;
            let a_sized = make_box(
                *b"trak",
                &rewrite_trak_chunk_offsets(&a_trak_id_patched, &dummy_a, promote_a, "音频")?,
            )?;
            let moov_payload_size = (mvhd_box.len() + v_sized.len() + a_sized.len()) as u64;
            let moov_size = box_header_size_for_payload(moov_payload_size)? + moov_payload_size;

            let video_mdat_payload_base = (ftyp_box.len() as u64)
                .checked_add(moov_size)
                .and_then(|o| o.checked_add(video_mdat_hdr_size))
                .ok_or_else(|| VodError::Mux("video mdat 偏移溢出".into()))?;
            let audio_mdat_payload_base = video_mdat_payload_base
                .checked_add(video_total_payload)
                .and_then(|o| o.checked_add(audio_mdat_hdr_size))
                .ok_or_else(|| VodError::Mux("audio mdat 偏移溢出".into()))?;

            let mut v_cursor = video_mdat_payload_base;
            let v_mappings: Vec<MdatMapping> = video_mdats
                .iter()
                .map(|m| {
                    let map = MdatMapping {
                        orig_payload_start: m.payload_offset,
                        orig_payload_end: m.payload_offset + m.payload_size,
                        new_payload_start: v_cursor,
                    };
                    v_cursor += m.payload_size;
                    map
                })
                .collect();

            let mut a_cursor = audio_mdat_payload_base;
            let a_mappings: Vec<MdatMapping> = audio_mdats
                .iter()
                .map(|m| {
                    let map = MdatMapping {
                        orig_payload_start: m.payload_offset,
                        orig_payload_end: m.payload_offset + m.payload_size,
                        new_payload_start: a_cursor,
                    };
                    a_cursor += m.payload_size;
                    map
                })
                .collect();

            let need_promote_v =
                !promote_v && check_stco_needs_co64(&v_trak_id_patched, &v_mappings, "视频")?;
            let need_promote_a =
                !promote_a && check_stco_needs_co64(&a_trak_id_patched, &a_mappings, "音频")?;
            if need_promote_v || need_promote_a {
                promote_v |= need_promote_v;
                promote_a |= need_promote_a;
                continue;
            }

            let v_final = make_box(
                *b"trak",
                &rewrite_trak_chunk_offsets(&v_trak_id_patched, &v_mappings, promote_v, "视频")?,
            )?;
            let a_final = make_box(
                *b"trak",
                &rewrite_trak_chunk_offsets(&a_trak_id_patched, &a_mappings, promote_a, "音频")?,
            )?;
            let mut moov_payload =
                Vec::with_capacity(mvhd_box.len() + v_final.len() + a_final.len());
            moov_payload.extend_from_slice(&mvhd_box);
            moov_payload.extend_from_slice(&v_final);
            moov_payload.extend_from_slice(&a_final);
            built = Some(make_box(*b"moov", &moov_payload)?);
            break;
        }
        built.ok_or_else(|| VodError::Mux("无法收敛 moov stco/co64 偏移".into()))?
    };

    writer
        .write_all(&ftyp_box)
        .map_err(|e| VodError::Mux(format!("写入 ftyp 失败: {e}")))?;
    writer
        .write_all(&final_moov)
        .map_err(|e| VodError::Mux(format!("写入 moov 失败: {e}")))?;

    let mut copy_buf = vec![0u8; COPY_BUF_SIZE];

    write_box_header(writer, *b"mdat", video_total_payload)?;
    for m in video_mdats {
        copy_range(video_file, m.payload_offset, m.payload_size, writer, &mut copy_buf, cancel)?;
    }

    write_box_header(writer, *b"mdat", audio_total_payload)?;
    for m in audio_mdats {
        copy_range(audio_file, m.payload_offset, m.payload_size, writer, &mut copy_buf, cancel)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn mk_box(tag: [u8; 4], payload: &[u8]) -> Vec<u8> {
        make_box(tag, payload).expect("make_box")
    }

    fn mk_ftyp(major: [u8; 4], compat: &[[u8; 4]]) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&major);
        p.extend_from_slice(&512u32.to_be_bytes());
        for c in compat {
            p.extend_from_slice(c);
        }
        mk_box(*b"ftyp", &p)
    }

    fn mk_mvhd_v0(timescale: u32, duration: u32, next_track_id: u32) -> Vec<u8> {
        let mut p = vec![0u8; 100];
        p[12..16].copy_from_slice(&timescale.to_be_bytes());
        p[16..20].copy_from_slice(&duration.to_be_bytes());
        p[20..24].copy_from_slice(&0x00010000u32.to_be_bytes()); // rate 1.0
        p[24..26].copy_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
        p[96..100].copy_from_slice(&next_track_id.to_be_bytes());
        mk_box(*b"mvhd", &p)
    }

    fn mk_tkhd_v0(track_id: u32, duration: u32) -> Vec<u8> {
        let mut p = vec![0u8; 84];
        p[3] = 3; // enabled | in_movie
        p[12..16].copy_from_slice(&track_id.to_be_bytes());
        p[20..24].copy_from_slice(&duration.to_be_bytes());
        mk_box(*b"tkhd", &p)
    }

    fn mk_mdhd_v0(timescale: u32, duration: u32) -> Vec<u8> {
        let mut p = vec![0u8; 24];
        p[12..16].copy_from_slice(&timescale.to_be_bytes());
        p[16..20].copy_from_slice(&duration.to_be_bytes());
        mk_box(*b"mdhd", &p)
    }

    fn mk_hdlr(handler_type: [u8; 4]) -> Vec<u8> {
        let mut p = vec![0u8; 25];
        p[8..12].copy_from_slice(&handler_type);
        mk_box(*b"hdlr", &p)
    }

    fn mk_stco(offsets: &[u32]) -> Vec<u8> {
        let mut p = Vec::with_capacity(8 + offsets.len() * 4);
        p.extend_from_slice(&0u32.to_be_bytes());
        p.extend_from_slice(&(offsets.len() as u32).to_be_bytes());
        for off in offsets {
            p.extend_from_slice(&off.to_be_bytes());
        }
        mk_box(*b"stco", &p)
    }

    fn mk_trak(track_id: u32, handler: [u8; 4], timescale: u32, duration: u32, stco: Option<&[u32]>) -> Vec<u8> {
        let tkhd = mk_tkhd_v0(track_id, duration);
        let mdhd = mk_mdhd_v0(timescale, duration);
        let hdlr = mk_hdlr(handler);
        let stsd = mk_box(*b"stsd", &[0u8; 8]);
        let mut stbl_payload = stsd;
        if let Some(offsets) = stco {
            stbl_payload.extend_from_slice(&mk_stco(offsets));
        }
        let stbl = mk_box(*b"stbl", &stbl_payload);
        let minf = mk_box(*b"minf", &stbl);
        let mut mdia_payload = mdhd;
        mdia_payload.extend_from_slice(&hdlr);
        mdia_payload.extend_from_slice(&minf);
        let mdia = mk_box(*b"mdia", &mdia_payload);
        let mut trak_payload = tkhd;
        trak_payload.extend_from_slice(&mdia);
        mk_box(*b"trak", &trak_payload)
    }

    fn mk_mvex(track_id: u32, mehd_dur: Option<u32>) -> Vec<u8> {
        let mut p = Vec::new();
        if let Some(d) = mehd_dur {
            let mut mp = [0u8; 8];
            mp[4..8].copy_from_slice(&d.to_be_bytes());
            p.extend_from_slice(&mk_box(*b"mehd", &mp));
        }
        let mut tp = [0u8; 24];
        tp[4..8].copy_from_slice(&track_id.to_be_bytes());
        tp[8..12].copy_from_slice(&1u32.to_be_bytes());
        p.extend_from_slice(&mk_box(*b"trex", &tp));
        mk_box(*b"mvex", &p)
    }

    fn mk_fragment(
        seq: u32,
        track_id: u32,
        decode_time: u64,
        with_base_data_offset: bool,
        orig_moof_offset: u64,
        data: &[u8],
    ) -> Vec<u8> {
        let mut mfhd_p = [0u8; 8];
        mfhd_p[4..8].copy_from_slice(&seq.to_be_bytes());
        let mfhd = mk_box(*b"mfhd", &mfhd_p);

        let mut tfhd_p = Vec::new();
        let tfhd_flags: u32 = if with_base_data_offset { 0x000001 } else { 0x020000 };
        tfhd_p.push(0);
        tfhd_p.extend_from_slice(&tfhd_flags.to_be_bytes()[1..4]);
        tfhd_p.extend_from_slice(&track_id.to_be_bytes());
        if with_base_data_offset {
            tfhd_p.extend_from_slice(&orig_moof_offset.to_be_bytes());
        }
        let tfhd = mk_box(*b"tfhd", &tfhd_p);

        let mut tfdt_p = [0u8; 12];
        tfdt_p[0] = 1; // v1
        tfdt_p[4..12].copy_from_slice(&decode_time.to_be_bytes());
        let tfdt = mk_box(*b"tfdt", &tfdt_p);

        // Build trun twice to set exact data_offset.
        let make_trun = |data_offset: i32| {
            let mut trun_p = Vec::new();
            trun_p.push(0);
            trun_p.extend_from_slice(&0x000001u32.to_be_bytes()[1..4]); // data-offset-present
            trun_p.extend_from_slice(&1u32.to_be_bytes()); // sample_count
            trun_p.extend_from_slice(&data_offset.to_be_bytes());
            mk_box(*b"trun", &trun_p)
        };

        let build_moof = |data_offset: i32| {
            let trun = make_trun(data_offset);
            let mut traf_p = Vec::new();
            traf_p.extend_from_slice(&tfhd);
            traf_p.extend_from_slice(&tfdt);
            traf_p.extend_from_slice(&trun);
            let traf = mk_box(*b"traf", &traf_p);
            let mut moof_p = Vec::new();
            moof_p.extend_from_slice(&mfhd);
            moof_p.extend_from_slice(&traf);
            mk_box(*b"moof", &moof_p)
        };

        let dummy_moof = build_moof(0);
        let moof = build_moof((dummy_moof.len() + 8) as i32);
        let mdat = mk_box(*b"mdat", data);
        let mut out = Vec::with_capacity(moof.len() + mdat.len());
        out.extend_from_slice(&moof);
        out.extend_from_slice(&mdat);
        out
    }

    fn build_synthetic_fmp4(
        orig_track_id: u32,
        handler: [u8; 4],
        timescale: u32,
        duration: u32,
        with_base_data_offset: bool,
        frags: &[(u64, &[u8])],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&mk_ftyp(*b"iso5", &[*b"isom", *b"iso5", *b"dash"]));
        let mut moov_p = Vec::new();
        moov_p.extend_from_slice(&mk_mvhd_v0(timescale, duration, orig_track_id + 1));
        moov_p.extend_from_slice(&mk_trak(orig_track_id, handler, timescale, duration, None));
        moov_p.extend_from_slice(&mk_mvex(orig_track_id, Some(duration)));
        out.extend_from_slice(&mk_box(*b"moov", &moov_p));
        for (i, (dts, data)) in frags.iter().enumerate() {
            let moof_off = out.len() as u64;
            out.extend_from_slice(&mk_fragment(
                (i + 1) as u32,
                orig_track_id,
                *dts,
                with_base_data_offset,
                moof_off,
                data,
            ));
        }
        out
    }

    fn build_synthetic_mp4(
        orig_track_id: u32,
        handler: [u8; 4],
        timescale: u32,
        duration: u32,
        chunks: &[&[u8]],
    ) -> Vec<u8> {
        let ftyp = mk_ftyp(*b"mp42", &[*b"isom", *b"mp42"]);
        let mdat_payload: Vec<u8> = chunks.iter().flat_map(|c| c.iter().copied()).collect();
        let dummy_offsets = vec![0u32; chunks.len()];

        let make_moov = |offsets: &[u32]| {
            let mut mp = Vec::new();
            mp.extend_from_slice(&mk_mvhd_v0(timescale, duration, orig_track_id + 1));
            mp.extend_from_slice(&mk_trak(
                orig_track_id,
                handler,
                timescale,
                duration,
                Some(offsets),
            ));
            mk_box(*b"moov", &mp)
        };

        let dummy_moov = make_moov(&dummy_offsets);
        let mdat_payload_start = ftyp.len() + dummy_moov.len() + 8;
        let mut cursor = mdat_payload_start;
        let mut offsets = Vec::new();
        for c in chunks {
            offsets.push(cursor as u32);
            cursor += c.len();
        }
        let moov = make_moov(&offsets);
        let mdat = mk_box(*b"mdat", &mdat_payload);

        let mut out = Vec::new();
        out.extend_from_slice(&ftyp);
        out.extend_from_slice(&moov);
        out.extend_from_slice(&mdat);
        out
    }

    #[test]
    fn mux_fmp4_interleaves_rewrites_ids_seq_and_data_offsets() {
        let dir = tempdir().unwrap();
        let v_path = dir.path().join("video.m4s");
        let a_path = dir.path().join("audio.m4s");
        let out_path = dir.path().join("out.mp4");

        // Video: timescale 1000, fragments at 0.0s and 2.0s, track_id=5, with base_data_offset=true
        let v_bytes = build_synthetic_fmp4(
            5,
            *b"vide",
            1000,
            4000,
            true,
            &[(0, b"VIDEO_FRAG_0"), (2000, b"VIDEO_FRAG_1")],
        );
        // Audio: timescale 48000, fragments at 1.0s and 3.0s, track_id=9, without base_data_offset
        let a_bytes = build_synthetic_fmp4(
            9,
            *b"soun",
            48000,
            48000 * 5, // 5s > video 4s
            false,
            &[(48000, b"AUDIO_FRAG_0"), (48000 * 3, b"AUDIO_FRAG_1")],
        );

        fs::write(&v_path, &v_bytes).unwrap();
        fs::write(&a_path, &a_bytes).unwrap();

        assert!(is_isobmff_file(&v_path));
        assert!(is_isobmff_file(&a_path));

        mux_isobmff_tracks(&v_path, &a_path, &out_path).unwrap();

        let out = fs::read(&out_path).unwrap();
        let top = iter_boxes(&out).unwrap();

        assert_eq!(&top[0].box_type, b"ftyp");
        assert_eq!(&top[1].box_type, b"moov");

        // Verify moov: mvhd next_track_ID == 3, duration == 5000 (max of 4s and 5s in vid ts 1000),
        // track IDs 1 and 2, mvex trex IDs 1 and 2.
        let moov_p = top[1].payload(&out);
        let moov_children = iter_boxes(moov_p).unwrap();

        let mvhd = moov_children.iter().find(|b| &b.box_type == b"mvhd").unwrap();
        let mvhd_p = mvhd.payload(moov_p);
        assert_eq!(read_u32_be(mvhd_p, 16).unwrap(), 5000);
        assert_eq!(read_u32_be(mvhd_p, mvhd_p.len() - 4).unwrap(), 3);

        let traks: Vec<_> = moov_children.iter().filter(|b| &b.box_type == b"trak").collect();
        assert_eq!(traks.len(), 2);
        assert_eq!(extract_trak_id(traks[0].payload(moov_p)).unwrap(), 1);
        assert_eq!(extract_trak_id(traks[1].payload(moov_p)).unwrap(), 2);

        let mvex = moov_children.iter().find(|b| &b.box_type == b"mvex").unwrap();
        let mvex_p = mvex.payload(moov_p);
        let trex_ids: Vec<u32> = iter_boxes(mvex_p)
            .unwrap()
            .into_iter()
            .filter(|b| &b.box_type == b"trex")
            .map(|b| read_u32_be(b.payload(mvex_p), 4).unwrap())
            .collect();
        assert_eq!(trex_ids, vec![1, 2]);

        // Verify top-level sidx precedes the first moof and indexes all video subsegments cleanly.
        assert_eq!(&top[2].box_type, b"sidx");
        let sidx_p = top[2].payload(&out);
        assert_eq!(read_u32_be(sidx_p, 4).unwrap(), 1); // reference_ID = video track 1
        assert_eq!(read_u32_be(sidx_p, 8).unwrap(), 1000); // timescale = video mdhd timescale
        let ref_count = u16::from_be_bytes([sidx_p[22], sidx_p[23]]);
        assert_eq!(ref_count, 2); // 2 video subsegments (each folding following audio)

        // Verify audio tkhd.duration was rescaled from 240_000 (aud_ts 48000) -> 5000 (vid_ts 1000).
        let a_tkhd = iter_boxes(traks[1].payload(moov_p))
            .unwrap()
            .into_iter()
            .find(|b| &b.box_type == b"tkhd")
            .unwrap();
        assert_eq!(read_u32_be(a_tkhd.payload(traks[1].payload(moov_p)), 20).unwrap(), 5000);

        // Verify 4 interleaved fragments: V0 (0s), A0 (1s), V1 (2s), A1 (3s)
        let expected: &[(u32, u32, &[u8])] = &[
            (1, 1, b"VIDEO_FRAG_0"),
            (2, 2, b"AUDIO_FRAG_0"),
            (3, 1, b"VIDEO_FRAG_1"),
            (4, 2, b"AUDIO_FRAG_1"),
        ];
        assert_eq!(top.len(), 3 + expected.len() * 2);

        // Verify sidx byte offsets land on V0 and V1 moofs.
        let sidx_end = top[2].end;
        let first_off = read_u32_be(sidx_p, 16).unwrap() as usize;
        let size0 = (read_u32_be(sidx_p, 24).unwrap() & 0x7FFF_FFFF) as usize;
        let size1 = (read_u32_be(sidx_p, 36).unwrap() & 0x7FFF_FFFF) as usize;
        assert_eq!(sidx_end + first_off, top[3].start); // V0 moof
        assert_eq!(sidx_end + first_off + size0, top[7].start); // V1 moof
        assert_eq!(sidx_end + first_off + size0 + size1, out.len());

        for (i, (exp_seq, exp_tid, exp_data)) in expected.iter().enumerate() {
            let moof = &top[3 + i * 2];
            let mdat = &top[3 + i * 2 + 1];
            assert_eq!(&moof.box_type, b"moof");
            assert_eq!(&mdat.box_type, b"mdat");

            let moof_p = moof.payload(&out);
            let moof_children = iter_boxes(moof_p).unwrap();

            let mfhd = moof_children.iter().find(|b| &b.box_type == b"mfhd").unwrap();
            assert_eq!(read_u32_be(mfhd.payload(moof_p), 4).unwrap(), *exp_seq);

            let traf = moof_children.iter().find(|b| &b.box_type == b"traf").unwrap();
            let traf_p = traf.payload(moof_p);
            let traf_children = iter_boxes(traf_p).unwrap();

            let tfhd = traf_children.iter().find(|b| &b.box_type == b"tfhd").unwrap();
            let tfhd_p = tfhd.payload(traf_p);
            assert_eq!(read_u32_be(tfhd_p, 4).unwrap(), *exp_tid);
            let tfhd_flags = u32::from_be_bytes([0, tfhd_p[1], tfhd_p[2], tfhd_p[3]]);
            // base_data_offset must be stripped and default-base-is-moof set!
            assert_eq!(tfhd_flags & 0x000001, 0);
            assert_ne!(tfhd_flags & 0x020000, 0);

            let trun = traf_children.iter().find(|b| &b.box_type == b"trun").unwrap();
            let trun_p = trun.payload(traf_p);
            let data_offset = read_i32_be(trun_p, 8).unwrap();
            let abs_data_pos = (moof.start as i64 + data_offset as i64) as usize;
            assert_eq!(
                &out[abs_data_pos..abs_data_pos + exp_data.len()],
                *exp_data
            );
        }
    }

    #[test]
    fn mux_standard_mp4_rewrites_stco_chunk_offsets() {
        let dir = tempdir().unwrap();
        let v_path = dir.path().join("video.mp4");
        let a_path = dir.path().join("audio.mp4");
        let out_path = dir.path().join("out.mp4");

        let v_bytes = build_synthetic_mp4(1, *b"vide", 1000, 3000, &[b"VCHUNK_11", b"VCHUNK_222"]);
        let a_bytes = build_synthetic_mp4(1, *b"soun", 48000, 48000 * 2, &[b"ACHUNK_A", b"ACHUNK_BB"]);

        fs::write(&v_path, &v_bytes).unwrap();
        fs::write(&a_path, &a_bytes).unwrap();

        mux_isobmff_tracks(&v_path, &a_path, &out_path).unwrap();

        let out = fs::read(&out_path).unwrap();
        let top = iter_boxes(&out).unwrap();
        assert_eq!(&top[0].box_type, b"ftyp");
        assert_eq!(&top[1].box_type, b"moov");
        assert_eq!(&top[2].box_type, b"mdat");
        assert_eq!(&top[3].box_type, b"mdat");

        let moov_p = top[1].payload(&out);
        let moov_children = iter_boxes(moov_p).unwrap();

        let mvhd = moov_children.iter().find(|b| &b.box_type == b"mvhd").unwrap();
        assert_eq!(read_u32_be(mvhd.payload(moov_p), mvhd.payload(moov_p).len() - 4).unwrap(), 3);
        assert_eq!(read_u32_be(mvhd.payload(moov_p), 16).unwrap(), 3000);

        let traks: Vec<_> = moov_children.iter().filter(|b| &b.box_type == b"trak").collect();
        assert_eq!(traks.len(), 2);
        assert_eq!(extract_trak_id(traks[0].payload(moov_p)).unwrap(), 1);
        assert_eq!(extract_trak_id(traks[1].payload(moov_p)).unwrap(), 2);

        let extract_stco = |trak_p: &[u8]| -> Vec<u32> {
            let mdia = iter_boxes(trak_p).unwrap().into_iter().find(|b| &b.box_type == b"mdia").unwrap();
            let mdia_p = mdia.payload(trak_p);
            let minf = iter_boxes(mdia_p).unwrap().into_iter().find(|b| &b.box_type == b"minf").unwrap();
            let minf_p = minf.payload(mdia_p);
            let stbl = iter_boxes(minf_p).unwrap().into_iter().find(|b| &b.box_type == b"stbl").unwrap();
            let stbl_p = stbl.payload(minf_p);
            let stco = iter_boxes(stbl_p).unwrap().into_iter().find(|b| &b.box_type == b"stco").unwrap();
            let p = stco.payload(stbl_p);
            let count = read_u32_be(p, 4).unwrap() as usize;
            (0..count).map(|i| read_u32_be(p, 8 + i * 4).unwrap()).collect()
        };

        let v_offsets = extract_stco(traks[0].payload(moov_p));
        let a_offsets = extract_stco(traks[1].payload(moov_p));

        assert_eq!(&out[v_offsets[0] as usize..v_offsets[0] as usize + 9], b"VCHUNK_11");
        assert_eq!(&out[v_offsets[1] as usize..v_offsets[1] as usize + 10], b"VCHUNK_222");
        assert_eq!(&out[a_offsets[0] as usize..a_offsets[0] as usize + 8], b"ACHUNK_A");
        assert_eq!(&out[a_offsets[1] as usize..a_offsets[1] as usize + 9], b"ACHUNK_BB");
    }

    #[test]
    fn mux_rejects_truncated_and_corrupt_inputs() {
        let dir = tempdir().unwrap();
        let bad_v = dir.path().join("bad.mp4");
        let good_a = dir.path().join("good.mp4");
        let out_path = dir.path().join("out.mp4");

        fs::write(&bad_v, b"\x00\x00\x00\x20ftypisom").unwrap();
        fs::write(&good_a, build_synthetic_mp4(1, *b"soun", 48000, 1000, &[b"A"])).unwrap();

        assert!(mux_isobmff_tracks(&bad_v, &good_a, &out_path).is_err());
        assert!(!out_path.exists());

        // Also reject non-ISO-BMFF magic
        fs::write(&bad_v, b"not a valid media file at all").unwrap();
        assert!(!is_isobmff_file(&bad_v));
        assert!(mux_isobmff_tracks(&bad_v, &good_a, &out_path).is_err());
    }

    #[test]
    fn mux_rejects_mismatched_fmp4_and_mp4() {
        let dir = tempdir().unwrap();
        let v_path = dir.path().join("v.m4s");
        let a_path = dir.path().join("a.mp4");
        let out_path = dir.path().join("out.mp4");

        fs::write(
            &v_path,
            build_synthetic_fmp4(1, *b"vide", 1000, 1000, false, &[(0, b"V0")]),
        )
        .unwrap();
        fs::write(&a_path, build_synthetic_mp4(1, *b"soun", 48000, 1000, &[b"A0"])).unwrap();

        let err = mux_isobmff_tracks(&v_path, &a_path, &out_path).unwrap_err();
        assert!(matches!(err, VodError::Mux(_)));
        assert!(!out_path.exists());
    }

    #[test]
    fn mux_rescales_audio_tkhd_elst_strips_tref_and_normalizes_alternate_group() {
        let dir = tempdir().unwrap();
        let v_path = dir.path().join("v.mp4");
        let a_path = dir.path().join("a.mp4");
        let out_path = dir.path().join("out.mp4");

        // Build video (mvhd_ts=1000, dur=5000, alt_group=1)
        let v_bytes = build_synthetic_mp4(1, *b"vide", 1000, 5000, &[b"VID0"]);

        // Build custom audio (mvhd_ts=48000, tkhd.dur=240_000, alt_group=1, volume=0x0100, elst, tref)
        let ftyp = mk_ftyp(*b"msdh", &[*b"isom", *b"mp4a"]);
        let mdat = mk_box(*b"mdat", b"AUD0");
        let mut a_tkhd_p = vec![0u8; 84];
        a_tkhd_p[3] = 3;
        a_tkhd_p[12..16].copy_from_slice(&7u32.to_be_bytes());
        a_tkhd_p[20..24].copy_from_slice(&(48000u32 * 5).to_be_bytes());
        a_tkhd_p[34..36].copy_from_slice(&1u16.to_be_bytes()); // alternate_group = 1
        a_tkhd_p[36..38].copy_from_slice(&0x0100u16.to_be_bytes()); // volume = 1.0 (MUST be preserved!)
        let a_tkhd = mk_box(*b"tkhd", &a_tkhd_p);

        // elst v0 with 4 entries: empty priming edit, normal edit, u32::MAX sentinel, 0 implicit
        let mut elst_p = Vec::new();
        elst_p.extend_from_slice(&0u32.to_be_bytes()); // v0, flags=0
        elst_p.extend_from_slice(&4u32.to_be_bytes()); // 4 entries
        for (seg_dur, media_time) in [
            (1024u32, -1i32),
            (48000 * 5, 0),
            (u32::MAX, 123),
            (0, 456),
        ] {
            elst_p.extend_from_slice(&seg_dur.to_be_bytes());
            elst_p.extend_from_slice(&media_time.to_be_bytes());
            elst_p.extend_from_slice(&1u16.to_be_bytes()); // rate int
            elst_p.extend_from_slice(&0u16.to_be_bytes()); // rate frac
        }
        let edts = mk_box(*b"edts", &mk_box(*b"elst", &elst_p));
        let tref = mk_box(*b"tref", &mk_box(*b"cdsc", &1u32.to_be_bytes()));

        let make_a_moov = |stco_off: u32| {
            let stbl = mk_box(
                *b"stbl",
                &[mk_box(*b"stsd", &[0u8; 8]), mk_stco(&[stco_off])].concat(),
            );
            let mdia = mk_box(
                *b"mdia",
                &[
                    mk_mdhd_v0(48000, 48000 * 5),
                    mk_hdlr(*b"soun"),
                    mk_box(*b"minf", &stbl),
                ]
                .concat(),
            );
            let trak = mk_box(
                *b"trak",
                &[a_tkhd.clone(), edts.clone(), tref.clone(), mdia].concat(),
            );
            mk_box(*b"moov", &[mk_mvhd_v0(48000, 48000 * 5, 8), trak].concat())
        };
        let dummy_moov = make_a_moov(0);
        let a_moov = make_a_moov((ftyp.len() + dummy_moov.len() + 8) as u32);
        let a_bytes = [ftyp, a_moov, mdat].concat();

        fs::write(&v_path, &v_bytes).unwrap();
        fs::write(&a_path, &a_bytes).unwrap();
        mux_isobmff_tracks(&v_path, &a_path, &out_path).unwrap();

        let out = fs::read(&out_path).unwrap();
        let top = iter_boxes(&out).unwrap();
        let moov_p = top[1].payload(&out);
        let traks: Vec<_> = iter_boxes(moov_p)
            .unwrap()
            .into_iter()
            .filter(|b| &b.box_type == b"trak")
            .collect();
        let a_trak_p = traks[1].payload(moov_p);
        let a_children = iter_boxes(a_trak_p).unwrap();

        // tref must be stripped!
        assert!(!a_children.iter().any(|b| &b.box_type == b"tref"));

        // tkhd duration rescaled 240_000 -> 5000, alternate_group == 0, volume == 0x0100!
        let tkhd_p = a_children
            .iter()
            .find(|b| &b.box_type == b"tkhd")
            .unwrap()
            .payload(a_trak_p);
        assert_eq!(read_u32_be(tkhd_p, 20).unwrap(), 5000);
        assert_eq!(u16::from_be_bytes([tkhd_p[34], tkhd_p[35]]), 0);
        assert_eq!(u16::from_be_bytes([tkhd_p[36], tkhd_p[37]]), 0x0100);

        // elst rescaled: 1024 -> 21, 240_000 -> 5000, u32::MAX preserved, 0 preserved; media_time intact!
        let edts_p = a_children
            .iter()
            .find(|b| &b.box_type == b"edts")
            .unwrap()
            .payload(a_trak_p);
        let elst = iter_boxes(edts_p)
            .unwrap()
            .into_iter()
            .find(|b| &b.box_type == b"elst")
            .unwrap();
        let ep = elst.payload(edts_p);
        assert_eq!(ep[0], 0);
        assert_eq!(read_u32_be(ep, 4).unwrap(), 4);
        assert_eq!((read_u32_be(ep, 8).unwrap(), read_i32_be(ep, 12).unwrap()), (21, -1));
        assert_eq!((read_u32_be(ep, 20).unwrap(), read_i32_be(ep, 24).unwrap()), (5000, 0));
        assert_eq!((read_u32_be(ep, 32).unwrap(), read_i32_be(ep, 36).unwrap()), (u32::MAX, 123));
        assert_eq!((read_u32_be(ep, 44).unwrap(), read_i32_be(ep, 48).unwrap()), (0, 456));

        // Also test v0 -> v1 upgrade when scaling 1000 -> 90000 exceeds u32::MAX.
        let mut big_elst_p = Vec::new();
        big_elst_p.extend_from_slice(&0u32.to_be_bytes());
        big_elst_p.extend_from_slice(&2u32.to_be_bytes());
        // Entry 0: 100_000_000 ms * 90 = 9_000_000_000 > u32::MAX
        big_elst_p.extend_from_slice(&100_000_000u32.to_be_bytes());
        big_elst_p.extend_from_slice(&(-1i32).to_be_bytes());
        big_elst_p.extend_from_slice(&0x00010000u32.to_be_bytes());
        // Entry 1: u32::MAX sentinel -> must become u64::MAX in v1
        big_elst_p.extend_from_slice(&u32::MAX.to_be_bytes());
        big_elst_p.extend_from_slice(&0i32.to_be_bytes());
        big_elst_p.extend_from_slice(&0x00010000u32.to_be_bytes());
        let up_elst = rewrite_elst_payload(&big_elst_p, 1000, 90000).unwrap();
        assert_eq!(up_elst[0], 1); // upgraded to v1
        assert_eq!(read_u64_be(&up_elst, 8).unwrap(), 9_000_000_000);
        assert_eq!(read_i64_be(&up_elst, 16).unwrap(), -1);
        assert_eq!(read_u64_be(&up_elst, 28).unwrap(), u64::MAX);

        let up_tkhd = rewrite_tkhd_payload(
            &{
                let mut t = vec![0u8; 84];
                t[20..24].copy_from_slice(&100_000_000u32.to_be_bytes());
                t[34..36].copy_from_slice(&2u16.to_be_bytes());
                t[36..38].copy_from_slice(&0x0100u16.to_be_bytes());
                t
            },
            2,
            Some((1000, 90000)),
            None,
            true,
        )
        .unwrap();
        assert_eq!(up_tkhd[0], 1);
        assert_eq!(read_u32_be(&up_tkhd, 20).unwrap(), 2);
        assert_eq!(read_u64_be(&up_tkhd, 28).unwrap(), 9_000_000_000);
        assert_eq!(u16::from_be_bytes([up_tkhd[46], up_tkhd[47]]), 0);
        assert_eq!(u16::from_be_bytes([up_tkhd[48], up_tkhd[49]]), 0x0100);
    }

    #[test]
    fn mux_fmp4_filters_multitrack_trafs_and_skips_unrelated_moofs() {
        let dir = tempdir().unwrap();
        let v_path = dir.path().join("v_multi.m4s");
        let a_path = dir.path().join("a.m4s");
        let out_path = dir.path().join("out.mp4");

        // Video file has track 5 (vide) and track 99 (sbtl).
        let mut v_out = Vec::new();
        v_out.extend_from_slice(&mk_ftyp(*b"dash", &[*b"isom", *b"dash"]));
        let moov_p = [
            mk_mvhd_v0(1000, 0, 100),
            mk_trak(5, *b"vide", 1000, 0, None),
            mk_trak(99, *b"sbtl", 1000, 0, None),
            mk_mvex(5, None),
        ]
        .concat();
        v_out.extend_from_slice(&mk_box(*b"moov", &moov_p));

        // Frag 0: has traf(track=5, data="VID_OK_0") + traf(track=99, data="SUBTITLE")
        {
            let mfhd = mk_box(*b"mfhd", &[0, 0, 0, 0, 0, 0, 0, 1]);
            let make_tfhd = |tid: u32, flags: u32| {
                let mut p = Vec::new();
                p.push(0);
                p.extend_from_slice(&flags.to_be_bytes()[1..4]);
                p.extend_from_slice(&tid.to_be_bytes());
                mk_box(*b"tfhd", &p)
            };
            let make_tfdt = |t: u64| {
                let mut p = [0u8; 12];
                p[0] = 1;
                p[4..12].copy_from_slice(&t.to_be_bytes());
                mk_box(*b"tfdt", &p)
            };
            let make_trun = |off: i32, dur: u32, size: u32| {
                let mut p = Vec::new();
                // flags: data_offset (0x1) | sample_dur (0x100) | sample_size (0x200)
                p.extend_from_slice(&0x000301u32.to_be_bytes());
                p.extend_from_slice(&1u32.to_be_bytes());
                p.extend_from_slice(&off.to_be_bytes());
                p.extend_from_slice(&dur.to_be_bytes());
                p.extend_from_slice(&size.to_be_bytes());
                mk_box(*b"trun", &p)
            };
            let build = |off_v: i32, off_s: i32| {
                let traf_v = mk_box(
                    *b"traf",
                    &[make_tfhd(5, 0x020000), make_tfdt(0), make_trun(off_v, 1000, 8)].concat(),
                );
                let traf_s = mk_box(
                    *b"traf",
                    &[make_tfhd(99, 0x020000), make_tfdt(0), make_trun(off_s, 1000, 8)].concat(),
                );
                mk_box(*b"moof", &[mfhd.clone(), traf_v, traf_s].concat())
            };
            let dummy = build(0, 0);
            let mdat_off = (dummy.len() + 8) as i32;
            v_out.extend_from_slice(&build(mdat_off, mdat_off + 8));
            v_out.extend_from_slice(&mk_box(*b"mdat", b"VID_OK_0SUBTITLE"));
        }

        // Frag 1: ONLY traf(track=99) -> must be skipped completely!
        let moof1_off = v_out.len() as u64;
        v_out.extend_from_slice(&mk_fragment(2, 99, 500, false, moof1_off, b"SKIP_SUB_ONLY"));

        // Frag 2: traf(track=99, 6 bytes "SUB_2_") followed by traf(track=5, implicit base without 0x01/0x020000, 8 bytes "VID_OK_2")
        {
            let mfhd = mk_box(*b"mfhd", &[0, 0, 0, 0, 0, 0, 0, 3]);
            let make_tfhd = |tid: u32, flags: u32| {
                let mut p = Vec::new();
                p.push(0);
                p.extend_from_slice(&flags.to_be_bytes()[1..4]);
                p.extend_from_slice(&tid.to_be_bytes());
                mk_box(*b"tfhd", &p)
            };
            let make_tfdt = |t: u64| {
                let mut p = [0u8; 12];
                p[0] = 1;
                p[4..12].copy_from_slice(&t.to_be_bytes());
                mk_box(*b"tfdt", &p)
            };
            let build = |off_s: i32| {
                let mut trun_s_p = Vec::new();
                trun_s_p.extend_from_slice(&0x000301u32.to_be_bytes());
                trun_s_p.extend_from_slice(&1u32.to_be_bytes());
                trun_s_p.extend_from_slice(&off_s.to_be_bytes());
                trun_s_p.extend_from_slice(&1000u32.to_be_bytes());
                trun_s_p.extend_from_slice(&6u32.to_be_bytes());
                let traf_s = mk_box(
                    *b"traf",
                    &[make_tfhd(99, 0x020000), make_tfdt(1000), mk_box(*b"trun", &trun_s_p)].concat(),
                );
                // Video traf #2 has flags=0 (no bdo, no default-base-is-moof) AND trun with data_offset=0 (relative to end of traf_s!)
                let mut trun_v_p = Vec::new();
                trun_v_p.extend_from_slice(&0x000301u32.to_be_bytes());
                trun_v_p.extend_from_slice(&1u32.to_be_bytes());
                trun_v_p.extend_from_slice(&0i32.to_be_bytes());
                trun_v_p.extend_from_slice(&1000u32.to_be_bytes());
                trun_v_p.extend_from_slice(&8u32.to_be_bytes());
                let traf_v = mk_box(
                    *b"traf",
                    &[make_tfhd(5, 0), make_tfdt(1000), mk_box(*b"trun", &trun_v_p)].concat(),
                );
                mk_box(*b"moof", &[mfhd.clone(), traf_s, traf_v].concat())
            };
            let dummy = build(0);
            let mdat_off = (dummy.len() + 8) as i32;
            v_out.extend_from_slice(&build(mdat_off));
            v_out.extend_from_slice(&mk_box(*b"mdat", b"SUB_2_VID_OK_2"));
        }

        let a_bytes = build_synthetic_fmp4(2, *b"soun", 48000, 96000, false, &[(0, b"AUD_0")]);

        fs::write(&v_path, &v_out).unwrap();
        fs::write(&a_path, &a_bytes).unwrap();
        mux_isobmff_tracks(&v_path, &a_path, &out_path).unwrap();

        let out = fs::read(&out_path).unwrap();
        assert!(!out.windows(13).any(|w| w == b"SKIP_SUB_ONLY"));

        let top = iter_boxes(&out).unwrap();
        // Verify ftyp major brand was normalized from "dash" -> "iso5" and includes "mp42"
        let ftyp_p = top[0].payload(&out);
        assert_eq!(&ftyp_p[0..4], b"iso5");
        assert!(ftyp_p[8..].chunks_exact(4).any(|c| c == b"mp42"));

        // Collect all moofs: should be 3 total (V0, A0, V2)
        let moofs: Vec<_> = top.iter().filter(|b| &b.box_type == b"moof").collect();
        assert_eq!(moofs.len(), 3);

        // Verify each video moof has ONLY 1 traf (track_ID == 1) and resolves exact payloads
        let mut vid_payloads = Vec::new();
        for moof in moofs {
            let mp = moof.payload(&out);
            let trafs: Vec<_> = iter_boxes(mp)
                .unwrap()
                .into_iter()
                .filter(|b| &b.box_type == b"traf")
                .collect();
            assert_eq!(trafs.len(), 1);
            let tp = trafs[0].payload(mp);
            let tc = iter_boxes(tp).unwrap();
            let tfhd_p = tc.iter().find(|b| &b.box_type == b"tfhd").unwrap().payload(tp);
            let tid = read_u32_be(tfhd_p, 4).unwrap();
            if tid == 1 {
                let trun_p = tc.iter().find(|b| &b.box_type == b"trun").unwrap().payload(tp);
                let doff = read_i32_be(trun_p, 8).unwrap();
                let abs = (moof.start as i64 + doff as i64) as usize;
                vid_payloads.push(out[abs..abs + 8].to_vec());
            }
        }
        assert_eq!(vid_payloads, vec![b"VID_OK_0".to_vec(), b"VID_OK_2".to_vec()]);
    }

    #[test]
    fn mux_fmp4_multi_trun_preserves_bdo_when_first_trun_lacks_data_offset() {
        let dir = tempdir().unwrap();
        let v_path = dir.path().join("v_multitrun.m4s");
        let a_path = dir.path().join("a.m4s");
        let out_path = dir.path().join("out.mp4");

        // Build video fMP4 where tfhd has base_data_offset=mdat_payload_offset,
        // trun #1 lacks data_offset (0x000200), trun #2 has data_offset=6 (0x000201).
        let mut v_out = Vec::new();
        v_out.extend_from_slice(&mk_ftyp(*b"iso5", &[*b"isom", *b"iso5"]));
        v_out.extend_from_slice(&mk_box(
            *b"moov",
            &[
                mk_mvhd_v0(1000, 1000, 2),
                mk_trak(1, *b"vide", 1000, 1000, None),
                mk_mvex(1, Some(1000)),
            ]
            .concat(),
        ));

        let moof_start = v_out.len() as u64;
        let mfhd = mk_box(*b"mfhd", &[0, 0, 0, 0, 0, 0, 0, 1]);
        let mut tfdt_p = [0u8; 12];
        tfdt_p[0] = 1;
        let tfdt = mk_box(*b"tfdt", &tfdt_p);

        // trun #1: sample_size_present (0x000200), NO data_offset_present!
        let mut trun1_p = Vec::new();
        trun1_p.extend_from_slice(&0x000200u32.to_be_bytes());
        trun1_p.extend_from_slice(&1u32.to_be_bytes());
        trun1_p.extend_from_slice(&6u32.to_be_bytes());
        let trun1 = mk_box(*b"trun", &trun1_p);

        // trun #2: data_offset_present | sample_size_present (0x000201), data_offset = 6
        let mut trun2_p = Vec::new();
        trun2_p.extend_from_slice(&0x000201u32.to_be_bytes());
        trun2_p.extend_from_slice(&1u32.to_be_bytes());
        trun2_p.extend_from_slice(&6i32.to_be_bytes());
        trun2_p.extend_from_slice(&6u32.to_be_bytes());
        let trun2 = mk_box(*b"trun", &trun2_p);

        let build_moof = |bdo: u64| {
            let mut tfhd_p = Vec::new();
            tfhd_p.extend_from_slice(&0x000001u32.to_be_bytes());
            tfhd_p.extend_from_slice(&1u32.to_be_bytes());
            tfhd_p.extend_from_slice(&bdo.to_be_bytes());
            let traf = mk_box(
                *b"traf",
                &[mk_box(*b"tfhd", &tfhd_p), tfdt.clone(), trun1.clone(), trun2.clone()].concat(),
            );
            mk_box(*b"moof", &[mfhd.clone(), traf].concat())
        };
        let dummy = build_moof(0);
        let orig_mdat_payload_off = moof_start + dummy.len() as u64 + 8;
        v_out.extend_from_slice(&build_moof(orig_mdat_payload_off));
        v_out.extend_from_slice(&mk_box(*b"mdat", b"TRUN1!TRUN2!"));

        let a_bytes = build_synthetic_fmp4(1, *b"soun", 48000, 48000, false, &[(0, b"AUD_0")]);
        fs::write(&v_path, &v_out).unwrap();
        fs::write(&a_path, &a_bytes).unwrap();
        mux_isobmff_tracks(&v_path, &a_path, &out_path).unwrap();

        let out = fs::read(&out_path).unwrap();
        let top = iter_boxes(&out).unwrap();
        // Find video moof (track_ID == 1)
        let v_moof = top
            .iter()
            .find(|b| {
                if &b.box_type != b"moof" {
                    return false;
                }
                let mp = b.payload(&out);
                let traf = iter_boxes(mp).unwrap().into_iter().find(|c| &c.box_type == b"traf").unwrap();
                let tp = traf.payload(mp);
                let tfhd = iter_boxes(tp).unwrap().into_iter().find(|c| &c.box_type == b"tfhd").unwrap();
                read_u32_be(tfhd.payload(tp), 4).unwrap() == 1
            })
            .unwrap();

        let mp = v_moof.payload(&out);
        let traf = iter_boxes(mp).unwrap().into_iter().find(|c| &c.box_type == b"traf").unwrap();
        let tp = traf.payload(mp);
        let tc = iter_boxes(tp).unwrap();
        let tfhd_p = tc.iter().find(|c| &c.box_type == b"tfhd").unwrap().payload(tp);
        let tfhd_flags = u32::from_be_bytes([0, tfhd_p[1], tfhd_p[2], tfhd_p[3]]);
        // MUST keep base_data_offset (0x000001) and NOT set default-base-is-moof (0x020000)!
        assert_ne!(tfhd_flags & 0x000001, 0);
        assert_eq!(tfhd_flags & 0x020000, 0);
        let new_bdo = read_u64_be(tfhd_p, 8).unwrap() as usize;
        assert_eq!(&out[new_bdo..new_bdo + 6], b"TRUN1!");

        let truns: Vec<_> = tc.iter().filter(|c| &c.box_type == b"trun").collect();
        assert_eq!(truns.len(), 2);
        let trun2_off = read_i32_be(truns[1].payload(tp), 8).unwrap();
        let trun2_abs = (new_bdo as i64 + trun2_off as i64) as usize;
        assert_eq!(&out[trun2_abs..trun2_abs + 6], b"TRUN2!");
    }

    #[test]
    fn mux_fmp4_populates_mehd_mvhd_tkhd_durations_and_valid_sidx_on_empty_moov() {
        let dir = tempdir().unwrap();
        let v_path = dir.path().join("v_empty.m4s");
        let a_path = dir.path().join("a_empty.m4s");
        let out_path = dir.path().join("out.mp4");

        let make_timed_fmp4 = |tid: u32, handler: [u8; 4], ts: u32, frag_dur: u32, count: usize| {
            let mut buf = Vec::new();
            buf.extend_from_slice(&mk_ftyp(*b"iso5", &[*b"isom", *b"iso5"]));
            // Empty moov: mvhd.dur=0, tkhd.dur=0, no mehd
            buf.extend_from_slice(&mk_box(
                *b"moov",
                &[
                    mk_mvhd_v0(ts, 0, tid + 1),
                    mk_trak(tid, handler, ts, 0, None),
                    mk_mvex(tid, None),
                ]
                .concat(),
            ));
            for i in 0..count {
                let mfhd = mk_box(*b"mfhd", &[0, 0, 0, 0, 0, 0, 0, (i + 1) as u8]);
                let mut tfhd_p = vec![0u8; 8];
                tfhd_p[1..4].copy_from_slice(&0x020000u32.to_be_bytes()[1..4]);
                tfhd_p[4..8].copy_from_slice(&tid.to_be_bytes());
                let tfhd = mk_box(*b"tfhd", &tfhd_p);
                let mut tfdt_p = [0u8; 12];
                tfdt_p[0] = 1;
                tfdt_p[4..12].copy_from_slice(&((i as u64) * u64::from(frag_dur)).to_be_bytes());
                let tfdt = mk_box(*b"tfdt", &tfdt_p);
                let build = |off: i32| {
                    let mut trun_p = Vec::new();
                    // data_offset | sample_duration | sample_size
                    trun_p.extend_from_slice(&0x000301u32.to_be_bytes());
                    trun_p.extend_from_slice(&1u32.to_be_bytes());
                    trun_p.extend_from_slice(&off.to_be_bytes());
                    trun_p.extend_from_slice(&frag_dur.to_be_bytes());
                    trun_p.extend_from_slice(&4u32.to_be_bytes());
                    let traf = mk_box(*b"traf", &[tfhd.clone(), tfdt.clone(), mk_box(*b"trun", &trun_p)].concat());
                    mk_box(*b"moof", &[mfhd.clone(), traf].concat())
                };
                let dummy = build(0);
                buf.extend_from_slice(&build((dummy.len() + 8) as i32));
                buf.extend_from_slice(&mk_box(*b"mdat", b"DATA"));
            }
            buf
        };

        // 3 video fragments of 2s each (6000ms), 3 audio fragments of 2s each (96000 ticks @ 48kHz)
        fs::write(&v_path, make_timed_fmp4(1, *b"vide", 1000, 2000, 3)).unwrap();
        fs::write(&a_path, make_timed_fmp4(1, *b"soun", 48000, 96000, 3)).unwrap();

        mux_isobmff_tracks(&v_path, &a_path, &out_path).unwrap();

        let out = fs::read(&out_path).unwrap();
        let top = iter_boxes(&out).unwrap();
        assert_eq!(&top[0].box_type, b"ftyp");
        assert_eq!(&top[1].box_type, b"moov");
        assert_eq!(&top[2].box_type, b"sidx");

        let moov_p = top[1].payload(&out);
        let mc = iter_boxes(moov_p).unwrap();
        let mvhd_p = mc.iter().find(|b| &b.box_type == b"mvhd").unwrap().payload(moov_p);
        assert_eq!(read_u32_be(mvhd_p, 16).unwrap(), 6000);

        let mvex_p = mc.iter().find(|b| &b.box_type == b"mvex").unwrap().payload(moov_p);
        assert_eq!(parse_mehd_duration(mvex_p), Some(6000));

        // Both tkhds populated with 6000!
        for trak in mc.iter().filter(|b| &b.box_type == b"trak") {
            let tp = trak.payload(moov_p);
            let tkhd_p = iter_boxes(tp).unwrap().into_iter().find(|b| &b.box_type == b"tkhd").unwrap().payload(tp);
            assert_eq!(read_u32_be(tkhd_p, 20).unwrap(), 6000);
        }

        // Verify sidx has 3 entries of 2000ms each landing on exact video moofs!
        let sidx_p = top[2].payload(&out);
        assert_eq!(sidx_p[0], 0);
        assert_eq!(read_u32_be(sidx_p, 4).unwrap(), 1);
        assert_eq!(read_u32_be(sidx_p, 8).unwrap(), 1000);
        assert_eq!(read_u32_be(sidx_p, 12).unwrap(), 0); // ept
        assert_eq!(read_u32_be(sidx_p, 16).unwrap(), 0); // first_offset
        assert_eq!(u16::from_be_bytes([sidx_p[22], sidx_p[23]]), 3);

        let mut cursor = top[2].end;
        for i in 0..3 {
            let ref_size = (read_u32_be(sidx_p, 24 + i * 12).unwrap() & 0x7FFF_FFFF) as usize;
            let sub_dur = read_u32_be(sidx_p, 28 + i * 12).unwrap();
            let sap = read_u32_be(sidx_p, 32 + i * 12).unwrap();
            assert_eq!(sub_dur, 2000);
            assert_ne!(sap & (1 << 31), 0); // starts_with_SAP = 1
            assert_eq!(&out[cursor + 4..cursor + 8], b"moof");
            cursor += ref_size;
        }
        assert_eq!(cursor, out.len());
    }

    #[test]
    fn mux_handles_empty_moof_multi_mdat_bounds_sentinels_and_validation() {
        let dir = tempdir().unwrap();

        // 1. mvhd unknown duration sentinel (u32::MAX) + vid_ts == 0 fallback + trailing padding
        let mut vid_mvhd_p = vec![0u8; 108]; // 8 bytes trailing padding
        vid_mvhd_p[12..16].copy_from_slice(&0u32.to_be_bytes()); // vid_ts = 0!
        vid_mvhd_p[16..20].copy_from_slice(&u32::MAX.to_be_bytes()); // unknown sentinel!
        let mut aud_mvhd_p = vec![0u8; 100];
        aud_mvhd_p[12..16].copy_from_slice(&48000u32.to_be_bytes());
        aud_mvhd_p[16..20].copy_from_slice(&96000u32.to_be_bytes()); // 2s
        let (combined, _, _, out_ts) = build_combined_mvhd(&vid_mvhd_p, &aud_mvhd_p, None).unwrap();
        assert_eq!(out_ts, 48000);
        let cmvhd_p = &combined[8..];
        assert_eq!(cmvhd_p[0], 0); // NOT upgraded to v1 with bogus 49-day duration!
        assert_eq!(read_u32_be(cmvhd_p, 12).unwrap(), 48000);
        assert_eq!(read_u32_be(cmvhd_p, 16).unwrap(), 96000);
        assert_eq!(read_u32_be(cmvhd_p, 96).unwrap(), 3); // fixed offset 96, not len-4!

        // 2. uuid box < 16 byte usertype rejected
        let bad_uuid = mk_box(*b"uuid", &[0u8; 10]);
        assert!(iter_boxes(&bad_uuid).is_err());

        // 3. is_isobmff_file supports free / wide / mdat
        let free_path = dir.path().join("free.mp4");
        fs::write(&free_path, mk_box(*b"free", &[0u8; 8])).unwrap();
        assert!(is_isobmff_file(&free_path));
        let mdat_path = dir.path().join("mdat.mp4");
        fs::write(&mdat_path, mk_box(*b"mdat", b"hello")).unwrap();
        assert!(is_isobmff_file(&mdat_path));

        // 4. Empty zero-sample moof (no mdat) + multi-mdat fragment + bounds check
        let v_path = dir.path().join("v_edge.m4s");
        let a_path = dir.path().join("a_edge.m4s");
        let out_path = dir.path().join("out_edge.mp4");
        let mut v_buf = Vec::new();
        v_buf.extend_from_slice(&mk_ftyp(*b"iso5", &[*b"isom", *b"iso5"]));
        v_buf.extend_from_slice(&mk_box(
            *b"moov",
            &[
                mk_mvhd_v0(1000, 2000, 2),
                mk_trak(1, *b"vide", 1000, 2000, None),
                mk_mvex(1, Some(2000)),
            ]
            .concat(),
        ));
        // Empty moof (0 samples, no mdat)
        {
            let mfhd = mk_box(*b"mfhd", &[0, 0, 0, 0, 0, 0, 0, 1]);
            let mut tfhd_p = vec![0u8; 8];
            tfhd_p[1..4].copy_from_slice(&0x030000u32.to_be_bytes()[1..4]); // default-base-is-moof | duration-is-empty
            tfhd_p[4..8].copy_from_slice(&1u32.to_be_bytes());
            let traf = mk_box(*b"traf", &mk_box(*b"tfhd", &tfhd_p));
            v_buf.extend_from_slice(&mk_box(*b"moof", &[mfhd, traf].concat()));
        }
        // Multi-mdat fragment: trun #1 points to mdat #1 ("AAA"), trun #2 points to mdat #2 ("BBBB")
        {
            let mfhd = mk_box(*b"mfhd", &[0, 0, 0, 0, 0, 0, 0, 2]);
            let mut tfhd_p = vec![0u8; 8];
            tfhd_p[1..4].copy_from_slice(&0x020000u32.to_be_bytes()[1..4]);
            tfhd_p[4..8].copy_from_slice(&1u32.to_be_bytes());
            let tfhd = mk_box(*b"tfhd", &tfhd_p);
            let build = |off1: i32, off2: i32| {
                let mk_t = |off: i32, sz: u32| {
                    let mut p = Vec::new();
                    p.extend_from_slice(&0x000201u32.to_be_bytes());
                    p.extend_from_slice(&1u32.to_be_bytes());
                    p.extend_from_slice(&off.to_be_bytes());
                    p.extend_from_slice(&sz.to_be_bytes());
                    mk_box(*b"trun", &p)
                };
                let traf = mk_box(*b"traf", &[tfhd.clone(), mk_t(off1, 3), mk_t(off2, 4)].concat());
                mk_box(*b"moof", &[mfhd.clone(), traf].concat())
            };
            let dummy = build(0, 0);
            let off1 = (dummy.len() + 8) as i32;
            let off2 = (dummy.len() + 8 + 3 + 8) as i32; // after mdat #1 (8+3) + mdat #2 header (8)
            v_buf.extend_from_slice(&build(off1, off2));
            v_buf.extend_from_slice(&mk_box(*b"mdat", b"AAA"));
            v_buf.extend_from_slice(&mk_box(*b"mdat", b"BBBB"));
        }
        fs::write(&v_path, &v_buf).unwrap();
        fs::write(
            &a_path,
            build_synthetic_fmp4(1, *b"soun", 48000, 48000, false, &[(0, b"AUD")]),
        )
        .unwrap();
        mux_isobmff_tracks(&v_path, &a_path, &out_path).unwrap();
        let out = fs::read(&out_path).unwrap();
        assert!(out.windows(7).any(|w| w == b"AAABBBB"));

        // 5. Out-of-bounds trun.data_offset rejected
        let oob_path = dir.path().join("v_oob.m4s");
        let mut oob = build_synthetic_fmp4(1, *b"vide", 1000, 1000, false, &[(0, b"OK")]);
        // Corrupt trun data_offset to point +9999 bytes past mdat
        let trun_pos = oob.windows(4).position(|w| w == b"trun").unwrap();
        oob[trun_pos + 12..trun_pos + 16].copy_from_slice(&9999i32.to_be_bytes());
        fs::write(&oob_path, &oob).unwrap();
        assert!(mux_isobmff_tracks(&oob_path, &a_path, &dir.path().join("oob_out.mp4")).is_err());

        // 6. Cancellation token aborts cleanly
        let cancel = CancelToken::new();
        cancel.cancel();
        let cancel_out = dir.path().join("cancel_out.mp4");
        let err = mux_isobmff_tracks_cancellable(&v_path, &a_path, &cancel_out, &cancel).unwrap_err();
        assert!(matches!(err, VodError::Cancelled));
        assert!(!cancel_out.exists());
    }

    #[test]
    fn normalize_single_fmp4_fixes_per_segment_bdo_seq_duration_and_sidx() {
        let dir = tempdir().unwrap();
        let in_path = dir.path().join("concat.m4s");
        let out_path = dir.path().join("norm.mp4");

        // Assemble init + 2 standalone .m4s segments where EACH segment has seq=1 and
        // tfhd.base_data_offset=0 (relative to its own segment start!).
        let init = [
            mk_ftyp(*b"dash", &[*b"isom", *b"dash"]),
            mk_box(
                *b"moov",
                &[
                    mk_mvhd_v0(1000, 0, 2),
                    mk_trak(1, *b"vide", 1000, 0, None),
                    mk_mvex(1, None),
                ]
                .concat(),
            ),
        ]
        .concat();

        let make_seg = |dts: u64, data: &[u8]| {
            let styp = mk_box(*b"styp", b"msdh\x00\x00\x00\x00msdhmsix");
            let mfhd = mk_box(*b"mfhd", &[0, 0, 0, 0, 0, 0, 0, 1]); // duplicate seq=1!
            let mut tfhd_p = Vec::new();
            tfhd_p.extend_from_slice(&0x000001u32.to_be_bytes()); // explicit base_data_offset
            tfhd_p.extend_from_slice(&1u32.to_be_bytes());
            tfhd_p.extend_from_slice(&(styp.len() as u64).to_be_bytes()); // relative to seg start!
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
                trun_p.extend_from_slice(&(data.len() as u32).to_be_bytes());
                let traf = mk_box(*b"traf", &[tfhd.clone(), tfdt.clone(), mk_box(*b"trun", &trun_p)].concat());
                mk_box(*b"moof", &[mfhd.clone(), traf].concat())
            };
            let dummy = build(0);
            let moof = build((dummy.len() + 8) as i32);
            let mdat = mk_box(*b"mdat", data);
            [styp, moof, mdat].concat()
        };

        let seg0 = make_seg(0, b"HLS_SEG_0");
        let seg1 = make_seg(2000, b"HLS_SEG_1");
        let seg_offsets = vec![0u64, init.len() as u64, (init.len() + seg0.len()) as u64];
        fs::write(&in_path, [&init[..], &seg0[..], &seg1[..]].concat()).unwrap();

        let normalized = normalize_single_fmp4(&in_path, &out_path, &seg_offsets, &CancelToken::new()).unwrap();
        assert!(normalized);

        let out = fs::read(&out_path).unwrap();
        let top = iter_boxes(&out).unwrap();
        assert_eq!(&top[0].box_type, b"ftyp");
        assert_eq!(&top[0].payload(&out)[0..4], b"iso5");
        assert_eq!(&top[1].box_type, b"moov");
        assert_eq!(&top[2].box_type, b"sidx");

        // mvhd & mehd populated with 4000ms
        let moov_p = top[1].payload(&out);
        let mc = iter_boxes(moov_p).unwrap();
        assert_eq!(
            read_u32_be(mc.iter().find(|b| &b.box_type == b"mvhd").unwrap().payload(moov_p), 16).unwrap(),
            4000
        );
        assert_eq!(
            parse_mehd_duration(mc.iter().find(|b| &b.box_type == b"mvex").unwrap().payload(moov_p)),
            Some(4000)
        );

        // Both moofs have monotonic seq 1, 2 and resolve exact payloads with default-base-is-moof!
        for (i, exp) in [(1u32, b"HLS_SEG_0".as_slice()), (2u32, b"HLS_SEG_1".as_slice())] {
            let moof = &top[3 + (i as usize - 1) * 2];
            let mp = moof.payload(&out);
            let children = iter_boxes(mp).unwrap();
            let mfhd_p = children.iter().find(|b| &b.box_type == b"mfhd").unwrap().payload(mp);
            assert_eq!(read_u32_be(mfhd_p, 4).unwrap(), i);
            let traf_p = children.iter().find(|b| &b.box_type == b"traf").unwrap().payload(mp);
            let tc = iter_boxes(traf_p).unwrap();
            let tfhd_p = tc.iter().find(|b| &b.box_type == b"tfhd").unwrap().payload(traf_p);
            let flags = u32::from_be_bytes([0, tfhd_p[1], tfhd_p[2], tfhd_p[3]]);
            assert_eq!(flags & 0x000001, 0);
            assert_ne!(flags & 0x020000, 0);
            let trun_p = tc.iter().find(|b| &b.box_type == b"trun").unwrap().payload(traf_p);
            let off = read_i32_be(trun_p, 8).unwrap();
            let abs = (moof.start as i64 + off as i64) as usize;
            assert_eq!(&out[abs..abs + exp.len()], exp);
        }
    }
}
