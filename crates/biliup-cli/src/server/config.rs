use crate::server::auto_clip::settings::AutoClipConfig;
use crate::server::core::downloader::DownloaderType;
use crate::server::errors::{AppError, AppResult};
use crate::server::infrastructure::models::hook_step::HookStep;
use error_stack::{ResultExt, bail};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, fs, path::Path, path::PathBuf};
use struct_patch::Patch;

/// 直播预览的取流方式，见 [`Config::preview_transport`]。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PreviewTransport {
    /// 经 biliup 中转：复用正在写盘的那一路，不多拉 CDN
    #[default]
    Relay,
    /// 浏览器直连 CDN：每个观众自己拉一路，省服务器出口带宽
    Direct,
}

/// Mesio logs the proxy endpoint. Keep credentials and URL parameters out of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct MediaProxy(String);

impl MediaProxy {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for MediaProxy {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        const ERROR: &str =
            "expected an HTTP(S) proxy origin without credentials, path, query or fragment";
        let url = url::Url::parse(&value).map_err(|_| ERROR)?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.has_host()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(ERROR);
        }
        Ok(Self(url.origin().ascii_serialization()))
    }
}

/// 全局配置结构体
#[derive(bon::Builder, Debug, PartialEq, Clone, Serialize, Deserialize, Patch)]
#[patch(attribute(derive(Debug, Clone, Default, Deserialize, Serialize)))]
pub struct Config {
    // ===== 全局录播与上传设置 =====
    /// 下载器类型：streamlink | ffmpeg | stream-gears | sync-downloader | mesio | 自定义
    #[serde(default)]
    pub downloader: Option<DownloaderType>,

