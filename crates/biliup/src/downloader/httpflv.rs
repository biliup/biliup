use crate::downloader::flv_parser::{
    AACPacketType, FrameType, SoundFormat, TagData, TagHeader, TagType, aac_audio_packet_header,
    script_data, tag_data, tag_header,
};
use crate::downloader::flv_writer::{FlvFile, FlvTag, TagDataHeader};
use crate::downloader::preview::{self, ChunkKind, PreviewSink};
use crate::downloader::util::{LifecycleFile, Segmentable};
use bytes::{Buf, BufMut, Bytes, BytesMut};
use nom::{Err, IResult};
use reqwest::Response;

use std::time::Duration;
use tokio::time::timeout;
use tracing::{info, warn};

/// 下载 FLV 流并按关键帧分段落盘。
///
/// `preview` 为直播预览的写入端：每个写盘的 tag 顺带旁路一份给它，`None` 则不旁路。
pub async fn download(
    connection: Connection,
    file: LifecycleFile<'_>,
    segment: Segmentable,
    preview: Option<PreviewSink>,
) {
    if let Err(e) = download_with_result(connection, file, segment, preview).await {
        warn!("{e}");
    }
}

/// 同 [`download`]，但在拉流或解析失败时把错误返回给调用方。
pub async fn download_with_result(
    connection: Connection,
    file: LifecycleFile<'_>,
    segment: Segmentable,
    preview: Option<PreviewSink>,
) -> crate::downloader::error::Result<()> {
    let file_name = file.file_name.clone();
    parse_flv(connection, file, segment, preview).await?;
    info!("Done... {}", file_name);
    Ok(())
}

/// 同 [`download`]，但把错误返回给调用方，而不是只打一条 `warn` 日志。
pub async fn parse_flv(
    mut connection: Connection,
    file: LifecycleFile<'_>,
    mut segment: Segmentable,
    mut preview: Option<PreviewSink>,
) -> crate::downloader::error::Result<()> {
    // println!("parse_flv Segment: {:?}", segment);
    let _previous_tag_size = connection.read_frame(4).await?;

    let mut out = FlvFile::new(file)?;
    segment.set_size_position(9 + 4);
    if let Some(sink) = preview.as_mut() {
        sink.push(
            ChunkKind::Header,
            Bytes::from_static(&preview::flv::FILE_HEADER),
        );
    }
    let mut gop = GopCache::default();
    let result = read_tags(
        &mut connection,
        &mut out,
        &mut segment,
        &mut preview,
        &mut gop,
    )
    .await;
    // 连接因 EOF、读超时或解析错误结束时，缓存里还留着最后一个 GOP（都是完整读到并解析过的 tag）：
    // 先写出再返回原结果，否则每次断流、重连、下播都会丢掉最后 1–10 秒
    let drained = gop.write_to(&mut out, &mut segment);
    match (result, drained) {
        (Ok(()), drained) => Ok(drained?),
        (Err(e), Err(drained)) => {
            warn!("writing the cached GOP after `{e}` failed: {drained}");
            Err(e)
        }
        (Err(e), Ok(())) => Err(e),
    }
}

/// 时间戳单调性按轨道判断时，音频、视频各自状态的下标。
///
/// FLV 只要求同一轨道内 DTS 单调：音视频交错时彼此的时间戳本就可以前后差几十毫秒，
/// 跨轨道比较会把每次正常的交错都当成回退。脚本 tag（onMetaData）中途重发时时间戳常为 0，
/// 也不参与判断。
fn track_index(tag_type: TagType) -> Option<usize> {
    match tag_type {
        TagType::Audio => Some(0),
        TagType::Video => Some(1),
        TagType::Script => None,
    }
}

/// 写盘循环的 GOP 缓存：tag 先攒着，遇到下一个关键帧或连接结束时整组落盘。
#[derive(Default)]
struct GopCache {
    tags: Vec<(TagHeader, Bytes, Bytes)>,
    /// 此前写出的最大时间戳（0 即还没写出过时间戳非 0 的 tag）。
    prev_timestamp: u32,
    /// 音频、视频各自上一个写出的时间戳，见 [`track_index`]。
    prev_track_timestamp: [Option<u32>; 2],
}

impl GopCache {
    fn write_to(
        &mut self,
        out: &mut FlvFile<'_>,
        segment: &mut Segmentable,
    ) -> std::io::Result<()> {
        let Self {
            tags,
            prev_timestamp,
            prev_track_timestamp,
        } = self;
        // drain：中途写失败时剩下的 tag 也一并丢弃，不会在收尾时再写一遍造成重复
        for (mut tag_header, flv_tag_data, previous_tag_size_bytes) in tags.drain(..) {
            // 音视频各自保持单调；脚本 tag 不早于此前写出的任何 tag
            let track = track_index(tag_header.tag_type);
            let floor = match track {
                Some(track) => prev_track_timestamp[track],
                None => Some(*prev_timestamp),
            };
            if let Some(floor) = floor
                && tag_header.timestamp < floor
            {
                warn!(
                    "Non-monotonous DTS in output stream; previous: {floor}, current: {}; clamping to previous",
                    tag_header.timestamp
                );
                tag_header.timestamp = floor;
            }
            if let Some(track) = track {
                prev_track_timestamp[track] = Some(tag_header.timestamp);
            }
            out.write_tag(&tag_header, &flv_tag_data, &previous_tag_size_bytes)?;
            segment.increase_size((11 + tag_header.data_size + 4) as u64);
            *prev_timestamp = (*prev_timestamp).max(tag_header.timestamp);
        }
        Ok(())
    }
}

/// 连续这么多个 tag 解析失败就认定流已错位或不是 FLV，不再逐个跳过。
const MAX_CONSECUTIVE_MALFORMED_TAGS: u32 = 32;

/// FLV 文件头里 DataOffset 的合理上限（规范值是 9）。
const MAX_FLV_HEADER_LEN: usize = 1024;

/// stream-gears 解析不了、但能认出来的视频编码：整条视频轨都录不了，要报错让用户换 mesio / ffmpeg，
/// 不能当成个别残缺的 tag 跳过（那样会悄悄录出一个只有音频的文件）。
///
/// 只认明确的标记，免得把 CDN 切换时的随机残缺字节误判成不支持的编码：
/// - 老式 FLV 的 HEVC（codec id 12）与 AV1（13）、Enhanced-FLV（Enhanced RTMP）的 `hvc1`（`hev1`）
///   与 `av01` 都照常录制，见 [`crate::downloader::flv_parser::video_data`]；
/// - Enhanced-FLV 的 `vp09`（VP9）目前录不了。
fn unsupported_video_codec(body: &[u8]) -> Option<&'static str> {
    let first = *body.first()?;
    if first & 0x80 == 0 {
        return None;
    }
    match body.get(1..5)? {
        b"vp09" => Some("VP9 (Enhanced-FLV vp09)"),
        _ => None,
    }
}

/// 连接是否在一个 tag 中间断开。
///
/// [`Connection::read_frame`] 在 EOF（或连接出错）时返回不足 `chunk_size` 的剩余字节。
fn truncated(bytes: &Bytes, expected: usize) -> bool {
    bytes.len() < expected
}

/// 在 tag 头的位置读到的是重发的 FLV 文件头时的处理结果，见 [`skip_resent_file_header`]。
enum ResentFileHeader {
    /// 不是文件头，按 tag 头解析。
    No,
    /// 整个文件头（含 PreviousTagSize0）已跳过，接着读后面的 tag。
    Skipped,
    /// 连接在文件头中间断开。
    Truncated,
}

/// 读完一个重发的 FLV 文件头（`tag_header_bytes` 是以 `FLV` 开头的 11 字节）。
///
/// 上游推流端断开重连时，有的 CDN 不断开 HTTP 连接，而是在原连接上重新发一遍文件头，
/// 后面跟着从 0 开始的新时间戳、新的 onMetaData 与序列头。跳过文件头后录制接着读后面的 tag；
/// 时间戳的回退由调用方按轨道平移。
async fn skip_resent_file_header(
    connection: &mut Connection,
    tag_header_bytes: &Bytes,
) -> crate::downloader::error::Result<ResentFileHeader> {
    if tag_header_bytes.len() < 11 || !tag_header_bytes.starts_with(b"FLV") {
        return Ok(ResentFileHeader::No);
    }
    let data_offset = u32::from_be_bytes([
        tag_header_bytes[5],
        tag_header_bytes[6],
        tag_header_bytes[7],
        tag_header_bytes[8],
    ]) as usize;
    if !(9..=MAX_FLV_HEADER_LEN).contains(&data_offset) {
        return Ok(ResentFileHeader::No);
    }
    // 文件头 data_offset 字节 + PreviousTagSize0 的 4 字节，已经读了 11 字节
    let rest = data_offset + 4 - 11;
    let skipped = connection.read_frame(rest).await?;
    Ok(if truncated(&skipped, rest) {
        ResentFileHeader::Truncated
    } else {
        ResentFileHeader::Skipped
    })
}

