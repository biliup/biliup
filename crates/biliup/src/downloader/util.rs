use crate::downloader::index_tap::{FileTap, IndexTap};
use chrono::{DateTime, Local};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use std::time::Duration;
use tokio::sync::Notify;
use tracing::{error, info};

pub type CallbackFn<'a> = Box<dyn FnMut(&str) + Send + Sync + 'a>;

/// 已写盘字节的原子累计，供录制线程之外（如 Web 接口）读取实时速率。
///
/// 写盘路径上只做一次 `fetch_add` 和一次原子读：不 await、不会失败，
/// 因此不改变录制的任何控制流。有人通过 [`ByteCounter::watch`] 等新数据时才顺带
/// 唤醒它们（这时才会碰 [`Notify`] 内部的锁），没人等时不加锁。
/// `Clone` 得到的是同一计数器的另一个句柄。
#[derive(Debug, Clone, Default)]
pub struct ByteCounter(Arc<CounterInner>);

#[derive(Debug, Default)]
struct CounterInner {
    total: AtomicU64,
    watchers: AtomicUsize,
    grown: Notify,
}

impl ByteCounter {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn add(&self, bytes: u64) {
        // 与 `ByteWatch::grown_since` 的「先登记再读总数」配对，两边都用 SeqCst，
        // 保证等待方要么读到新总数、要么被这里唤醒
        self.0.total.fetch_add(bytes, Ordering::SeqCst);
        if self.0.watchers.load(Ordering::SeqCst) > 0 {
            self.0.grown.notify_waiters();
        }
    }

    pub fn total(&self) -> u64 {
        self.0.total.load(Ordering::Relaxed)
    }

    /// 订阅「又写了新数据」的通知（DVR 回看跟随正在写的分段时用）。
    pub fn watch(&self) -> ByteWatch {
        self.0.watchers.fetch_add(1, Ordering::SeqCst);
        ByteWatch(self.0.clone())
    }
}

/// [`ByteCounter::watch`] 的句柄，drop 时退订。
#[derive(Debug)]
pub struct ByteWatch(Arc<CounterInner>);

impl ByteWatch {
    /// 等到累计字节数超过 `seen`，返回新的累计值；已经超过就立即返回。
    pub async fn grown_since(&self, seen: u64) -> u64 {
        loop {
            let notified = self.0.grown.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let total = self.0.total.load(Ordering::SeqCst);
            if total > seen {
                return total;
            }
            notified.await;
        }
    }

    pub fn total(&self) -> u64 {
        self.0.total.load(Ordering::Relaxed)
    }
}

impl Drop for ByteWatch {
    fn drop(&mut self) {
        self.0.watchers.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Debug, Clone)]
pub struct Segmentable {
    time: Time,
    size: Size,
}

#[derive(Debug, Clone)]
struct Time {
    expected: Option<Duration>,
    start: Duration,
    current: Duration,
}

#[derive(Debug, Clone)]
struct Size {
    expected: Option<u64>,
    current: u64,
}

impl Segmentable {
    pub fn new(expected_time: Option<Duration>, expected_size: Option<u64>) -> Self {
        Self {
            time: Time {
                expected: expected_time,
                start: Duration::ZERO,
                current: Duration::ZERO,
            },
            size: Size {
                expected: expected_size,
                current: 0,
            },
        }
    }

    /// 检查是否需要分割 - 只要时间或大小任一条件满足就返回 true
    pub fn needed(&self) -> bool {
        let time_exceeded = self.time_needed();
        let size_exceeded = self.size_needed();
        let result = time_exceeded || size_exceeded;

        // 添加调试信息
        if result {
            self.log_segmentation_reason(time_exceeded, size_exceeded);
        }

        result
    }

    fn elapsed_time(&self) -> Duration {
        self.time.current.saturating_sub(self.time.start)
    }

    /// 检查单独的时间条件
    pub fn time_needed(&self) -> bool {
        if let Some(expected_time) = self.time.expected {
            self.elapsed_time() >= expected_time
        } else {
            false
        }
    }

    /// 检查单独的大小条件
    pub fn size_needed(&self) -> bool {
        if let Some(expected_size) = self.size.expected {
            self.size.current >= expected_size
        } else {
            false
        }
    }