    /// Mesio 媒体请求的 HTTP(S) 代理。主播覆写缺省时继承，显式 null 恢复系统代理行为。
    #[patch(attribute(serde(
        default,
        deserialize_with = "deserialize_option_patch",
        skip_serializing_if = "Option::is_none"
    )))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mesio_media_proxy: Option<MediaProxy>,

    /// 外部下载器（如 yt-dlp / ytarchive）代理地址。缺省时回退 `mesio_media_proxy`。
    #[patch(attribute(serde(
        default,
        deserialize_with = "deserialize_option_patch",
        skip_serializing_if = "Option::is_none"
    )))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,

    /// 普通录像目录。与数据库和配置目录无关；节点级设置。
    #[patch(skip)]
    #[serde(default)]
    pub recording_dir: Option<String>,

    /// 边录边传额外保存本地目录（仅 sync-downloader）
    #[serde(default)]
    pub sync_save_dir: Option<String>,

    /// ffmpeg 可执行文件路径。不填时先用桌面版安装包自带的，再到 PATH 里找 `ffmpeg`。
    /// 全局生效，主播覆写里不能改。
    #[patch(skip)]
    #[serde(default)]
    pub ffmpeg_path: Option<String>,

    /// 弹幕字体目录：浏览器预览与合成（FFmpeg/libass）共用这里的字体。不填时用随包的
    /// Noto Sans CJK SC 与 Noto Emoji。填目录本身或它下面的 `fonts/` 都可以。
    #[patch(skip)]
    #[serde(default)]
    pub render_fonts_dir: Option<String>,

    /// Legacy, ignored: XML to ASS conversion is built into biliup and no
    /// longer runs a DanmakuFactory executable. Still read so that existing
    /// configurations load; a non-empty value only logs a warning, and it is
    /// not written back when unset.
    #[patch(skip)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub danmaku_factory_path: Option<String>,

    /// 文件大小限制（字节）
    ///
    /// 主播覆写里这个字段的 `null` 是“显式清除、按主播关闭大小分段”，与其它字段不同。
    /// 因此补丁序列化时必须略过未设置（`None`）：整份补丁会随主播落库、经接口回传，
    /// 若把未设置也写成 `null`，下一次读取就会被当成显式清除，把全局 `file_size`
    /// 清掉（边录边传因此退回 2 GiB 默认分段，stream-gears 则不再按大小分段）。
    #[patch(attribute(serde(
        default,
        deserialize_with = "deserialize_option_patch",
        skip_serializing_if = "Option::is_none"
    )))]
    #[serde(default = "default_file_size")]
    pub file_size: Option<u64>,

    /// 分段时间：[HH:]MM:SS[.小数] 或秒数，保留字符串以保持直观。
    /// 主播补丁缺少此键时继承全局，显式 null 关闭时长分段。
    #[patch(attribute(serde(
        default,
        deserialize_with = "deserialize_option_patch",
        skip_serializing_if = "Option::is_none"
    )))]
    #[serde(default)]
    pub segment_time: Option<String>,

    /// 过滤阈值（MB）
    #[builder(default = default_filtering_threshold())]
    #[serde(default = "default_filtering_threshold")]
    pub filtering_threshold: u64,

    /// 文件名前缀
    #[serde(default)]
    pub filename_prefix: Option<String>,

    /// 分段处理器是否并行执行
    #[serde(default)]
    pub segment_processor_parallel: Option<bool>,

    /// 上传器类型：Noop | bili_web | biliup-rs | 其他
    #[serde(default)]
    pub uploader: Option<String>,

    /// 投稿接口：web（默认）| app | b-cut-android
    #[serde(default)]
    pub submit_api: Option<String>,

    /// 上传线路：AUTO | alia | bda2 | bldsa | tx | txa | estx | akbd
    #[builder(default = default_lines())]
    #[serde(default = "default_lines")]
    pub lines: String,

    /// 上传线程数
    #[builder(default = default_threads())]
    #[serde(default = "default_threads")]
    pub threads: u32,

    /// 同一分段因网络故障（断网、DNS 解析失败、超时、5xx）上传失败时最多上传几次，含第一次；
    /// 两次之间从 30 秒起翻倍等待，最长 5 分钟。不填为 6 次，0 与 1 都是不重试。
    /// B 站限流、风控等拒绝不重试；次数用完仍失败就跳过该分段，文件留在本地。
    #[serde(default)]
    pub max_upload_limit: Option<u32>,

    /// 普通直播断流后的重连窗口（秒）；窗口内安排的退避不截短，0 表示不等待。
    #[builder(default = default_delay())]
    #[serde(default = "default_delay")]
    pub delay: u64,

    /// 事件循环间隔（秒）
    #[builder(default = default_event_loop_interval())]
    #[serde(default = "default_event_loop_interval")]
    pub event_loop_interval: u64,

    /// 检查器休眠时间（秒）
    #[builder(default = default_checker_sleep())]
    #[serde(default = "default_checker_sleep")]
    pub checker_sleep: u64,

    /// 连接池1大小
    #[builder(default = default_pool1_size())]
    #[serde(default = "default_pool1_size")]
    pub pool1_size: u32,

    /// 连接池2大小
    #[builder(default = default_pool2_size())]
    #[serde(default = "default_pool2_size")]
    pub pool2_size: u32,

    /// 同一主播下播后多少分钟内再开播，接着记在上一场（直播历史里算一场，断流记在切片工作台
    /// 的时间轴上）；0 = 不合并。投稿不受影响：断流后重新开始的录制仍单独投稿。
    #[builder(default = default_live_merge_minutes())]
    #[serde(default = "default_live_merge_minutes")]
    pub live_merge_minutes: u64,

    /// 投稿后保留录像的小时数：执行后处理 `rm` 时，录像先留这么久，
    /// 到期后由每分钟一次的清理任务删除。0（默认）= 立即删除，与以前一样。
    /// 被切片工作台引用、或所在场次设了「保留这场」的分段，不论这里怎么设都会等引用释放后再删。
    #[builder(default)]
    #[serde(default)]
    pub retention_hours: u64,

    /// 录像所在磁盘的最低可用空间（字节）：低于它时，每分钟一次按「没被引用的最旧 → 被引用的最旧」
    /// 删已录完的分段，直到回到阈值以上。只删切片工作台记录过的分段，不删正在录的。
    /// 空或 0（默认）= 不启用。
    #[serde(default)]
    pub min_free_space: Option<u64>,

    /// 直播预览的取流方式：`relay`（默认，复用正在录制的那一路、经 biliup 中转，不多拉 CDN）
    /// 或 `direct`（浏览器直接向 CDN 拉一路，省服务器带宽；平台不支持时自动回落中转）。
    /// `None` 视同 `relay`。
    #[serde(default)]
    pub preview_transport: Option<PreviewTransport>,

    /// 单条中转预览连接最长持续多少分钟，到点结束响应，播放器自动重连。服务端看不出客户端是否
    /// 还在看（经过会替客户端读完上游的代理 / 隧道时，关掉播放器 TCP 也不断），这是回收这类
    /// 「幽灵连接」的兜底。空 = 默认 30 分钟；0 = 不限。只认全局配置。
    #[patch(skip)]
    #[serde(default)]
    pub preview_max_minutes: Option<u64>,

    /// 自动切片（实验）：OpenAI 兼容的 chat / 转写接口。没配置时不序列化，与以前的配置完全一样。
    /// 只认全局配置；接口只回显 key 的掩码，见 [`crate::server::auto_clip::settings`]。
    #[patch(skip)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_clip: Option<AutoClipConfig>,

    /// 自动切片：这个主播下播（过了断流合并窗口）后自动生成候选。只认主播覆写，全局配置里写了
    /// 不生效（按主播开，免得每一场都花钱）；还要全局 `auto_clip.enabled` 打开才会跑。
    #[patch(attribute(serde(skip_serializing_if = "Option::is_none")))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_clip_after_live: Option<bool>,

    // ===== 各平台录播设置 =====
    /// 是否使用直播封面
    #[serde(default)]
    pub use_live_cover: Option<bool>,

    // 斗鱼平台设置
    /// 斗鱼CDN节点
    #[serde(default)]
    pub douyu_cdn: Option<String>,
    /// 斗鱼强制 hs 流使用构造链接
    #[serde(default)]
    pub douyu_force_hs: Option<bool>,
    /// 斗鱼弹幕录制
    #[serde(default)]
    pub douyu_danmaku: Option<bool>,
    /// 斗鱼码率
    #[serde(default)]
    pub douyu_rate: Option<u32>,
    /// 用户 Cookie 中 acf_did 的值
    #[serde(default, rename = "douyu_deviceId", alias = "douyu_device_id")]
    pub douyu_device_id: Option<String>,
    /// 斗鱼网页版登录 Cookie（请求头字符串或浏览器 JSON 导出）。部分房间的原画需要登录。
    /// 属于账号凭据：不在 `VISIBLE_CONFIG_KEYS` 里，非超管看不到，Fleet 也不下发
    #[serde(default)]
    pub douyu_cookie: Option<String>,
    /// 斗鱼 passport 长期续期凭据 LTP0；仅本机保存，不下发到 Fleet。
    #[serde(default)]
    pub douyu_ltp0: Option<String>,
    /// 续期时使用的斗鱼 Web 设备号（dy_did）。不填时从 Cookie / 导出 JSON 读取。
    #[serde(default)]
    pub douyu_refresh_device_id: Option<String>,
    /// 是否自动续期斗鱼 Web 登录 Cookie；有 LTP0 时默认开启。
    #[serde(default)]
    pub douyu_auto_refresh: Option<bool>,
    /// 斗鱼视频编码：AVC 或 HEVC
    #[serde(default)]
    pub douyu_codec: Option<String>,
    /// 斗鱼互动游戏运行时跳过录制
    #[serde(default)]
    pub douyu_disable_interactive_game: Option<bool>,

    // 虎牙平台设置
    /// 虎牙CDN节点
    #[serde(default)]
    pub huya_cdn: Option<String>,
    /// 虎牙CDN回退
    #[serde(default)]
    pub huya_cdn_fallback: Option<bool>,
    /// 虎牙弹幕录制
    #[serde(default)]
    pub huya_danmaku: Option<bool>,
    /// 虎牙最大比率
    #[serde(default)]
    pub huya_max_ratio: Option<u32>,
    /// 虎牙 Flv or Hls
    #[serde(default)]
    pub huya_protocol: Option<String>,
    /// 虎牙是否保留 imgplus 流名
    #[serde(default)]
    pub huya_imgplus: Option<bool>,
    /// 虎牙走小程序 API 获取房间信息
    #[serde(default)]
    pub huya_mobile_api: Option<bool>,
    /// 虎牙编码参数
    #[serde(default)]
    pub huya_codec: Option<String>,

    // 抖音平台设置
    /// 抖音弹幕录制
    #[serde(default)]
    pub douyin_danmaku: Option<bool>,
    /// 抖音画质
    #[serde(default)]
    pub douyin_quality: Option<String>,
    /// 抖音直播协议：flv 或 hls
    #[serde(default)]
    pub douyin_protocol: Option<String>,
    /// 双屏直播录制方式
    #[serde(default)]
    pub douyin_double_screen: Option<bool>,
    /// 抖音真原画
    #[serde(default)]
    pub douyin_true_origin: Option<bool>,

    // 快手平台设置
    /// 快手Cookie
    #[serde(default)]
    pub kuaishou_cookie: Option<String>,

    // 网易 CC 平台设置
    /// 直播协议：hls 或 flv
    #[serde(default)]
    pub cc_protocol: Option<String>,

    // Kilakila 平台设置
    /// 直播协议：hls 或 flv
    #[serde(default)]
    pub kila_protocol: Option<String>,

    // 哔哩哔哩平台设置
    /// B站弹幕录制
    #[serde(default)]
    pub bilibili_danmaku: Option<bool>,
    /// B站弹幕详细信息
    #[serde(default)]
    pub bilibili_danmaku_detail: Option<bool>,
    /// B站弹幕原始数据
    #[serde(default)]
    pub bilibili_danmaku_raw: Option<bool>,
    /// B站弹幕文件浏览器预览
    #[serde(default)]
    pub bilibili_danmaku_preview: Option<bool>,
    /// B站协议类型：stream | hls_ts | hls_fmp4
    #[serde(default)]
    pub bili_protocol: Option<String>,
    /// B站CDN节点列表
    #[serde(default)]
    pub bili_cdn: Option<Vec<String>>,
    /// B站强制原画
    #[serde(default)]
    pub bili_force_source: Option<bool>,
    /// B站直播API
    #[serde(default)]
    pub bili_liveapi: Option<String>,
    /// B站回退API
    #[serde(default)]
    pub bili_fallback_api: Option<String>,
    /// B站CDN回退
    #[serde(default)]
    pub bili_cdn_fallback: Option<bool>,
    /// B站 hls_fmp4 转码等待时间（秒）
    #[serde(default)]
    pub bili_hls_transcode_timeout: Option<u64>,
    /// B站cn01节点替换
    #[serde(default)]
    pub bili_replace_cn01: Option<Vec<String>>,
    /// B站画质编号
    #[serde(default)]
    pub bili_qn: Option<u32>,
    /// B站免登录原画
    #[serde(default)]
    pub bili_anonymous_origin: Option<bool>,

    // YouTube平台设置
    /// YouTube首选视频编码
    #[serde(default)]
    pub youtube_prefer_vcodec: Option<String>,
    /// YouTube首选音频编码
    #[serde(default)]
    pub youtube_prefer_acodec: Option<String>,
    /// YouTube最大分辨率
    #[serde(default)]
    pub youtube_max_resolution: Option<u32>,
    /// YouTube最大视频大小
    #[serde(default)]
    pub youtube_max_videosize: Option<String>,
    /// YouTube开始日期
    #[serde(default)]
    pub youtube_after_date: Option<String>,
    /// YouTube结束日期
    #[serde(default)]
    pub youtube_before_date: Option<String>,
    /// YouTube启用直播下载
    #[serde(default)]
    pub youtube_enable_download_live: Option<bool>,
    /// YouTube启用回放下载
    #[serde(default)]
    pub youtube_enable_download_playback: Option<bool>,
    /// YouTube弹幕录制
    #[serde(default)]
    pub youtube_danmaku: Option<bool>,
    /// 兼容旧版配置的 YouTube 弹幕录制字段
    #[serde(default)]
    pub ytb_danmaku: Option<bool>,

    // Twitch平台设置
    /// Twitch弹幕录制
    #[serde(default)]
    pub twitch_danmaku: Option<bool>,
    /// Twitch禁用广告
    #[serde(default)]
    pub twitch_disable_ads: Option<bool>,

    // TwitCasting平台设置
    /// TwitCasting弹幕录制
    #[serde(default)]
    pub twitcasting_danmaku: Option<bool>,
    /// TwitCasting密码
    #[serde(default)]
    pub twitcasting_password: Option<String>,
    /// TwitCasting画质 high | medium | low
    #[serde(default)]
    pub twitcasting_quality: Option<String>,

    /// 录制主播配置映射
    #[serde(default)]
    pub streamers: HashMap<String, StreamerConfig>,

    /// 用户Cookie配置
    #[serde(default)]
    pub user: Option<UserConfig>,

    pub loggers_level: Option<String>,

    /// 马赛克配置（画面遮挡功能）
    #[patch(attribute(serde(skip_serializing_if = "Option::is_none")))]
    #[serde(default)]
    pub mosaic_config: Option<serde_json::Value>,
}