async fn read_tags(
    connection: &mut Connection,
    out: &mut FlvFile<'_>,
    segment: &mut Segmentable,
    preview: &mut Option<PreviewSink>,
    gop: &mut GopCache,
) -> crate::downloader::error::Result<()> {
    let mut on_meta_data = None;
    let mut aac_sequence_header = None;
    let mut video_sequence_header: Option<(TagHeader, Bytes, Bytes)> = None;
    let mut create_new = false;
    // Keep timestamp correction per media track. A restart of one encoder must
    // not shift the timestamps of the other track, which may still be running.
    let mut timestamp_offsets: [u32; 2] = [0, 0];
    // 音频、视频各自上一个 tag 矫正后的时间戳，见 [`track_index`]
    let mut prev_track_timestamp: [Option<u32>; 2] = [None, None];
    // 已经正常解析过 tag：流确实是 FLV，之后 CDN 切换、断流时的残缺数据按「跳过 / 正常结束」处理，
    // 不让一次抖动中断整场录制。一个有效 tag 都还没有时保持原样报错（地址不对、根本不是 FLV 流）。
    let mut seen_valid_tag = false;
    let mut consecutive_malformed: u32 = 0;
    loop {
        let tag_header_bytes = connection.read_frame(11).await?;
        if tag_header_bytes.is_empty() {
            // let mut rdr = Cursor::new(tag_header_bytes);
            // println!("{}", rdr.read_u32::<BigEndian>().unwrap());
            break;
        }
        if seen_valid_tag && truncated(&tag_header_bytes, 11) {
            warn!(
                "FLV stream ended in the middle of a tag header ({} of 11 bytes); treating it as the end of the stream",
                tag_header_bytes.len()
            );
            break;
        }
        match skip_resent_file_header(connection, &tag_header_bytes).await? {
            ResentFileHeader::No => {}
            ResentFileHeader::Skipped => {
                warn!(
                    "FLV file header resent mid-stream (upstream restarted the stream); continuing the recording"
                );
                continue;
            }
            ResentFileHeader::Truncated if seen_valid_tag => {
                warn!(
                    "FLV stream ended in the middle of a resent file header; treating it as the end of the stream"
                );
                break;
            }
            ResentFileHeader::Truncated => {
                return Err(crate::downloader::error::Error::Custom(
                    "FLV stream ended in the middle of a resent file header".to_string(),
                ));
            }
        }

        let (_, mut tag_header) = map_parse_err(tag_header(&tag_header_bytes), "tag header")?;
        // 上游 CDN（如斗鱼）在流分发切片或重连时时间戳可能断裂或重置回 0。
        // 通过按轨道累加 offset 矫正时间戳，保证输出流的时间戳单调递增，避免下游播放与分段逻辑异常。
        // 只在同一轨道回退时累加：跨轨道比较会把每次音视频交错都当成断裂，offset 越积越大，
        // 录像时间轴被越拉越长。脚本 tag 没有轨道，使用当前最大的轨道 offset，保持在共享时间轴上。
        // 这里只算出矫正结果，tag 解析成功后才记账：被跳过的残缺 tag（常见的是 CDN 切换瞬间
        // 时间戳为 0 的空 tag）不能把 offset 带偏。
        let raw_timestamp = tag_header.timestamp;
        let track = track_index(tag_header.tag_type);
        let script_offset = timestamp_offsets.iter().copied().max().unwrap_or_default();
        let offset = track.map_or(script_offset, |track| timestamp_offsets[track]);
        let mut timestamp = raw_timestamp.wrapping_add(offset);
        let mut offset_after = offset;
        let mut rewound_from = None;
        if let Some(track) = track
            && let Some(prev) = prev_track_timestamp[track]
            && timestamp < prev
        {
            rewound_from = Some(prev);
            offset_after = offset.wrapping_add(prev - timestamp);
            timestamp = prev;
        }
        tag_header.timestamp = timestamp;
        // write_tag_header(&mut out, &tag_header)?;

        let data_size = tag_header.data_size as usize;
        let bytes = connection.read_frame(data_size).await?;
        let previous_tag_size = connection.read_frame(4).await?;
        if seen_valid_tag && (truncated(&bytes, data_size) || truncated(&previous_tag_size, 4)) {
            warn!(
                "FLV stream ended in the middle of a {:?} tag; dropping the incomplete tag and treating it as the end of the stream",
                tag_header.tag_type
            );
            break;
        }
        if tag_header.tag_type == TagType::Video
            && let Some(codec) = unsupported_video_codec(&bytes)
        {
            return Err(crate::downloader::error::Error::Custom(format!(
                "收到 {codec} 编码的视频流，stream-gears 下载器不支持这种编码。\n\
                解决方案：\n\
                1. 将下载器切换为 mesio 或 ffmpeg\n\
                2. 或在平台设置中将视频编码改为 AVC (H.264)、HEVC 或 AV1"
            )));
        }
        // out.write(&bytes)?;
        let parsed = 'parse: {
            let (i, flv_tag_data) =
                match map_parse_err(tag_data(tag_header.tag_type, data_size)(&bytes), "tag data") {
                    Ok(parsed) => parsed,
                    Err(e) => break 'parse Err(e),
                };
            Ok(match flv_tag_data {
                TagData::Audio(audio_data) => {
                    let packet_type = if audio_data.sound_format == SoundFormat::AAC {
                        let (_, packet_header) = match map_parse_err(
                            aac_audio_packet_header(audio_data.sound_data),
                            "aac audio packet header",
                        ) {
                            Ok(parsed) => parsed,
                            Err(e) => break 'parse Err(e),
                        };
                        if packet_header.packet_type == AACPacketType::SequenceHeader {
                            if aac_sequence_header.is_some() {
                                warn!("Unexpected aac sequence header tag. {tag_header:?}");
                                // panic!("Unexpected aac_sequence_header tag.");
                                // create_new = true;
                            }
                            aac_sequence_header =
                                Some((tag_header, bytes.clone(), previous_tag_size.clone()))
                        }
                        Some(packet_header.packet_type)
                    } else {
                        None
                    };

                    FlvTag {
                        header: tag_header,
                        data: TagDataHeader::Audio {
                            sound_format: audio_data.sound_format,
                            sound_rate: audio_data.sound_rate,
                            sound_size: audio_data.sound_size,
                            sound_type: audio_data.sound_type,
                            packet_type,
                        },
                    }
                }
                TagData::Video(video_data) => {
                    // H.264 / HEVC / AV1 的序列头一律参与轮转：编码配置变了就另开分段，
                    // 老式 codec id 12/13 与 Enhanced-FLV 的 hvc1 / av01 都走这一条路。
                    if video_data.is_sequence_header() {
                        if let Some((_, binary_data, _)) = &video_sequence_header {
                            warn!("Unexpected video sequence header tag. {tag_header:?}");
                            if bytes != binary_data {
                                create_new = true;
                                warn!("Different video sequence header tag. {tag_header:?}");
                            }
                        }
                        video_sequence_header =
                            Some((tag_header, bytes.clone(), previous_tag_size.clone()))
                    }

                    FlvTag {
                        header: tag_header,
                        data: TagDataHeader::Video {
                            frame_type: video_data.frame_type,
                            codec_id: video_data.codec_id,
                            packet_type: video_data.packet_type,
                            composition_time: video_data
                                .packet_type
                                .map(|_| video_data.composition_time),
                            fourcc: video_data.fourcc_name(),
                        },
                    }
                }
                TagData::Script => {
                    let (_, tag_data) = match map_parse_err(script_data(i), "script tag") {
                        Ok(parsed) => parsed,
                        Err(e) => break 'parse Err(e),
                    };
                    if on_meta_data.is_some() {
                        warn!("Unexpected script tag. {tag_header:?}");
                    }
                    on_meta_data = Some((tag_header, bytes.clone(), previous_tag_size.clone()));

                    FlvTag {
                        header: tag_header,
                        data: TagDataHeader::Script(tag_data),
                    }
                }
            })
        };
        let flv_tag = match parsed {
            Ok(flv_tag) => flv_tag,
            // tag 头完整、长度可信，只是内容解析不了（CDN 切换瞬间的空 tag、残缺的包头）：
            // 丢掉这一个 tag 接着录。帧边界由 tag 头里的长度保证，不会因此错位
            Err(e) if seen_valid_tag && consecutive_malformed < MAX_CONSECUTIVE_MALFORMED_TAGS => {
                consecutive_malformed += 1;
                warn!(
                    "skipping a malformed {:?} tag (raw timestamp {raw_timestamp} ms): {e}",
                    tag_header.tag_type
                );
                continue;
            }
            Err(e) => return Err(e),
        };
        seen_valid_tag = true;
        consecutive_malformed = 0;
        if let Some(prev) = rewound_from {
            warn!(
                "Non-monotonous DTS in upstream stream; previous: {prev}, current: {}; adjusting offset by +{}",
                raw_timestamp.wrapping_add(offset),
                offset_after.wrapping_sub(offset)
            );
        }
        if let Some(track) = track {
            timestamp_offsets[track] = offset_after;
        }
        if let Some(track) = track {
            prev_track_timestamp[track] = Some(timestamp);
        }
        // 直播预览旁路：在解析点、进 GOP 缓存之前就推给 hub，让预览端按 tag 实时收到。
        // 写盘循环要等到下一个关键帧才把整个 GOP 一起落盘，若在那里旁路，预览端会每个
        // GOP 间隔收到一次整 GOP 的突发、其余时间颗粒不进，播放器缓冲刚好在下一个突发到达时
        // 耗尽，链路上稍有 RTT / 抖动就 waiting（#1713 ForgQi 异地实测「非常卡」的根因）。
        // 与写盘同一份字节，只是 push：不 await、不返回错误，预览端的状况不改变这里的控制流。
        // 放在解析之后：被跳过的残缺 tag 也不旁路给预览端。
        if let Some(sink) = preview.as_mut() {
            let tag_type = tag_header.tag_type as u8;
            sink.push(
                preview::flv::classify(tag_type, &bytes),
                preview::flv::tag_chunk_from_parts(
                    &preview::flv::tag_header(tag_type, tag_header.data_size, tag_header.timestamp),
                    &bytes,
                    &previous_tag_size,
                ),
            );
        }
        match &flv_tag {
            FlvTag {
                data:
                    TagDataHeader::Video {
                        frame_type: FrameType::Key,
                        ..
                    },
                ..
            } => {
                let timestamp = flv_tag.header.timestamp as u64;
                if gop.prev_timestamp == 0 && timestamp != 0 {
                    segment.set_start_time(Duration::from_millis(timestamp));
                }
                segment.set_time_position(Duration::from_millis(timestamp));
                gop.write_to(out, segment)?;

                if segment.needed() || create_new {
                    segment.set_start_time(Duration::from_millis(timestamp));
                    segment.set_size_position(9 + 4);

                    // 开启新分段时补齐已捕获的头部标签。这些头部并非所有直播流都具备
                    // （例如纯视频流没有 AAC 序列头，部分流缺少 onMetaData 脚本标签），
                    // 缺失时跳过并告警，而不是像原先那样直接 expect/panic 中断录制。
                    // onMetaData
                    if let Some((meta_header, meta_bytes, previous_meta_tag_size)) =
                        on_meta_data.as_ref()
                    {
                        gop.tags.push((
                            *meta_header,
                            meta_bytes.clone(),
                            previous_meta_tag_size.clone(),
                        ));
                    } else {
                        warn!("onMetaData not found before segmenting; new segment will omit it.");
                    }
                    // AACSequenceHeader
                    if let Some((aac_header, aac_bytes, aac_prev_tag_size)) =
                        aac_sequence_header.as_ref()
                    {
                        gop.tags
                            .push((*aac_header, aac_bytes.clone(), aac_prev_tag_size.clone()));
                    }
                    // 新分段带上当前的视频序列头（H.264 / HEVC / AV1 的编码配置记录）。序列头变化
                    // 触发的轮转里，变化后的那个 tag 跟着上一个 GOP 写进了旧文件，新文件必须补一份，
                    // 否则新分段没有解码配置。
                    if let Some(video_header) = video_sequence_header.as_ref() {
                        gop.tags.push(video_header.clone());
                    } else {
                        warn!(
                            "video sequence header not found before segmenting; new segment may be unplayable."
                        );
                    }
                    info!("{} splitting.{segment:?}", out.file.file_name);
                    out.create_new()?;
                    create_new = false;
                }
                gop.tags
                    .push((tag_header, bytes.clone(), previous_tag_size.clone()));
            }
            _ => {
                gop.tags
                    .push((tag_header, bytes.clone(), previous_tag_size.clone()));
            }
        }
    }
    Ok(())
}