    /// 记录分割原因的调试信息
    fn log_segmentation_reason(&self, time_exceeded: bool, size_exceeded: bool) {
        match (time_exceeded, size_exceeded) {
            (true, true) => {
                tracing::info!(
                    "Segmentation needed: Both time ({:?} >= {:?}) and size ({} >= {}) conditions met",
                    self.elapsed_time(),
                    self.time.expected.unwrap(),
                    self.size.current,
                    self.size.expected.unwrap()
                );
            }
            (true, false) => {
                tracing::info!(
                    "Segmentation needed: Time condition met ({:?} >= {:?})",
                    self.elapsed_time(),
                    self.time.expected.unwrap()
                );
            }
            (false, true) => {
                tracing::info!(
                    "Segmentation needed: Size condition met ({} >= {})",
                    self.size.current,
                    self.size.expected.unwrap()
                );
            }
            (false, false) => {} // 不应该到达这里，因为只有在需要分割时才调用
        }
    }

    pub fn increase_time(&mut self, number: Duration) {
        self.time.current += number
    }

    pub fn set_time_position(&mut self, number: Duration) {
        self.time.current = number
    }

    pub fn set_start_time(&mut self, number: Duration) {
        self.time.start = number
    }

    pub fn increase_size(&mut self, number: u64) {
        self.size.current += number
    }

    pub fn set_size_position(&mut self, number: u64) {
        self.size.current = number
    }

    /// 重置计数器，通常在创建新分割后调用
    pub fn reset(&mut self) {
        self.size.current = 0;
        self.time.start = self.time.current; // 保持当前时间位置，但重置起始点
    }

    /// 完全重置所有状态
    pub fn full_reset(&mut self) {
        self.size.current = 0;
        self.time.current = Duration::ZERO;
        self.time.start = Duration::ZERO;
    }
}

impl Default for Segmentable {
    fn default() -> Self {
        Self::new(None, None)
    }
}

/// Shared lazy-open/flush/cleanup/Drop state for segment writers (`FlvFile`, `TsFile`).
#[derive(Default)]
pub(crate) struct SegmentState {
    buf_writer: Option<std::io::BufWriter<fs::File>>,
    finished: bool,
    pub(crate) pos: u64,
    pub(crate) index: Option<FileTap>,
}

impl SegmentState {
    pub(crate) fn ensure_open<F>(
        &mut self,
        file: &mut LifecycleFile<'_>,
        label: &str,
        init_pos: u64,
        init_writer: F,
    ) -> std::io::Result<&mut std::io::BufWriter<fs::File>>
    where
        F: FnOnce(&mut std::io::BufWriter<fs::File>) -> std::io::Result<()>,
    {
        if self.buf_writer.is_none() {
            let path = file.create()?;
            let out = fs::File::create(&path).map_err(|e| {
                std::io::Error::new(
                    e.kind(),
                    format!("Unable to create {label} {}", path.display()),
                )
            })?;
            info!("create {label} {}", path.display());
            let mut buf_writer = std::io::BufWriter::new(out);
            init_writer(&mut buf_writer)?;
            let index = file.index.as_ref().map(|tap| tap.open(&file.path));
            self.pos = init_pos;
            self.index = index;
            self.buf_writer = Some(buf_writer);
        }
        Ok(self.buf_writer.as_mut().expect("buf_writer initialized"))
    }

