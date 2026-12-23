use crate::server::common::util::danmaku_filename_template;
use crate::server::config::Config;
use crate::server::core::downloader::mesio::Mesio;
use crate::server::core::downloader::native_vod::{NativeVodConfig, NativeVodDownloader};
use crate::server::core::downloader::streamlink::{Platform, Streamlink, StreamlinkDownloader};
use crate::server::core::downloader::ytdlp::{
    Backend as RuntimeYtDlpBackend, DownloadConfig as YtDlpConfig,
    YouTubeDownloader as YtDlpDownloader,
};
use crate::server::core::downloader::{DownloaderRuntime, DownloaderType, RustDanmakuClient};
use crate::server::infrastructure::context::Worker;
use crate::server::infrastructure::models::StreamerInfo;
use biliup::downloader::live::{
    BatchCheckRequest, BilibiliOptions, CcOptions, DanmakuSource, DouyinOptions, DouyuOptions,
    DownloaderHint, HuyaOptions, KilakilaOptions, KuaishouOptions, LiveCredentials, LiveOptions,
    LiveRequest, LiveStream, RuntimeOptions, StreamlinkOptions, StreamlinkPlatform,
    TwitcastingOptions, TwitchOptions, YoutubeOptions, YtDlpBackend, YtDlpOptions,
};
use danmaku_client::{PlatformContext, RecorderConfig};
use std::path::Path;
use std::sync::Arc;
use tracing::{info, warn};

pub fn live_request(worker: &Worker) -> LiveRequest {
    let config = worker.get_config();
    LiveRequest {
        client: worker.client.client.clone(),
        url: worker.get_streamer().url.clone(),
        name: worker.get_streamer().remark.clone(),
        options: live_options(&config),
        credentials: live_credentials(&config),
    }
}

/// 以某个 worker 的客户端与配置为基础，构造同平台的批量检测请求。
pub fn batch_check_request(worker: &Worker, urls: Vec<String>) -> BatchCheckRequest {
    let config = worker.get_config();
    BatchCheckRequest {
        client: worker.client.client.clone(),
        urls,
        options: live_options(&config),
        credentials: live_credentials(&config),
    }
}

fn live_options(config: &Config) -> LiveOptions {
    LiveOptions {
        bilibili: BilibiliOptions {
            qn: config.bili_qn.unwrap_or(25000),
            protocol: config
                .bili_protocol
                .clone()
                .unwrap_or_else(|| "stream".to_string()),
            cdn: config.bili_cdn.clone().unwrap_or_default(),
            cdn_fallback: config.bili_cdn_fallback.unwrap_or(false),
            force_source: config.bili_force_source.unwrap_or(false),
            replace_cn01: config.bili_replace_cn01.clone().unwrap_or_default(),
            hls_transcode_timeout: config.bili_hls_transcode_timeout.unwrap_or(60),
            anonymous_origin: config.bili_anonymous_origin.unwrap_or(false),
            live_api: config.bili_liveapi.clone(),
            fallback_api: config.bili_fallback_api.clone(),
            danmaku: config.bilibili_danmaku.unwrap_or(false),
            danmaku_raw: config.bilibili_danmaku_raw.unwrap_or(false),
            danmaku_detail: config.bilibili_danmaku_detail.unwrap_or(false),
        },
        cc: CcOptions {
            protocol: config
                .cc_protocol
                .clone()
                .unwrap_or_else(|| "hls".to_string()),
        },
        douyin: DouyinOptions {
            quality: config
                .douyin_quality
                .clone()
                .unwrap_or_else(|| "origin".to_string()),
            protocol: config
                .douyin_protocol
                .clone()
                .unwrap_or_else(|| "flv".to_string()),
            double_screen: config.douyin_double_screen.unwrap_or(false),
            true_origin: config.douyin_true_origin.unwrap_or(false),
            danmaku: config.douyin_danmaku.unwrap_or(false),
        },
        douyu: DouyuOptions {
            cdn: config
                .douyu_cdn
                .clone()
                .unwrap_or_else(|| "hw-h5".to_string()),
            force_hs: config.douyu_force_hs.unwrap_or(false),
            rate: config.douyu_rate.unwrap_or(0),
            device_id: config.douyu_device_id.clone().unwrap_or_default(),
            codec: config.douyu_codec.clone().unwrap_or_default(),
            disable_interactive_game: config.douyu_disable_interactive_game.unwrap_or(false),
            danmaku: config.douyu_danmaku.unwrap_or(false),
        },
        huya: HuyaOptions {
            cdn: config.huya_cdn.clone().unwrap_or_default(),
            cdn_fallback: config.huya_cdn_fallback.unwrap_or(false),
            max_ratio: config.huya_max_ratio.unwrap_or(0),
            protocol: config
                .huya_protocol
                .clone()
                .unwrap_or_else(|| "Flv".to_string()),
            imgplus: config.huya_imgplus.unwrap_or(true),
            mobile_api: config.huya_mobile_api.unwrap_or(false),
            codec: config
                .huya_codec
                .clone()
                .unwrap_or_else(|| "264".to_string()),
            danmaku: config.huya_danmaku.unwrap_or(false),
        },
        kilakila: KilakilaOptions {
            protocol: config
                .kila_protocol
                .clone()
                .unwrap_or_else(|| "hls".to_string()),
        },
        kuaishou: KuaishouOptions {
            cookie: config.kuaishou_cookie.clone(),
        },
        twitcasting: TwitcastingOptions {
            password: config.twitcasting_password.clone(),
            quality: config.twitcasting_quality.clone(),
            danmaku: config.twitcasting_danmaku.unwrap_or(false),
        },
        twitch: TwitchOptions {
            danmaku: config.twitch_danmaku.unwrap_or(false),
            disable_ads: config.twitch_disable_ads.unwrap_or(true),
        },
        youtube: YoutubeOptions {
            enable_download_live: config.youtube_enable_download_live.unwrap_or(true),
            enable_download_playback: config.youtube_enable_download_playback.unwrap_or(true),
            after_date: config.youtube_after_date.clone(),
            before_date: config.youtube_before_date.clone(),
            prefer_vcodec: config.youtube_prefer_vcodec.clone(),
            prefer_acodec: config.youtube_prefer_acodec.clone(),
            max_resolution: config.youtube_max_resolution,
            max_videosize: config.youtube_max_videosize.clone(),
            danmaku: config
                .youtube_danmaku
                .or(config.ytb_danmaku)
                .unwrap_or(false),
            proxy: config.effective_proxy().map(str::to_string),
        },
    }
}

