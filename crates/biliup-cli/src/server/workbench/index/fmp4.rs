//! 分片 MP4：逐个顶层 box 读 box 头；`moov` 里找视频轨（`hdlr` = `vide`）的 track_ID、
//! `mdhd` timescale 和 `trex` 默认值，`moof` 里读该轨的 `tfdt` 与 `trun` 首个 sample 的
//! flags / 合成时间偏移。首个 sample 是同步 sample 的 `moof` 就是一个关键帧，`mdat` 整个跳过。
//!
//! rust-srec 的 `mp4` crate 只做 init 段的编解码识别，box 遍历是 crate 私有的，读不到
//! `moof` / `tfdt` / `trun`，所以这里自己写了最小的 box 解析。

use super::{KeyframeIndex, Source, read_at};
use bytes::Bytes;
use std::collections::HashMap;
use std::io::{self, SeekFrom};

/// `moov` / `moof` 超过这个大小就当文件损坏。
const MAX_META_BOX: u64 = 64 * 1024 * 1024;
/// 单个 `trun` 允许的最大样本数（正常分片仅数十至数百帧；防止无每样本表项的畸形 `trun` 令 `count = u32::MAX`）。
pub(in crate::server::workbench) const MAX_TRUN_SAMPLES: u32 = 1_000_000;
const SAMPLE_IS_NON_SYNC: u32 = 0x0001_0000;

struct BoxHeader {
    kind: [u8; 4],
    size: u64,
    header: u64,
}

fn read_box_header(
    reader: &mut impl Source,
    offset: u64,
    file_len: u64,
) -> io::Result<Option<BoxHeader>> {
    if offset + 8 > file_len {
        return Ok(None);
    }
    let mut head = [0u8; 8];
    reader.read_exact(&mut head)?;
    let size32 = u32::from_be_bytes(head[..4].try_into().unwrap()) as u64;
    let kind: [u8; 4] = head[4..].try_into().unwrap();
    let (size, header) = match size32 {
        // 延伸到文件末尾：只有写完的最后一个 box 才会这样，正在写时当作不完整
        0 => return Ok(None),
        1 => {
            if offset + 16 > file_len {
                return Ok(None);
            }
            let mut large = [0u8; 8];
            reader.read_exact(&mut large)?;
            (u64::from_be_bytes(large), 16)
        }
        n => (n, 8),
    };
    // 64 位 largesize 是文件里的原样数据：加上偏移会溢出的必定是坏数据。不拦住的话回绕后的
    // 「末尾」落回前面，扫描器倒退回去重扫，永远停不下来
    let Some(end) = offset.checked_add(size).filter(|_| size >= header) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("MP4 box at offset {offset} has size {size}"),
        ));
    };
    if end > file_len {
        return Ok(None);
    }
    Ok(Some(BoxHeader { kind, size, header }))
}

/// 在一段已读入内存的 box 内容里按顺序遍历子 box：`(类型, 起点, 头长, 总长)`。
pub(in crate::server::workbench) fn iter_boxes(
    data: &[u8],
) -> impl Iterator<Item = ([u8; 4], usize, usize, usize)> + '_ {
    let mut at = 0usize;
    std::iter::from_fn(move || {
        if at + 8 > data.len() {
            return None;
        }
        let size32 = be_u32(data, at)? as usize;
        let kind: [u8; 4] = data[at + 4..at + 8].try_into().ok()?;
        let (size, header) = match size32 {
            0 => (data.len() - at, 8),
            1 => (usize::try_from(be_u64(data, at + 8)?).ok()?, 16),
            n => (n, 8),
        };
        // `at + 8 <= data.len()`，减法不会下溢；不写成 `at + size`：坏数据里的 largesize 会让它溢出
        if size < header || size > data.len() - at {
            return None;
        }
        let start = at;
        at += size;
        Some((kind, start, header, size))
    })
}