/// 投稿模板 `credits` 的一项：简介里的一个 `@credit` 换成 @ 这个用户。
///
/// 与 Web 表单存进 `uploadstreamers.credits` 的形状相同；表单存的 uid 是字符串，
/// 配置文件里通常写成数字，两种都接受，统一存成字符串。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplateCredit {
    pub username: String,
    #[serde(deserialize_with = "uid_from_number_or_string")]
    pub uid: String,
}

fn uid_from_number_or_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Uid {
        Number(u64),
        Text(String),
    }
    Ok(match Uid::deserialize(deserializer)? {
        Uid::Number(n) => n.to_string(),
        Uid::Text(s) => s,
    })
}

/// 主播配置结构体
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct StreamerConfig {
    /// 直播间URL列表
    pub url: Vec<String>,

    /// 视频标题
    #[serde(default)]
    pub title: Option<String>,

    /// 分区ID
    #[serde(default)]
    pub tid: Option<u32>,

    /// 新版分区ID (tid_v2)
    #[serde(default)]
    pub tid_v2: Option<u32>,

    /// 版权类型
    #[serde(default)]
    pub copyright: Option<u8>,

    /// 转载来源
    #[serde(default)]
    pub copyright_source: Option<String>,

    /// 封面路径
    #[serde(default)]
    pub cover_path: Option<PathBuf>,

    /// 视频描述（保留缩进和多行格式）
    #[serde(default)]
    pub description: Option<String>,

    /// 简介里 `@credit` 占位符依次替换成的用户
    #[serde(default)]
    pub credits: Option<Vec<TemplateCredit>>,

    #[serde(default)]
    pub dynamic: Option<String>,

    #[serde(default)]
    pub dtime: Option<u64>,

    #[serde(default)]
    pub dolby: Option<u8>,

    #[serde(default)]
    pub hires: Option<u8>,

    #[serde(default)]
    pub charging_pay: Option<u8>,

    #[serde(default)]
    pub no_reprint: Option<u8>,

    #[serde(default)]
    pub up_selection_reply: Option<u8>,

    #[serde(default)]
    pub up_close_reply: Option<u8>,

    #[serde(default)]
    pub up_close_danmu: Option<u8>,

    #[serde(default)]
    pub is_only_self: Option<u8>,

    #[serde(default)]
    pub uploader: Option<String>,

    #[serde(default)]
    pub filename_prefix: Option<String>,

    #[serde(default)]
    pub user_cookie: Option<String>,

    #[serde(default)]
    pub use_live_cover: Option<bool>,

    #[serde(default)]
    pub tags: Option<Vec<String>>,

    #[serde(default)]
    pub extra_fields: Option<String>,

    #[serde(default)]
    pub time_range: Option<String>,

    #[serde(default)]
    pub excluded_keywords: Option<Vec<String>>,

    #[serde(default)]
    pub preprocessor: Option<Vec<HookStep>>,

    #[serde(default)]
    pub segment_processor: Option<Vec<HookStep>>,

    #[serde(default)]
    pub downloaded_processor: Option<Vec<HookStep>>,

    #[serde(default)]
    pub postprocessor: Option<Vec<HookStep>>,

    #[serde(default)]
    pub format: Option<String>,

    #[serde(default)]
    pub opt_args: Option<Vec<String>>,

    // “override” 是字段名，这里改为 override_cfg 避免与保留字混淆
    #[serde(rename = "override", default)]
    pub override_cfg: Option<HashMap<String, serde_json::Value>>,
}