fn live_credentials(config: &Config) -> LiveCredentials {
    // 斗鱼 Cookie 是顶层配置（可按主播覆写），不在 `user` 里，没有 `user` 段时也要带上
    let douyu_cookie = config
        .douyu_cookie
        .clone()
        .filter(|cookie| !cookie.trim().is_empty());
    let Some(user) = &config.user else {
        return LiveCredentials {
            douyu_cookie,
            ..LiveCredentials::default()
        };
    };
    LiveCredentials {
        bilibili_cookie: user.bili_cookie.clone(),
        bilibili_cookie_file: user.bili_cookie_file.clone(),
        douyin_cookie: user.douyin_cookie.clone(),
        douyu_cookie,
        twitcasting_cookie: user.twitcasting_cookie.clone(),
        twitch_cookie: user.twitch_cookie.clone(),
        youtube_cookie: user.youtube_cookie.clone(),
        afreecatv_username: user.afreecatv_username.clone(),
        afreecatv_password: user.afreecatv_password.clone(),
        niconico_email: user.niconico_email.clone(),
        niconico_password: user.niconico_password.clone(),
        niconico_user_session: user.niconico_user_session.clone(),
        niconico_purge_credentials: user.niconico_purge_credentials.clone(),
    }
}

pub fn streamer_info(stream: &LiveStream) -> StreamerInfo {
    StreamerInfo::new(
        &stream.name,
        &stream.url,
        &stream.title,
        stream.date,
        &stream.live_cover_url,
    )
}

/// Snapshot of external tool availability used for deterministic downloader routing.
#[derive(Debug, Clone, Copy)]
pub struct RuntimeAvailability {
    pub can_spawn: bool,
    pub ffmpeg: bool,
    pub yt_dlp: bool,
    pub ytarchive: bool,
    pub streamlink: bool,
}

impl RuntimeAvailability {
    pub fn detect() -> Self {
        let can_spawn = crate::tools::can_spawn_subprocesses();
        Self {
            can_spawn,
            ffmpeg: can_spawn && crate::tools::ffmpeg_available_quick(),
            yt_dlp: can_spawn && crate::tools::tool_available("yt-dlp"),
            ytarchive: can_spawn && crate::tools::tool_available("ytarchive"),
            streamlink: can_spawn && crate::tools::tool_available("streamlink"),
        }
    }
}

pub fn downloader_runtime(
    config_type: Option<DownloaderType>,
    stream: &LiveStream,
    output_format: Option<&str>,
) -> DownloaderRuntime {
    downloader_runtime_with_proxy(config_type, stream, output_format, None)
}