    pub(crate) fn finish(
        &mut self,
        file: &mut LifecycleFile<'_>,
        keep_segment: bool,
    ) -> std::io::Result<()> {
        self.finished = true;
        if !keep_segment {
            if let Some(index) = self.index.take() {
                index.mark_lost();
            }
            drop(self.buf_writer.take());
            if !file.path.as_os_str().is_empty() {
                let _ = fs::remove_file(&file.path);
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
        file.finish(&mut buf_writer)
    }

    pub(crate) fn reset(&mut self) {
        self.buf_writer = None;
        self.finished = false;
        self.pos = 0;
        self.index = None;
    }

    pub(crate) fn finish_on_drop(&mut self, file: &mut LifecycleFile<'_>, keep_segment: bool) {
        if !self.finished
            && let Err(e) = self.finish(file, keep_segment)
        {
            error!("{e}");
        }
    }
}

pub struct LifecycleFile<'a> {
    pub fmt_file_name: String,
    pub file_name: String,
    pub path: PathBuf,
    pub hook: CallbackFn<'a>,
    /// 每个分段文件 [`Self::create`] 时调用，参数是带 `.part` 的临时路径。
    pub start_hook: Option<CallbackFn<'a>>,
    pub extension: &'static str,
    /// 写入这一系列分段文件的字节累计（跨分段，不随 `create_new` 归零）。
    pub bytes_written: ByteCounter,
    /// 关键帧索引旁路：写盘处把每个分段写了什么交给索引任务，见 [`IndexTap`]。
    pub index: Option<IndexTap>,
    /// 当前分段格式化后的不含扩展名基准路径，用于同秒切段或收尾重命名冲突时按 `-1`, `-2` 递增避让。
    stem: String,
}

fn candidate_paths(stem: &str, extension: &str, suffix: usize) -> (String, PathBuf) {
    let file_name = if suffix == 0 {
        format!("{stem}.{extension}")
    } else {
        format!("{stem}-{suffix}.{extension}")
    };
    let part_path = PathBuf::from(format!("{file_name}.part"));
    (file_name, part_path)
}

fn path_exists(path: impl AsRef<Path>) -> bool {
    fs::symlink_metadata(path).is_ok()
}

impl<'a> LifecycleFile<'a> {
    pub fn new(fmt_file_name: &str, extension: &'static str) -> Self {
        Self::with_hook(fmt_file_name, extension, |_| {})
    }

    pub fn with_hook<F>(fmt_file_name: &str, extension: &'static str, hook: F) -> Self
    where
        F: FnMut(&str) + Send + Sync + 'a,
    {
        Self {
            fmt_file_name: fmt_file_name.to_string(),
            file_name: "".to_string(),
            path: Default::default(),
            hook: Box::new(hook),
            start_hook: None,
            extension,
            bytes_written: ByteCounter::new(),
            index: None,
            stem: String::new(),
        }
    }

    /// 开始写每个分段文件时回调（参数为 `.part` 临时路径）。
    pub fn with_start_hook<F>(mut self, hook: F) -> Self
    where
        F: FnMut(&str) + Send + Sync + 'a,
    {
        self.start_hook = Some(Box::new(hook));
        self
    }

    /// 让写盘字节累计到调用方持有的计数器上（例如按录制任务汇总速率）。
    pub fn with_counter(mut self, counter: ByteCounter) -> Self {
        self.bytes_written = counter;
        self
    }

    /// 边写边建关键帧索引，见 [`IndexTap`]。
    pub fn with_index_tap(mut self, index: Option<IndexTap>) -> Self {
        self.index = index;
        self
    }

    pub fn create(&mut self) -> Result<&Path, std::io::Error> {
        // 构建最终文件名；若同秒二次切段或使用无时间占位符的静态文件名导致目标文件（或 .part）已存在，
        // 自动追加 `-1`, `-2`, ... 后缀避让，绝不覆盖已完成录像。
        self.stem = format_filename(&self.fmt_file_name);
        let mut suffix = 0usize;
        let (file_name, part_path) = loop {
            let (file_name, part_path) = candidate_paths(&self.stem, self.extension, suffix);
            if !path_exists(&file_name) && !path_exists(&part_path) {
                break (file_name, part_path);
            }
            suffix += 1;
        };
        self.file_name = file_name;
        self.path = part_path;

        // 确保父目录存在
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }

        info!("Save to {}", self.path.display());
        if let Some(hook) = self.start_hook.as_mut() {
            hook(&self.path.to_string_lossy());
        }
        Ok(self.path.as_path())
    }

    pub fn rename(&mut self) {
        // 若录制期间目标路径已被其他文件占据，同样按 `-1`, `-2`, ... 后缀避让后再转正
        if path_exists(&self.file_name) {
            let fallback_stem;
            let stem = if !self.stem.is_empty() {
                self.stem.as_str()
            } else {
                let ext_suffix = format!(".{}", self.extension);
                fallback_stem = self
                    .file_name
                    .strip_suffix(&ext_suffix)
                    .unwrap_or(&self.file_name)
                    .to_string();
                fallback_stem.as_str()
            };
            let mut suffix = 1usize;
            loop {
                let (candidate, candidate_part) = candidate_paths(stem, self.extension, suffix);
                if !path_exists(&candidate)
                    && (candidate_part == self.path || !path_exists(&candidate_part))
                {
                    self.file_name = candidate;
                    break;
                }
                suffix += 1;
            }
        }
        // 去掉 .part 后缀
        match fs::rename(&self.path, &self.file_name) {
            Ok(_) => (self.hook)(&self.file_name),
            Err(e) => {
                error!("drop {} {e}", self.path.display())
            }
        }
    }