pub fn map_parse_err<'a, T>(
    i_result: IResult<&'a [u8], T>,
    msg: &str,
) -> core::result::Result<(&'a [u8], T), crate::downloader::error::Error> {
    match i_result {
        Ok((i, res)) => Ok((i, res)),
        Err(nom::Err::Incomplete(needed)) => Err(crate::downloader::error::Error::NomIncomplete(
            msg.to_string(),
            needed,
        )),
        Err(Err::Error(e)) => Err(crate::downloader::error::Error::Custom(format!(
            "parse {msg} err: {e:?}"
        ))),
        Err(Err::Failure(f)) => Err(crate::downloader::error::Error::Custom(format!(
            "{msg} Failure: {f:?}"
        ))),
    }
}

pub struct Connection {
    resp: Response,
    buffer: BytesMut,
}

impl Connection {
    pub fn new(resp: Response) -> Connection {
        Connection {
            resp,
            buffer: BytesMut::with_capacity(8 * 1024),
        }
    }

    pub async fn read_frame(
        &mut self,
        chunk_size: usize,
    ) -> crate::downloader::error::Result<Bytes> {
        // let mut buf = [0u8; 8 * 1024];
        loop {
            if chunk_size <= self.buffer.len() {
                let bytes = Bytes::copy_from_slice(&self.buffer[..chunk_size]);
                self.buffer.advance(chunk_size);
                return Ok(bytes);
            }
            // BytesMut::with_capacity(0).deref_mut()
            // tokio::fs::File::open("").read()
            // self.resp.chunk()
            match timeout(Duration::from_secs(30), self.resp.chunk()).await? {
                Ok(Some(chunk)) => {
                    // let n = chunk.len();
                    // println!("Chunk: {:?}", chunk);
                    self.buffer.put(chunk);
                    // self.buffer.put_slice(&buf[..n]);
                }
                _ => {
                    return Ok(self.buffer.split().freeze());
                }
            }
            // let n = match self.resp.read(&mut buf).await {
            //     Ok(n) => n,
            //     Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            //     Err(e) => return Err(e),
            // };

            // if n == 0 {
            //     return Ok(self.buffer.split().freeze());
            // }
            // self.buffer.put_slice(&buf[..n]);
        }
    }
}

#[cfg(test)]
mod tests {
    use bytes::{Buf, BufMut, BytesMut};

    #[test]
    fn byte_it_works() -> Result<(), Box<dyn std::error::Error>> {
        let mut bb = bytes::BytesMut::with_capacity(10);
        println!("chunk {:?}", bb.chunk());
        println!("capacity {}", bb.capacity());
        bb.put(&b"hello"[..]);
        println!("chunk {:?}", bb.chunk());
        println!("remaining {}", bb.remaining());
        bb.advance(5);
        println!("capacity {}", bb.capacity());
        println!("chunk {:?}", bb.chunk());
        println!("remaining {}", bb.remaining());
        bb.put(&b"hello"[..]);
        bb.put(&b"hello"[..]);
        println!("chunk {:?}", bb.chunk());
        println!("capacity {}", bb.capacity());
        println!("remaining {}", bb.remaining());

        let mut buf = BytesMut::with_capacity(11);
        buf.put(&b"hello world"[..]);

        let other = buf.split();
        // buf.advance_mut()

        assert!(buf.is_empty());
        assert_eq!(0, buf.capacity());
        assert_eq!(11, other.capacity());
        assert_eq!(other, b"hello world"[..]);

        Ok(())
    }

    #[test]
    fn it_works() -> Result<(), Box<dyn std::error::Error>> {
        // download(
        //     "test.flv")?;
        Ok(())
    }

    /// 一段最小的纯视频 FLV 流体（不含 9 字节文件头）：
    /// onMetaData 脚本标签 + 一个 H264 序列头关键帧，没有任何音频标签。
    fn pure_video_flv_body() -> Vec<u8> {
        let mut data: Vec<u8> = Vec::new();
        // parse_flv 起始会先读取 4 字节（上一个 tag 的大小），这里给占位。
        data.extend_from_slice(&[0, 0, 0, 0]);

        // Script 标签（onMetaData），其值为 Null（0x05）。
        // 结构：0x02(字符串) + u16 长度(10) + "onMetaData" + 0x05(Null)
        let script_body: [u8; 14] = [
            0x02, 0x00, 0x0A, b'o', b'n', b'M', b'e', b't', b'a', b'D', b'a', b't', b'a', 0x05,
        ];
        // tag_header: type=18(script), data_size=14, timestamp=0, stream_id=0
        data.extend_from_slice(&[
            0x12, 0x00, 0x00, 0x0E, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ]);
        data.extend_from_slice(&script_body);
        data.extend_from_slice(&[0, 0, 0, 0]); // previous_tag_size

        // Video 标签：关键帧 + H264 序列头（无音频）。
        // body[0]=0x17 → frame_type=Key(1), codec_id=H264(7)
        // 其后 4 字节：avc packet_type=0(SequenceHeader) + composition_time(i24)=0
        let video_body: [u8; 5] = [0x17, 0x00, 0x00, 0x00, 0x00];
        // tag_header: type=9(video), data_size=5, timestamp=0, stream_id=0
        data.extend_from_slice(&[
            0x09, 0x00, 0x00, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ]);
        data.extend_from_slice(&video_body);
        data.extend_from_slice(&[0, 0, 0, 0]); // previous_tag_size
        data
    }

