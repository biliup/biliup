//! 分片 MP4：文件开头原样复制第一段的 `ftyp` + `moov`，之后从起始关键帧的 `moof` 起逐个复制
//! `moof` / `mdat`：`mfhd` 的序号重新往下数，各轨 `tfdt` 减去起始关键帧的解码时间（按各轨的
//! timescale 换算）再加上这一段在产物上的起点；`tfhd` 写了绝对 `base_data_offset` 的按产物里的
//! 位置改写。`styp` / `sidx` / `prft` 等其余顶层 box 丢掉。

use super::super::plan::Piece;
use super::{Cut, VideoClock};
use crate::server::workbench::index::fmp4::{
    TrackDefaults, be_u32, be_u64, iter_boxes, parse_moov_info, parse_trun_header,
};
use std::collections::HashMap;
use std::io;

/// `traf` 里要改的位置。
struct Traf {
    track_id: u32,
    /// `tfhd` 里 `base_data_offset` 在 moof 内的偏移。
    base_offset_at: Option<usize>,
    /// `tfdt` 内容在 moof 内的偏移与版本。
    tfdt_at: Option<(usize, u8)>,
    samples: u64,
    duration: u64,
}

fn parse_traf(
    moof: &[u8],
    traf_body: usize,
    traf_end: usize,
    tracks: &HashMap<u32, TrackDefaults>,
) -> io::Result<Traf> {
    let invalid = |msg: &str| io::Error::new(io::ErrorKind::InvalidData, msg.to_string());
    let data = &moof[traf_body..traf_end];
    let mut traf = Traf {
        track_id: 0,
        base_offset_at: None,
        tfdt_at: None,
        samples: 0,
        duration: 0,
    };
    let mut default_duration = 0u32;
    for (kind, at, header, size) in iter_boxes(data) {
        let body = &data[at + header..at + size];
        let body_at = traf_body + at + header;
        match &kind {
            b"tfhd" => {
                let flags = be_u32(body, 0).unwrap_or(0) & 0x00FF_FFFF;
                traf.track_id = be_u32(body, 4).unwrap_or(0);
                default_duration = tracks.get(&traf.track_id).map_or(0, |t| t.default_duration);
                let mut pos = 8;
                if flags & 0x01 != 0 {
                    if body.len() >= pos + 8 {
                        traf.base_offset_at = Some(body_at + pos);
                    }
                    pos += 8;
                }
                if flags & 0x02 != 0 {
                    pos += 4;
                }
                if flags & 0x08 != 0 {
                    default_duration = be_u32(body, pos).unwrap_or(default_duration);
                }
            }
            b"tfdt" => {
                let version = *body.first().ok_or_else(|| invalid("truncated tfdt"))?;
                let need = if version == 1 { 12 } else { 8 };
                if body.len() < need {
                    return Err(invalid("truncated tfdt"));
                }
                traf.tfdt_at = Some((body_at + 4, version));
            }
            b"trun" => {
                let trun = parse_trun_header(body)?;
                if trun.flags & 0x100 == 0 {
                    traf.duration = traf
                        .duration
                        .saturating_add((trun.count as u64).saturating_mul(default_duration as u64));
                } else {
                    for i in 0..trun.count as usize {
                        let duration = be_u32(body, trun.table_start + i * trun.per_sample)
                            .unwrap_or(default_duration);
                        traf.duration = traf.duration.saturating_add(duration as u64);
                    }
                }
                traf.samples = traf.samples.saturating_add(trun.count as u64);
            }
            _ => {}
        }
    }
    Ok(traf)
}

fn read_tfdt(moof: &[u8], at: usize, version: u8) -> Option<u64> {
    if version == 1 {
        be_u64(moof, at)
    } else {
        be_u32(moof, at).map(u64::from)
    }
}

fn write_tfdt(moof: &mut [u8], at: usize, version: u8, value: i128) {
    let value = value.clamp(0, u64::MAX as i128) as u64;
    if version == 1 {
        moof[at..at + 8].copy_from_slice(&value.to_be_bytes());
    } else {
        moof[at..at + 4].copy_from_slice(&(value.min(u32::MAX as u64) as u32).to_be_bytes());
    }
}

fn rescale_u128(value: u128, from: u32, to: u32) -> u128 {
    if from == 0 {
        return 0;
    }
    value.saturating_mul(to as u128) / from as u128
}

#[derive(Debug, Default)]
pub(super) struct Fmp4Cut {
    tracks: HashMap<u32, TrackDefaults>,
    video_id: Option<u32>,
    sequence: u32,
    written: u64,
    src: u64,
    origin_ms: i64,
    /// 这一段起始关键帧的视频解码时间（视频轨单位）。
    raw_origin: Option<u128>,
    video: VideoClock,
}

impl Fmp4Cut {
    fn timescale(&self, track: u32) -> u32 {
        self.tracks.get(&track).map_or(0, |t| t.timescale)
    }

