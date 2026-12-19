use crate::downloader::flv_parser::{
    AACPacketType, AVCPacketType, CodecId, FrameType, ScriptData, SoundFormat, SoundRate,
    SoundSize, SoundType, TagHeader, TagType,
};

use crate::downloader::index_tap::FileTap;
use crate::downloader::util::LifecycleFile;
use byteorder::{BigEndian, WriteBytesExt};
use bytes::Bytes;
use serde::Serialize;
use std::fs::File;
use std::io::{BufWriter, Write};

use tracing::{error, info};

const FLV_HEADER: [u8; 9] = [
    0x46, // 'F'
    0x4c, //'L'
    0x56, //'V'
    0x01, //version
    0x05, //00000101  audio tag  and video tag
    0x00, 0x00, 0x00, 0x09, //flv header size
]; // 9

pub struct FlvFile<'a> {
    buf_writer: Option<BufWriter<File>>,
    pub file: LifecycleFile<'a>,
    /// 当前分段已交给 [`LifecycleFile::finish`]，`Drop` 不再重复改名、触发钩子。
    finished: bool,
    /// 当前分段是否已写入至少一个音视频媒体 tag（避免仅含 13 字节文件头或脚本 tag 的空文件落盘转正）。
    has_media_tag: bool,
    /// 当前分段已写的字节数（含文件头），即下一个 tag 的偏移。
    pos: u64,
    index: Option<FileTap>,
}

impl<'a> FlvFile<'a> {
    pub fn new(file: LifecycleFile<'a>) -> std::io::Result<Self> {
        Ok(Self {
            buf_writer: None,
            file,
            finished: false,
            has_media_tag: false,
            pos: 0,
            index: None,
        })
    }

    pub fn has_media_tag(&self) -> bool {
        self.has_media_tag
    }

    fn ensure_open(&mut self) -> std::io::Result<&mut BufWriter<File>> {
        if self.buf_writer.is_none() {
            let path = self.file.create()?;
            let buf_writer = Self::create(path)?;
            let index = self
                .file
                .index
                .as_ref()
                .map(|tap| tap.open(&self.file.path));
            self.pos = (FLV_HEADER.len() + 4) as u64;
            self.index = index;
            self.buf_writer = Some(buf_writer);
        }
        Ok(self.buf_writer.as_mut().expect("buf_writer initialized"))
    }

    /// 结束当前分段并开始下一个。当前分段 flush 失败时返回错误，不再开新文件。
    pub fn create_new(&mut self) -> std::io::Result<()> {
        self.finish()?;
        self.buf_writer = None;
        self.finished = false;
        self.has_media_tag = false;
        self.pos = 0;
        self.index = None;
        Ok(())
    }

    /// flush 并检查错误 → 去掉 `.part` → 触发钩子，见 [`LifecycleFile::finish`]。
    ///
    /// 若当前分段未写入任何音视频媒体 tag（例如仅创建了文件头或仅收到 `onMetaData` 脚本 tag 即断流），
    /// 则直接关闭句柄并清理临时 `.part` 文件，不转正为 `.flv`、也不触发分段完成钩子。
    fn finish(&mut self) -> std::io::Result<()> {
        self.finished = true;
        if !self.has_media_tag {
            if let Some(index) = self.index.take() {
                index.mark_lost();
            }
            drop(self.buf_writer.take());
            if !self.file.path.as_os_str().is_empty() {
                let _ = std::fs::remove_file(&self.file.path);
            }
            return Ok(());
        }
        let Some(mut buf_writer) = self.buf_writer.take() else {
            return Ok(());
        };
        // 先于改名钩子发出：录制器收到分段关闭时，索引任务队列里已有这个文件的全部事件
        if let Some(index) = self.index.take() {
            index.closed(self.pos);
        }
        self.file.finish(&mut buf_writer)
    }

    fn create<P: AsRef<std::path::Path>>(path: P) -> std::io::Result<BufWriter<File>> {
        let path = path.as_ref();
        let out = match File::create(path) {
            Ok(o) => o,
            Err(e) => {
                return Err(std::io::Error::new(
                    e.kind(),
                    format!("Unable to create flv file {}", path.display()),
                ));
            }
        };
        info!("create flv file {}", path.display());
        let mut buf_writer = BufWriter::new(out);
        buf_writer.write_all(&FLV_HEADER)?;
        Self::write_previous_tag_size(&mut buf_writer, 0)?;
        Ok(buf_writer)
    }

    pub fn write_tag(
        &mut self,
        tag_header: &TagHeader,
        body: &Bytes,
        previous_tag_size: &[u8],
    ) -> std::io::Result<usize> {
        self.write_tag_header(tag_header)?;
        let buf_writer = self.ensure_open()?;
        buf_writer.write_all(body)?;
        // write 允许部分写入，短写会静默丢字节并破坏 FLV 结构，必须用 write_all
        buf_writer.write_all(previous_tag_size)?;
        if matches!(tag_header.tag_type, TagType::Audio | TagType::Video) {
            self.has_media_tag = true;
        }
        let len = (11 + body.len() + previous_tag_size.len()) as u64;
        self.file.bytes_written.add(len);
        if let Some(index) = &self.index {
            index.flv_tag(
                self.pos,
                tag_header.tag_type as u8,
                tag_header.timestamp,
                body,
            );
        }
        self.pos += len;
        Ok(previous_tag_size.len())
    }