/// 用户配置结构体
#[derive(bon::Builder, PartialEq, Debug, Clone, Serialize, Deserialize, Default, Patch)]
#[patch(attribute(derive(Debug, Default, Deserialize)))]
pub struct UserConfig {
    // B站配置
    /// B站Cookie字符串
    #[serde(default)]
    pub bili_cookie: Option<String>,
    /// B站Cookie文件路径
    #[serde(default)]
    pub bili_cookie_file: Option<PathBuf>,

    // 抖音配置
    /// 抖音Cookie
    #[serde(default)]
    pub douyin_cookie: Option<String>,

    // Twitch配置
    /// Twitch Cookie
    #[serde(default)]
    pub twitch_cookie: Option<String>,

    // TwitCasting配置
    /// TwitCasting Cookie
    #[serde(default)]
    pub twitcasting_cookie: Option<String>,

    // YouTube配置
    /// YouTube Cookie文件路径
    #[serde(default)]
    pub youtube_cookie: Option<PathBuf>,

    // Niconico配置（使用rename保持与配置文件一致）
    /// Niconico邮箱
    #[serde(rename = "niconico-email", default)]
    pub niconico_email: Option<String>,
    /// Niconico密码
    #[serde(rename = "niconico-password", default)]
    pub niconico_password: Option<String>,
    /// Niconico用户会话
    #[serde(rename = "niconico-user-session", default)]
    pub niconico_user_session: Option<String>,
    /// Niconico清除凭据
    #[serde(rename = "niconico-purge-credentials", default)]
    pub niconico_purge_credentials: Option<String>,

    // AfreecaTV配置
    /// AfreecaTV用户名
    #[serde(default)]
    pub afreecatv_username: Option<String>,
    /// AfreecaTV密码
    #[serde(default)]
    pub afreecatv_password: Option<String>,
}

/// 默认文件大小：2.5GB
fn default_file_size() -> Option<u64> {
    Some(2_621_440_000)
}

fn deserialize_option_patch<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// 默认分段时间：不启用时长分段
pub fn default_segment_time() -> Option<String> {
    None
}

/// 默认过滤阈值：20MB
fn default_filtering_threshold() -> u64 {
    20
}

/// 默认上传线路：自动选择
fn default_lines() -> String {
    "AUTO".to_string()
}

/// 默认线程数：3
fn default_threads() -> u32 {
    3
}

/// 默认延迟：300秒
fn default_delay() -> u64 {
    300
}

