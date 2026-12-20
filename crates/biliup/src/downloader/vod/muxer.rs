use super::types::{VodError, VodResult};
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
/// (`ftyp`, `styp`, `moov`, `sidx`, or `moof`).
pub fn is_isobmff_file(path: &Path) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut header = [0u8; 8];
    if file.read_exact(&mut header).is_err() {
        return false;
    }
    let size = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
    let box_type = &header[4..8];
    let size_ok = size == 0 || size == 1 || size >= 8;
    let type_ok = matches!(box_type, b"ftyp" | b"styp" | b"moov" | b"sidx" | b"moof");
    size_ok && type_ok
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

    let video_scan = scan_top_level(&mut video_file, video_len, "视频")?;
    let audio_scan = scan_top_level(&mut audio_file, audio_len, "音频")?;

    let video_moov_loc = video_scan
        .moov
        .ok_or_else(|| VodError::Mux("视频文件缺少 moov box".into()))?;
    let audio_moov_loc = audio_scan
        .moov
        .ok_or_else(|| VodError::Mux("音频文件缺少 moov box".into()))?;

    let video_moov = read_box_payload(&mut video_file, video_moov_loc, MAX_METADATA_BOX_BYTES, "视频 moov")?;
    let audio_moov = read_box_payload(&mut audio_file, audio_moov_loc, MAX_METADATA_BOX_BYTES, "音频 moov")?;

    let video_ftyp = match video_scan.ftyp {
        Some(loc) => Some(read_box_payload(&mut video_file, loc, 1024 * 1024, "视频 ftyp")?),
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
                &video_moov,
                &audio_moov,
                &video_scan.fragments,
                &audio_scan.fragments,
                &mut writer,
            )?;
        } else {
            mux_progressive(
                &mut video_file,
                &mut audio_file,
                video_ftyp.as_deref(),
                &video_moov,
                &audio_moov,
                &video_scan.mdats,
                &audio_scan.mdats,
                &mut writer,
            )?;
        }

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