/// 在一段已读入内存的 box 内容里按顺序遍历子 box：`(类型, 内容)`。
fn children(data: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    iter_boxes(data).map(|(kind, at, header, size)| (kind, &data[at + header..at + size]))
}

pub(in crate::server::workbench) fn be_u32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

pub(in crate::server::workbench) fn be_u64(data: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(data.get(at..at + 8)?.try_into().ok()?))
}

#[derive(Debug, Clone, Copy, Default)]
pub(in crate::server::workbench) struct TrackDefaults {
    pub timescale: u32,
    pub default_duration: u32,
    pub default_flags: u32,
}

pub(in crate::server::workbench) struct MoovInfo {
    pub fragmented: bool,
    pub tracks: HashMap<u32, TrackDefaults>,
    pub video_id: Option<u32>,
}

/// 解析 `moov` 里的各轨 timescale、`trex` 默认值、视频轨 ID 以及是否存在 `mvex`。
pub(in crate::server::workbench) fn parse_moov_info(moov: &[u8]) -> MoovInfo {
    let mut tracks: HashMap<u32, TrackDefaults> = HashMap::new();
    let mut video_id = None;
    let mut fragmented = false;
    for (kind, body) in children(moov) {
        match &kind {
            b"trak" => {
                let (mut id, mut timescale, mut is_video) = (0, 0, false);
                for (kind, body) in children(body) {
                    match &kind {
                        b"tkhd" => {
                            let pos = if body.first() == Some(&1) { 20 } else { 12 };
                            id = be_u32(body, pos).unwrap_or(0);
                        }
                        b"mdia" => {
                            for (kind, body) in children(body) {
                                match &kind {
                                    b"mdhd" => {
                                        let pos = if body.first() == Some(&1) { 20 } else { 12 };
                                        timescale = be_u32(body, pos).unwrap_or(0);
                                    }
                                    b"hdlr" => is_video = body.get(8..12) == Some(b"vide"),
                                    _ => {}
                                }
                            }
                        }
                        _ => {}
                    }
                }
                tracks.entry(id).or_default().timescale = timescale;
                if is_video && video_id.is_none() {
                    video_id = Some(id);
                }
            }
            b"mvex" => {
                fragmented = true;
                for (kind, body) in children(body) {
                    if &kind == b"trex"
                        && let (Some(id), Some(duration)) = (be_u32(body, 4), be_u32(body, 12))
                    {
                        let entry = tracks.entry(id).or_default();
                        entry.default_duration = duration;
                        if let Some(flags) = be_u32(body, 20) {
                            entry.default_flags = flags;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    MoovInfo {
        fragmented,
        tracks,
        video_id,
    }
}

pub(in crate::server::workbench) struct TrunHeader {
    pub version: u8,
    pub flags: u32,
    pub count: u32,
    pub first_flags: Option<u32>,
    pub table_start: usize,
    pub per_sample: usize,
}

/// 校验并解析 `trun` 头部与每样本表长度，防止畸形 `sample_count` 越界或空转。
pub(in crate::server::workbench) fn parse_trun_header(body: &[u8]) -> io::Result<TrunHeader> {
    let invalid = |msg: &str| io::Error::new(io::ErrorKind::InvalidData, msg.to_string());
    let version = *body.first().ok_or_else(|| invalid("truncated trun"))?;
    let flags = be_u32(body, 0).ok_or_else(|| invalid("truncated trun"))? & 0x00FF_FFFF;
    let count = be_u32(body, 4).ok_or_else(|| invalid("truncated trun"))?;
    if count > MAX_TRUN_SAMPLES {
        return Err(invalid(&format!(
            "MP4 trun sample_count {count} exceeds limit"
        )));
    }
    let mut at = 8usize;
    if flags & 0x01 != 0 {
        at += 4;
    }
    let first_flags = if flags & 0x04 != 0 {
        let v = be_u32(body, at).ok_or_else(|| invalid("truncated trun"))?;
        at += 4;
        Some(v)
    } else {
        None
    };
    if at > body.len() {
        return Err(invalid("truncated trun header"));
    }
    let per_sample = [0x100u32, 0x200, 0x400, 0x800]
        .into_iter()
        .filter(|f| flags & *f != 0)
        .count()
        * 4;
    let table_end = (count as usize)
        .checked_mul(per_sample)
        .and_then(|n| at.checked_add(n))
        .ok_or_else(|| invalid("MP4 trun sample table overflow"))?;
    if table_end > body.len() {
        return Err(invalid("MP4 trun sample_count exceeds box payload"));
    }
    Ok(TrunHeader {
        version,
        flags,
        count,
        first_flags,
        table_start: at,
        per_sample,
    })
}

#[derive(Default)]
struct VideoTrack {
    id: u32,
    timescale: u32,
    default_duration: u32,
    default_flags: u32,
}

/// 从 `moov` 内容里找视频轨。没有 `mvex`（不是分片 MP4）返回 `Unsupported`。
fn parse_moov(moov: &[u8]) -> io::Result<Option<VideoTrack>> {
    let info = parse_moov_info(moov);
    if !info.fragmented {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "不是分片 MP4（moov 里没有 mvex），不建关键帧索引",
        ));
    }
    Ok(info.video_id.map(|id| {
        let d = info.tracks.get(&id).copied().unwrap_or_default();
        VideoTrack {
            id,
            timescale: d.timescale,
            default_duration: d.default_duration,
            default_flags: d.default_flags,
        }
    }))
}

struct Fragment {
    decode_time: u64,
    first_cto: i64,
    first_is_sync: bool,
    duration: u64,
}

/// 从 `moof` 内容里取视频轨那个 `traf` 的时间与首帧信息。
fn parse_moof(moof: &[u8], track: &VideoTrack) -> io::Result<Option<Fragment>> {
    let invalid = |msg: &str| io::Error::new(io::ErrorKind::InvalidData, msg.to_string());
    for (kind, traf) in children(moof) {
        if &kind != b"traf" {
            continue;
        }
        let mut track_id = 0;
        let mut default_duration = track.default_duration;
        let mut default_flags = track.default_flags;
        let mut decode_time = None;
        let mut first_flags = None;
        let mut first_cto = 0i64;
        let mut duration = 0u64;
        for (kind, body) in children(traf) {
            match &kind {
                b"tfhd" => {
                    let Some(raw_flags) = be_u32(body, 0) else {
                        return Ok(None);
                    };
                    let flags = raw_flags & 0x00FF_FFFF;
                    let Some(id) = be_u32(body, 4) else {
                        return Ok(None);
                    };
                    track_id = id;
                    let mut at = 8;
                    if flags & 0x01 != 0 {
                        at += 8;
                    }
                    if flags & 0x02 != 0 {
                        at += 4;
                    }
                    if flags & 0x08 != 0 {
                        let Some(v) = be_u32(body, at) else {
                            return Ok(None);
                        };
                        default_duration = v;
                        at += 4;
                    }
                    if flags & 0x10 != 0 {
                        at += 4;
                    }
                    if flags & 0x20 != 0 {
                        let Some(v) = be_u32(body, at) else {
                            return Ok(None);
                        };
                        default_flags = v;
                    }
                }
                b"tfdt" => {
                    decode_time = if body.first() == Some(&1) {
                        be_u64(body, 4)
                    } else {
                        be_u32(body, 4).map(u64::from)
                    };
                }
                b"trun" => {
                    let trun = parse_trun_header(body)?;
                    let mut at = trun.table_start;
                    let flags = trun.flags;
                    let count = trun.count;
                    if trun.per_sample == 0 {
                        if count > 0 && first_flags.is_none() {
                            first_flags = Some(trun.first_flags.unwrap_or(default_flags));
                            first_cto = 0;
                        }
                        duration = duration
                            .saturating_add((count as u64).saturating_mul(default_duration as u64));
                    } else {
                        for i in 0..count {
                            let mut sample_duration = default_duration;
                            let mut sample_flags = None;
                            let mut cto = 0i64;
                            if flags & 0x100 != 0 {
                                sample_duration =
                                    be_u32(body, at).ok_or_else(|| invalid("truncated trun"))?;
                                at += 4;
                            }
                            if flags & 0x200 != 0 {
                                at += 4;
                            }
                            if flags & 0x400 != 0 {
                                sample_flags = Some(
                                    be_u32(body, at).ok_or_else(|| invalid("truncated trun"))?,
                                );
                                at += 4;
                            }
                            if flags & 0x800 != 0 {
                                let raw =
                                    be_u32(body, at).ok_or_else(|| invalid("truncated trun"))?;
                                cto = if trun.version == 0 {
                                    raw as i64
                                } else {
                                    raw as i32 as i64
                                };
                                at += 4;
                            }
                            if i == 0 && first_flags.is_none() {
                                first_flags = Some(
                                    trun.first_flags.or(sample_flags).unwrap_or(default_flags),
                                );
                                first_cto = cto;
                            }
                            duration = duration.saturating_add(sample_duration as u64);
                        }
                    }
                }
                _ => {}
            }
        }
        if track_id != track.id {
            continue;
        }
        let Some(decode_time) = decode_time else {
            return Ok(None);
        };
        return Ok(Some(Fragment {
            decode_time,
            first_cto,
            first_is_sync: first_flags.is_some_and(|f| f & SAMPLE_IS_NON_SYNC == 0),
            duration,
        }));
    }
    Ok(None)
}

fn read_body(reader: &mut impl Source, header: &BoxHeader) -> io::Result<Bytes> {
    let len = header.size - header.header;
    if len > MAX_META_BOX {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("MP4 box {:?} too large: {len}", header.kind),
        ));
    }
    reader.read_bytes(len as usize)
}

/// 从 `index.scanned_upto` 扫到文件末尾最后一个完整的顶层 box。
pub(super) fn scan(
    reader: &mut impl Source,
    file_len: u64,
    index: &mut KeyframeIndex,
) -> io::Result<()> {
    let mut offset = index.scanned_upto;
    let mut track = VideoTrack {
        id: index.track.id,
        timescale: index.timescale,
        default_duration: index.track.aux,
        default_flags: index.track.default_flags,
    };
    reader.seek(SeekFrom::Start(offset))?;
    while let Some(header) = read_box_header(reader, offset, file_len)? {
        let mut consumed = false;
        match &header.kind {
            b"moov" => {
                consumed = true;
                let body = read_body(reader, &header)?;
                if let Some(video) = parse_moov(&body)? {
                    track = video;
                    index.track.id = track.id;
                    index.track.aux = track.default_duration;
                    index.track.default_flags = track.default_flags;
                    index.timescale = track.timescale;
                }
            }
            b"moof" => {
                index.finalize_header(offset);
                consumed = true;
                let body = read_body(reader, &header)?;
                if track.id != 0
                    && track.timescale != 0
                    && let Some(fragment) = parse_moof(&body, &track)?
                {
                    let start = (fragment.decode_time as i128 + fragment.first_cto as i128)
                        .clamp(0, u64::MAX as i128) as u64;
                    if fragment.first_is_sync {
                        index.push_keyframe(start as i64, offset);
                    }
                    let end = fragment.decode_time.saturating_add(fragment.duration);
                    index.observe_media(end as i64);
                }
            }
            _ => {}
        }
        if !consumed {
            reader.skip((header.size - header.header) as i64)?;
        }
        offset += header.size;
        index.scanned_upto = offset;
    }
    Ok(())
}

/// `offset` 处是不是一个完整的 `moof`。
pub(super) fn is_moof_at(reader: &mut impl Source, offset: u64, file_len: u64) -> bool {
    let mut head = [0u8; 8];
    if offset + 8 > file_len || read_at(reader, offset, &mut head).is_err() {
        return false;
    }
    &head[4..] == b"moof"
}