#[cfg(test)]
#[allow(dead_code)]
pub fn downloader_runtime_with_config(
    config: &Config,
    stream: &LiveStream,
    output_format: Option<&str>,
) -> DownloaderRuntime {
    downloader_runtime_with_proxy(
        config.downloader,
        stream,
        output_format,
        config.effective_proxy(),
    )
}

pub(crate) fn downloader_runtime_with_proxy(
    config_type: Option<DownloaderType>,
    stream: &LiveStream,
    output_format: Option<&str>,
    proxy: Option<&str>,
) -> DownloaderRuntime {
    downloader_runtime_with_availability(
        config_type,
        stream,
        output_format,
        proxy,
        RuntimeAvailability::detect(),
    )
}

fn is_direct_live_stream_url(raw: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw.trim()) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    let path = parsed.path().to_ascii_lowercase();
    path.ends_with(".m3u8") || path.ends_with(".flv") || path.ends_with(".ts")
}

fn native_vod_runtime(stream: &LiveStream, proxy: Option<&str>) -> DownloaderRuntime {
    let proxy = proxy
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let cfg = match stream.runtime_options.as_ref() {
        Some(RuntimeOptions::YtDlp(options)) => {
            let (arg_proxy, _) = extract_proxy_from_extra_args(&options.extra_ytdlp_args);
            NativeVodConfig {
                webpage_url: if options.webpage_url.trim().is_empty() {
                    stream.url.clone()
                } else {
                    options.webpage_url.clone()
                },
                download_url: options.download_url.clone(),
                cookies_file: options.cookies_file.clone(),
                proxy: proxy.or(arg_proxy),
                prefer_vcodec: options.prefer_vcodec.clone(),
                prefer_acodec: options.prefer_acodec.clone(),
                max_filesize: options.max_filesize.clone(),
                max_height: options.max_height,
                download_archive: options.download_archive.clone(),
                use_live_cover: options.use_live_cover,
                cover_url: options.cover_url.clone(),
            }
        }
        _ => NativeVodConfig {
            webpage_url: stream.url.clone(),
            download_url: (!stream.raw_stream_url.trim().is_empty())
                .then(|| stream.raw_stream_url.clone()),
            proxy,
            ..Default::default()
        },
    };
    DownloaderRuntime::Vod(Box::new(NativeVodDownloader::new(cfg)))
}