    /// 结束当前分段：先把 `writer` 缓冲的数据写进文件并检查错误，再去掉 `.part` 后缀、触发钩子，
    /// 钩子（上传、`FileValidator`）看到的文件大小即最终大小。
    ///
    /// flush 失败（如盘满）时，已经写进文件的部分照常改名交给钩子，不留下没人处理的 `.part`；
    /// 错误返回给调用方。
    pub fn finish(&mut self, writer: &mut impl Write) -> std::io::Result<()> {
        let flushed = writer.flush().map_err(|e| {
            std::io::Error::new(e.kind(), format!("flush {}: {e}", self.path.display()))
        });
        self.rename();
        flushed
    }
}

pub fn format_filename(file_name: &str) -> String {
    format_filename_at(file_name, &Local::now())
}

fn format_filename_at(file_name: &str, local: &DateTime<Local>) -> String {
    let mut out = String::with_capacity(file_name.len());
    match local
        .format_with_items(chrono::format::StrftimeItems::new_lenient(file_name))
        .write_to(&mut out)
    {
        Ok(()) => out,
        Err(_) => file_name.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    #[test]
    fn it_works() -> Result<(), Box<dyn std::error::Error>> {
        let mut p = PathBuf::from("/feel/the");

        p.set_extension("force");
        assert_eq!(Path::new("/feel/the.force"), p.as_path());

        p.set_extension("");
        assert_eq!(Path::new("/feel/the"), p.as_path());

        Ok(())
    }

    #[test]
    fn byte_counter_clones_share_one_total() {
        let counter = ByteCounter::new();
        let handle = counter.clone();
        counter.add(10);
        handle.add(5);
        assert_eq!(counter.total(), 15);
        assert_eq!(handle.total(), 15);

        let file = LifecycleFile::new("x", "flv").with_counter(counter.clone());
        file.bytes_written.add(1);
        assert_eq!(counter.total(), 16);
    }

    #[tokio::test]
    async fn byte_watch_wakes_on_growth_and_unsubscribes_on_drop() {
        let counter = ByteCounter::new();
        counter.add(3);
        let watch = counter.watch();
        assert_eq!(watch.grown_since(0).await, 3);

        let writer = counter.clone();
        let waiter = tokio::spawn(async move { watch.grown_since(3).await });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        writer.add(4);
        let total = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("add 之后应当被唤醒")
            .unwrap();
        assert_eq!(total, 7);
        assert_eq!(counter.0.watchers.load(Ordering::SeqCst), 0);

        let watch = counter.watch();
        let waiter = tokio::spawn(async move { watch.grown_since(10).await });
        writer.add(2);
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished(), "还没超过给定的门槛");
        writer.add(2);
        let total = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(total, 11);
    }

    /// flush 失败时不再静默：错误返回给调用方，已写入的部分照常改名交给钩子。
    #[test]
    fn finish_reports_a_failed_flush_and_still_hands_the_file_over() {
        struct FullDisk;
        impl std::io::Write for FullDisk {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::StorageFull.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::ErrorKind::StorageFull.into())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let hooked: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let mut file = LifecycleFile::with_hook(dir.path().join("rec").to_str().unwrap(), "flv", {
            let hooked = hooked.clone();
            move |name: &str| hooked.lock().unwrap().push(name.to_string())
        });
        let part = file.create().unwrap().to_path_buf();
        fs::write(&part, b"FLV").unwrap();

        let err = file.finish(&mut FullDisk).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::StorageFull);
        assert!(err.to_string().contains("rec.flv.part"), "{err}");
        assert!(!part.exists());
        assert_eq!(*hooked.lock().unwrap(), vec![file.file_name.clone()]);
        assert_eq!(fs::read(&file.file_name).unwrap(), b"FLV");
    }

    #[test]
    fn lifecycle_file_appends_disambiguating_suffixes_instead_of_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let stem = dir.path().join("room-123");
        let started: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let finalized: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();

        let mut file = LifecycleFile::with_hook(stem.to_str().unwrap(), "flv", {
            let finalized = finalized.clone();
            move |name: &str| finalized.lock().unwrap().push(name.to_string())
        })
        .with_start_hook({
            let started = started.clone();
            move |part: &str| started.lock().unwrap().push(part.to_string())
        });

