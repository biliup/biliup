//! Pure-Rust container header & SPS dimension probing for FLV, MP4/fMP4/MOV, and MPEG-TS.
//!
//! Shared by `biliup media info` (`agent_domains_creator/media_cli.rs`), danmaku ASS preview
//! (`server/common/processing/engine.rs`), and the video editor recording probe
//! (`server/workbench/editor/media.rs`) so all platforms (with or without external FFmpeg)
//! resolve exact video dimensions, audio presence, duration, and frame rate in-process without
//! spawning `ffmpeg` or `ffprobe`.

use flv::framing::{PREV_TAG_SIZE_FIELD_SIZE, TAG_HEADER_SIZE, parse_tag_header_bytes};
use flv::tag::FlvTagType;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

const MAX_BOX_SCAN_BYTES: u64 = 32 * 1024 * 1024;
const MAX_FLV_METADATA_BYTES: u64 = 1024 * 1024;
const MAX_FLV_SEQ_HDR_BYTES: u64 = 64 * 1024;
const MAX_TS_SCAN_BYTES: u64 = 2 * 1024 * 1024;
const MAX_TS_ES_BYTES: usize = 512 * 1024;
const MAX_SPS_RBSP_BYTES: usize = 4096;
const MAX_DIMENSION: u32 = 16384;

#[derive(Debug, Clone, PartialEq)]
pub struct NativeStreamInfo {
    pub kind: String,
    pub codec: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
    pub bitrate_kbps: Option<u64>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NativeMediaInfo {
    pub path: String,
    pub size_bytes: u64,
    pub container: String,
    pub duration_secs: Option<f64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub bitrate_kbps: Option<u64>,
    pub keyframes: Option<usize>,
    pub streams: Vec<NativeStreamInfo>,
    pub parser: String,
}

impl NativeMediaInfo {
    pub fn has_audio(&self) -> bool {
        self.streams.iter().any(|s| s.kind == "audio")
    }

    pub fn fps(&self) -> Option<f64> {
        self.streams
            .iter()
            .find(|s| s.kind == "video")
            .and_then(|s| s.fps)
            .filter(|fps| fps.is_finite() && (1.0..=240.0).contains(fps))
    }

    pub fn duration_ms(&self) -> Option<i64> {
        self.duration_secs
            .filter(|d| d.is_finite() && *d > 0.0)
            .map(|d| (d * 1000.0).round() as i64)
    }

    pub fn valid_dimensions(&self) -> Option<(u32, u32)> {
        let (w, h) = (self.width?, self.height?);
        valid_dim_pair(w, h)
    }
}

fn valid_dim_pair(w: u32, h: u32) -> Option<(u32, u32)> {
    (w > 0 && h > 0 && w <= MAX_DIMENSION && h <= MAX_DIMENSION).then_some((w, h))
}

/// Pure-Rust probe of FLV, MP4/fMP4/MOV, or MPEG-TS files (blocking I/O).
pub fn probe_file(path: &Path) -> Result<NativeMediaInfo, String> {
    let meta = std::fs::metadata(path)
        .map_err(|e| format!("读取文件元数据失败 {}: {e}", path.display()))?;
    let size_bytes = meta.len();
    let mut file =
        File::open(path).map_err(|e| format!("打开媒体文件失败 {}: {e}", path.display()))?;
    let mut magic = [0u8; 16];
    let n = file
        .read(&mut magic)
        .map_err(|e| format!("读取文件头失败: {e}"))?;
    file.seek(SeekFrom::Start(0)).ok();

    if n >= 9 && &magic[0..3] == b"FLV" {
        return probe_flv(path, &mut file, size_bytes);
    }
    if n >= 8
        && matches!(
            &magic[4..8],
            b"ftyp" | b"styp" | b"moov" | b"moof" | b"mdat" | b"free" | b"wide" | b"skip"
        )
    {
        return probe_mp4(path, &mut file, size_bytes);
    }
    if n >= 1 && magic[0] == 0x47 && size_bytes >= 188 {
        return probe_ts(path, &mut file, size_bytes);
    }
    Err(format!(
        "纯 Rust 解析器不支持该文件格式（非 FLV/MP4/TS），请安装 ffprobe/FFmpeg: {}",
        path.display()
    ))
}

/// Async wrapper running [`probe_file`] off Tokio worker threads.
pub async fn probe_file_async(path: &Path) -> Result<NativeMediaInfo, String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || probe_file(&path))
        .await
        .map_err(|e| format!("纯 Rust 媒体探测任务异常: {e}"))?
}

/// Resolves `(width, height)` in pure Rust for FLV, MP4/fMP4, and MPEG-TS files.
pub fn probe_dimensions(path: &Path) -> Result<(u32, u32), String> {
    let info = probe_file(path)?;
    info.valid_dimensions()
        .ok_or_else(|| format!("纯 Rust 解析器未能读取录像分辨率: {}", path.display()))
}

/// Async wrapper for [`probe_dimensions`].
pub async fn probe_dimensions_async(path: &Path) -> Result<(u32, u32), String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || probe_dimensions(&path))
        .await
        .map_err(|e| format!("纯 Rust 分辨率探测任务异常: {e}"))?
}

// =============================================================================
// FLV (AMF0 onMetaData + AVC/HEVC Sequence Header SPS Fallback)
// =============================================================================