pub(crate) fn downloader_runtime_with_availability(
    config_type: Option<DownloaderType>,
    stream: &LiveStream,
    output_format: Option<&str>,
    proxy: Option<&str>,
    avail: RuntimeAvailability,
) -> DownloaderRuntime {
    // mesio 与 stream-gears 都不转封装，只把扩展名改成 .mp4 会得到没有可用视频流的文件
    let wants_mp4 = output_format.is_some_and(|format| {
        format
            .trim()
            .trim_start_matches('.')
            .eq_ignore_ascii_case("mp4")
    });
    let downloader_type = match config_type {
        Some(explicit) => explicit,
        None => match stream.downloader_hint {
            // 要求 MP4 输出时仅在 FFmpeg 可用时自动改用 ffmpeg 转封装；无 FFmpeg 时留在 Mesio
            DownloaderHint::StreamGears if wants_mp4 => {
                if avail.ffmpeg {
                    DownloaderType::Ffmpeg
                } else {
                    warn!(
                        url = %stream.url,
                        "房间输出格式为 mp4，但当前环境无可用 FFmpeg，保持使用内置 Mesio 录制原生容器"
                    );
                    DownloaderType::Mesio
                }
            }
            // 未配置下载器时用 mesio：写出的 FLV 带 onMetaData.keyframes、每段时间戳从 0 开始，
            // 能录 HEVC / Enhanced-FLV 与 HLS fMP4。显式配置 stream-gears 的不受影响
            DownloaderHint::StreamGears => DownloaderType::Mesio,
            // 内置纯 Rust 提取器解析到的点播内容全平台默认直走 NativeVod（显式指定 yt-dlp 时尊重配置）
            DownloaderHint::NativeVod => return native_vod_runtime(stream, proxy),
            DownloaderHint::Ffmpeg => DownloaderType::Ffmpeg,
            DownloaderHint::Streamlink => DownloaderType::Streamlink,
            DownloaderHint::YtDlp => DownloaderType::YtDlp,
        },
    };

    // Explicit native downloaders keep their selection and report their actual
    // container. Only automatic selection may choose ffmpeg for MP4 output.
    match downloader_type {
        DownloaderType::Streamlink => {
            if avail.can_spawn && avail.streamlink {
                streamlink_runtime(stream)
            } else {
                warn!(
                    url = %stream.url,
                    platform = %stream.platform,
                    "streamlink 在当前环境不可用，已回退至内置 Mesio 录制"
                );
                DownloaderRuntime::Mesio(Mesio::new())
            }
        }
        // Twitch 指定 ffmpeg 时也走 streamlink：Python 版 ffmpeg 消费的是
        // streamlink --player-external-http 的代理输出（twitch.py:114-144），
        // 去广告与 OAuth 鉴权都由 streamlink 完成；无 streamlink 时直接走内置 Mesio。
        DownloaderType::Ffmpeg
            if matches!(
                stream.runtime_options.as_ref(),
                Some(RuntimeOptions::Streamlink(StreamlinkOptions {
                    platform: StreamlinkPlatform::Twitch { .. },
                    ..
                }))
            ) =>
        {
            if avail.can_spawn && avail.streamlink {
                streamlink_runtime(stream)
            } else {
                warn!(
                    url = %stream.url,
                    "Twitch 录制在当前环境无 streamlink，已改为内置 Mesio 直拉 HLS"
                );
                DownloaderRuntime::Mesio(Mesio::new())
            }
        }
        DownloaderType::Ffmpeg
        | DownloaderType::FfmpegExternal
        | DownloaderType::FfmpegInternal => {
            if avail.can_spawn && avail.ffmpeg {
                DownloaderRuntime::from_type(downloader_type)
            } else {
                warn!(
                    url = %stream.url,
                    ?downloader_type,
                    "当前环境无可用 FFmpeg，直播录制已自动回退至内置 Mesio"
                );
                DownloaderRuntime::Mesio(Mesio::new())
            }
        }
        DownloaderType::YtDlp => {
            let wants_ytarchive = matches!(
                stream.runtime_options.as_ref(),
                Some(RuntimeOptions::YtDlp(YtDlpOptions {
                    backend: YtDlpBackend::YtArchive,
                    ..
                }))
            );
            if wants_ytarchive {
                return ytdlp_runtime(stream, DownloaderType::Ytarchive, proxy);
            }
            if avail.can_spawn && avail.yt_dlp {
                ytdlp_runtime(stream, downloader_type, proxy)
            } else {
                let is_vod_option = matches!(
                    stream.runtime_options.as_ref(),
                    Some(RuntimeOptions::YtDlp(opts)) if !opts.is_live
                );
                if !is_vod_option && is_direct_live_stream_url(&stream.raw_stream_url) {
                    info!(
                        url = %stream.url,
                        "yt-dlp 不可用且已解析到直接流地址，改用内置 Mesio 录制"
                    );
                    DownloaderRuntime::Mesio(Mesio::new())
                } else {
                    info!(
                        url = %stream.url,
                        "yt-dlp 在当前环境不可用，已自动切换至内置纯 Rust 点播下载器"
                    );
                    native_vod_runtime(stream, proxy)
                }
            }
        }
        DownloaderType::Ytarchive => {
            // 保留 YtArchive 运行时，由 run_ytarchive 按子进程能力与二进制存在性返回本地化错误。
            ytdlp_runtime(stream, downloader_type, proxy)
        }
        _ => DownloaderRuntime::from_type(downloader_type),
    }
}

fn streamlink_runtime(stream: &LiveStream) -> DownloaderRuntime {
    let (url, platform, from_stream_url) = match stream.runtime_options.as_ref() {
        Some(RuntimeOptions::Streamlink(StreamlinkOptions { url, platform })) => (
            url.clone().unwrap_or_else(|| stream.raw_stream_url.clone()),
            streamlink_platform(platform),
            false,
        ),
        // yt-dlp 型来源（如 YouTube）交给 streamlink 时，传入网页地址让其自行提取，
        // 而非已解析的 manifest 直链（对齐 youtube.py:96-101）
        Some(RuntimeOptions::YtDlp(options)) if !options.webpage_url.is_empty() => {
            (options.webpage_url.clone(), Platform::Generic, false)
        }
        _ => (stream.raw_stream_url.clone(), Platform::Generic, true),
    };
    let mut downloader =
        StreamlinkDownloader::new(url, platform).with_headers(stream.stream_headers.clone());
    if from_stream_url {
        downloader = downloader.following_stream_url();
    }
    DownloaderRuntime::StreamLink(Streamlink::new(downloader))
}

fn streamlink_platform(platform: &StreamlinkPlatform) -> Platform {
    match platform {
        StreamlinkPlatform::Bilibili => Platform::Bilibili,
        StreamlinkPlatform::Twitch {
            disable_ads,
            auth_token,
        } => Platform::Twitch {
            disable_ads: *disable_ads,
            auth_token: auth_token.clone(),
        },
        StreamlinkPlatform::Niconico {
            email,
            password,
            user_session,
            purge_credentials,
        } => Platform::Niconico {
            email: email.clone(),
            password: password.clone(),
            user_session: user_session.clone(),
            purge_credentials: purge_credentials.clone(),
        },
        StreamlinkPlatform::Generic => Platform::Generic,
    }
}