#[derive(Debug, Clone, Copy)]
struct FragmentLoc {
    moof: BoxLoc,
    mdat: BoxLoc,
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

fn scan_top_level(file: &mut File, file_len: u64, label: &str) -> VodResult<TopLevelScan> {
    if file_len == 0 {
        return Err(VodError::Mux(format!("{label}文件为空")));
    }
    let mut scan = TopLevelScan::default();
    let mut offset = 0u64;
    let mut pending_moof: Option<BoxLoc> = None;

    while let Some((box_type, loc)) = read_box_header(file, offset, file_len)? {
        match &box_type {
            b"ftyp" => {
                if scan.ftyp.is_none() {
                    scan.ftyp = Some(loc);
                }
            }
            b"moov" => {
                if scan.moov.is_none() {
                    scan.moov = Some(loc);
                }
            }
            b"moof" => {
                if pending_moof.is_some() {
                    return Err(VodError::Mux(format!(
                        "{label}文件中存在连续 moof box 而缺少对应 mdat box"
                    )));
                }
                pending_moof = Some(loc);
            }
            b"mdat" => {
                if let Some(moof) = pending_moof.take() {
                    scan.fragments.push(FragmentLoc { moof, mdat: loc });
                } else {
                    scan.mdats.push(loc);
                }
            }
            _ => {
                // Ignore sidx, styp, free, skip, prft, emsg, uuid, pdin, meta, etc.
            }
        }
        offset = loc
            .offset
            .checked_add(loc.total_size)
            .ok_or_else(|| VodError::Mux(format!("{label}文件偏移溢出")))?;
    }

    if pending_moof.is_some() {
        return Err(VodError::Mux(format!(
            "{label}文件末尾的 moof box 缺少对应 mdat box"
        )));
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
) -> VodResult<()> {
    src.seek(SeekFrom::Start(src_offset))
        .map_err(|e| VodError::Mux(format!("读取源 mdat 寻址失败: {e}")))?;
    let mut remaining = len;
    while remaining > 0 {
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

fn build_combined_ftyp(video_ftyp: Option<&[u8]>, fragmented: bool) -> VodResult<Vec<u8>> {
    let mut major_brand = *b"isom";
    let mut minor_version = 0x200u32;
    let mut brands: Vec<[u8; 4]> = Vec::new();

    if let Some(ftyp) = video_ftyp
        && ftyp.len() >= 8
    {
        major_brand.copy_from_slice(&ftyp[0..4]);
        minor_version = read_u32_be(ftyp, 4)?;
        let mut i = 8;
        while i + 4 <= ftyp.len() {
            let b = [ftyp[i], ftyp[i + 1], ftyp[i + 2], ftyp[i + 3]];
            if !brands.contains(&b) {
                brands.push(b);
            }
            i += 4;
        }
    }

    if !brands.contains(&major_brand) {
        brands.insert(0, major_brand);
    }

    let required: &[[u8; 4]] = if fragmented {
        &[*b"isom", *b"iso5", *b"mp41", *b"dash"]
    } else {
        &[*b"isom", *b"iso2", *b"mp41"]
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

fn parse_mvhd_timing(mvhd: &[u8]) -> VodResult<(u32, u64)> {
    if mvhd.is_empty() {
        return Err(VodError::Mux("空的 mvhd box".into()));
    }
    match mvhd[0] {
        0 => {
            if mvhd.len() < 100 {
                return Err(VodError::Mux(format!("mvhd v0 长度不足: {}", mvhd.len())));
            }
            Ok((read_u32_be(mvhd, 12)?, u64::from(read_u32_be(mvhd, 16)?)))
        }
        1 => {
            if mvhd.len() < 112 {
                return Err(VodError::Mux(format!("mvhd v1 长度不足: {}", mvhd.len())));
            }
            Ok((read_u32_be(mvhd, 20)?, read_u64_be(mvhd, 24)?))
        }
        v => Err(VodError::Mux(format!("不支持的 mvhd 版本 {v}"))),
    }
}

fn scale_duration(duration: u64, from_timescale: u32, to_timescale: u32) -> u64 {
    if from_timescale == 0 || to_timescale == 0 || duration == 0 {
        return 0;
    }
    let scaled = (u128::from(duration) * u128::from(to_timescale)) / u128::from(from_timescale);
    scaled.min(u64::MAX as u128) as u64
}

fn build_combined_mvhd(video_mvhd: &[u8], audio_mvhd: &[u8]) -> VodResult<Vec<u8>> {
    let (vid_ts, vid_dur) = parse_mvhd_timing(video_mvhd)?;
    let (aud_ts, aud_dur) = parse_mvhd_timing(audio_mvhd)?;
    let aud_in_vid_ts = scale_duration(aud_dur, aud_ts, vid_ts);
    let max_dur = vid_dur.max(aud_in_vid_ts);

    let mut payload = if video_mvhd[0] == 0 && max_dur > u32::MAX as u64 {
        // Upgrade mvhd v0 -> v1 to avoid truncating duration > 2^32 - 1.
        let mut up = Vec::with_capacity(video_mvhd.len() + 12);
        up.push(1u8); // version 1
        up.extend_from_slice(&video_mvhd[1..4]); // flags
        up.extend_from_slice(&u64::from(read_u32_be(video_mvhd, 4)?).to_be_bytes()); // creation_time
        up.extend_from_slice(&u64::from(read_u32_be(video_mvhd, 8)?).to_be_bytes()); // modification_time
        up.extend_from_slice(&vid_ts.to_be_bytes()); // timescale
        up.extend_from_slice(&max_dur.to_be_bytes()); // duration
        up.extend_from_slice(&video_mvhd[20..]); // rate .. next_track_ID
        up
    } else {
        let mut copy = video_mvhd.to_vec();
        if copy[0] == 0 {
            write_u32_be(&mut copy, 16, max_dur as u32)?;
        } else {
            write_u64_be(&mut copy, 24, max_dur)?;
        }
        copy
    };

    let next_id_off = payload
        .len()
        .checked_sub(4)
        .ok_or_else(|| VodError::Mux("mvhd 长度非法".into()))?;
    write_u32_be(&mut payload, next_id_off, 3)?;
    make_box(*b"mvhd", &payload)
}

fn rewrite_tkhd_track_id(trak_payload: &[u8], new_track_id: u32) -> VodResult<Vec<u8>> {
    let children = iter_boxes(trak_payload)?;
    let mut out = Vec::with_capacity(trak_payload.len());
    let mut found_tkhd = false;
    for b in children {
        if &b.box_type == b"tkhd" {
            let mut p = b.payload(trak_payload).to_vec();
            if p.is_empty() {
                return Err(VodError::Mux("空的 tkhd box".into()));
            }
            match p[0] {
                0 => write_u32_be(&mut p, 12, new_track_id)?,
                1 => write_u32_be(&mut p, 20, new_track_id)?,
                v => return Err(VodError::Mux(format!("不支持的 tkhd 版本 {v}"))),
            }
            out.extend_from_slice(&make_box(*b"tkhd", &p)?);
            found_tkhd = true;
        } else {
            out.extend_from_slice(b.raw(trak_payload));
        }
    }
    if !found_tkhd {
        return Err(VodError::Mux("trak 缺少 tkhd box".into()));
    }
    Ok(out)
}

fn parse_mehd_duration(mvex_payload: &[u8]) -> Option<u64> {
    let children = iter_boxes(mvex_payload).ok()?;
    let mehd = children.into_iter().find(|b| &b.box_type == b"mehd")?;
    let p = mehd.payload(mvex_payload);
    match p.first()? {
        0 => read_u32_be(p, 4).ok().map(u64::from),
        1 => read_u64_be(p, 4).ok(),
        _ => None,
    }
}

fn extract_and_rewrite_trex(mvex_payload: Option<&[u8]>, orig_track_id: u32, new_track_id: u32) -> VodResult<Vec<u8>> {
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

fn build_combined_mvex(
    video_mvex: Option<&[u8]>,
    audio_mvex: Option<&[u8]>,
    video_mvhd: &[u8],
    audio_mvhd: &[u8],
    orig_vid_id: u32,
    orig_aud_id: u32,
) -> VodResult<Vec<u8>> {
    let mut payload = Vec::new();
    let (vid_ts, _) = parse_mvhd_timing(video_mvhd)?;
    let (aud_ts, _) = parse_mvhd_timing(audio_mvhd)?;

    let vid_mehd = video_mvex.and_then(parse_mehd_duration);
    let aud_mehd = audio_mvex.and_then(parse_mehd_duration);
    if vid_mehd.is_some() || aud_mehd.is_some() {
        let v_dur = vid_mehd.unwrap_or(0);
        let a_dur = scale_duration(aud_mehd.unwrap_or(0), aud_ts, vid_ts);
        let max_mehd = v_dur.max(a_dur);
        let mehd_box = if max_mehd <= u32::MAX as u64 {
            let mut p = [0u8; 8];
            p[0] = 0;
            p[4..8].copy_from_slice(&(max_mehd as u32).to_be_bytes());
            make_box(*b"mehd", &p)?
        } else {
            let mut p = [0u8; 12];
            p[0] = 1;
            p[4..12].copy_from_slice(&max_mehd.to_be_bytes());
            make_box(*b"mehd", &p)?
        };
        payload.extend_from_slice(&mehd_box);
    }

    payload.extend_from_slice(&extract_and_rewrite_trex(video_mvex, orig_vid_id, 1)?);
    payload.extend_from_slice(&extract_and_rewrite_trex(audio_mvex, orig_aud_id, 2)?);
    make_box(*b"mvex", &payload)
}

#[derive(Debug)]
struct FragmentItem {
    is_audio: bool,
    orig_index: usize,
    decode_time_secs: Option<f64>,
    loc: FragmentLoc,
}

fn read_moof_tfdt(moof_payload: &[u8]) -> Option<u64> {
    let children = iter_boxes(moof_payload).ok()?;
    let traf = children.into_iter().find(|b| &b.box_type == b"traf")?;
    let traf_payload = traf.payload(moof_payload);
    let traf_children = iter_boxes(traf_payload).ok()?;
    let tfdt = traf_children.into_iter().find(|b| &b.box_type == b"tfdt")?;
    let p = tfdt.payload(traf_payload);
    match p.first()? {
        0 => read_u32_be(p, 4).ok().map(u64::from),
        1 => read_u64_be(p, 4).ok(),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn mux_fragmented(
    video_file: &mut File,
    audio_file: &mut File,
    video_ftyp: Option<&[u8]>,
    video_moov: &[u8],
    audio_moov: &[u8],
    video_frags: &[FragmentLoc],
    audio_frags: &[FragmentLoc],
    writer: &mut impl Write,
) -> VodResult<()> {
    let v_parsed = parse_moov(video_moov, "视频")?;
    let a_parsed = parse_moov(audio_moov, "音频")?;

    let v_trak = pick_trak(&v_parsed.traks, *b"vide");
    let a_trak = pick_trak(&a_parsed.traks, *b"soun");

    let orig_vid_id = extract_trak_id(v_trak)?;
    let orig_aud_id = extract_trak_id(a_trak)?;

    let v_timescale = extract_mdhd_timescale(v_trak).unwrap_or(0);
    let a_timescale = extract_mdhd_timescale(a_trak).unwrap_or(0);

    let ftyp_box = build_combined_ftyp(video_ftyp, true)?;
    let mvhd_box = build_combined_mvhd(v_parsed.mvhd, a_parsed.mvhd)?;
    let v_trak_box = make_box(*b"trak", &rewrite_tkhd_track_id(v_trak, 1)?)?;
    let a_trak_box = make_box(*b"trak", &rewrite_tkhd_track_id(a_trak, 2)?)?;
    let mvex_box = build_combined_mvex(
        v_parsed.mvex,
        a_parsed.mvex,
        v_parsed.mvhd,
        a_parsed.mvhd,
        orig_vid_id,
        orig_aud_id,
    )?;

    let mut moov_payload =
        Vec::with_capacity(mvhd_box.len() + v_trak_box.len() + a_trak_box.len() + mvex_box.len());
    moov_payload.extend_from_slice(&mvhd_box);
    moov_payload.extend_from_slice(&v_trak_box);
    moov_payload.extend_from_slice(&a_trak_box);
    moov_payload.extend_from_slice(&mvex_box);
    let moov_box = make_box(*b"moov", &moov_payload)?;

    writer
        .write_all(&ftyp_box)
        .map_err(|e| VodError::Mux(format!("写入 ftyp 失败: {e}")))?;
    writer
        .write_all(&moov_box)
        .map_err(|e| VodError::Mux(format!("写入 moov 失败: {e}")))?;

    let mut current_offset = (ftyp_box.len() as u64)
        .checked_add(moov_box.len() as u64)
        .ok_or_else(|| VodError::Mux("输出文件偏移溢出".into()))?;

    // Collect fragment decode times for interleaving.
    let mut items = Vec::with_capacity(video_frags.len() + audio_frags.len());
    let mut all_have_tfdt = true;

    for (idx, loc) in video_frags.iter().copied().enumerate() {
        let moof_payload = read_box_payload(video_file, loc.moof, MAX_MOOF_BOX_BYTES, "视频 moof")?;
        let dts = read_moof_tfdt(&moof_payload).and_then(|t| {
            if v_timescale > 0 {
                Some(t as f64 / v_timescale as f64)
            } else {
                None
            }
        });
        if dts.is_none() {
            all_have_tfdt = false;
        }
        items.push(FragmentItem {
            is_audio: false,
            orig_index: idx,
            decode_time_secs: dts,
            loc,
        });
    }

    for (idx, loc) in audio_frags.iter().copied().enumerate() {
        let moof_payload = read_box_payload(audio_file, loc.moof, MAX_MOOF_BOX_BYTES, "音频 moof")?;
        let dts = read_moof_tfdt(&moof_payload).and_then(|t| {
            if a_timescale > 0 {
                Some(t as f64 / a_timescale as f64)
            } else {
                None
            }
        });
        if dts.is_none() {
            all_have_tfdt = false;
        }
        items.push(FragmentItem {
            is_audio: true,
            orig_index: idx,
            decode_time_secs: dts,
            loc,
        });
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

    let mut copy_buf = vec![0u8; COPY_BUF_SIZE];
    for (seq_idx, item) in ordered_items.into_iter().enumerate() {
        let seq_number = u32::try_from(seq_idx + 1)
            .map_err(|_| VodError::Mux("fragment sequence_number 溢出".into()))?;
        let new_track_id = if item.is_audio { 2u32 } else { 1u32 };
        let src_file = if item.is_audio {
            &mut *audio_file
        } else {
            &mut *video_file
        };
        let label = if item.is_audio { "音频 moof" } else { "视频 moof" };

        let moof_payload = read_box_payload(src_file, item.loc.moof, MAX_MOOF_BOX_BYTES, label)?;
        let new_mdat_header_size = box_header_size_for_payload(item.loc.mdat.payload_size)?;
        let new_moof_box = rewrite_moof(
            &moof_payload,
            item.loc,
            current_offset,
            new_mdat_header_size,
            seq_number,
            new_track_id,
        )?;

        writer
            .write_all(&new_moof_box)
            .map_err(|e| VodError::Mux(format!("写入 moof 失败: {e}")))?;
        write_box_header(writer, *b"mdat", item.loc.mdat.payload_size)?;
        copy_range(
            src_file,
            item.loc.mdat.payload_offset,
            item.loc.mdat.payload_size,
            writer,
            &mut copy_buf,
        )?;

        current_offset = current_offset
            .checked_add(new_moof_box.len() as u64)
            .and_then(|o| o.checked_add(new_mdat_header_size))
            .and_then(|o| o.checked_add(item.loc.mdat.payload_size))
            .ok_or_else(|| VodError::Mux("输出 fMP4 偏移溢出".into()))?;
    }

    Ok(())
}

fn rewrite_moof(
    moof_payload: &[u8],
    orig_loc: FragmentLoc,
    new_moof_offset: u64,
    new_mdat_header_size: u64,
    seq_number: u32,
    new_track_id: u32,
) -> VodResult<Vec<u8>> {
    let children = iter_boxes(moof_payload)?;
    let mut new_moof_payload = Vec::with_capacity(moof_payload.len());
    let mut traf_entries: Vec<(Vec<u8>, Option<u64>, bool)> = Vec::new();
    let mut pieces: Vec<MoofPiece> = Vec::with_capacity(children.len());

    enum MoofPiece {
        Raw(Vec<u8>),
        Traf(usize),
    }

    for b in children {
        match &b.box_type {
            b"mfhd" => {
                let mut p = b.payload(moof_payload).to_vec();
                if p.len() < 8 {
                    return Err(VodError::Mux(format!("mfhd 长度不足: {}", p.len())));
                }
                write_u32_be(&mut p, 4, seq_number)?;
                pieces.push(MoofPiece::Raw(make_box(*b"mfhd", &p)?));
            }
            b"traf" => {
                let idx = traf_entries.len();
                let (traf_payload, orig_bdo, had_bdo_field) =
                    rewrite_traf_pass1(b.payload(moof_payload), orig_loc.moof.offset, new_track_id)?;
                traf_entries.push((traf_payload, orig_bdo, had_bdo_field));
                pieces.push(MoofPiece::Traf(idx));
            }
            _ => {
                pieces.push(MoofPiece::Raw(b.raw(moof_payload).to_vec()));
            }
        }
    }

    // Compute exact new moof payload size (pass 2 only updates fixed-width integers in place).
    let mut payload_size = 0u64;
    for piece in &pieces {
        match piece {
            MoofPiece::Raw(raw) => payload_size += raw.len() as u64,
            MoofPiece::Traf(idx) => {
                let tp_len = traf_entries[*idx].0.len() as u64;
                payload_size += box_header_size_for_payload(tp_len)? + tp_len;
            }
        }
    }
    let new_moof_header_size = box_header_size_for_payload(payload_size)?;
    let new_moof_size = new_moof_header_size
        .checked_add(payload_size)
        .ok_or_else(|| VodError::Mux("new moof size overflow".into()))?;
    let new_mdat_payload_offset = new_moof_offset
        .checked_add(new_moof_size)
        .and_then(|o| o.checked_add(new_mdat_header_size))
        .ok_or_else(|| VodError::Mux("new mdat payload offset overflow".into()))?;

    // Pass 2: patch trun.data_offset (or tfhd.base_data_offset if kept).
    for (traf_payload, orig_base_offset, kept_bdo_field) in &mut traf_entries {
        rewrite_traf_pass2(
            traf_payload,
            orig_loc,
            *orig_base_offset,
            *kept_bdo_field,
            new_moof_offset,
            new_moof_size,
            new_mdat_header_size,
            new_mdat_payload_offset,
        )?;
    }

    for piece in pieces {
        match piece {
            MoofPiece::Raw(raw) => new_moof_payload.extend_from_slice(&raw),
            MoofPiece::Traf(idx) => {
                new_moof_payload.extend_from_slice(&make_box(*b"traf", &traf_entries[idx].0)?);
            }
        }
    }

    make_box(*b"moof", &new_moof_payload)
}

/// First pass over `traf`:
/// - Updates `tfhd.track_ID`.
/// - Determines original `base_data_offset` (if `0x000001` was set).
/// - If ANY `trun` has `data_offset_present` (`0x000001`), strips `tfhd`'s `base_data_offset`
///   field and sets `default-base-is-moof` (`0x020000`) so offsets remain self-contained and valid
///   after interleaving.
/// - Otherwise (no `trun.data_offset`), retains `tfhd`'s `base_data_offset` field so pass 2 can
///   relocate it to the new `mdat` position.
fn rewrite_traf_pass1(
    traf_payload: &[u8],
    orig_moof_offset: u64,
    new_track_id: u32,
) -> VodResult<(Vec<u8>, Option<u64>, bool)> {
    let children = iter_boxes(traf_payload)?;
    let has_any_trun_data_offset = children.iter().any(|b| {
        if &b.box_type != b"trun" {
            return false;
        }
        let p = b.payload(traf_payload);
        if p.len() < 4 {
            return false;
        }
        let flags = u32::from_be_bytes([0, p[1], p[2], p[3]]);
        (flags & 0x000001) != 0
    });

    let mut out = Vec::with_capacity(traf_payload.len());
    let mut orig_base_data_offset = None;
    let mut kept_bdo_field = false;

    for b in children {
        if &b.box_type == b"tfhd" {
            let p = b.payload(traf_payload);
            if p.len() < 8 {
                return Err(VodError::Mux(format!("tfhd 长度不足: {}", p.len())));
            }
            let version = p[0];
            let orig_flags = u32::from_be_bytes([0, p[1], p[2], p[3]]);
            let has_bdo = (orig_flags & 0x000001) != 0;

            if has_bdo {
                if p.len() < 16 {
                    return Err(VodError::Mux("tfhd base_data_offset 截断".into()));
                }
                orig_base_data_offset = Some(read_u64_be(p, 8)?);
                if has_any_trun_data_offset {
                    // Strip base_data_offset (8 bytes) and mark default-base-is-moof (0x020000).
                    let new_flags = (orig_flags & !0x000001) | 0x020000;
                    let mut new_tfhd = Vec::with_capacity(p.len() - 8);
                    new_tfhd.push(version);
                    new_tfhd.extend_from_slice(&new_flags.to_be_bytes()[1..4]);
                    new_tfhd.extend_from_slice(&new_track_id.to_be_bytes());
                    new_tfhd.extend_from_slice(&p[16..]);
                    out.extend_from_slice(&make_box(*b"tfhd", &new_tfhd)?);
                } else {
                    // Keep base_data_offset field; pass 2 updates it to the new file position.
                    let mut new_tfhd = p.to_vec();
                    write_u32_be(&mut new_tfhd, 4, new_track_id)?;
                    out.extend_from_slice(&make_box(*b"tfhd", &new_tfhd)?);
                    kept_bdo_field = true;
                }
            } else {
                orig_base_data_offset = Some(orig_moof_offset);
                let mut new_tfhd = p.to_vec();
                write_u32_be(&mut new_tfhd, 4, new_track_id)?;
                if has_any_trun_data_offset && (orig_flags & 0x020000) == 0 {
                    let new_flags = orig_flags | 0x020000;
                    new_tfhd[1..4].copy_from_slice(&new_flags.to_be_bytes()[1..4]);
                }
                out.extend_from_slice(&make_box(*b"tfhd", &new_tfhd)?);
            }
        } else {
            out.extend_from_slice(b.raw(traf_payload));
        }
    }

    Ok((out, orig_base_data_offset, kept_bdo_field))
}

#[allow(clippy::too_many_arguments)]
fn rewrite_traf_pass2(
    traf_payload: &mut [u8],
    orig_loc: FragmentLoc,
    orig_base_offset: Option<u64>,
    kept_bdo_field: bool,
    new_moof_offset: u64,
    new_moof_size: u64,
    new_mdat_header_size: u64,
    new_mdat_payload_offset: u64,
) -> VodResult<()> {
    let children = iter_boxes(traf_payload)?;
    let orig_base = orig_base_offset.unwrap_or(orig_loc.moof.offset);

    for b in children {
        let payload_start = b.start + b.header_len;
        let payload_end = b.end;
        let p = &mut traf_payload[payload_start..payload_end];

        if &b.box_type == b"tfhd" && kept_bdo_field {
            if p.len() < 16 {
                return Err(VodError::Mux("tfhd base_data_offset 截断".into()));
            }
            let delta = i128::from(orig_base) - i128::from(orig_loc.mdat.payload_offset);
            let new_bdo = i128::from(new_mdat_payload_offset) + delta;
            let new_bdo_u64 = u64::try_from(new_bdo)
                .map_err(|_| VodError::Mux(format!("重写 base_data_offset 越界: {new_bdo}")))?;
            write_u64_be(p, 8, new_bdo_u64)?;
        } else if &b.box_type == b"trun" {
            if p.len() < 8 {
                return Err(VodError::Mux(format!("trun 长度不足: {}", p.len())));
            }
            let flags = u32::from_be_bytes([0, p[1], p[2], p[3]]);
            if (flags & 0x000001) != 0 {
                if p.len() < 12 {
                    return Err(VodError::Mux("trun data_offset 截断".into()));
                }
                let orig_data_offset = read_i32_be(p, 8)?;
                let orig_data_abs = i128::from(orig_base) + i128::from(orig_data_offset);
                let delta_in_mdat = orig_data_abs - i128::from(orig_loc.mdat.payload_offset);
                let new_data_offset = if kept_bdo_field {
                    // Relative to updated base_data_offset.
                    let orig_rel = orig_data_offset;
                    i128::from(orig_rel)
                } else {
                    // Relative to new_moof_offset (default-base-is-moof).
                    let _ = new_moof_offset;
                    i128::from(new_moof_size) + i128::from(new_mdat_header_size) + delta_in_mdat
                };
                let new_data_offset_i32 = i32::try_from(new_data_offset).map_err(|_| {
                    VodError::Mux(format!("trun data_offset 超出 i32 范围: {new_data_offset}"))
                })?;
                write_i32_be(p, 8, new_data_offset_i32)?;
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
    video_moov: &[u8],
    audio_moov: &[u8],
    video_mdats: &[BoxLoc],
    audio_mdats: &[BoxLoc],
    writer: &mut impl Write,
) -> VodResult<()> {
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

    let ftyp_box = build_combined_ftyp(video_ftyp, false)?;
    let mvhd_box = build_combined_mvhd(v_parsed.mvhd, a_parsed.mvhd)?;
    let v_trak_id_patched = rewrite_tkhd_track_id(v_trak, 1)?;
    let a_trak_id_patched = rewrite_tkhd_track_id(a_trak, 2)?;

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
        copy_range(video_file, m.payload_offset, m.payload_size, writer, &mut copy_buf)?;
    }

    write_box_header(writer, *b"mdat", audio_total_payload)?;
    for m in audio_mdats {
        copy_range(audio_file, m.payload_offset, m.payload_size, writer, &mut copy_buf)?;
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

        // Verify 4 interleaved fragments: V0 (0s), A0 (1s), V1 (2s), A1 (3s)
        let expected: &[(u32, u32, &[u8])] = &[
            (1, 1, b"VIDEO_FRAG_0"),
            (2, 2, b"AUDIO_FRAG_0"),
            (3, 1, b"VIDEO_FRAG_1"),
            (4, 2, b"AUDIO_FRAG_1"),
        ];
        assert_eq!(top.len(), 2 + expected.len() * 2);

        for (i, (exp_seq, exp_tid, exp_data)) in expected.iter().enumerate() {
            let moof = &top[2 + i * 2];
            let mdat = &top[2 + i * 2 + 1];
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
}