fn probe_flv(path: &Path, file: &mut File, size_bytes: u64) -> Result<NativeMediaInfo, String> {
    let mut reader = BufReader::new(file);
    let mut hdr = [0u8; 9];
    reader
        .read_exact(&mut hdr)
        .map_err(|e| format!("读取 FLV 头失败: {e}"))?;
    let flags = hdr[4];
    let has_audio = (flags & 0x04) != 0;
    let has_video = (flags & 0x01) != 0;
    let data_offset = u32::from_be_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]) as u64;
    if data_offset < 9 || data_offset > size_bytes {
        return Err("FLV 文件头 data_offset 无效".into());
    }
    reader.seek(SeekFrom::Start(data_offset)).ok();

    let mut prev_size = [0u8; 4];
    if reader.read_exact(&mut prev_size).is_err() {
        return Ok(NativeMediaInfo {
            path: path.display().to_string(),
            size_bytes,
            container: "flv".into(),
            duration_secs: None,
            width: None,
            height: None,
            bitrate_kbps: None,
            keyframes: Some(0),
            streams: Vec::new(),
            parser: "pure-rust-flv".into(),
        });
    }

    let mut min_ts: Option<u32> = None;
    let mut max_ts: u32 = 0;
    let mut video_codec: Option<String> = None;
    let mut audio_codec: Option<String> = None;
    let mut keyframes = 0usize;
    let mut meta_duration: Option<f64> = None;
    let mut meta_width: Option<u32> = None;
    let mut meta_height: Option<u32> = None;
    let mut sps_dims: Option<(u32, u32)> = None;
    let mut meta_fps: Option<f64> = None;
    let mut meta_vbitrate: Option<u64> = None;
    let mut meta_abitrate: Option<u64> = None;

    let mut pos = data_offset + 4;
    let mut tag_hdr = [0u8; TAG_HEADER_SIZE];
    while pos + (TAG_HEADER_SIZE + PREV_TAG_SIZE_FIELD_SIZE) as u64 <= size_bytes {
        if reader.read_exact(&mut tag_hdr).is_err() {
            break;
        }
        let Ok(parsed) = parse_tag_header_bytes(tag_hdr) else {
            break;
        };
        let data_size = parsed.data_size as u64;
        if pos + TAG_HEADER_SIZE as u64 + data_size > size_bytes {
            break;
        }

        match parsed.tag_type {
            FlvTagType::ScriptData => {
                if data_size <= MAX_FLV_METADATA_BYTES {
                    let mut payload = vec![0u8; data_size as usize];
                    if reader.read_exact(&mut payload).is_ok() {
                        parse_flv_amf0_metadata(
                            &payload,
                            &mut meta_duration,
                            &mut meta_width,
                            &mut meta_height,
                            &mut meta_fps,
                            &mut meta_vbitrate,
                            &mut meta_abitrate,
                        );
                    }
                } else {
                    let _ = reader.seek(SeekFrom::Current(data_size as i64));
                }
            }
            FlvTagType::Video => {
                min_ts = Some(min_ts.map_or(parsed.timestamp_ms, |m| m.min(parsed.timestamp_ms)));
                max_ts = max_ts.max(parsed.timestamp_ms);
                let peek_len = data_size.min(8) as usize;
                let mut peek = [0u8; 8];
                if peek_len > 0 && reader.read_exact(&mut peek[..peek_len]).is_ok() {
                    let first = peek[0];
                    let enhanced = (first & 0x80) != 0;
                    let is_seq_header = if enhanced {
                        let frame_type = (first >> 4) & 0x07;
                        let packet_type = first & 0x0F;
                        if frame_type == 1 && packet_type != 0 {
                            keyframes += 1;
                        }
                        if video_codec.is_none() && peek_len >= 5 {
                            video_codec = Some(
                                String::from_utf8_lossy(&peek[1..5])
                                    .trim()
                                    .to_ascii_uppercase(),
                            );
                        }
                        packet_type == 0
                    } else {
                        let frame_type = (first >> 4) & 0x0F;
                        let codec_id = first & 0x0F;
                        if frame_type == 1 && (peek_len < 2 || peek[1] != 0) {
                            keyframes += 1;
                        }
                        if video_codec.is_none() {
                            video_codec = Some(
                                match codec_id {
                                    7 => "AVC/H.264",
                                    12 => "HEVC/H.265",
                                    4 | 5 => "VP6",
                                    2 => "H.263",
                                    _ => "VIDEO",
                                }
                                .to_string(),
                            );
                        }
                        matches!(codec_id, 7 | 12) && peek_len >= 2 && peek[1] == 0
                    };

                    let rem = data_size.saturating_sub(peek_len as u64);
                    if is_seq_header && sps_dims.is_none() && data_size <= MAX_FLV_SEQ_HDR_BYTES {
                        let mut full = Vec::with_capacity(data_size as usize);
                        full.extend_from_slice(&peek[..peek_len]);
                        if rem > 0 {
                            let start = full.len();
                            full.resize(data_size as usize, 0);
                            if reader.read_exact(&mut full[start..]).is_ok() {
                                sps_dims = parse_flv_video_sequence_header_dims(&full);
                            }
                        }
                    } else if rem > 0 {
                        let _ = reader.seek(SeekFrom::Current(rem as i64));
                    }
                } else if data_size > 0 {
                    let _ = reader.seek(SeekFrom::Current(data_size as i64));
                }
            }
            FlvTagType::Audio => {
                min_ts = Some(min_ts.map_or(parsed.timestamp_ms, |m| m.min(parsed.timestamp_ms)));
                max_ts = max_ts.max(parsed.timestamp_ms);
                if data_size > 0 {
                    let mut b0 = [0u8; 1];
                    if reader.read_exact(&mut b0).is_ok() && audio_codec.is_none() {
                        let sound_fmt = (b0[0] >> 4) & 0x0F;
                        audio_codec = Some(
                            match sound_fmt {
                                10 => "AAC",
                                2 => "MP3",
                                13 => "Opus",
                                0 | 3 => "PCM",
                                _ => "AUDIO",
                            }
                            .to_string(),
                        );
                    }
                    if data_size > 1 {
                        let _ = reader.seek(SeekFrom::Current((data_size - 1) as i64));
                    }
                }
            }
            FlvTagType::Unknown(_) => {
                let _ = reader.seek(SeekFrom::Current(data_size as i64));
            }
        }

        if reader.read_exact(&mut prev_size).is_err() {
            break;
        }
        pos += (TAG_HEADER_SIZE + PREV_TAG_SIZE_FIELD_SIZE) as u64 + data_size;
    }

    let final_width = meta_width
        .filter(|&w| w > 0 && w <= MAX_DIMENSION)
        .or_else(|| sps_dims.map(|(w, _)| w));
    let final_height = meta_height
        .filter(|&h| h > 0 && h <= MAX_DIMENSION)
        .or_else(|| sps_dims.map(|(_, h)| h));

    let duration_secs = meta_duration
        .filter(|d| d.is_finite() && *d > 0.0)
        .or_else(|| min_ts.map(|min| max_ts.saturating_sub(min) as f64 / 1000.0));
    let mut streams = Vec::new();
    if has_video || video_codec.is_some() {
        streams.push(NativeStreamInfo {
            kind: "video".into(),
            codec: video_codec.unwrap_or_else(|| "unknown".into()),
            width: final_width,
            height: final_height,
            fps: meta_fps,
            bitrate_kbps: meta_vbitrate,
            sample_rate: None,
            channels: None,
        });
    }
    if has_audio || audio_codec.is_some() {
        streams.push(NativeStreamInfo {
            kind: "audio".into(),
            codec: audio_codec.unwrap_or_else(|| "unknown".into()),
            width: None,
            height: None,
            fps: None,
            bitrate_kbps: meta_abitrate,
            sample_rate: None,
            channels: None,
        });
    }
    let bitrate_kbps = duration_secs
        .filter(|&d| d > 0.1)
        .map(|d| ((size_bytes as f64 * 8.0) / d / 1000.0).round() as u64);

    Ok(NativeMediaInfo {
        path: path.display().to_string(),
        size_bytes,
        container: "flv".into(),
        duration_secs,
        width: final_width,
        height: final_height,
        bitrate_kbps,
        keyframes: Some(keyframes),
        streams,
        parser: "pure-rust-flv".into(),
    })
}

fn parse_flv_video_sequence_header_dims(body: &[u8]) -> Option<(u32, u32)> {
    let first = *body.first()?;
    let enhanced = (first & 0x80) != 0;
    if enhanced {
        let packet_type = first & 0x0F;
        if packet_type != 0 || body.len() < 6 {
            return None;
        }
        let fourcc = &body[1..5];
        let payload = &body[5..];
        match fourcc {
            b"avc1" => parse_avc_decoder_config_record(payload),
            b"hvc1" => parse_hevc_decoder_config_record(payload),
            _ => None,
        }
    } else {
        if body.len() < 6 || body[1] != 0 {
            return None;
        }
        let codec_id = first & 0x0F;
        let payload = &body[5..];
        match codec_id {
            7 => parse_avc_decoder_config_record(payload),
            12 => parse_hevc_decoder_config_record(payload),
            _ => None,
        }
    }
}