fn ytdlp_runtime(
    stream: &LiveStream,
    downloader_type: DownloaderType,
    proxy: Option<&str>,
) -> DownloaderRuntime {
    let proxy = proxy
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let cfg = match stream.runtime_options.as_ref() {
        Some(RuntimeOptions::YtDlp(options)) => {
            ytdlp_config(options, downloader_type, proxy.as_deref())
        }
        _ => YtDlpConfig {
            webpage_url: stream.url.clone(),
            download_url: Some(stream.raw_stream_url.clone()),
            backend: ytdlp_backend(None, downloader_type),
            proxy,
            ..Default::default()
        },
    };
    DownloaderRuntime::YtDlp(Box::new(YtDlpDownloader::new(cfg)))
}

fn ytdlp_config(
    options: &YtDlpOptions,
    downloader_type: DownloaderType,
    proxy: Option<&str>,
) -> YtDlpConfig {
    let (arg_proxy, extra_ytdlp_args) = extract_proxy_from_extra_args(&options.extra_ytdlp_args);
    let proxy = proxy
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or(arg_proxy);
    YtDlpConfig {
        webpage_url: options.webpage_url.clone(),
        download_url: options.download_url.clone(),
        backend: ytdlp_backend(Some(options.backend), downloader_type),
        is_live: options.is_live,
        use_live_cover: options.use_live_cover,
        cover_url: options.cover_url.clone(),
        cookies_file: options.cookies_file.clone(),
        proxy,
        prefer_vcodec: options.prefer_vcodec.clone(),
        prefer_acodec: options.prefer_acodec.clone(),
        max_filesize: options.max_filesize.clone(),
        max_height: options.max_height,
        download_archive: options.download_archive.clone(),
        extra_ytdlp_args,
        ..Default::default()
    }
}

fn extract_proxy_from_extra_args(args: &[String]) -> (Option<String>, Vec<String>) {
    let mut extracted = None;
    let mut remaining = Vec::with_capacity(args.len());
    let mut idx = 0;
    while idx < args.len() {
        let arg = &args[idx];
        if arg == "--proxy" {
            if let Some(val) = args.get(idx + 1) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    extracted = Some(trimmed.to_string());
                }
                idx += 2;
                continue;
            }
        } else if let Some(val) = arg.strip_prefix("--proxy=") {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                extracted = Some(trimmed.to_string());
            }
            idx += 1;
            continue;
        }
        remaining.push(arg.clone());
        idx += 1;
    }
    (extracted, remaining)
}

fn ytdlp_backend(
    option: Option<YtDlpBackend>,
    downloader_type: DownloaderType,
) -> RuntimeYtDlpBackend {
    match (downloader_type, option) {
        (DownloaderType::Ytarchive, _) => RuntimeYtDlpBackend::YtArchive,
        (_, Some(YtDlpBackend::YtArchive)) => RuntimeYtDlpBackend::YtArchive,
        _ => RuntimeYtDlpBackend::YtDlp,
    }
}

pub(crate) const DANMAKU_PREVIEW_XML: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../build/danmaku-preview.xml"
));