    fn rewrite_moof(&mut self, moof: &mut [u8], src_at: u64) -> io::Result<()> {
        let video_id = self.video_id.unwrap_or(0);
        let video_scale = self.timescale(video_id);
        let mut trafs = Vec::new();
        let moof_header = if be_u32(moof, 0) == Some(1) { 16 } else { 8 };
        let children: Vec<_> = iter_boxes(&moof[moof_header..]).collect();
        for (kind, at, header, size) in children {
            let at = at + moof_header;
            match &kind {
                b"mfhd" if size >= header + 8 => {
                    self.sequence = self.sequence.wrapping_add(1);
                    let pos = at + header + 4;
                    moof[pos..pos + 4].copy_from_slice(&self.sequence.to_be_bytes());
                }
                b"traf" => trafs.push(parse_traf(moof, at + header, at + size, &self.tracks)?),
                _ => {}
            }
        }
        if self.raw_origin.is_none() {
            let first = trafs
                .iter()
                .find(|t| t.track_id == video_id)
                .or(trafs.first());
            if let Some(traf) = first
                && let Some((at, version)) = traf.tfdt_at
                && let Some(raw) = read_tfdt(moof, at, version)
            {
                let scale = self.timescale(traf.track_id);
                self.raw_origin = Some(rescale_u128(raw as u128, scale, video_scale.max(1)));
            }
        }
        let origin = self.raw_origin.unwrap_or(0);
        for traf in &trafs {
            if let Some(at) = traf.base_offset_at
                && let Some(base) = be_u64(moof, at)
            {
                let out = (base as i128 - src_at as i128 + self.written as i128)
                    .clamp(0, u64::MAX as i128) as u64;
                moof[at..at + 8].copy_from_slice(&out.to_be_bytes());
            }
            let Some((at, version)) = traf.tfdt_at else {
                continue;
            };
            let Some(raw) = read_tfdt(moof, at, version) else {
                continue;
            };
            let scale = self.timescale(traf.track_id);
            let origin_units =
                rescale_u128(origin, video_scale.max(1), scale).min(i128::MAX as u128) as i128;
            let shift_units = rescale_u128(self.origin_ms.max(0) as u128, 1000, scale)
                .min(i128::MAX as u128) as i128;
            let out = (raw as i128)
                .saturating_sub(origin_units)
                .saturating_add(shift_units);
            write_tfdt(moof, at, version, out);
            if traf.track_id == video_id && scale > 0 && traf.samples > 0 {
                let end_ticks = (out.max(0) as u128).saturating_add(traf.duration as u128);
                let end_ms = rescale_u128(end_ticks, scale, 1000).min(i64::MAX as u128) as i64;
                let frame = rescale_u128((traf.duration / traf.samples) as u128, scale, 1000)
                    .clamp(1, i64::MAX as u128) as i64;
                self.video.last = Some(end_ms.saturating_sub(frame));
                self.video.frame = Some(frame);
            }
        }
        Ok(())
    }
}

impl Cut for Fmp4Cut {
    fn header(&mut self, region: &[u8], out: &mut Vec<u8>) -> io::Result<()> {
        for (kind, at, header, size) in iter_boxes(region) {
            match &kind {
                b"ftyp" => out.extend_from_slice(&region[at..at + size]),
                b"moov" => {
                    let info = parse_moov_info(&region[at + header..at + size]);
                    self.tracks = info.tracks;
                    self.video_id = info.video_id;
                    out.extend_from_slice(&region[at..at + size]);
                }
                _ => {}
            }
        }
        if self.video_id.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "分片 MP4 的 moov 里没有视频轨",
            ));
        }
        self.written = out.len() as u64;
        Ok(())
    }

    fn begin(&mut self, origin_ms: i64, piece: &Piece) {
        self.origin_ms = origin_ms;
        self.src = piece.from;
        self.raw_origin = None;
    }

    fn process(&mut self, input: &[u8], out: &mut Vec<u8>) -> io::Result<usize> {
        let mut consumed = 0;
        loop {
            let rest = &input[consumed..];
            if rest.len() < 8 {
                break;
            }
            let size32 = be_u32(rest, 0).unwrap_or(0) as u64;
            let size = match size32 {
                1 => match be_u64(rest, 8) {
                    Some(size) => size,
                    None => break,
                },
                0 => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "分片 MP4 里有延伸到文件末尾的 box",
                    ));
                }
                n => n,
            };
            if size < 8 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("MP4 box at offset {} has size {size}", self.src),
                ));
            }
            if (rest.len() as u64) < size {
                break;
            }
            let size = size as usize;
            let kind: [u8; 4] = rest[4..8].try_into().unwrap();
            match &kind {
                b"moof" => {
                    let mut moof = rest[..size].to_vec();
                    self.rewrite_moof(&mut moof, self.src)?;
                    out.extend_from_slice(&moof);
                    self.written += size as u64;
                }
                b"mdat" => {
                    out.extend_from_slice(&rest[..size]);
                    self.written += size as u64;
                }
                _ => {}
            }
            consumed += size;
            self.src += size as u64;
        }
        Ok(consumed)
    }

    fn video(&self) -> VideoClock {
        self.video
    }

    fn finish(&mut self, _total_len: u64, _duration_ms: i64) -> Option<(u64, Vec<u8>)> {
        None
    }
}