    /// 回归测试：纯视频流（没有任何音频标签）在首次分段时不应 panic。
    ///
    /// 该流只包含一个 onMetaData 脚本标签和一个 H264 序列头关键帧，`aac_sequence_header`
    /// 全程为 `None`。修复前，分段重建逻辑会对 `aac_sequence_header` 执行
    /// `expect("aac_sequence_header does not exist")` 而 panic，导致纯视频直播录制中断。
    #[tokio::test]
    async fn pure_video_stream_segments_without_panic() -> Result<(), Box<dyn std::error::Error>> {
        use crate::downloader::util::{LifecycleFile, Segmentable};

        let http_resp = http::Response::builder()
            .status(200)
            .body(pure_video_flv_body())?;
        let resp = reqwest::Response::from(http_resp);
        let connection = super::Connection::new(resp);

        let dir = tempfile::tempdir()?;
        let file_stem = dir.path().join("pure_video_seg");
        let file = LifecycleFile::new(file_stem.to_str().unwrap(), "flv");

        // expected_size 设得极小，确保首个关键帧即触发分段，进入头部重建路径。
        let segment = Segmentable::new(None, Some(1));

        // 修复前：此调用会 panic（aac_sequence_header does not exist）。
        super::parse_flv(connection, file, segment, None).await?;
        Ok(())
    }

    /// 一段带 onMetaData、AVC 序列头与 `keyframes` 个 GOP（每 GOP 一个关键帧 + 两个普通帧）
    /// 的 FLV 流体（不含 9 字节文件头，含起始的 PreviousTagSize0）。
    fn gop_flv_body(keyframes: u32) -> Vec<u8> {
        fn tag(data: &mut Vec<u8>, tag_type: u8, ts: u32, body: &[u8]) {
            data.push(tag_type);
            data.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
            data.extend_from_slice(&(ts & 0xff_ffff).to_be_bytes()[1..]);
            data.push((ts >> 24) as u8);
            data.extend_from_slice(&[0, 0, 0]);
            data.extend_from_slice(body);
            data.extend_from_slice(&((11 + body.len()) as u32).to_be_bytes());
        }
        let mut data = vec![0, 0, 0, 0];
        tag(
            &mut data,
            18,
            0,
            &[
                0x02, 0x00, 0x0A, b'o', b'n', b'M', b'e', b't', b'a', b'D', b'a', b't', b'a', 0x05,
            ],
        );
        // AVC 序列头（packet_type 0）
        tag(&mut data, 9, 0, &[0x17, 0x00, 0x00, 0x00, 0x00, 0x01, 0x64]);
        for i in 0..keyframes {
            let base = i * 3000;
            // 关键帧 NALU（packet_type 1）+ 两个普通帧，载荷里带序号便于比对
            let mut key = vec![0x17, 0x01, 0, 0, 0];
            key.extend_from_slice(&i.to_be_bytes());
            key.resize(300, 0xaa);
            tag(&mut data, 9, base, &key);
            tag(&mut data, 9, base + 1000, &[0x27, 0x01, 0, 0, 0, 0x11]);
            tag(&mut data, 9, base + 2000, &[0x27, 0x01, 0, 0, 0, 0x22]);
        }
        data
    }

    fn concat(chunks: &[bytes::Bytes]) -> Vec<u8> {
        chunks.iter().flat_map(|b| b.iter().copied()).collect()
    }

    /// 预览快照 + 实时分块拼起来，恰好等于源流「文件头 + 从第一个关键帧起的全部 tag」，
    /// 即预览在解析点按 tag 实时旁路，不等写盘循环在下一个关键帧才整 GOP 落盘（那会让
    /// 预览端每个 GOP 间隔收到一次突发，缓冲刚好在下一个突发到达时耗尽）；
    /// 跨多个分段文件（rolling）时连接不断、不重发 FLV 文件头，分段本身照常切。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn preview_follows_the_parsed_tags_across_rolling_segments()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::downloader::preview::{PreviewFormat, PreviewHub};
        use crate::downloader::util::{LifecycleFile, Segmentable};
        use futures::StreamExt;
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        // 按真实直播的节奏分块送入（每块之间隔 2 ms），而不是一次性给完：
        // 瞬时灌完会让订阅者必然掉队（Lagged），那是另一个测试覆盖的场景
        let body = gop_flv_body(120);
        let pieces: Vec<Vec<u8>> = body.chunks(512).map(|c| c.to_vec()).collect();
        let paced = futures::stream::iter(pieces).then(|piece| async move {
            tokio::time::sleep(Duration::from_millis(2)).await;
            Ok::<_, std::io::Error>(piece)
        });
        let http_resp = http::Response::builder()
            .status(200)
            .body(reqwest::Body::wrap_stream(paced))?;
        let connection = super::Connection::new(reqwest::Response::from(http_resp));

        // 文件名模板不含时间占位符时每个分段都叫同一个名字，会互相覆盖；
        // 在 rename 钩子里把每个分段改成带序号的名字留下来，并记下钩子触发时的文件大小
        let dir = tempfile::tempdir()?;
        let file_stem = dir.path().join("rolling");
        let segments: Arc<Mutex<Vec<(std::path::PathBuf, u64)>>> = Arc::default();
        let file = LifecycleFile::with_hook(file_stem.to_str().unwrap(), "flv", {
            let segments = segments.clone();
            let dir = dir.path().to_path_buf();
            move |name: &str| {
                let mut segments = segments.lock().unwrap();
                let size_at_hook = std::fs::metadata(name).unwrap().len();
                let kept = dir.join(format!("seg-{:04}.flv", segments.len()));
                std::fs::rename(name, &kept).unwrap();
                segments.push((kept, size_at_hook));
            }
        });

        let hub = PreviewHub::new(4);
        let sink = hub.attach(PreviewFormat::Flv);
        // 每个分段 2 KB 左右，120 个 GOP 会切出二十多个文件
        let segment = Segmentable::new(None, Some(2 * 1024));

        // 先把订阅请求确定地排进写入端的队列（poll 一次即入队），再开始写盘，
        // 这样快照一定在第一个关键帧被回应，预览覆盖整条流
        let mut subscribe = Box::pin({
            let hub = hub.clone();
            async move { hub.subscribe(Duration::from_secs(5)).await }
        });
        assert!(futures::poll!(subscribe.as_mut()).is_pending());
        let subscriber = tokio::spawn(async move {
            let mut sub = subscribe.await.unwrap();
            let mut live = Vec::new();
            while let Ok(chunk) = sub.rx.recv().await {
                live.extend_from_slice(&chunk);
            }
            (sub.snapshot, live)
        });

        super::parse_flv(connection, file, segment, Some(sink)).await?;

        let (snapshot, live) = subscriber.await?;
        // 快照 = 文件头 + onMetaData + AVC 序列头 + 从第一个关键帧起的 GOP
        assert_eq!(
            &snapshot[0][..],
            &crate::downloader::preview::flv::FILE_HEADER
        );
        let is_key_nalu =
            |c: &bytes::Bytes| c.len() > 12 && c[0] == 9 && c[11] == 0x17 && c[12] == 0x01;
        let first_key = snapshot
            .iter()
            .position(is_key_nalu)
            .expect("snapshot must contain a keyframe");
        let seq_headers: Vec<u8> = snapshot[1..first_key].iter().map(|c| c[0]).collect();
        assert_eq!(
            seq_headers,
            vec![18, 9],
            "onMetaData + AVC sequence header before the GOP"
        );
        let mut received = concat(&snapshot);
        received.extend_from_slice(&live);
        // 整条流里不再出现第二个文件头
        assert_eq!(
            received[13..].windows(3).filter(|w| *w == b"FLV").count(),
            0,
            "existing subscribers must never get the FLV file header again"
        );

        // 预览 = 文件头 + 序列头 + 从第一个关键帧起的全部 tag = 源流逐字节（源流体不含 9 字节
        // 文件头、含 PreviousTagSize0）
        assert_eq!(
            &received[13..],
            &body[4..],
            "preview must reproduce the source tags byte for byte"
        );