/// 构造弹幕客户端。`live_tx` 为直播预览的实时弹幕广播：客户端每解出一条就 `send` 一份
/// （不等待、无订阅者时丢弃），XML 录制不受影响。
pub fn danmaku_client(
    source: Option<&DanmakuSource>,
    filename_prefix: Option<&str>,
    output_dir: &Path,
    name: &str,
    embed_preview: bool,
    live_tx: Option<tokio::sync::broadcast::Sender<danmaku_client::DanmakuEvent>>,
) -> Option<Arc<dyn crate::server::core::downloader::DanmakuClient + Send + Sync>> {
    let source = source?;
    let mut context = PlatformContext::new();
    if let Some(room_id) = &source.room_id {
        context = context.with_room_id(room_id.clone());
    }
    if let Some(cookie) = &source.cookie {
        context = context.with_cookie(cookie.clone());
    }
    context.extra = source.extra.clone();
    context.movie_id = source.movie_id.clone();
    context.password = source.password.clone();

    let mut config = RecorderConfig::new(
        source.url.clone(),
        crate::server::common::util::template_in(
            output_dir,
            &danmaku_filename_template(filename_prefix, name),
        ),
    )
    .with_context(context)
    .with_raw(source.raw)
    .with_detail(source.detail)
    .with_xml_preview(
        (embed_preview && source.platform == "bilibili").then_some(DANMAKU_PREVIEW_XML),
    );
    if let Some(tx) = live_tx {
        config = config.with_live_tx(tx);
    }

    Some(Arc::new(RustDanmakuClient::new(config)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn stream(hint: DownloaderHint) -> LiveStream {
        LiveStream {
            name: "room".into(),
            url: "https://live.bilibili.com/1".into(),
            title: "t".into(),
            date: chrono::Utc::now(),
            live_cover_url: String::new(),
            avatar_url: None,
            raw_stream_url: "https://cdn.example/live.flv".into(),
            platform: "bilibili".into(),
            stream_headers: HashMap::new(),
            suffix: "flv".into(),
            danmaku: None,
            downloader_hint: hint,
            runtime_options: None,
        }
    }

    fn all_tools_available() -> RuntimeAvailability {
        RuntimeAvailability {
            can_spawn: true,
            ffmpeg: true,
            yt_dlp: true,
            ytarchive: true,
            streamlink: true,
        }
    }

    fn no_external_tools() -> RuntimeAvailability {
        RuntimeAvailability {
            can_spawn: false,
            ffmpeg: false,
            yt_dlp: false,
            ytarchive: false,
            streamlink: false,
        }
    }

    #[test]
    fn unconfigured_rooms_default_to_mesio() {
        let runtime = downloader_runtime(None, &stream(DownloaderHint::StreamGears), None);
        assert!(matches!(runtime, DownloaderRuntime::Mesio(_)));
        let runtime = downloader_runtime(None, &stream(DownloaderHint::StreamGears), Some("flv"));
        assert!(matches!(runtime, DownloaderRuntime::Mesio(_)));
    }

    #[test]
    fn an_explicit_stream_gears_choice_is_kept() {
        let runtime = downloader_runtime(
            Some(DownloaderType::StreamGears),
            &stream(DownloaderHint::StreamGears),
            None,
        );
        assert!(matches!(runtime, DownloaderRuntime::StreamGears(_)));
    }

    #[test]
    fn automatic_mp4_uses_ffmpeg_but_explicit_downloaders_keep_native_containers() {
        let runtime = downloader_runtime_with_availability(
            None,
            &stream(DownloaderHint::StreamGears),
            Some("mp4"),
            None,
            all_tools_available(),
        );
        assert!(matches!(runtime, DownloaderRuntime::Ffmpeg(_)));
        let runtime = downloader_runtime(
            Some(DownloaderType::StreamGears),
            &stream(DownloaderHint::StreamGears),
            Some(".MP4"),
        );
        assert!(matches!(runtime, DownloaderRuntime::StreamGears(_)));
        // 边录边传与显式 mesio 保持用户的选择
        let runtime = downloader_runtime(
            Some(DownloaderType::SyncDownloader),
            &stream(DownloaderHint::StreamGears),
            Some("mp4"),
        );
        assert!(matches!(runtime, DownloaderRuntime::Sync(_)));
        let runtime = downloader_runtime(
            Some(DownloaderType::Mesio),
            &stream(DownloaderHint::StreamGears),
            Some("mp4"),
        );
        assert!(matches!(runtime, DownloaderRuntime::Mesio(_)));
    }

    #[test]
    fn plugin_hints_for_external_tools_are_unchanged() {
        let runtime = downloader_runtime_with_availability(
            None,
            &stream(DownloaderHint::Streamlink),
            Some("mp4"),
            None,
            all_tools_available(),
        );
        assert!(matches!(runtime, DownloaderRuntime::StreamLink(_)));
        let runtime = downloader_runtime_with_availability(
            None,
            &stream(DownloaderHint::Ffmpeg),
            None,
            None,
            all_tools_available(),
        );
        assert!(matches!(runtime, DownloaderRuntime::Ffmpeg(_)));
    }

    #[test]
    fn room_ffmpeg_args_reach_every_ffmpeg_runtime() {
        // #1559：房间的「ffmpeg参数」（opt_args）要追加到 ffmpeg 命令行里，
        // 显式选 ffmpeg、插件默认 ffmpeg、要求 MP4 时改用 ffmpeg 都一样
        let args = vec!["-metadata".to_string(), "comment=opt-args".to_string()];
        for (config_type, hint, format) in [
            (
                Some(DownloaderType::Ffmpeg),
                DownloaderHint::StreamGears,
                None,
            ),
            (
                Some(DownloaderType::FfmpegExternal),
                DownloaderHint::StreamGears,
                None,
            ),
            (
                Some(DownloaderType::FfmpegInternal),
                DownloaderHint::StreamGears,
                None,
            ),
            (None, DownloaderHint::Ffmpeg, None),
            (None, DownloaderHint::StreamGears, Some("mp4")),
        ] {
            let runtime = downloader_runtime_with_availability(
                config_type,
                &stream(hint),
                format,
                None,
                all_tools_available(),
            )
            .with_ffmpeg_args(args.clone());
            let DownloaderRuntime::Ffmpeg(ffmpeg) = runtime else {
                panic!("{config_type:?} 应构造 ffmpeg 下载器");
            };
            assert_eq!(ffmpeg.extra_args, args, "{config_type:?} {format:?}");
        }
    }

    #[test]
    fn room_ffmpeg_args_do_not_change_other_downloaders() {
        let args = vec!["-ss".to_string(), "00:00:16".to_string()];
        let runtime = downloader_runtime(None, &stream(DownloaderHint::StreamGears), None)
            .with_ffmpeg_args(args.clone());
        assert!(matches!(runtime, DownloaderRuntime::Mesio(_)));
        // Twitch 指定 ffmpeg 在 streamlink 可用时走 streamlink
        let mut twitch = stream(DownloaderHint::Ffmpeg);
        twitch.runtime_options = Some(RuntimeOptions::Streamlink(StreamlinkOptions {
            url: None,
            platform: StreamlinkPlatform::Twitch {
                disable_ads: true,
                auth_token: None,
            },
        }));
        let runtime = downloader_runtime_with_availability(
            Some(DownloaderType::Ffmpeg),
            &twitch,
            None,
            None,
            all_tools_available(),
        )
        .with_ffmpeg_args(args);
        assert!(matches!(runtime, DownloaderRuntime::StreamLink(_)));
    }

    #[test]
    fn missing_tools_and_native_vod_hint_route_to_pure_rust_vod_and_mesio() {
        // 1. wants_mp4 stays on Mesio when FFmpeg is unavailable.
        let runtime = downloader_runtime_with_availability(
            None,
            &stream(DownloaderHint::StreamGears),
            Some("mp4"),
            None,
            no_external_tools(),
        );
        assert!(matches!(runtime, DownloaderRuntime::Mesio(_)));

        // 2. Twitch + Ffmpeg routes to Mesio when streamlink is unavailable.
        let mut twitch = stream(DownloaderHint::Ffmpeg);
        twitch.runtime_options = Some(RuntimeOptions::Streamlink(StreamlinkOptions {
            url: None,
            platform: StreamlinkPlatform::Twitch {
                disable_ads: true,
                auth_token: None,
            },
        }));
        let runtime = downloader_runtime_with_availability(
            Some(DownloaderType::Ffmpeg),
            &twitch,
            None,
            None,
            no_external_tools(),
        );
        assert!(matches!(runtime, DownloaderRuntime::Mesio(_)));

        // 3. Explicit Streamlink / Ffmpeg on live streams fall back to Mesio when unavailable.
        let runtime = downloader_runtime_with_availability(
            Some(DownloaderType::Streamlink),
            &stream(DownloaderHint::StreamGears),
            None,
            None,
            no_external_tools(),
        );
        assert!(matches!(runtime, DownloaderRuntime::Mesio(_)));
        let runtime = downloader_runtime_with_availability(
            Some(DownloaderType::Ffmpeg),
            &stream(DownloaderHint::StreamGears),
            None,
            None,
            no_external_tools(),
        );
        assert!(matches!(runtime, DownloaderRuntime::Mesio(_)));

        // 4. DownloaderHint::NativeVod defaults to DownloaderRuntime::Vod across all platforms
        //    even when external yt-dlp IS installed, while explicit Some(DownloaderType::YtDlp)
        //    honors the user's choice when yt-dlp is available.
        let mut yt_native_vod = stream(DownloaderHint::NativeVod);
        yt_native_vod.raw_stream_url = "https://www.youtube.com/watch?v=abc12345678".into();
        yt_native_vod.runtime_options = Some(RuntimeOptions::YtDlp(YtDlpOptions {
            webpage_url: "https://www.youtube.com/watch?v=abc12345678".into(),
            download_url: None,
            backend: YtDlpBackend::YtDlp,
            is_live: false,
            use_live_cover: false,
            cover_url: None,
            cookies_file: None,
            prefer_vcodec: None,
            prefer_acodec: None,
            max_filesize: None,
            max_height: Some(1080),
            download_archive: None,
            extra_ytdlp_args: vec!["--proxy=http://127.0.0.1:7890".into()],
        }));
        let DownloaderRuntime::Vod(vod_all_tools) = downloader_runtime_with_availability(
            None,
            &yt_native_vod,
            None,
            None,
            all_tools_available(),
        ) else {
            panic!("expected DownloaderRuntime::Vod for DownloaderHint::NativeVod even when yt-dlp is installed");
        };
        assert_eq!(vod_all_tools.proxy(), Some("http://127.0.0.1:7890"));
        let runtime_explicit = downloader_runtime_with_availability(
            Some(DownloaderType::YtDlp),
            &yt_native_vod,
            None,
            None,
            all_tools_available(),
        );
        assert!(matches!(runtime_explicit, DownloaderRuntime::YtDlp(_)));

        // 5. DownloaderHint::YtDlp for VOD falls back to DownloaderRuntime::Vod when yt-dlp is unavailable.
        let mut yt_vod = stream(DownloaderHint::YtDlp);
        yt_vod.raw_stream_url = "https://www.youtube.com/watch?v=abc12345678".into();
        yt_vod.runtime_options = yt_native_vod.runtime_options.clone();
        let DownloaderRuntime::Vod(vod) = downloader_runtime_with_availability(
            None,
            &yt_vod,
            None,
            None,
            no_external_tools(),
        ) else {
            panic!("expected DownloaderRuntime::Vod when yt-dlp unavailable");
        };
        assert_eq!(vod.proxy(), Some("http://127.0.0.1:7890"));

        // 6. Explicit YtDlp on a direct .m3u8/.flv live stream routes to Mesio when yt-dlp unavailable.
        let mut direct_hls = stream(DownloaderHint::StreamGears);
        direct_hls.raw_stream_url = "https://cdn.example/live/master.m3u8".into();
        let runtime = downloader_runtime_with_availability(
            Some(DownloaderType::YtDlp),
            &direct_hls,
            None,
            None,
            no_external_tools(),
        );
        assert!(matches!(runtime, DownloaderRuntime::Mesio(_)));
    }

    #[test]
    fn live_options_wires_bili_force_source_and_replace_cn01() {
        let default_opts = live_options(&Config::default());
        assert!(!default_opts.bilibili.force_source);
        assert!(default_opts.bilibili.replace_cn01.is_empty());

        let cfg = Config {
            bili_force_source: Some(true),
            bili_replace_cn01: Some(vec!["cn-tj-ct-01-01".into(), "cn-hjlheb-cu-01-01".into()]),
            ..Config::default()
        };
        let opts = live_options(&cfg);
        assert!(opts.bilibili.force_source);
        assert_eq!(
            opts.bilibili.replace_cn01,
            vec![
                "cn-tj-ct-01-01".to_string(),
                "cn-hjlheb-cu-01-01".to_string()
            ]
        );
    }

    #[test]
    fn ytdlp_config_and_runtime_wire_proxy_from_config_and_extra_args() {
        use crate::server::config::MediaProxy;

        let mut yt_stream = stream(DownloaderHint::YtDlp);
        yt_stream.runtime_options = Some(RuntimeOptions::YtDlp(YtDlpOptions {
            webpage_url: "https://www.youtube.com/watch?v=abc".into(),
            download_url: None,
            backend: YtDlpBackend::YtDlp,
            is_live: false,
            use_live_cover: false,
            cover_url: None,
            cookies_file: None,
            prefer_vcodec: None,
            prefer_acodec: None,
            max_filesize: None,
            max_height: None,
            download_archive: None,
            extra_ytdlp_args: vec![
                "--proxy=http://arg-proxy.test:8080".into(),
                "--no-part".into(),
            ],
        }));

        // Explicit Config proxy takes precedence over extra_ytdlp_args and removes duplicate --proxy.
        let cfg = Config {
            mesio_media_proxy: Some(
                MediaProxy::try_from("http://127.0.0.1:7890".to_string()).unwrap(),
            ),
            ..Config::default()
        };
        let DownloaderRuntime::YtDlp(yt) = downloader_runtime_with_availability(
            cfg.downloader,
            &yt_stream,
            None,
            cfg.effective_proxy(),
            all_tools_available(),
        ) else {
            panic!("expected YtDlp runtime");
        };
        assert_eq!(yt.proxy(), Some("http://127.0.0.1:7890"));
        assert_eq!(yt.extra_ytdlp_args(), &["--no-part".to_string()]);

        // Without Config proxy, --proxy in extra_ytdlp_args is wired into YtDlpConfig::proxy.
        let DownloaderRuntime::YtDlp(yt_from_args) = downloader_runtime_with_availability(
            None,
            &yt_stream,
            None,
            None,
            all_tools_available(),
        ) else {
            panic!("expected YtDlp runtime");
        };
        assert_eq!(yt_from_args.proxy(), Some("http://arg-proxy.test:8080"));
        assert_eq!(yt_from_args.extra_ytdlp_args(), &["--no-part".to_string()]);
    }
}