/// 默认事件循环间隔：30秒
fn default_event_loop_interval() -> u64 {
    30
}

/// 默认检查器休眠时间：10秒
fn default_checker_sleep() -> u64 {
    10
}

/// 默认连接池1大小：5
fn default_pool1_size() -> u32 {
    5
}

/// 默认连接池2大小：3
fn default_pool2_size() -> u32 {
    3
}

/// 默认断流合并窗口：10 分钟
fn default_live_merge_minutes() -> u64 {
    10
}

impl Default for Config {
    fn default() -> Self {
        serde_json::from_value(serde_json::json!({})).expect("default config should deserialize")
    }
}

/// [`Config::preview_max_minutes`] 不填时的默认值。
pub const DEFAULT_PREVIEW_MAX_MINUTES: u64 = 30;

impl Config {
    pub fn recording_root(&self) -> &std::path::Path {
        std::path::Path::new(
            self.recording_dir
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("."),
        )
    }

    pub fn effective_proxy(&self) -> Option<&str> {
        self.proxy
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .or_else(|| self.mesio_media_proxy.as_ref().map(MediaProxy::as_str))
    }

    /// Validate new masking settings before persisting. The processor also checks
    /// imported/legacy settings so invalid config never bypasses masking.
    pub fn validate_mosaic(&self) -> Result<(), String> {
        let Some(value) = &self.mosaic_config else {
            return Ok(());
        };
        let mosaic: crate::server::common::processing::masking::MosaicConfig =
            serde_json::from_value(value.clone())
                .map_err(|_| "画面遮挡配置格式错误".to_string())?;
        mosaic.validate()
    }
    /// 单条中转预览连接的最长寿命，`None` 为不限，见 [`Config::preview_max_minutes`]。
    pub fn preview_max_lifetime(&self) -> Option<std::time::Duration> {
        match self
            .preview_max_minutes
            .unwrap_or(DEFAULT_PREVIEW_MAX_MINUTES)
        {
            0 => None,
            minutes => Some(std::time::Duration::from_secs(minutes.saturating_mul(60))),
        }
    }