    pub fn write_tag_header(&mut self, tag_header: &TagHeader) -> std::io::Result<()> {
        let buf_writer = self.ensure_open()?;
        buf_writer.write_u8(tag_header.tag_type as u8)?;
        buf_writer.write_u24::<BigEndian>(tag_header.data_size)?;
        buf_writer.write_u24::<BigEndian>(tag_header.timestamp & 0xffffff)?;
        let timestamp_ext = ((tag_header.timestamp >> 24) & 0xff) as u8;
        buf_writer.write_u8(timestamp_ext)?;
        buf_writer.write_u24::<BigEndian>(tag_header.stream_id)
    }

    pub fn write_previous_tag_size(
        writer: &mut impl Write,
        previous_tag_size: u32,
    ) -> std::io::Result<usize> {
        let bytes = previous_tag_size.to_be_bytes();
        writer.write_all(&bytes)?;
        Ok(bytes.len())
    }
}

/// 分段没正常收尾就被丢弃（断流、出错、录制被停止）时照常收尾：flush、去掉 `.part`、触发钩子。
///
/// **未完成的录像一律保留，不删除**：FLV 截断后前面的内容仍可播放，删掉就等于丢掉这一段录像；
/// 读到一半断开的最后一个 tag 在 `httpflv` 里已经丢弃，不会写进文件。
impl Drop for FlvFile<'_> {
    fn drop(&mut self) {
        if !self.finished
            && let Err(e) = self.finish()
        {
            error!("{e}");
        }
    }
}

#[derive(Debug, PartialEq, Serialize)]
pub struct FlvTag<'a> {
    pub header: TagHeader,
    pub data: TagDataHeader<'a>,
}

pub fn to_json<T: ?Sized + Serialize>(mut writer: impl Write, t: &T) -> std::io::Result<usize> {
    serde_json::to_writer(&mut writer, t)?;
    writer.write_all(b"\n")?;
    Ok(1)
}

#[derive(Debug, PartialEq, Serialize)]
pub enum TagDataHeader<'a> {
    Audio {
        sound_format: SoundFormat,
        sound_rate: SoundRate,
        sound_size: SoundSize,
        sound_type: SoundType,
        packet_type: Option<AACPacketType>,
    },
    Video {
        frame_type: FrameType,
        codec_id: CodecId,
        packet_type: Option<AVCPacketType>,
        composition_time: Option<i32>,
        /// Enhanced-FLV（E-RTMP）的 FourCC；老式 FLV tag 没有这个字段。
        #[serde(skip_serializing_if = "Option::is_none")]
        fourcc: Option<&'a str>,
    },
    Script(ScriptData<'a>),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 模拟每次调用最多接受 1 字节的 Writer。
    /// 对这类 Writer，`write` 只写入部分数据也返回 Ok，必须用 `write_all` 才能保证完整写入。
    struct ShortWriter(Vec<u8>);

    impl Write for ShortWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let take = buf.len().min(1);
            self.0.extend_from_slice(&buf[..take]);
            Ok(take)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn previous_tag_size_is_fully_written_even_on_short_writes() {
        let mut writer = ShortWriter(Vec::new());
        let written = FlvFile::write_previous_tag_size(&mut writer, 0x0102_0304).unwrap();
        assert_eq!(written, 4);
        assert_eq!(writer.0, [0x01, 0x02, 0x03, 0x04]);
    }

    #[test]
    fn to_json_writes_trailing_newline_even_on_short_writes() {
        let mut writer = ShortWriter(Vec::new());
        to_json(&mut writer, &serde_json::json!({"k": "v"})).unwrap();
        assert!(writer.0.ends_with(b"\n"));
    }

    #[test]
    fn flv_file_without_media_tags_cleans_up_part_without_promoting_or_calling_hook() {
        use std::sync::{Arc, Mutex};

        let dir = tempfile::tempdir().unwrap();
        let stem = dir.path().join("script_only");
        let hooked: Arc<Mutex<Vec<String>>> = Arc::default();
        let file = LifecycleFile::with_hook(stem.to_str().unwrap(), "flv", {
            let hooked = hooked.clone();
            move |name: &str| hooked.lock().unwrap().push(name.to_string())
        });

        let mut flv = FlvFile::new(file).unwrap();
        let script_body = Bytes::from_static(&[
            0x02, 0x00, 0x0A, b'o', b'n', b'M', b'e', b't', b'a', b'D', b'a', b't', b'a', 0x05,
        ]);
        let script_header = TagHeader {
            tag_type: TagType::Script,
            data_size: script_body.len() as u32,
            timestamp: 0,
            stream_id: 0,
        };
        let prev = ((11 + script_body.len()) as u32).to_be_bytes();
        flv.write_tag(&script_header, &script_body, &prev).unwrap();
        assert!(dir.path().join("script_only.flv.part").exists());
        assert!(!flv.has_media_tag());

        drop(flv);
        assert!(hooked.lock().unwrap().is_empty());
        assert!(!dir.path().join("script_only.flv").exists());
        assert!(!dir.path().join("script_only.flv.part").exists());
    }
}