        // 落盘不受影响：多个分段，每个都以 FLV 头开始，tag 序列是源流的子序列（分段处补了序列头）
        let segments = segments.lock().unwrap();
        assert!(
            segments.len() > 5,
            "expected rolling into many segments, got {}",
            segments.len()
        );
        let mut written_tags = Vec::new();
        for (path, size_at_hook) in segments.iter() {
            let data = std::fs::read(path)?;
            assert_eq!(&data[..13], &crate::downloader::preview::flv::FILE_HEADER);
            assert_eq!(
                *size_at_hook,
                data.len() as u64,
                "the hook must see the flushed file ({})",
                path.display()
            );
            written_tags.extend_from_slice(&data[13..]);
        }
        // 关键帧 NALU 的标记：连接结束时缓存里的最后一个 GOP 也落盘，写盘与预览都是 120 个
        assert_eq!(keyframes(&written_tags), 120);
        assert_eq!(keyframes(&received), 120);
        Ok(())
    }

    fn keyframes(data: &[u8]) -> usize {
        data.windows(5)
            .filter(|w| *w == [0x17, 0x01, 0, 0, 0])
            .count()
    }

    /// 录一段不分段的流，返回 `parse_flv` 的结果与落盘文件内容。
    async fn record_unsegmented(
        body: reqwest::Body,
    ) -> (crate::downloader::error::Result<()>, Vec<u8>) {
        use crate::downloader::util::{LifecycleFile, Segmentable};

        let http_resp = http::Response::builder().status(200).body(body).unwrap();
        let connection = super::Connection::new(reqwest::Response::from(http_resp));
        let dir = tempfile::tempdir().unwrap();
        let file_stem = dir.path().join("rec");
        let file = LifecycleFile::new(file_stem.to_str().unwrap(), "flv");
        let result = super::parse_flv(connection, file, Segmentable::new(None, None), None).await;
        let data = std::fs::read(dir.path().join("rec.flv")).unwrap();
        (result, data)
    }

    /// 下播：源站在 tag 边界干净地关掉连接，最后一个 GOP 照样落盘。
    #[tokio::test]
    async fn the_last_gop_is_written_when_the_stream_ends() {
        let body = gop_flv_body(5);
        let (result, data) = record_unsegmented(body.clone().into()).await;
        result.unwrap();
        assert_eq!(keyframes(&data), 5);
        assert_eq!(&data[13..], &body[4..], "every source tag is on disk");
    }

    /// 断流：读到一半 30 秒没有新数据，读超时照样作为错误返回，但此前完整读到的 GOP 都已落盘。
    #[tokio::test(start_paused = true)]
    async fn the_last_gop_is_written_when_a_read_times_out() {
        use futures::StreamExt;

        let body = gop_flv_body(5);
        let stalled = futures::stream::iter([Ok::<_, std::io::Error>(body.clone())])
            .chain(futures::stream::pending());
        let (result, data) = record_unsegmented(reqwest::Body::wrap_stream(stalled)).await;
        assert!(
            matches!(
                result,
                Err(crate::downloader::error::Error::ElapsedError(_))
            ),
            "the read timeout must still be reported: {result:?}"
        );
        assert_eq!(keyframes(&data), 5);
        assert_eq!(&data[13..], &body[4..]);
    }

    /// 解析错误：流里混进一个坏 tag，错误照样返回，坏 tag 之前的 GOP 都已落盘，坏字节不落盘。
    #[tokio::test]
    async fn the_last_gop_is_written_when_parsing_fails() {
        let good = gop_flv_body(5);
        let mut body = good.clone();
        body.extend_from_slice(&[0xff; 32]);
        let (result, data) = record_unsegmented(body.into()).await;
        assert!(result.is_err(), "the parse error must still be reported");
        assert_eq!(keyframes(&data), 5);
        assert_eq!(&data[13..], &good[4..]);
    }

    /// 一个从不读取的订阅者在场时，录制照常结束、落盘内容与无订阅者时完全一致。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stalled_preview_subscriber_does_not_change_what_is_written()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::downloader::preview::{PreviewFormat, PreviewHub, PreviewSink};
        use crate::downloader::util::{LifecycleFile, Segmentable};
        use std::time::Duration;

        // 足够多的 tag，让掉队的订阅者远超广播缓冲容量
        let body = gop_flv_body(PreviewFormat::Flv.broadcast_capacity() as u32 * 2);
        let run = |body: Vec<u8>, dir: &std::path::Path, sink: Option<PreviewSink>| {
            let dir = dir.to_path_buf();
            async move {
                let http_resp = http::Response::builder().status(200).body(body).unwrap();
                let connection = super::Connection::new(reqwest::Response::from(http_resp));
                let file_stem = dir.join("rec");
                let file = LifecycleFile::new(file_stem.to_str().unwrap(), "flv");
                let started = std::time::Instant::now();
                super::parse_flv(connection, file, Segmentable::new(None, None), sink)
                    .await
                    .unwrap();
                let data = std::fs::read(dir.join("rec.flv")).unwrap();
                (data, started.elapsed())
            }
        };

        let plain_dir = tempfile::tempdir()?;
        let (plain, _) = run(body.clone(), plain_dir.path(), None).await;

        let hub = PreviewHub::new(4);
        let sink = hub.attach(PreviewFormat::Flv);
        let mut subscribe = Box::pin({
            let hub = hub.clone();
            async move { hub.subscribe(Duration::from_secs(5)).await }
        });
        assert!(futures::poll!(subscribe.as_mut()).is_pending());
        let stalled = tokio::spawn(async move {
            let sub = subscribe.await.unwrap();
            // 拿到订阅后一个字节都不读，直到写入端结束
            tokio::time::sleep(Duration::from_millis(1500)).await;
            sub
        });
        let teed_dir = tempfile::tempdir()?;
        let (teed, elapsed) = run(body, teed_dir.path(), Some(sink)).await;

        assert_eq!(
            teed, plain,
            "the recording must not depend on preview subscribers"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "the producer must not wait for a stalled subscriber ({elapsed:?})"
        );
        let mut sub = stalled.await?;
        assert!(matches!(
            sub.rx.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_))
                | Err(tokio::sync::broadcast::error::TryRecvError::Closed)
        ));
        Ok(())
    }

    /// 写盘字节计数：只统计真正经 `write_tag` 落盘的 tag（11 字节头 + 数据 + 4 字节 previous tag size）。
    ///
    /// 这段流里 onMetaData 脚本标签在遇到关键帧时写出（14 字节数据 → 29 字节），
    /// 关键帧（5 字节数据 → 20 字节）留在缓存里，流结束时一并落盘。
    #[tokio::test]
    async fn written_bytes_are_counted_on_the_shared_counter()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::downloader::util::{ByteCounter, LifecycleFile, Segmentable};

        let http_resp = http::Response::builder()
            .status(200)
            .body(pure_video_flv_body())?;
        let connection = super::Connection::new(reqwest::Response::from(http_resp));

        let dir = tempfile::tempdir()?;
        let file_stem = dir.path().join("counted");
        let counter = ByteCounter::new();
        let file =
            LifecycleFile::new(file_stem.to_str().unwrap(), "flv").with_counter(counter.clone());

        super::parse_flv(connection, file, Segmentable::new(None, None), None).await?;
        assert_eq!(counter.total(), (11 + 14 + 4) + (11 + 5 + 4));
        Ok(())
    }

    /// 关键帧索引旁路报告的每个 tag（偏移、时间戳、长度、判定）与落盘文件逐一对应，
    /// 跨分段时每个文件从头计偏移，关段报告的长度就是文件长度。
    #[tokio::test]
    async fn index_tap_reports_the_on_disk_offset_of_every_tag()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::downloader::index_tap::{FlvTagKind, IndexEvent, IndexTap};
        use crate::downloader::util::{LifecycleFile, Segmentable};
        use std::sync::{Arc, Mutex};

        fn classify(tag_type: u8, body: &[u8]) -> FlvTagKind {
            FlvTagKind {
                media: matches!(tag_type, 8 | 9),
                sequence_header: tag_type == 9 && body.get(1) == Some(&0),
                keyframe: tag_type == 9 && body[0] >> 4 == 1,
            }
        }

        let http_resp = http::Response::builder()
            .status(200)
            .body(gop_flv_body(40))?;
        let connection = super::Connection::new(reqwest::Response::from(http_resp));

        let dir = tempfile::tempdir()?;
        let kept: Arc<Mutex<Vec<std::path::PathBuf>>> = Arc::default();
        let file = LifecycleFile::with_hook(dir.path().join("tap").to_str().unwrap(), "flv", {
            let kept = kept.clone();
            let dir = dir.path().to_path_buf();
            move |name: &str| {
                let mut kept = kept.lock().unwrap();
                let path = dir.join(format!("seg-{:04}.flv", kept.len()));
                std::fs::rename(name, &path).unwrap();
                kept.push(path);
            }
        });
        let (tap, mut rx) = IndexTap::channel(1 << 16, |tag_type, body| classify(tag_type, body));
        let file = file.with_index_tap(Some(tap));
        super::parse_flv(connection, file, Segmentable::new(None, Some(2048)), None).await?;

        type Tags = Vec<(u64, u32, u32, FlvTagKind)>;
        let mut reported: Vec<(Tags, Option<u64>)> = Vec::new();
        while let Ok(event) = rx.try_recv() {
            match event {
                IndexEvent::Opened(file) => {
                    assert!(file.path().to_string_lossy().ends_with("tap.flv.part"));
                    reported.push((Vec::new(), None));
                }
                IndexEvent::FlvTag {
                    offset,
                    timestamp,
                    data_size,
                    kind,
                    ..
                } => reported
                    .last_mut()
                    .unwrap()
                    .0
                    .push((offset, timestamp, data_size, kind)),
                IndexEvent::Closed { len, .. } => reported.last_mut().unwrap().1 = Some(len),
                other => panic!("unexpected {other:?}"),
            }
        }

        let kept = kept.lock().unwrap();
        assert!(
            kept.len() > 3,
            "expected several segments, got {}",
            kept.len()
        );
        assert_eq!(reported.len(), kept.len());
        for ((tags, closed), path) in reported.iter().zip(kept.iter()) {
            let bytes = std::fs::read(path)?;
            assert_eq!(*closed, Some(bytes.len() as u64));
            let mut on_disk = Vec::new();
            let mut offset = 13;
            while offset < bytes.len() {
                let h = &bytes[offset..offset + 11];
                let size = u32::from_be_bytes([0, h[1], h[2], h[3]]);
                let ts = u32::from_be_bytes([h[7], h[4], h[5], h[6]]);
                let body = &bytes[offset + 11..offset + 11 + size as usize];
                on_disk.push((offset as u64, ts, size, classify(h[0], body)));
                offset += 15 + size as usize;
            }
            assert_eq!(*tags, on_disk, "{}", path.display());
        }
        Ok(())
    }

    #[tokio::test]
    async fn non_monotonous_dts_is_repaired_monotonically() -> Result<(), Box<dyn std::error::Error>>
    {
        use crate::downloader::util::{LifecycleFile, Segmentable};

        fn tag(data: &mut Vec<u8>, tag_type: u8, ts: u32, body: &[u8]) {
            data.push(tag_type);
            data.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
            data.extend_from_slice(&(ts & 0xff_ffff).to_be_bytes()[1..]);
            data.push((ts >> 24) as u8);
            data.extend_from_slice(&[0, 0, 0]);
            data.extend_from_slice(body);
            data.extend_from_slice(&((11 + body.len()) as u32).to_be_bytes());
        }
        let mut data = vec![0, 0, 0, 0];
        tag(
            &mut data,
            18,
            0,
            &[
                0x02, 0x00, 0x0A, b'o', b'n', b'M', b'e', b't', b'a', b'D', b'a', b't', b'a', 0x05,
            ],
        );
        // AVC sequence header
        tag(&mut data, 9, 0, &[0x17, 0x00, 0x00, 0x00, 0x00, 0x01, 0x64]);

        let key_body = &[0x17, 0x01, 0, 0, 0, 0xaa, 0xbb];
        tag(&mut data, 9, 1000, key_body);
        tag(&mut data, 9, 2000, key_body);
        // Stream discontinuity: timestamp resets to 0!
        tag(&mut data, 9, 0, key_body);
        tag(&mut data, 9, 1000, key_body);

        let http_resp = http::Response::builder().status(200).body(data)?;
        let connection = super::Connection::new(reqwest::Response::from(http_resp));

        let dir = tempfile::tempdir()?;
        let file_stem = dir.path().join("dts_repair_test");
        let file = LifecycleFile::new(file_stem.to_str().unwrap(), "flv");
        let segment = Segmentable::new(None, None);

        super::parse_flv(connection, file, segment, None).await?;

        let out_path = file_stem.with_extension("flv");
        let bytes = std::fs::read(&out_path)?;
        assert!(bytes.len() >= 9 + 4);

        let mut offset = 13;
        let mut prev_ts: Option<u32> = None;
        while offset < bytes.len() {
            let h = &bytes[offset..offset + 11];
            let size = u32::from_be_bytes([0, h[1], h[2], h[3]]);
            let ts = u32::from_be_bytes([h[7], h[4], h[5], h[6]]);
            if let Some(prev) = prev_ts {
                assert!(
                    ts >= prev,
                    "Timestamps must be monotonically increasing! prev: {prev}, current: {ts}"
                );
            }
            prev_ts = Some(ts);
            offset += 15 + size as usize;
        }
        assert!(prev_ts.is_some());
        assert!(prev_ts.unwrap() >= 3000);
        Ok(())
    }

    fn push_tag(data: &mut Vec<u8>, tag_type: u8, ts: u32, body: &[u8]) {
        data.push(tag_type);
        data.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
        data.extend_from_slice(&(ts & 0xff_ffff).to_be_bytes()[1..]);
        data.push((ts >> 24) as u8);
        data.extend_from_slice(&[0, 0, 0]);
        data.extend_from_slice(body);
        data.extend_from_slice(&((11 + body.len()) as u32).to_be_bytes());
    }

    /// 从 `offset` 起逐个读出 tag 的（类型, 时间戳）。
    fn tag_timestamps(bytes: &[u8], mut offset: usize) -> Vec<(u8, u32)> {
        let mut out = Vec::new();
        while offset + 11 <= bytes.len() {
            let h = &bytes[offset..offset + 11];
            let size = u32::from_be_bytes([0, h[1], h[2], h[3]]) as usize;
            out.push((h[0], u32::from_be_bytes([h[7], h[4], h[5], h[6]])));
            offset += 15 + size;
        }
        out
    }

    /// 音视频交错：音频 tag 先到、时间戳比紧随其后的视频帧晚 30 ms（FLV 只要求同一轨道单调），
    /// 中途还重发了一次时间戳为 0 的 onMetaData。这些都不是时间戳断裂：落盘的音视频时间戳
    /// 必须与源流逐个相同，不能每遇到一次交错就把 offset 累加一次、把整条时间轴越拉越长。
    #[tokio::test]
    async fn interleaved_audio_video_timestamps_are_kept_as_is() {
        let meta = [
            0x02, 0x00, 0x0A, b'o', b'n', b'M', b'e', b't', b'a', b'D', b'a', b't', b'a', 0x05,
        ];
        let mut body = vec![0, 0, 0, 0];
        push_tag(&mut body, 18, 0, &meta);
        push_tag(&mut body, 9, 0, &[0x17, 0x00, 0x00, 0x00, 0x00, 0x01, 0x64]);
        push_tag(&mut body, 8, 0, &[0xaf, 0x00, 0x12, 0x10]);
        for i in 0..50u32 {
            let video_ts = i * 40;
            push_tag(&mut body, 8, video_ts + 30, &[0xaf, 0x01, 0x21]);
            let video: &[u8] = if i % 10 == 0 {
                &[0x17, 0x01, 0, 0, 0, 0xaa]
            } else {
                &[0x27, 0x01, 0, 0, 0, 0xbb]
            };
            push_tag(&mut body, 9, video_ts, video);
            if i == 25 {
                push_tag(&mut body, 18, 0, &meta);
            }
        }

        let (result, data) = record_unsegmented(body.clone().into()).await;
        result.unwrap();
        let media = |tags: Vec<(u8, u32)>| -> Vec<(u8, u32)> {
            tags.into_iter().filter(|(t, _)| *t != 18).collect()
        };
        let written = media(tag_timestamps(&data, 13));
        let source = media(tag_timestamps(&body, 4));
        assert_eq!(written.len(), 102);
        assert_eq!(written, source);
    }

    /// A restart of only the audio encoder must not shift the video timeline.
    /// The correction is tracked per media track; the old global offset made
    /// the video jump forward when an audio timestamp reset to zero.
    #[tokio::test]
    async fn an_audio_timestamp_reset_does_not_shift_video() {
        let mut body = vec![0, 0, 0, 0];
        push_tag(&mut body, 18, 0, &META);
        push_tag(&mut body, 9, 0, &AVC_SEQUENCE_HEADER);
        push_tag(&mut body, 8, 0, &AAC_SEQUENCE_HEADER);
        push_tag(&mut body, 9, 1000, &[0x17, 0x01, 0, 0, 0, 0xaa]);
        push_tag(&mut body, 8, 1000, &[0xaf, 0x01, 0x21]);
        // Only the audio clock restarts at zero.
        push_tag(&mut body, 8, 0, &[0xaf, 0x01, 0x21]);
        push_tag(&mut body, 9, 1040, &[0x17, 0x01, 0, 0, 0, 0xbb]);
        push_tag(&mut body, 8, 40, &[0xaf, 0x01, 0x21]);

        let (result, data) = record_unsegmented(body.into()).await;
        result.unwrap();
        let video_timestamps: Vec<u32> = tag_timestamps(&data, 13)
            .into_iter()
            .filter(|(tag_type, _)| *tag_type == 9)
            .map(|(_, timestamp)| timestamp)
            .collect();
        assert_eq!(video_timestamps, vec![0, 1000, 1040]);
    }

    /// 每个关键帧前都重发一次时间戳为 0 的 onMetaData 时，按时长分段照常进行：
    /// 写出的脚本 tag 不能让「已写出的时间戳」退回 0，否则每个关键帧都会重置分段起点、永远不切。
    #[tokio::test]
    async fn resent_metadata_does_not_reset_the_segment_clock() {
        use crate::downloader::util::{LifecycleFile, Segmentable};
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        let meta = [
            0x02, 0x00, 0x0A, b'o', b'n', b'M', b'e', b't', b'a', b'D', b'a', b't', b'a', 0x05,
        ];
        let mut body = vec![0, 0, 0, 0];
        push_tag(&mut body, 18, 0, &meta);
        push_tag(&mut body, 9, 0, &[0x17, 0x00, 0x00, 0x00, 0x00, 0x01, 0x64]);
        for i in 0..10u32 {
            push_tag(&mut body, 18, 0, &meta);
            push_tag(&mut body, 9, i * 500, &[0x17, 0x01, 0, 0, 0, 0xaa]);
            push_tag(&mut body, 9, i * 500 + 250, &[0x27, 0x01, 0, 0, 0, 0xbb]);
        }

        let http_resp = http::Response::builder().status(200).body(body).unwrap();
        let connection = super::Connection::new(reqwest::Response::from(http_resp));
        let dir = tempfile::tempdir().unwrap();
        let segments = Arc::new(Mutex::new(0usize));
        let file = LifecycleFile::with_hook(dir.path().join("rec").to_str().unwrap(), "flv", {
            let segments = segments.clone();
            move |_: &str| *segments.lock().unwrap() += 1
        });
        let segment = Segmentable::new(Some(Duration::from_secs(1)), None);
        super::parse_flv(connection, file, segment, None)
            .await
            .unwrap();
        let segments = *segments.lock().unwrap();
        assert!(
            segments >= 4,
            "4.5 s of stream split every second, got {segments} segment(s)"
        );
    }

    const META: [u8; 14] = [
        0x02, 0x00, 0x0A, b'o', b'n', b'M', b'e', b't', b'a', b'D', b'a', b't', b'a', 0x05,
    ];
    const AVC_SEQUENCE_HEADER: [u8; 7] = [0x17, 0x00, 0x00, 0x00, 0x00, 0x01, 0x64];
    const AAC_SEQUENCE_HEADER: [u8; 4] = [0xaf, 0x00, 0x12, 0x10];

    /// 开头的 onMetaData + 序列头，接着 `frames` 帧音视频（视频每 40 ms 一帧、每 25 帧一个关键帧，
    /// 音频比同一帧的视频晚 20 ms），时间戳从 `start` 起。CDN 切换后的新流同样以这一组头开头。
    fn douyu_segment(body: &mut Vec<u8>, start: u32, frames: u32) {
        push_tag(body, 18, start, &META);
        push_tag(body, 9, start, &AVC_SEQUENCE_HEADER);
        push_tag(body, 8, start, &AAC_SEQUENCE_HEADER);
        for i in 0..frames {
            let ts = start + i * 40;
            let video: &[u8] = if i % 25 == 0 {
                &[0x17, 0x01, 0, 0, 0, 0xaa]
            } else {
                &[0x27, 0x01, 0, 0, 0, 0xbb]
            };
            push_tag(body, 9, ts, video);
            push_tag(body, 8, ts + 20, &[0xaf, 0x01, 0x21]);
        }
    }

    /// 音频、视频各自的落盘时间戳必须单调不减，返回（音频, 视频）时间戳。
    fn assert_tracks_monotonic(written: &[(u8, u32)]) -> (Vec<u32>, Vec<u32>) {
        let track = |kind: u8| -> Vec<u32> {
            written
                .iter()
                .filter(|(t, _)| *t == kind)
                .map(|(_, ts)| *ts)
                .collect()
        };
        let (audio, video) = (track(8), track(9));
        for (name, ts) in [("audio", &audio), ("video", &video)] {
            assert!(
                ts.windows(2).all(|w| w[0] <= w[1]),
                "{name} timestamps go backwards: {ts:?}"
            );
        }
        (audio, video)
    }

    /// 斗鱼 CDN 切换（日志里的 `Non-monotonous DTS ... previous: 4877, current: 0`）：时间戳归 0，
    /// 切换瞬间夹着一个空的视频 tag，随后重发 onMetaData 与序列头，最后连接在一个 tag 中间断开。
    /// 录制要一直录到断开为止并正常结束：空 tag 丢掉，切换后的时间戳接在切换前后面，
    /// 不能因为时间戳回退、空 tag 或残缺的结尾把整场录制当成失败。
    #[tokio::test]
    async fn douyu_cdn_switch_keeps_recording_across_the_timestamp_reset() {
        let mut body = vec![0, 0, 0, 0];
        douyu_segment(&mut body, 0, 122); // 视频最后一帧在 4840 ms，音频在 4860 ms
        push_tag(&mut body, 9, 0, &[]); // 切换瞬间的空视频 tag
        douyu_segment(&mut body, 0, 50);
        let source = tag_timestamps(&body, 4);
        body.extend_from_slice(&[0x09, 0x00, 0x00, 0x06, 0x00]); // 下一个 tag 头只到了 5 字节

        let (result, data) = record_unsegmented(body.into()).await;
        result.expect("a CDN switch must not end the recording with an error");
        let written = tag_timestamps(&data, 13);
        let (_, video) = assert_tracks_monotonic(&written);

        // 空 tag 之外的每个 tag 都落盘
        assert_eq!(written.len(), source.len() - 1);
        // 切换前 122 帧 + 两次序列头 + 切换后 50 帧
        assert_eq!(video.len(), 122 + 2 + 50);
        // 切换后的帧接在切换前最后一帧之后，间隔与源流一致，而不是从 0 重来
        let after_switch = &video[123..];
        assert!(
            after_switch.iter().all(|&ts| ts >= 4840),
            "{after_switch:?}"
        );
        assert_eq!(
            after_switch[after_switch.len() - 1] - after_switch[1],
            49 * 40
        );
    }

    /// 推流端重连时，有的 CDN 在原连接上重新发一遍 FLV 文件头，再从时间戳 0 开始发新流。
    /// 文件头要跳过，录制接着进行，而不是把 `FLV` 当成 tag 头解析失败。
    #[tokio::test]
    async fn a_resent_flv_file_header_does_not_end_the_recording() {
        let mut body = vec![0, 0, 0, 0];
        douyu_segment(&mut body, 0, 30);
        let before = tag_timestamps(&body, 4).len();
        body.extend_from_slice(b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00");
        let mut rest = Vec::new();
        douyu_segment(&mut rest, 0, 30);
        let after = tag_timestamps(&rest, 0).len();
        body.extend_from_slice(&rest);

        let (result, data) = record_unsegmented(body.into()).await;
        result.expect("a resent FLV header must not end the recording");
        let written = tag_timestamps(&data, 13);
        assert_eq!(written.len(), before + after);
        let (_, video) = assert_tracks_monotonic(&written);
        assert!(video[video.len() - 1] >= 29 * 40 + 29 * 40);

        // 连接断在重发的文件头中间：按正常断流结束，此前的内容都已落盘
        let mut cut = vec![0, 0, 0, 0];
        douyu_segment(&mut cut, 0, 30);
        cut.extend_from_slice(b"FLV\x01\x05\x00\x00\x00\x09\x00\x00");
        let (result, data) = record_unsegmented(cut.into()).await;
        result.expect("a cut inside a resent header ends the stream normally");
        assert_eq!(tag_timestamps(&data, 13).len(), before);
    }

    /// 一个有效 tag 都还没读到就断开或解析失败：照旧报错（地址不对、根本不是 FLV 流），
    /// 与 stream-gears 的 `download` 对 `truncated.flv` / `bad-script.flv` 抛错的约定一致。
    #[tokio::test]
    async fn problems_before_the_first_valid_tag_are_still_errors() {
        let mut truncated = vec![0, 0, 0, 0];
        truncated.extend_from_slice(&[0x09, 0x00, 0x00, 0x10, 0x00]);
        let (result, _) = record_unsegmented(truncated.into()).await;
        assert!(result.is_err());

        let mut bad_script = vec![0, 0, 0, 0];
        push_tag(&mut bad_script, 18, 0, &[0x02, 0x00, 0x00]);
        let (result, _) = record_unsegmented(bad_script.into()).await;
        let error = result.expect_err("a malformed first tag must be reported");
        assert!(error.to_string().contains("script tag"), "{error}");
    }

    /// 流开头正常、之后连续几十个 tag 都解析不了：流已错位，报错而不是一直跳过去。
    #[tokio::test]
    async fn a_run_of_malformed_tags_is_an_error() {
        let mut body = vec![0, 0, 0, 0];
        douyu_segment(&mut body, 0, 10);
        for _ in 0..=super::MAX_CONSECUTIVE_MALFORMED_TAGS {
            push_tag(&mut body, 9, 400, &[]);
        }
        douyu_segment(&mut body, 400, 10);
        let (result, data) = record_unsegmented(body.into()).await;
        assert!(result.is_err(), "{result:?}");
        // 出错之前读到的都已落盘
        assert_eq!(keyframes(&data), 1);
    }

    /// HEVC / AV1 的流照常录制：老式 codec id 12/13 与 Enhanced-FLV 的 `hvc1` / `av01` 都逐字节
    /// 落盘，视频 tag 不是被跳过、也不会录出一个只有音频的文件。
    #[tokio::test]
    async fn hevc_and_av1_streams_are_recorded_verbatim() {
        let cases = [
            // 国内 CDN 常用的 HEVC / AV1 codec id：载荷与 AVC 同构（序列头 / 关键帧 / 普通帧）
            (
                "HEVC (codec id 12)",
                vec![0x1c, 0x00, 0, 0, 0, 0x01, 0x64],
                vec![0x1c, 0x01, 0, 0, 0, 0xaa],
                vec![0x2c, 0x01, 0, 0, 0, 0xbb],
            ),
            (
                "AV1 (codec id 13)",
                vec![0x1d, 0x00, 0, 0, 0, 0x0a, 0x0b],
                vec![0x1d, 0x01, 0, 0, 0, 0xaa],
                vec![0x2d, 0x01, 0, 0, 0, 0xbb],
            ),
            // Enhanced-FLV：IsExHeader 位 + FourCC，CodedFrames 带 3 字节 composition time
            (
                "Enhanced-FLV hvc1",
                vec![0x90, b'h', b'v', b'c', b'1', 0x01, 0x64],
                vec![0x91, b'h', b'v', b'c', b'1', 0, 0, 0, 0xaa],
                vec![0xa1, b'h', b'v', b'c', b'1', 0, 0, 0, 0xbb],
            ),
            (
                "Enhanced-FLV av01",
                vec![0x90, b'a', b'v', b'0', b'1', 0x0a, 0x0b],
                vec![0x91, b'a', b'v', b'0', b'1', 0, 0, 0, 0xaa],
                vec![0xa1, b'a', b'v', b'0', b'1', 0, 0, 0, 0xbb],
            ),
        ];
        for (name, sequence_header, keyframe, inter) in cases {
            let mut body = vec![0, 0, 0, 0];
            push_tag(&mut body, 18, 0, &META);
            push_tag(&mut body, 9, 0, &sequence_header);
            push_tag(&mut body, 8, 0, &AAC_SEQUENCE_HEADER);
            for i in 0..50u32 {
                let video = if i % 25 == 0 { &keyframe } else { &inter };
                push_tag(&mut body, 9, i * 40, video);
                push_tag(&mut body, 8, i * 40 + 20, &[0xaf, 0x01, 0x21]);
            }
            let (result, data) = record_unsegmented(body.clone().into()).await;
            result.unwrap_or_else(|e| panic!("{name} 应该能录：{e}"));
            // 每个 tag（含全部视频 tag）原样落盘，时间戳没有被改写
            assert_eq!(&data[13..], &body[4..], "{name}：源流的每个 tag 都要落盘");
            let video_tags: Vec<(u8, u32)> = tag_timestamps(&data, 13)
                .into_iter()
                .filter(|(tag_type, _)| *tag_type == 9)
                .collect();
            // 1 个序列头 + 50 个视频帧（每 25 帧一个关键帧）
            assert_eq!(video_tags.len(), 51, "{name}：视频 tag 一个都不能少");
            assert_eq!(video_tags[0].1, 0);
            assert_eq!(video_tags[50].1, 49 * 40);
            assert!(
                data.windows(keyframe.len()).any(|w| w == &keyframe[..]),
                "{name}：关键帧必须写进文件"
            );
            assert!(
                data.windows(sequence_header.len())
                    .any(|w| w == &sequence_header[..]),
                "{name}：序列头必须写进文件"
            );
        }
    }

    /// 真正不支持的编码（Enhanced-FLV 的 VP9）仍然报错：整条视频轨录不了，不能悄悄录成纯音频文件。
    #[tokio::test]
    async fn an_unsupported_codec_is_an_error_not_an_audio_only_recording() {
        let mut body = vec![0, 0, 0, 0];
        push_tag(&mut body, 18, 0, &META);
        push_tag(&mut body, 8, 0, &AAC_SEQUENCE_HEADER);
        for i in 0..50u32 {
            let video: &[u8] = if i % 25 == 0 {
                &[0x91, b'v', b'p', b'0', b'9', 0, 0, 0, 0xaa]
            } else {
                &[0xa1, b'v', b'p', b'0', b'9', 0, 0, 0, 0xbb]
            };
            push_tag(&mut body, 9, i * 40, video);
            push_tag(&mut body, 8, i * 40 + 20, &[0xaf, 0x01, 0x21]);
        }
        let (result, _) = record_unsegmented(body.into()).await;
        let error = result.expect_err("an unsupported codec must not be recorded as audio only");
        assert!(error.to_string().contains("VP9"), "{error}");
        assert!(
            !error.to_string().contains("只支持 H.264"),
            "错误文案得说清楚支持哪些编码：{error}"
        );
    }

    /// 序列头变化（编码器重启、换编码参数）时另开分段：每个分段都自带序列头，且序列头在第一个
    /// 关键帧之前 —— 新分段少了它就没法解码。
    #[tokio::test]
    async fn a_changed_hevc_sequence_header_starts_a_new_segment() {
        use crate::downloader::util::{LifecycleFile, Segmentable};
        use std::sync::{Arc, Mutex};

        let first_header = [0x90, b'h', b'v', b'c', b'1', 0x01, 0x64, 0x00, 0x1f];
        let second_header = [0x90, b'h', b'v', b'c', b'1', 0x01, 0x64, 0x00, 0x2f];
        let keyframe = [0x91, b'h', b'v', b'c', b'1', 0, 0, 0, 0xaa];
        let inter = [0xa1, b'h', b'v', b'c', b'1', 0, 0, 0, 0xbb];

        let mut body = vec![0, 0, 0, 0];
        push_tag(&mut body, 18, 0, &META);
        push_tag(&mut body, 8, 0, &AAC_SEQUENCE_HEADER);
        push_tag(&mut body, 9, 0, &first_header);
        for i in 0..4u32 {
            push_tag(&mut body, 9, 1000 + i * 40, &keyframe);
            push_tag(&mut body, 8, 1000 + i * 40 + 20, &[0xaf, 0x01, 0x21]);
        }
        // 编码器重启：新的序列头跟着新的关键帧来
        push_tag(&mut body, 9, 1400, &second_header);
        for i in 0..4u32 {
            push_tag(
                &mut body,
                9,
                1400 + i * 40,
                if i == 0 { &keyframe } else { &inter },
            );
            push_tag(&mut body, 8, 1400 + i * 40 + 20, &[0xaf, 0x01, 0x21]);
        }

        let http_resp = http::Response::builder().status(200).body(body).unwrap();
        let connection = super::Connection::new(reqwest::Response::from(http_resp));
        let dir = tempfile::tempdir().unwrap();
        let segments: Arc<Mutex<Vec<std::path::PathBuf>>> = Arc::default();
        let file = LifecycleFile::with_hook(dir.path().join("rec").to_str().unwrap(), "flv", {
            let segments = segments.clone();
            let dir = dir.path().to_path_buf();
            move |name: &str| {
                let mut segments = segments.lock().unwrap();
                let path = dir.join(format!("seg-{:04}.flv", segments.len()));
                std::fs::rename(name, &path).unwrap();
                segments.push(path);
            }
        });
        // 不按大小 / 时长分段，只有序列头变化能切开
        super::parse_flv(connection, file, Segmentable::new(None, None), None)
            .await
            .unwrap();

        let segments = segments.lock().unwrap();
        assert!(
            segments.len() >= 2,
            "the changed sequence header must split the recording, got {} segment(s)",
            segments.len()
        );
        for path in segments.iter() {
            let bytes = std::fs::read(path).unwrap();
            let header_at = bytes
                .windows(first_header.len())
                .position(|w| w == &first_header[..] || w == &second_header[..])
                .unwrap_or_else(|| panic!("{}: no video sequence header", path.display()));
            let keyframe_at = bytes
                .windows(keyframe.len())
                .position(|w| w == &keyframe[..])
                .unwrap_or_else(|| panic!("{}: no keyframe", path.display()));
            assert!(
                header_at < keyframe_at,
                "{}: the sequence header must come before the first keyframe",
                path.display()
            );
        }
        // 第一个分段带旧序列头，最后一个分段带新的
        let first = std::fs::read(&segments[0]).unwrap();
        let last = std::fs::read(segments.last().unwrap()).unwrap();
        assert!(
            first
                .windows(first_header.len())
                .any(|w| w == &first_header[..])
        );
        assert!(
            last.windows(second_header.len())
                .any(|w| w == &second_header[..]),
            "the new segment must carry the new sequence header"
        );
    }
}