    pub fn validate_segment_limits(&self) -> AppResult<()> {
        if let Some(value) = self
            .segment_time
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            let duration = crate::server::common::util::parse_segment_time(value);
            if duration.is_none_or(|duration| duration.is_zero()) {
                bail!(AppError::Custom(
                    "视频分段时长（segment_time）必须为大于 0 的时:分:秒、分:秒或秒数，例如 00:07:30、7:30、450；关闭时长分段请清空此字段".to_string()
                ));
            }
        }
        Ok(())
    }

    /// 下载池 / 上传池至少为 1：保存即生效，0 会让新录制 / 上传静默地再也不开始
    pub fn validate_pool_sizes(&self) -> Result<(), String> {
        if self.pool1_size == 0 {
            return Err("下载线程池大小（pool1_size）至少为 1".to_string());
        }
        if self.pool2_size == 0 {
            return Err("上传线程池大小（pool2_size）至少为 1".to_string());
        }
        Ok(())
    }

    /// 修复历史数据库中可能残留的 0 容量线程池配置，返回是否发生了修正。
    pub fn clamp_zero_pool_sizes(&mut self) -> bool {
        let mut changed = false;
        if self.pool1_size == 0 {
            self.pool1_size = default_pool1_size();
            changed = true;
        }
        if self.pool2_size == 0 {
            self.pool2_size = default_pool2_size();
            changed = true;
        }
        changed
    }

    pub fn normalize_segment_limits(&mut self) {
        if let Some(value) = self.segment_time.as_deref() {
            let trimmed = value.trim();
            // Older configs used zero to disable the limit. Keep that behavior on upgrade,
            // but do not turn a positive value smaller than the recorder's precision into zero.
            let legacy_zero = crate::server::common::util::parse_segment_time(trimmed)
                .is_some_and(|duration| duration.is_zero())
                && trimmed
                    .bytes()
                    .filter(u8::is_ascii_digit)
                    .all(|byte| byte == b'0');
            self.segment_time = if trimmed.is_empty() || legacy_zero {
                None
            } else {
                Some(trimmed.to_string())
            };
        }
    }

    pub fn load<P: AsRef<Path>>(path: P) -> AppResult<Self> {
        let path = path.as_ref();
        let contents = fs::read_to_string(path)
            .change_context(AppError::Unknown)
            .attach_with(|| format!("read config {}", path.display()))?;
        let extension = path.extension().and_then(|ext| ext.to_str());
        let mut config: Config = match extension {
            Some("toml") => toml::from_str(&contents)
                .change_context(AppError::Unknown)
                .attach_with(|| format!("parse toml config {}", path.display()))?,
            Some("yaml") | Some("yml") => serde_yaml::from_str(&contents)
                .change_context(AppError::Unknown)
                .attach_with(|| format!("parse yaml config {}", path.display()))?,
            _ => bail!(AppError::Custom(format!(
                "unsupported config file extension: {}",
                path.display()
            ))),
        };
        config.normalize_segment_limits();
        config.validate_segment_limits()?;
        config
            .validate_pool_sizes()
            .map_err(|msg| error_stack::Report::new(AppError::Custom(msg)))?;
        config
            .validate_mosaic()
            .map_err(|msg| error_stack::Report::new(AppError::Custom(msg)))?;
        Ok(config)
    }

    /// 从指定路径加载配置文件，如果不存在则创建默认配置
    pub fn load_or_create<P: AsRef<Path>>(path: P) -> AppResult<Self> {
        let path = path.as_ref();
        if path.exists() {
            return Self::load(path);
        }

        let default_config = Self::default();
        let extension = path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase);
        let serialized = match extension.as_deref() {
            Some("toml") => {
                let value = toml::Value::try_from(&default_config)
                    .change_context(AppError::Unknown)
                    .attach_with(|| format!("serialize default toml config {}", path.display()))?;
                toml::to_string_pretty(&value)
                    .change_context(AppError::Unknown)
                    .attach_with(|| format!("format default toml config {}", path.display()))?
            }
            Some("yaml") | Some("yml") => serde_yaml::to_string(&default_config)
                .change_context(AppError::Unknown)
                .attach_with(|| format!("serialize default yaml config {}", path.display()))?,
            _ => bail!(AppError::Custom(format!(
                "unsupported config file extension: {}",
                path.display()
            ))),
        };

        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)
                .change_context(AppError::Unknown)
                .attach_with(|| format!("create config directory {}", parent.display()))?;
        }
        fs::write(path, serialized)
            .change_context(AppError::Unknown)
            .attach_with(|| format!("write default config {}", path.display()))?;
        Ok(default_config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mesio_media_proxy_room_override_survives_storage() {
        use serde_json::json;
        let global: Config = serde_json::from_value(json!({
            "mesio_media_proxy": "http://proxy.example:3128"
        }))
        .unwrap();
        assert!(
            serde_json::to_value(Config::default())
                .unwrap()
                .get("mesio_media_proxy")
                .is_none()
        );
        for (input, expected) in [
            (json!({}), Some("http://proxy.example:3128")),
            (
                json!({"mesio_media_proxy":"https://other.example/"}),
                Some("https://other.example"),
            ),
            (json!({"mesio_media_proxy":null}), None),
        ] {
            let patch: ConfigPatch = serde_json::from_value(input).unwrap();
            let stored = serde_json::to_value(patch).unwrap();
            let mut effective = global.clone();
            effective.apply(serde_json::from_value::<ConfigPatch>(stored).unwrap());
            assert_eq!(
                effective.mesio_media_proxy.as_ref().map(MediaProxy::as_str),
                expected
            );
        }
    }

    #[test]
    fn mesio_media_proxy_rejects_secrets_and_non_proxy_urls() {
        for endpoint in [
            "",
            "file:///tmp/x",
            "http://user@proxy.test",
            "http://proxy.test/path",
            "http://proxy.test/?key=x",
            "https://proxy.test/#x",
        ] {
            let error = MediaProxy::try_from(endpoint.to_owned()).unwrap_err();
            assert_eq!(
                error,
                "expected an HTTP(S) proxy origin without credentials, path, query or fragment"
            );
        }
    }

    #[test]
    fn deserialize_missing_file_size_uses_default() {
        let config: Config = serde_json::from_str(r#"{}"#).unwrap();

        assert_eq!(config.file_size, default_file_size());
        assert_eq!(config.segment_time, None);
        assert!(config.validate_segment_limits().is_ok());
    }

    #[test]
    fn legacy_danmaku_factory_path_still_loads_but_is_not_written_when_unset() {
        let config: Config =
            serde_json::from_str(r#"{"danmaku_factory_path": "/opt/DanmakuFactory"}"#).unwrap();
        assert_eq!(
            config.danmaku_factory_path.as_deref(),
            Some("/opt/DanmakuFactory")
        );
        let config: Config = serde_yaml::from_str("danmaku_factory_path: null\n").unwrap();
        assert_eq!(config.danmaku_factory_path, None);
        let saved = serde_json::to_value(Config::default()).unwrap();
        assert!(saved.get("danmaku_factory_path").is_none(), "{saved}");
    }

    #[test]
    fn deserialize_null_file_size_keeps_none() {
        let config: Config =
            serde_json::from_str(r#"{"file_size": null, "segment_time": "01:00:00"}"#).unwrap();

        assert_eq!(config.file_size, None);
        assert_eq!(config.segment_time, Some("01:00:00".to_string()));
        assert!(config.validate_segment_limits().is_ok());
    }

    #[test]
    fn size_or_time_segment_limit_is_valid() {
        let mut size_only = Config {
            file_size: Some(1024),
            segment_time: None,
            ..Config::default()
        };
        assert!(size_only.validate_segment_limits().is_ok());

        let mut time_only = Config {
            file_size: None,
            segment_time: Some("01:00:00".to_string()),
            ..Config::default()
        };
        assert!(time_only.validate_segment_limits().is_ok());

        time_only.segment_time = Some("".to_string());
        time_only.normalize_segment_limits();
        assert_eq!(time_only.segment_time, None);
        assert!(time_only.validate_segment_limits().is_ok());

        size_only.segment_time = Some("00:30:00".to_string());
        assert!(size_only.validate_segment_limits().is_ok());
    }

    #[test]
    fn empty_size_and_time_disables_segmentation() {
        let mut config = Config {
            file_size: None,
            segment_time: Some("".to_string()),
            ..Config::default()
        };

        config.normalize_segment_limits();

        assert_eq!(config.file_size, None);
        assert_eq!(config.segment_time, None);
        assert!(config.validate_segment_limits().is_ok());
    }

    #[test]
    fn config_patch_can_clear_file_size() {
        let mut config = Config::default();
        let patch: ConfigPatch =
            serde_json::from_str(r#"{"file_size": null, "segment_time": "01:00:00"}"#).unwrap();

        config.apply(patch);

        assert_eq!(config.file_size, None);
        assert_eq!(config.segment_time, Some("01:00:00".to_string()));
        assert!(config.validate_segment_limits().is_ok());
    }

    /// 主播覆写只写了 downloader 时，补丁经落库/接口回传一轮（序列化再反序列化）
    /// 也不能凭空长出 `file_size: null` 把全局值清掉。
    #[test]
    fn override_round_trip_without_file_size_keeps_global_value() {
        let global_size = 104_857_600;
        let mut config = Config {
            file_size: Some(global_size),
            ..Config::default()
        };
        let patch: ConfigPatch =
            serde_json::from_str(r#"{"downloader":"sync-downloader"}"#).unwrap();

        let stored = serde_json::to_string(&patch).unwrap();
        assert!(
            !stored.contains("file_size"),
            "未设置的 file_size 不应被序列化成占位 null: {stored}"
        );

        let reloaded: ConfigPatch = serde_json::from_str(&stored).unwrap();
        config.apply(reloaded);
        assert_eq!(config.downloader, Some(DownloaderType::SyncDownloader));
        assert_eq!(config.file_size, Some(global_size));
    }

    /// 用户显式清空（前端发 null）依旧表示按主播关闭大小分段，且能在落库后保留。
    #[test]
    fn override_explicit_null_file_size_survives_round_trip() {
        let mut config = Config {
            file_size: Some(104_857_600),
            ..Config::default()
        };
        let patch: ConfigPatch = serde_json::from_str(r#"{"file_size":null}"#).unwrap();

        let stored = serde_json::to_string(&patch).unwrap();
        assert!(stored.contains(r#""file_size":null"#), "{stored}");

        let reloaded: ConfigPatch = serde_json::from_str(&stored).unwrap();
        config.apply(reloaded);
        assert_eq!(config.file_size, None);
    }

    #[test]
    fn custom_segment_times_and_legacy_disabled_values_normalize_and_validate() {
        for value in ["00:07:30", "7:30", "450", " 00:07:30.5 ", "0.001"] {
            let mut config = Config {
                segment_time: Some(value.to_string()),
                ..Config::default()
            };
            config.normalize_segment_limits();
            assert!(config.validate_segment_limits().is_ok(), "{value}");
            assert_eq!(config.segment_time.as_deref(), Some(value.trim()));
        }
        for value in ["", " ", "0", "0.0", "00:00:00", "00:00:00.000"] {
            let mut config = Config {
                segment_time: Some(value.to_string()),
                ..Config::default()
            };
            config.normalize_segment_limits();
            assert_eq!(config.segment_time, None, "{value}");
            assert!(config.validate_segment_limits().is_ok());
        }
        for value in [
            "abc",
            "7:60",
            "90:00",
            "-450",
            "NaN",
            "1e3",
            "0.0000000001",
            "999999999999999999999:00:00",
        ] {
            let mut config = Config {
                segment_time: Some(value.to_string()),
                ..Config::default()
            };
            config.normalize_segment_limits();
            assert!(config.validate_segment_limits().is_err(), "{value}");
        }
    }

    #[test]
    fn custom_segment_time_patch_round_trips_and_distinguishes_inheritance_from_disabled() {
        let global_time = "00:30:00";
        for raw in [
            r#"{"downloader":"mesio"}"#,
            r#"{"segment_time":null}"#,
            r#"{"segment_time":"00:07:30"}"#,
        ] {
            let patch: ConfigPatch = serde_json::from_str(raw).unwrap();
            let stored = serde_json::to_value(patch).unwrap();
            let submitted: serde_json::Value = serde_json::from_str(raw).unwrap();
            assert_eq!(stored.get("segment_time"), submitted.get("segment_time"));
            let reloaded: ConfigPatch = serde_json::from_value(stored).unwrap();
            let mut config = Config {
                segment_time: Some(global_time.to_string()),
                ..Config::default()
            };
            config.apply(reloaded);
            let expected = match submitted.get("segment_time") {
                None => Some(global_time),
                Some(serde_json::Value::Null) => None,
                Some(value) => value.as_str(),
            };
            assert_eq!(config.segment_time.as_deref(), expected, "{raw}");
            assert!(config.validate_segment_limits().is_ok());
        }
    }

    #[tokio::test]
    async fn segment_time_migration_removes_legacy_null_and_preserves_custom_duration() {
        // The cleanup is part of the schema migration, so the database has to
        // start at the schema from before it and bring the legacy rows along.
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let mut through_14 = sqlx::migrate!();
        through_14.migrations = through_14
            .migrations
            .iter()
            .filter(|migration| migration.version <= 14)
            .cloned()
            .collect::<Vec<_>>()
            .into();
        through_14.run(&pool).await.unwrap();
        for (id, value) in [
            (
                1,
                r#"{"segment_time":null,"downloader":"mesio","file_size":123}"#,
            ),
            (2, r#"{"segment_time":"00:07:30","file_size":456}"#),
            (3, r#"{"downloader":"ffmpeg"}"#),
        ] {
            sqlx::query(
                "INSERT INTO livestreamers (id, url, remark, \"override\") VALUES (?, ?, ?, ?)",
            )
            .bind(id)
            .bind(format!("https://live.bilibili.com/{id}"))
            .bind(format!("streamer-{id}"))
            .bind(value)
            .execute(&pool)
            .await
            .unwrap();
        }
        // Still the same in-memory database, still at the pre-squash schema:
        // the full migrator now applies the merged migration to it.
        sqlx::migrate!().run(&pool).await.unwrap();
        let rows: Vec<String> =
            sqlx::query_scalar("SELECT override FROM livestreamers ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        let values: Vec<serde_json::Value> = rows
            .iter()
            .map(|raw| serde_json::from_str(raw).unwrap())
            .collect();
        assert!(values[0].get("segment_time").is_none());
        assert_eq!(values[0]["downloader"], "mesio");
        assert_eq!(values[0]["file_size"], 123);
        assert_eq!(values[1]["segment_time"], "00:07:30");
        assert_eq!(values[1]["file_size"], 456);
        assert_eq!(values[2], serde_json::json!({"downloader":"ffmpeg"}));
        let patch: ConfigPatch = serde_json::from_str(&rows[0]).unwrap();
        let mut config = Config {
            segment_time: Some("01:00:00".into()),
            ..Config::default()
        };
        config.apply(patch);
        assert_eq!(config.segment_time.as_deref(), Some("01:00:00"));
        sqlx::query("CREATE TABLE fleet_rooms AS SELECT * FROM livestreamers")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE fleet_rooms SET override = ? WHERE id = 1")
            .bind(r#"{"segment_time":null,"downloader":"mesio"}"#)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::raw_sql(include_str!(
            "../../fleet_migrations/7_override_segment_time_placeholder_null.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        let fleet: String = sqlx::query_scalar("SELECT override FROM fleet_rooms WHERE id = 1")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&fleet).unwrap(),
            serde_json::json!({"downloader":"mesio"})
        );
        pool.close().await;
    }

    #[test]
    fn streamer_config_tid_v2_round_trip() {
        let raw = r#"{"url":["https://example.com"],"tid":95,"tid_v2":2102,"tags":["a"]}"#;
        let cfg: StreamerConfig = serde_json::from_str(raw).unwrap();
        assert_eq!(cfg.tid, Some(95));
        assert_eq!(cfg.tid_v2, Some(2102));
        let back = serde_json::to_value(&cfg).unwrap();
        assert_eq!(back["tid"], 95);
        assert_eq!(back["tid_v2"], 2102);
    }

    #[test]
    fn streamer_config_tid_only_leaves_tid_v2_unset() {
        let cfg: StreamerConfig =
            serde_json::from_str(r#"{"url":["https://example.com"],"tid":171}"#).unwrap();
        assert_eq!(cfg.tid, Some(171));
        assert!(cfg.tid_v2.is_none());
    }

    fn credit(username: &str, uid: &str) -> TemplateCredit {
        TemplateCredit {
            username: username.into(),
            uid: uid.into(),
        }
    }

    #[test]
    fn toml_streamer_credits_follow_documented_format() {
        let config: Config = toml::from_str(
            r#"
[streamers."羊腿"]
url = ["https://live.bilibili.com/1"]
description = "@credit 直播回放"
credits = [
  { username = "羊腿umer", uid = 22158819 },
  { username = "允崽来啦", uid = "2063092494" },
]
"#,
        )
        .unwrap();
        assert_eq!(
            config.streamers["羊腿"].credits,
            Some(vec![
                credit("羊腿umer", "22158819"),
                credit("允崽来啦", "2063092494"),
            ])
        );
    }

    #[test]
    fn yaml_streamer_credits_follow_documented_format() {
        let config: Config = serde_yaml::from_str(
            r#"
streamers:
  羊腿:
    url: [https://live.bilibili.com/1]
    credits:
      - username: 羊腿umer
        uid: 22158819
"#,
        )
        .unwrap();
        assert_eq!(
            config.streamers["羊腿"].credits,
            Some(vec![credit("羊腿umer", "22158819")])
        );
    }

    #[test]
    fn template_credit_round_trips_web_form_shape() {
        let raw = r#"{"uid":"2063092494","username":"允崽来啦"}"#;
        let parsed: TemplateCredit = serde_json::from_str(raw).unwrap();
        assert_eq!(parsed, credit("允崽来啦", "2063092494"));
        assert_eq!(
            serde_json::to_value(&parsed).unwrap(),
            serde_json::json!({"username": "允崽来啦", "uid": "2063092494"})
        );
    }

    #[test]
    fn deserialize_sync_save_dir() {
        let config: Config =
            serde_json::from_str(r#"{"sync_save_dir":"/tmp/sync","downloader":"sync-downloader"}"#)
                .unwrap();
        assert_eq!(config.sync_save_dir.as_deref(), Some("/tmp/sync"));
        assert_eq!(config.downloader, Some(DownloaderType::SyncDownloader));

        let empty: Config = serde_json::from_str(r#"{}"#).unwrap();
        assert_eq!(empty.sync_save_dir, None);
    }

    #[test]
    fn load_rejects_zero_pool_sizes_and_invalid_mosaic_config() {
        let dir = tempfile::tempdir().unwrap();

        let zero_pool1 = dir.path().join("pool1.toml");
        fs::write(&zero_pool1, "pool1_size = 0\n").unwrap();
        assert!(Config::load(&zero_pool1).is_err());

        let zero_pool2 = dir.path().join("pool2.yaml");
        fs::write(&zero_pool2, "pool2_size: 0\n").unwrap();
        assert!(Config::load(&zero_pool2).is_err());

        let bad_mosaic = dir.path().join("mosaic.yaml");
        fs::write(
            &bad_mosaic,
            "mosaic_config:\n  enabled: true\n  mode: not_a_valid_mode\n",
        )
        .unwrap();
        assert!(Config::load(&bad_mosaic).is_err());
    }

    #[test]
    fn load_or_create_persists_default_toml_and_yaml_and_keeps_existing_files() {
        let dir = tempfile::tempdir().unwrap();

        let toml_path = dir.path().join("nested/config.toml");
        let created_toml = Config::load_or_create(&toml_path).unwrap();
        assert!(toml_path.is_file());
        assert_eq!(created_toml, Config::default());
        assert_eq!(Config::load(&toml_path).unwrap(), Config::default());

        let yaml_path = dir.path().join("config.yaml");
        let created_yaml = Config::load_or_create(&yaml_path).unwrap();
        assert!(yaml_path.is_file());
        assert_eq!(created_yaml, Config::default());
        assert_eq!(Config::load(&yaml_path).unwrap(), Config::default());

        // Existing valid config is loaded rather than overwritten.
        fs::write(&toml_path, "pool1_size = 9\npool2_size = 4\n").unwrap();
        let loaded_existing = Config::load_or_create(&toml_path).unwrap();
        assert_eq!(loaded_existing.pool1_size, 9);
        assert_eq!(loaded_existing.pool2_size, 4);

        // Unsupported extension fails without creating a file.
        let bad_ext = dir.path().join("config.txt");
        assert!(Config::load_or_create(&bad_ext).is_err());
        assert!(!bad_ext.exists());
    }
}