fn parse_flv_amf0_metadata(
    data: &[u8],
    duration: &mut Option<f64>,
    width: &mut Option<u32>,
    height: &mut Option<u32>,
    fps: &mut Option<f64>,
    vbitrate: &mut Option<u64>,
    abitrate: &mut Option<u64>,
) {
    let extract_num = |key: &[u8]| -> Option<f64> {
        let klen = (key.len() as u16).to_be_bytes();
        let mut pat = Vec::with_capacity(2 + key.len() + 1);
        pat.extend_from_slice(&klen);
        pat.extend_from_slice(key);
        pat.push(0x00); // AMF0 Number marker
        let idx = data.windows(pat.len()).position(|w| w == pat.as_slice())?;
        let start = idx + pat.len();
        let bytes: [u8; 8] = data.get(start..start + 8)?.try_into().ok()?;
        let val = f64::from_be_bytes(bytes);
        val.is_finite().then_some(val)
    };
    if let Some(d) = extract_num(b"duration").filter(|&v| v > 0.0) {
        *duration = Some(d);
    }
    if let Some(w) = extract_num(b"width").filter(|&v| v > 0.0) {
        *width = Some(w.round() as u32);
    }
    if let Some(h) = extract_num(b"height").filter(|&v| v > 0.0) {
        *height = Some(h.round() as u32);
    }
    if let Some(f) = extract_num(b"framerate").filter(|&v| v > 0.0) {
        *fps = Some(f);
    }
    if let Some(vb) = extract_num(b"videodatarate").filter(|&v| v > 0.0) {
        *vbitrate = Some(vb.round() as u64);
    }
    if let Some(ab) = extract_num(b"audiodatarate").filter(|&v| v > 0.0) {
        *abitrate = Some(ab.round() as u64);
    }
}

// =============================================================================
// MP4 / fMP4 / MOV (ISO-BMFF)
// =============================================================================

fn probe_mp4(path: &Path, file: &mut File, size_bytes: u64) -> Result<NativeMediaInfo, String> {
    let mut offset = 0u64;
    let mut container = "mp4".to_string();
    let mut moov_bytes: Option<Vec<u8>> = None;
    let mut fragmented = false;

    while offset + 8 <= size_bytes {
        let Some((box_type, header_len, box_size)) = read_mp4_box_header(file, offset, size_bytes)
        else {
            break;
        };
        let payload_len = box_size.saturating_sub(header_len);
        match &box_type {
            b"ftyp" if payload_len >= 4 && payload_len <= 1024 => {
                let mut buf = vec![0u8; payload_len as usize];
                if file.seek(SeekFrom::Start(offset + header_len)).is_ok()
                    && file.read_exact(&mut buf).is_ok()
                {
                    let brand = String::from_utf8_lossy(&buf[0..4]).trim().to_string();
                    if !brand.is_empty() {
                        container = format!("mp4 ({brand})");
                    }
                }
            }
            b"moov" if payload_len <= MAX_BOX_SCAN_BYTES => {
                let mut buf = vec![0u8; payload_len as usize];
                if file.seek(SeekFrom::Start(offset + header_len)).is_ok()
                    && file.read_exact(&mut buf).is_ok()
                {
                    moov_bytes = Some(buf);
                }
            }
            b"moof" => {
                fragmented = true;
            }
            _ => {}
        }
        if box_size == 0 {
            break;
        }
        offset = offset.saturating_add(box_size);
    }

    let mut duration_secs: Option<f64> = None;
    let mut width: Option<u32> = None;
    let mut height: Option<u32> = None;
    let mut streams: Vec<NativeStreamInfo> = Vec::new();
    let mut keyframes: Option<usize> = None;

    if let Some(moov) = moov_bytes.as_deref() {
        for (btype, payload) in iter_mp4_boxes(moov) {
            match btype {
                b"mvhd" => {
                    if let Some(dur) = parse_mvhd_duration(payload) {
                        duration_secs = Some(dur);
                    }
                }
                b"trak" => {
                    if let Some((stream, kf_count)) = parse_mp4_trak(payload) {
                        if stream.kind == "video" {
                            width = width.or(stream.width);
                            height = height.or(stream.height);
                            if kf_count.is_some() {
                                keyframes = kf_count;
                            }
                        }
                        streams.push(stream);
                    }
                }
                b"mvex" => {
                    fragmented = true;
                }
                _ => {}
            }
        }
    }

    if fragmented && !container.contains("fmp4") {
        container = format!("{container} [fragmented]");
    }
    let bitrate_kbps = duration_secs
        .filter(|&d| d > 0.1)
        .map(|d| ((size_bytes as f64 * 8.0) / d / 1000.0).round() as u64);

    Ok(NativeMediaInfo {
        path: path.display().to_string(),
        size_bytes,
        container,
        duration_secs,
        width,
        height,
        bitrate_kbps,
        keyframes,
        streams,
        parser: "pure-rust-mp4".into(),
    })
}

fn read_mp4_box_header(file: &mut File, offset: u64, file_len: u64) -> Option<([u8; 4], u64, u64)> {
    if offset + 8 > file_len {
        return None;
    }
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut hdr = [0u8; 8];
    file.read_exact(&mut hdr).ok()?;
    let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
    let box_type = [hdr[4], hdr[5], hdr[6], hdr[7]];
    if size32 == 1 {
        if offset + 16 > file_len {
            return None;
        }
        let mut ext = [0u8; 8];
        file.read_exact(&mut ext).ok()?;
        let size64 = u64::from_be_bytes(ext);
        if size64 < 16 || offset.saturating_add(size64) > file_len {
            return None;
        }
        Some((box_type, 16, size64))
    } else if size32 == 0 {
        Some((box_type, 8, file_len.saturating_sub(offset)))
    } else if size32 < 8 || offset.saturating_add(size32) > file_len {
        None
    } else {
        Some((box_type, 8, size32))
    }
}

fn iter_mp4_boxes(buf: &[u8]) -> Vec<(&[u8; 4], &[u8])> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= buf.len() {
        let size32 = u32::from_be_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
        let btype: &[u8; 4] = buf[pos + 4..pos + 8].try_into().unwrap();
        let (hdr_len, total_len) = if size32 == 1 {
            if pos + 16 > buf.len() {
                break;
            }
            let s64 = u64::from_be_bytes(buf[pos + 8..pos + 16].try_into().unwrap());
            let Ok(s) = usize::try_from(s64) else {
                break;
            };
            (16, s)
        } else if size32 == 0 {
            (8, buf.len() - pos)
        } else {
            (8, size32)
        };
        if total_len < hdr_len || pos.saturating_add(total_len) > buf.len() {
            break;
        }
        out.push((btype, &buf[pos + hdr_len..pos + total_len]));
        pos += total_len;
    }
    out
}