        // 同秒或静态文件名连续写出 3 个分段：分别落为 room-123.flv, room-123-1.flv, room-123-2.flv
        for payload in [b"seg-0".as_slice(), b"seg-1", b"seg-2"] {
            let part = file.create().unwrap().to_path_buf();
            let mut writer = fs::File::create(&part).unwrap();
            writer.write_all(payload).unwrap();
            file.finish(&mut writer).unwrap();
        }

        let expected_final = vec![
            dir.path()
                .join("room-123.flv")
                .to_string_lossy()
                .into_owned(),
            dir.path()
                .join("room-123-1.flv")
                .to_string_lossy()
                .into_owned(),
            dir.path()
                .join("room-123-2.flv")
                .to_string_lossy()
                .into_owned(),
        ];
        let expected_parts: Vec<String> =
            expected_final.iter().map(|p| format!("{p}.part")).collect();
        assert_eq!(*started.lock().unwrap(), expected_parts);
        assert_eq!(*finalized.lock().unwrap(), expected_final);
        assert_eq!(fs::read(&expected_final[0]).unwrap(), b"seg-0");
        assert_eq!(fs::read(&expected_final[1]).unwrap(), b"seg-1");
        assert_eq!(fs::read(&expected_final[2]).unwrap(), b"seg-2");

        // 即使在 create() 之后、finish()/rename() 之前外部创建了同名目标文件，rename 也会继续避让
        let mut race_file = LifecycleFile::new(dir.path().join("race").to_str().unwrap(), "ts");
        let part = race_file.create().unwrap().to_path_buf();
        let mut writer = fs::File::create(&part).unwrap();
        writer.write_all(b"new-segment").unwrap();
        fs::write(dir.path().join("race.ts"), b"existing-completed").unwrap();
        race_file.finish(&mut writer).unwrap();

        assert_eq!(
            Path::new(&race_file.file_name),
            dir.path().join("race-1.ts")
        );
        assert_eq!(
            fs::read(dir.path().join("race.ts")).unwrap(),
            b"existing-completed"
        );
        assert_eq!(
            fs::read(dir.path().join("race-1.ts")).unwrap(),
            b"new-segment"
        );
    }

    #[test]
    fn test_segmentation_logic() -> Result<(), Box<dyn std::error::Error>> {
        // 测试时间分割
        let mut seg = Segmentable::new(Some(Duration::from_secs(10)), None);
        assert!(!seg.needed());

        seg.increase_time(Duration::from_secs(15));
        assert!(seg.needed());
        assert!(seg.time_needed());
        assert!(!seg.size_needed());

        // 测试大小分割
        let mut seg = Segmentable::new(None, Some(1024));
        assert!(!seg.needed());

        seg.increase_size(2048);
        assert!(seg.needed());
        assert!(!seg.time_needed());
        assert!(seg.size_needed());

        // 测试双重条件
        let mut seg = Segmentable::new(Some(Duration::from_secs(10)), Some(1024));
        assert!(!seg.needed());

        // 只满足时间条件
        seg.increase_time(Duration::from_secs(15));
        assert!(seg.needed());

        // 重置并只满足大小条件
        seg.full_reset();
        seg.increase_size(2048);
        assert!(seg.needed());

        // 同时满足两个条件
        seg.increase_time(Duration::from_secs(15));
        assert!(seg.needed());
        assert!(seg.time_needed());
        assert!(seg.size_needed());

        Ok(())
    }

    #[test]
    fn format_filename_never_panics_on_dangling_or_invalid_percent_specifiers() {
        use chrono::TimeZone;

        let fixed = Local.with_ymd_and_hms(2026, 5, 6, 7, 8, 9).unwrap();
        assert_eq!(format_filename_at("%", &fixed), "%");
        assert_eq!(format_filename_at("live_%", &fixed), "live_%");
        assert_eq!(format_filename_at("100%游戏_%Q_%", &fixed), "100%游戏_%Q_%");
        assert_eq!(
            format_filename_at("100%达成_%Y-%m-%dT%H_%M_%S_%", &fixed),
            "100%达成_2026-05-06T07_08_09_%"
        );
        assert_eq!(format_filename("plain_title_%"), "plain_title_%");
    }
}