fn parse_mvhd_duration(payload: &[u8]) -> Option<f64> {
    let version = *payload.first()?;
    if version == 0 && payload.len() >= 20 {
        let timescale = u32::from_be_bytes(payload[12..16].try_into().ok()?);
        let duration = u32::from_be_bytes(payload[16..20].try_into().ok()?);
        (timescale > 0 && duration > 0).then(|| duration as f64 / timescale as f64)
    } else if version == 1 && payload.len() >= 32 {
        let timescale = u32::from_be_bytes(payload[20..24].try_into().ok()?);
        let duration = u64::from_be_bytes(payload[24..32].try_into().ok()?);
        (timescale > 0 && duration > 0).then(|| duration as f64 / timescale as f64)
    } else {
        None
    }
}

fn parse_mp4_trak(trak: &[u8]) -> Option<(NativeStreamInfo, Option<usize>)> {
    let mut tkhd_w: Option<u32> = None;
    let mut tkhd_h: Option<u32> = None;
    let mut kind = String::new();
    let mut codec = String::new();
    let mut stsd_w: Option<u32> = None;
    let mut stsd_h: Option<u32> = None;
    let mut sample_rate: Option<u32> = None;
    let mut channels: Option<u32> = None;
    let mut keyframe_count: Option<usize> = None;

    for (btype, payload) in iter_mp4_boxes(trak) {
        match btype {
            b"tkhd" => {
                if let Some(&ver) = payload.first() {
                    let wh_off = if ver == 1 { 88 } else { 76 };
                    if payload.len() >= wh_off + 8 {
                        let w = u32::from_be_bytes(payload[wh_off..wh_off + 4].try_into().unwrap())
                            >> 16;
                        let h = u32::from_be_bytes(
                            payload[wh_off + 4..wh_off + 8].try_into().unwrap(),
                        ) >> 16;
                        if w > 0 {
                            tkhd_w = Some(w);
                        }
                        if h > 0 {
                            tkhd_h = Some(h);
                        }
                    }
                }
            }
            b"mdia" => {
                for (mtype, mpay) in iter_mp4_boxes(payload) {
                    match mtype {
                        b"hdlr" if mpay.len() >= 12 => {
                            kind = match &mpay[8..12] {
                                b"vide" => "video".into(),
                                b"soun" => "audio".into(),
                                b"subt" | b"sbtl" | b"text" => "subtitle".into(),
                                other => String::from_utf8_lossy(other).into_owned(),
                            };
                        }
                        b"minf" => {
                            for (itype, ipay) in iter_mp4_boxes(mpay) {
                                if itype == b"stbl" {
                                    for (stype, spay) in iter_mp4_boxes(ipay) {
                                        if stype == b"stsd" && spay.len() >= 16 {
                                            if let Some((entry_fourcc, entry_pay)) =
                                                iter_mp4_boxes(&spay[8..]).into_iter().next()
                                            {
                                                codec = String::from_utf8_lossy(entry_fourcc)
                                                    .into_owned();
                                                if entry_pay.len() >= 28 {
                                                    let w = u16::from_be_bytes(
                                                        entry_pay[24..26].try_into().unwrap(),
                                                    ) as u32;
                                                    let h = u16::from_be_bytes(
                                                        entry_pay[26..28].try_into().unwrap(),
                                                    ) as u32;
                                                    if w > 0 && h > 0 {
                                                        stsd_w = Some(w);
                                                        stsd_h = Some(h);
                                                    }
                                                }
                                                if entry_pay.len() >= 28 && kind == "audio" {
                                                    let ch = u16::from_be_bytes(
                                                        entry_pay[16..18].try_into().unwrap(),
                                                    ) as u32;
                                                    let sr = u32::from_be_bytes(
                                                        entry_pay[24..28].try_into().unwrap(),
                                                    ) >> 16;
                                                    if ch > 0 {
                                                        channels = Some(ch);
                                                    }
                                                    if sr > 0 {
                                                        sample_rate = Some(sr);
                                                    }
                                                }
                                            }
                                        } else if stype == b"stss" && spay.len() >= 8 {
                                            let cnt = u32::from_be_bytes(
                                                spay[4..8].try_into().unwrap(),
                                            ) as usize;
                                            keyframe_count = Some(cnt);
                                        }
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    if kind.is_empty() && codec.is_empty() {
        return None;
    }
    let width = if kind == "video" {
        tkhd_w.or(stsd_w)
    } else {
        None
    };
    let height = if kind == "video" {
        tkhd_h.or(stsd_h)
    } else {
        None
    };
    Some((
        NativeStreamInfo {
            kind: if kind.is_empty() {
                "unknown".into()
            } else {
                kind
            },
            codec: if codec.is_empty() {
                "unknown".into()
            } else {
                codec
            },
            width,
            height,
            fps: None,
            bitrate_kbps: None,
            sample_rate,
            channels,
        },
        keyframe_count,
    ))
}

// =============================================================================
// MPEG-TS (PAT -> PMT -> Elementary Stream Annex-B AVC/HEVC SPS + Audio Detection)
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TsVideoCodec {
    Avc,
    Hevc,
}

fn probe_ts(path: &Path, file: &mut File, size_bytes: u64) -> Result<NativeMediaInfo, String> {
    let mut buf = vec![0u8; size_bytes.min(MAX_TS_SCAN_BYTES) as usize];
    let n = file.read(&mut buf).unwrap_or(0);
    let data = &buf[..n];

    let mut sync_packets = 0usize;
    let mut pmt_pid: Option<u16> = None;
    let mut video_pid: Option<(u16, TsVideoCodec)> = None;
    let mut audio_codec: Option<&'static str> = None;
    let mut video_es = Vec::new();
    let mut fallback_es = Vec::new();

    let mut pos = 0usize;
    while pos + 188 <= data.len() {
        if data[pos] != 0x47 {
            pos += 1;
            continue;
        }
        let pkt = &data[pos..pos + 188];
        sync_packets += 1;
        pos += 188;

        let pusi = (pkt[1] & 0x40) != 0;
        let pid = (((pkt[1] & 0x1F) as u16) << 8) | pkt[2] as u16;
        let afc = (pkt[3] >> 4) & 0x03;
        if afc == 0 || afc == 2 {
            continue;
        }
        let mut payload_off = 4usize;
        if afc == 3 {
            let af_len = pkt[4] as usize;
            payload_off = 5 + af_len;
            if payload_off >= 188 {
                continue;
            }
        }
        let payload = &pkt[payload_off..];

        if pid == 0x0000 && pmt_pid.is_none() {
            if let Some(found) = parse_ts_pat(payload, pusi) {
                pmt_pid = Some(found);
            }
            continue;
        }
        if Some(pid) == pmt_pid && (video_pid.is_none() || audio_codec.is_none()) {
            let (v, a) = parse_ts_pmt(payload, pusi);
            if video_pid.is_none() {
                video_pid = v;
            }
            if audio_codec.is_none() {
                audio_codec = a;
            }
            continue;
        }

        if let Some((vpid, _)) = video_pid
            && pid == vpid
            && video_es.len() < MAX_TS_ES_BYTES
        {
            let slice = strip_pes_header_if_present(payload, pusi);
            let remaining = MAX_TS_ES_BYTES - video_es.len();
            video_es.extend_from_slice(&slice[..slice.len().min(remaining)]);
        } else if video_pid.is_none()
            && pid >= 0x0020
            && pid != 0x1FFF
            && fallback_es.len() < MAX_TS_ES_BYTES
        {
            if pusi && payload.len() >= 4 && payload[0] == 0 && payload[1] == 0 && payload[2] == 1 {
                let stream_id = payload[3];
                if (0xC0..=0xDF).contains(&stream_id) && audio_codec.is_none() {
                    audio_codec = Some("AUDIO");
                } else if (0xE0..=0xEF).contains(&stream_id) {
                    let slice = strip_pes_header_if_present(payload, true);
                    let remaining = MAX_TS_ES_BYTES - fallback_es.len();
                    fallback_es.extend_from_slice(&slice[..slice.len().min(remaining)]);
                }
            } else if !fallback_es.is_empty() {
                let remaining = MAX_TS_ES_BYTES - fallback_es.len();
                fallback_es.extend_from_slice(&payload[..payload.len().min(remaining)]);
            }
        }
    }

    let (dims, detected_codec) = if let Some((_, codec)) = video_pid {
        let dims = match codec {
            TsVideoCodec::Avc => scan_annexb_avc_sps_dims(&video_es),
            TsVideoCodec::Hevc => scan_annexb_hevc_sps_dims(&video_es),
        };
        (
            dims,
            Some(match codec {
                TsVideoCodec::Avc => "AVC/H.264",
                TsVideoCodec::Hevc => "HEVC/H.265",
            }),
        )
    } else if let Some(dims) = scan_annexb_avc_sps_dims(&fallback_es) {
        (Some(dims), Some("AVC/H.264"))
    } else if let Some(dims) = scan_annexb_hevc_sps_dims(&fallback_es) {
        (Some(dims), Some("HEVC/H.265"))
    } else {
        (None, None)
    };

    let mut streams = Vec::new();
    if let Some(codec) = detected_codec {
        streams.push(NativeStreamInfo {
            kind: "video".into(),
            codec: codec.into(),
            width: dims.map(|(w, _)| w),
            height: dims.map(|(_, h)| h),
            fps: None,
            bitrate_kbps: None,
            sample_rate: None,
            channels: None,
        });
    }
    if let Some(acodec) = audio_codec {
        streams.push(NativeStreamInfo {
            kind: "audio".into(),
            codec: acodec.into(),
            width: None,
            height: None,
            fps: None,
            bitrate_kbps: None,
            sample_rate: None,
            channels: None,
        });
    }
    if streams.is_empty() {
        streams.push(NativeStreamInfo {
            kind: "transport".into(),
            codec: format!("mpegts ({sync_packets} packets sampled)"),
            width: None,
            height: None,
            fps: None,
            bitrate_kbps: None,
            sample_rate: None,
            channels: None,
        });
    }

    Ok(NativeMediaInfo {
        path: path.display().to_string(),
        size_bytes,
        container: "mpegts".into(),
        duration_secs: None,
        width: dims.map(|(w, _)| w),
        height: dims.map(|(_, h)| h),
        bitrate_kbps: None,
        keyframes: None,
        streams,
        parser: "pure-rust-ts".into(),
    })
}

fn parse_ts_pat(payload: &[u8], pusi: bool) -> Option<u16> {
    let mut off = 0usize;
    if pusi {
        let pointer = *payload.first()? as usize;
        off = 1 + pointer;
    }
    let sec = payload.get(off..)?;
    if sec.len() < 12 || sec[0] != 0x00 {
        return None;
    }
    let section_len = ((((sec[1] & 0x0F) as usize) << 8) | sec[2] as usize).min(sec.len() - 3);
    let end = (3 + section_len).saturating_sub(4);
    let mut pos = 8usize;
    while pos + 4 <= end {
        let prog_num = u16::from_be_bytes([sec[pos], sec[pos + 1]]);
        let pid = (((sec[pos + 2] & 0x1F) as u16) << 8) | sec[pos + 3] as u16;
        if prog_num != 0 && pid != 0 {
            return Some(pid);
        }
        pos += 4;
    }
    None
}

fn parse_ts_pmt(payload: &[u8], pusi: bool) -> (Option<(u16, TsVideoCodec)>, Option<&'static str>) {
    let mut off = 0usize;
    if pusi {
        let Some(&pointer) = payload.first() else {
            return (None, None);
        };
        off = 1 + pointer as usize;
    }
    let Some(sec) = payload.get(off..) else {
        return (None, None);
    };
    if sec.len() < 16 || sec[0] != 0x02 {
        return (None, None);
    }
    let section_len = ((((sec[1] & 0x0F) as usize) << 8) | sec[2] as usize).min(sec.len() - 3);
    let end = (3 + section_len).saturating_sub(4);
    let prog_info_len = (((sec[10] & 0x0F) as usize) << 8) | sec[11] as usize;
    let mut pos = 12 + prog_info_len;
    let mut video = None;
    let mut audio = None;
    while pos + 5 <= end {
        let stream_type = sec[pos];
        let elem_pid = (((sec[pos + 1] & 0x1F) as u16) << 8) | sec[pos + 2] as u16;
        let es_info_len = (((sec[pos + 3] & 0x0F) as usize) << 8) | sec[pos + 4] as usize;
        match stream_type {
            0x1B if video.is_none() => video = Some((elem_pid, TsVideoCodec::Avc)),
            0x24 if video.is_none() => video = Some((elem_pid, TsVideoCodec::Hevc)),
            0x0F | 0x11 if audio.is_none() => audio = Some("AAC"),
            0x03 | 0x04 if audio.is_none() => audio = Some("MP3"),
            0x81 if audio.is_none() => audio = Some("AC-3"),
            _ => {}
        }
        pos = pos.saturating_add(5 + es_info_len);
    }
    (video, audio)
}

fn strip_pes_header_if_present(payload: &[u8], pusi: bool) -> &[u8] {
    if !pusi || payload.len() < 9 || payload[0] != 0 || payload[1] != 0 || payload[2] != 1 {
        return payload;
    }
    let header_data_len = payload[8] as usize;
    let start = 9 + header_data_len;
    if start < payload.len() {
        &payload[start..]
    } else {
        &[]
    }
}

fn iter_annexb_nalus(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0usize;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                starts.push((i, i + 3));
                i += 3;
                continue;
            } else if i + 4 <= data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }
    let mut nalus = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let (_, body_start) = starts[idx];
        let body_end = starts.get(idx + 1).map_or(data.len(), |&(s, _)| s);
        if body_start < body_end {
            nalus.push(&data[body_start..body_end]);
        }
    }
    nalus
}

fn scan_annexb_avc_sps_dims(data: &[u8]) -> Option<(u32, u32)> {
    for nalu in iter_annexb_nalus(data) {
        if nalu.first().is_some_and(|&b| (b & 0x1F) == 7)
            && let Some(dims) = parse_avc_sps_dimensions(nalu)
        {
            return Some(dims);
        }
    }
    None
}

fn scan_annexb_hevc_sps_dims(data: &[u8]) -> Option<(u32, u32)> {
    for nalu in iter_annexb_nalus(data) {
        if nalu.len() >= 2
            && ((nalu[0] >> 1) & 0x3F) == 33
            && let Some(dims) = parse_hevc_sps_dimensions(nalu)
        {
            return Some(dims);
        }
    }
    None
}

// =============================================================================
// AVC (H.264) & HEVC (H.265) DecoderConfigurationRecord + SPS Bitstream Parsers
// =============================================================================

/// Parses `AVCDecoderConfigurationRecord` (ISO/IEC 14496-15) to extract SPS `(width, height)`.
pub fn parse_avc_decoder_config_record(data: &[u8]) -> Option<(u32, u32)> {
    if data.len() < 7 || data[0] != 1 {
        return None;
    }
    let num_sps = (data[5] & 0x1F) as usize;
    let mut pos = 6usize;
    for _ in 0..num_sps {
        if pos + 2 > data.len() {
            return None;
        }
        let sps_len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
        pos += 2;
        let sps = data.get(pos..pos + sps_len)?;
        pos += sps_len;
        if let Some(dims) = parse_avc_sps_dimensions(sps) {
            return Some(dims);
        }
    }
    None
}

/// Parses `HEVCDecoderConfigurationRecord` (ISO/IEC 14496-15) to extract SPS `(width, height)`.
pub fn parse_hevc_decoder_config_record(data: &[u8]) -> Option<(u32, u32)> {
    if data.len() < 23 {
        return None;
    }
    let num_arrays = data[22] as usize;
    let mut pos = 23usize;
    for _ in 0..num_arrays {
        if pos + 3 > data.len() {
            return None;
        }
        let nal_type = data[pos] & 0x3F;
        let num_nalus = u16::from_be_bytes([data[pos + 1], data[pos + 2]]) as usize;
        pos += 3;
        for _ in 0..num_nalus {
            if pos + 2 > data.len() {
                return None;
            }
            let len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
            pos += 2;
            let nalu = data.get(pos..pos + len)?;
            pos += len;
            if nal_type == 33
                && let Some(dims) = parse_hevc_sps_dimensions(nalu)
            {
                return Some(dims);
            }
        }
    }
    None
}

fn ebsp_to_rbsp(ebsp: &[u8]) -> Vec<u8> {
    let limit = ebsp.len().min(MAX_SPS_RBSP_BYTES);
    let mut rbsp = Vec::with_capacity(limit);
    let mut zeros = 0usize;
    for &b in &ebsp[..limit] {
        if zeros >= 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        if b == 0x00 {
            zeros += 1;
        } else {
            zeros = 0;
        }
        rbsp.push(b);
    }
    rbsp
}

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Option<u8> {
        let byte_idx = self.bit_pos / 8;
        let bit_idx = 7 - (self.bit_pos % 8);
        let byte = *self.data.get(byte_idx)?;
        self.bit_pos += 1;
        Some((byte >> bit_idx) & 1)
    }

    fn read_bits(&mut self, count: u8) -> Option<u32> {
        if count > 32 {
            return None;
        }
        let mut val = 0u32;
        for _ in 0..count {
            val = (val << 1) | u32::from(self.read_bit()?);
        }
        Some(val)
    }

    fn skip_bits(&mut self, count: usize) -> Option<()> {
        let next = self.bit_pos.checked_add(count)?;
        if next > self.data.len().saturating_mul(8) {
            return None;
        }
        self.bit_pos = next;
        Some(())
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut leading_zeros = 0u8;
        while self.read_bit()? == 0 {
            leading_zeros += 1;
            if leading_zeros >= 32 {
                return None;
            }
        }
        if leading_zeros == 0 {
            return Some(0);
        }
        let suffix = self.read_bits(leading_zeros)?;
        (1u32 << leading_zeros)
            .checked_sub(1)?
            .checked_add(suffix)
    }

    fn read_se(&mut self) -> Option<i32> {
        let ue = self.read_ue()?;
        let val = ((ue >> 1) as i32).checked_add((ue & 1) as i32)?;
        if ue & 1 == 1 {
            Some(val)
        } else {
            val.checked_neg()
        }
    }
}

fn skip_avc_scaling_list(reader: &mut BitReader<'_>, size: usize) -> Option<()> {
    let mut last_scale = 8i32;
    let mut next_scale = 8i32;
    for _ in 0..size {
        if next_scale != 0 {
            let delta = reader.read_se()?;
            next_scale = (last_scale + delta + 256) % 256;
        }
        if next_scale != 0 {
            last_scale = next_scale;
        }
    }
    Some(())
}

/// Parses an H.264/AVC SPS NAL unit (starting with NAL header byte `nal[0] & 0x1F == 7`).
pub fn parse_avc_sps_dimensions(nal: &[u8]) -> Option<(u32, u32)> {
    if nal.len() < 4 || (nal[0] & 0x1F) != 7 {
        return None;
    }
    let rbsp = ebsp_to_rbsp(&nal[1..]);
    let mut r = BitReader::new(&rbsp);

    let profile_idc = r.read_bits(8)?;
    r.skip_bits(16)?; // constraint flags + level_idc
    let _sps_id = r.read_ue()?;

    let mut chroma_format_idc = 1u32;
    let mut separate_colour_plane_flag = 0u8;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = r.read_ue()?;
        if chroma_format_idc > 3 {
            return None;
        }
        if chroma_format_idc == 3 {
            separate_colour_plane_flag = r.read_bit()?;
        }
        let _bit_depth_luma_minus8 = r.read_ue()?;
        let _bit_depth_chroma_minus8 = r.read_ue()?;
        let _qpprime_y_zero = r.read_bit()?;
        let seq_scaling_matrix_present = r.read_bit()?;
        if seq_scaling_matrix_present == 1 {
            let list_count = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..list_count {
                if r.read_bit()? == 1 {
                    skip_avc_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }

    let _log2_max_frame_num_minus4 = r.read_ue()?;
    let pic_order_cnt_type = r.read_ue()?;
    if pic_order_cnt_type == 0 {
        let _log2_max_poc_lsb_minus4 = r.read_ue()?;
    } else if pic_order_cnt_type == 1 {
        r.skip_bits(1)?;
        let _ = r.read_se()?;
        let _ = r.read_se()?;
        let num_ref = r.read_ue()?;
        if num_ref > 256 {
            return None;
        }
        for _ in 0..num_ref {
            let _ = r.read_se()?;
        }
    }
    let _max_num_ref_frames = r.read_ue()?;
    let _gaps_allowed = r.read_bit()?;

    let pic_width_in_mbs_minus1 = r.read_ue()?;
    let pic_height_in_map_units_minus1 = r.read_ue()?;
    let frame_mbs_only_flag = r.read_bit()?;
    if frame_mbs_only_flag == 0 {
        let _mb_adaptive_frame_field = r.read_bit()?;
    }
    let _direct_8x8 = r.read_bit()?;
    let frame_cropping_flag = r.read_bit()?;
    let (crop_left, crop_right, crop_top, crop_bottom) = if frame_cropping_flag == 1 {
        (r.read_ue()?, r.read_ue()?, r.read_ue()?, r.read_ue()?)
    } else {
        (0, 0, 0, 0)
    };

    let chroma_array_type = if separate_colour_plane_flag == 0 {
        chroma_format_idc
    } else {
        0
    };
    let (sub_width_c, sub_height_c) = match chroma_array_type {
        1 => (2u32, 2u32),
        2 => (2u32, 1u32),
        _ => (1u32, 1u32),
    };
    let mbs_factor = 2u32.checked_sub(u32::from(frame_mbs_only_flag))?;
    let (crop_unit_x, crop_unit_y) = if chroma_array_type == 0 {
        (1u32, mbs_factor)
    } else {
        (sub_width_c, sub_height_c.checked_mul(mbs_factor)?)
    };

    let raw_w = pic_width_in_mbs_minus1.checked_add(1)?.checked_mul(16)?;
    let raw_h = mbs_factor
        .checked_mul(pic_height_in_map_units_minus1.checked_add(1)?)?
        .checked_mul(16)?;
    let width = raw_w.checked_sub(crop_unit_x.checked_mul(crop_left.checked_add(crop_right)?)?)?;
    let height =
        raw_h.checked_sub(crop_unit_y.checked_mul(crop_top.checked_add(crop_bottom)?)?)?;
    valid_dim_pair(width, height)
}

/// Parses an H.265/HEVC SPS NAL unit (starting with 2-byte NAL header where `(nal[0] >> 1) & 0x3F == 33`).
pub fn parse_hevc_sps_dimensions(nal: &[u8]) -> Option<(u32, u32)> {
    if nal.len() < 16 || ((nal[0] >> 1) & 0x3F) != 33 {
        return None;
    }
    let rbsp = ebsp_to_rbsp(&nal[2..]);
    let mut r = BitReader::new(&rbsp);

    let _sps_video_parameter_set_id = r.read_bits(4)?;
    let max_sub_layers_minus1 = r.read_bits(3)? as usize;
    if max_sub_layers_minus1 > 6 {
        return None;
    }
    let _sps_temporal_id_nesting_flag = r.read_bit()?;

    // profile_tier_level(1, max_sub_layers_minus1)
    r.skip_bits(88)?; // general profile space/tier/idc/compat/constraints
    r.skip_bits(8)?; // general_level_idc
    let mut sub_profile_present = [false; 7];
    let mut sub_level_present = [false; 7];
    for i in 0..max_sub_layers_minus1 {
        sub_profile_present[i] = r.read_bit()? == 1;
        sub_level_present[i] = r.read_bit()? == 1;
    }
    if max_sub_layers_minus1 > 0 {
        r.skip_bits(2 * (8 - max_sub_layers_minus1))?;
    }
    for i in 0..max_sub_layers_minus1 {
        if sub_profile_present[i] {
            r.skip_bits(88)?;
        }
        if sub_level_present[i] {
            r.skip_bits(8)?;
        }
    }

    let _sps_seq_parameter_set_id = r.read_ue()?;
    let chroma_format_idc = r.read_ue()?;
    if chroma_format_idc > 3 {
        return None;
    }
    if chroma_format_idc == 3 {
        let _separate_colour_plane_flag = r.read_bit()?;
    }
    let pic_width = r.read_ue()?;
    let pic_height = r.read_ue()?;
    let conformance_window_flag = r.read_bit()?;
    let (width, height) = if conformance_window_flag == 1 {
        let left = r.read_ue()?;
        let right = r.read_ue()?;
        let top = r.read_ue()?;
        let bottom = r.read_ue()?;
        let (sub_width_c, sub_height_c) = match chroma_format_idc {
            1 => (2u32, 2u32),
            2 => (2u32, 1u32),
            _ => (1u32, 1u32),
        };
        let w = pic_width.checked_sub(sub_width_c.checked_mul(left.checked_add(right)?)?)?;
        let h = pic_height.checked_sub(sub_height_c.checked_mul(top.checked_add(bottom)?)?)?;
        (w, h)
    } else {
        (pic_width, pic_height)
    };
    valid_dim_pair(width, height)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct BitWriter {
        bytes: Vec<u8>,
        cur: u8,
        used: u8,
    }

    impl BitWriter {
        fn new() -> Self {
            Self {
                bytes: Vec::new(),
                cur: 0,
                used: 0,
            }
        }

        fn write_bit(&mut self, bit: u8) {
            self.cur = (self.cur << 1) | (bit & 1);
            self.used += 1;
            if self.used == 8 {
                self.bytes.push(self.cur);
                self.cur = 0;
                self.used = 0;
            }
        }

        fn write_bits(&mut self, val: u32, count: u8) {
            for shift in (0..count).rev() {
                self.write_bit(((val >> shift) & 1) as u8);
            }
        }

        fn write_ue(&mut self, val: u32) {
            let code_num = val + 1;
            let bits = 32 - code_num.leading_zeros() as u8;
            for _ in 0..(bits - 1) {
                self.write_bit(0);
            }
            self.write_bits(code_num, bits);
        }

        fn finish(mut self) -> Vec<u8> {
            if self.used > 0 {
                self.bytes.push(self.cur << (8 - self.used));
            }
            self.bytes
        }
    }

    fn build_avc_sps(width: u32, height: u32) -> Vec<u8> {
        let mbs_w = width.div_ceil(16);
        let mbs_h = height.div_ceil(16);
        let crop_right = (mbs_w * 16 - width) / 2;
        let crop_bottom = (mbs_h * 16 - height) / 2;
        let mut w = BitWriter::new();
        w.write_bits(100, 8); // High profile
        w.write_bits(0, 8); // constraints
        w.write_bits(40, 8); // level 4.0
        w.write_ue(0); // sps_id
        w.write_ue(1); // chroma_format_idc = 4:2:0
        w.write_ue(0); // bit_depth_luma_minus8
        w.write_ue(0); // bit_depth_chroma_minus8
        w.write_bit(0); // qpprime_y_zero
        w.write_bit(0); // seq_scaling_matrix_present
        w.write_ue(0); // log2_max_frame_num_minus4
        w.write_ue(0); // pic_order_cnt_type
        w.write_ue(0); // log2_max_pic_order_cnt_lsb_minus4
        w.write_ue(2); // max_num_ref_frames
        w.write_bit(0); // gaps
        w.write_ue(mbs_w - 1);
        w.write_ue(mbs_h - 1);
        w.write_bit(1); // frame_mbs_only_flag
        w.write_bit(1); // direct_8x8
        if crop_right > 0 || crop_bottom > 0 {
            w.write_bit(1);
            w.write_ue(0);
            w.write_ue(crop_right);
            w.write_ue(0);
            w.write_ue(crop_bottom);
        } else {
            w.write_bit(0);
        }
        let mut nal = vec![0x67]; // SPS NAL header
        nal.extend_from_slice(&w.finish());
        nal
    }

    fn build_hevc_sps(width: u32, height: u32) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.write_bits(0, 4); // vps_id
        w.write_bits(0, 3); // max_sub_layers_minus1 = 0
        w.write_bit(1); // temporal_id_nesting
        // 88 bits profile + 8 bits level = 96 bits
        for _ in 0..3 {
            w.write_bits(0, 32);
        }
        w.write_ue(0); // sps_id
        w.write_ue(1); // chroma_format_idc = 4:2:0
        w.write_ue(width);
        w.write_ue(height);
        w.write_bit(0); // conformance_window_flag
        let mut nal = vec![0x42, 0x01]; // HEVC SPS NAL type 33
        nal.extend_from_slice(&w.finish());
        nal
    }

    fn flv_tag(tag_type: u8, ts_ms: u32, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(11 + body.len() + 4);
        out.push(tag_type);
        out.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
        out.extend_from_slice(&ts_ms.to_be_bytes()[1..]);
        out.push(ts_ms.to_be_bytes()[0]);
        out.extend_from_slice(&[0, 0, 0]);
        out.extend_from_slice(body);
        out.extend_from_slice(&((11 + body.len()) as u32).to_be_bytes());
        out
    }

    #[test]
    fn parses_avc_and_hevc_sps_dimensions_including_1080p_crop() {
        let avc_1080p = build_avc_sps(1920, 1080);
        assert_eq!(parse_avc_sps_dimensions(&avc_1080p), Some((1920, 1080)));
        let avc_720p = build_avc_sps(1280, 720);
        assert_eq!(parse_avc_sps_dimensions(&avc_720p), Some((1280, 720)));

        let hevc_4k = build_hevc_sps(3840, 2160);
        assert_eq!(parse_hevc_sps_dimensions(&hevc_4k), Some((3840, 2160)));

        // Truncated / malformed inputs never panic.
        assert_eq!(parse_avc_sps_dimensions(&[]), None);
        assert_eq!(parse_avc_sps_dimensions(&[0x67, 0x64]), None);
        assert_eq!(parse_hevc_sps_dimensions(&[0x42, 0x01, 0x00]), None);
    }

    #[test]
    fn flv_without_amf0_metadata_resolves_dimensions_from_avc_sequence_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("no_meta.flv");
        let sps = build_avc_sps(1920, 1080);
        let mut avcc = vec![1, 100, 0, 40, 0xFF, 0xE1];
        avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        avcc.extend_from_slice(&sps);
        let mut video_seq = vec![0x17, 0x00, 0x00, 0x00, 0x00];
        video_seq.extend_from_slice(&avcc);

        let mut flv = b"FLV\x01\x05\0\0\0\x09\0\0\0\0".to_vec();
        flv.extend_from_slice(&flv_tag(9, 0, &video_seq));
        flv.extend_from_slice(&flv_tag(8, 1000, &[0xAF, 0x00, 0x12, 0x10]));
        std::fs::write(&path, flv).unwrap();

        let info = probe_file(&path).unwrap();
        assert_eq!(info.container, "flv");
        assert_eq!(info.width, Some(1920));
        assert_eq!(info.height, Some(1080));
        assert!(info.has_audio());
        assert_eq!(probe_dimensions(&path).unwrap(), (1920, 1080));
    }

    #[test]
    fn flv_enhanced_hevc_sequence_header_resolves_dimensions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hevc_eflv.flv");
        let sps = build_hevc_sps(2560, 1440);
        let mut hvcc = vec![0u8; 23];
        hvcc[0] = 1;
        hvcc[22] = 1; // numOfArrays
        hvcc.push(33); // SPS
        hvcc.extend_from_slice(&1u16.to_be_bytes());
        hvcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        hvcc.extend_from_slice(&sps);

        // Enhanced FLV: 0x80 | (frame_type=1 << 4) | packet_type=0 + FourCC "hvc1"
        let mut video_seq = vec![0x90, b'h', b'v', b'c', b'1'];
        video_seq.extend_from_slice(&hvcc);

        let mut flv = b"FLV\x01\x01\0\0\0\x09\0\0\0\0".to_vec();
        flv.extend_from_slice(&flv_tag(9, 0, &video_seq));
        std::fs::write(&path, flv).unwrap();

        let info = probe_file(&path).unwrap();
        assert_eq!(info.width, Some(2560));
        assert_eq!(info.height, Some(1440));
        assert!(!info.has_audio());
    }

    #[test]
    fn mpegts_pat_pmt_pes_resolves_avc_dimensions_and_audio_stream() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.ts");

        // Packet 1: PAT (PID 0x0000) -> program 1 on PMT PID 0x0100
        let mut pat_pkt = vec![0xFF; 188];
        pat_pkt[0] = 0x47;
        pat_pkt[1] = 0x40;
        pat_pkt[2] = 0x00;
        pat_pkt[3] = 0x10;
        pat_pkt[4] = 0x00; // pointer
        let pat_sec: [u8; 16] = [
            0x00, 0xB0, 0x0D, 0x00, 0x01, 0xC1, 0x00, 0x00, 0x00, 0x01, 0xE1, 0x00, 0, 0, 0, 0,
        ];
        pat_pkt[5..5 + pat_sec.len()].copy_from_slice(&pat_sec);

        // Packet 2: PMT (PID 0x0100) -> AVC video on 0x0101, AAC audio on 0x0102
        let mut pmt_pkt = vec![0xFF; 188];
        pmt_pkt[0] = 0x47;
        pmt_pkt[1] = 0x41;
        pmt_pkt[2] = 0x00;
        pmt_pkt[3] = 0x10;
        pmt_pkt[4] = 0x00;
        let pmt_sec: [u8; 26] = [
            0x02, 0xB0, 0x17, 0x00, 0x01, 0xC1, 0x00, 0x00, 0xE1, 0x01, 0xF0, 0x00, //
            0x1B, 0xE1, 0x01, 0xF0, 0x00, // AVC PID 0x101
            0x0F, 0xE1, 0x02, 0xF0, 0x00, // AAC PID 0x102
            0, 0, 0, 0,
        ];
        pmt_pkt[5..5 + pmt_sec.len()].copy_from_slice(&pmt_sec);

        // Packet 3: Video PES (PID 0x0101) carrying Annex-B SPS (1280x720)
        let sps = build_avc_sps(1280, 720);
        let mut pes = vec![0x00, 0x00, 0x01, 0xE0, 0x00, 0x00, 0x80, 0x00, 0x00];
        pes.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        pes.extend_from_slice(&sps);
        let mut vid_pkt = vec![0x00; 188];
        vid_pkt[0] = 0x47;
        vid_pkt[1] = 0x41;
        vid_pkt[2] = 0x01;
        vid_pkt[3] = 0x10;
        vid_pkt[4..4 + pes.len()].copy_from_slice(&pes);

        let mut ts = Vec::with_capacity(188 * 3);
        ts.extend_from_slice(&pat_pkt);
        ts.extend_from_slice(&pmt_pkt);
        ts.extend_from_slice(&vid_pkt);
        std::fs::write(&path, ts).unwrap();

        let info = probe_file(&path).unwrap();
        assert_eq!(info.container, "mpegts");
        assert_eq!(info.width, Some(1280));
        assert_eq!(info.height, Some(720));
        assert!(info.has_audio());
    }
}
