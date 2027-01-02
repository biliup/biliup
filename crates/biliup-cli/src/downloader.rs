use crate::server::common::construct_headers;
use crate::server::errors::{AppError, AppResult};
use crate::uploader::build_stateless_client;
use biliup::downloader::flv_parser::{
    SoundFormat, TagData, aac_audio_packet_header, header, script_data, tag_data, tag_header,
};
use biliup::downloader::flv_writer;
use biliup::downloader::flv_writer::{FlvTag, TagDataHeader};
use biliup::downloader::httpflv::{self, Connection, map_parse_err};
use biliup::downloader::live::{
    DownloaderHint, LiveCredentials, LiveOptions, LiveRequest, LiveStatus, builtin_plugins,
};
use biliup::downloader::util::{LifecycleFile, Segmentable};
use biliup::downloader::vod::{
    ExternalMuxHook, VodCredentials, VodDownloadOptions, VodError, VodInfo, VodRequest,
    VodStage, VodStreamKind, builtin_vod_plugins, download_format, matches_specific_vod_url,
    probe_vod, select_format,
};
use biliup::downloader::{hls, live};
use bytes::{Buf, BufMut, Bytes, BytesMut};
use error_stack::{Report, ResultExt};
use indicatif::{ProgressBar, ProgressStyle};
use reqwest::header::{ACCEPT_ENCODING, HeaderMap, HeaderValue};
use serde_json::Value;
use std::collections::HashMap;
use std::io::{BufReader, BufWriter, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use tracing::{info, warn};

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct LoadedCookie {
    pub(crate) header_value: String,
    pub(crate) is_bilibili_login_file: bool,
}

impl std::fmt::Debug for LoadedCookie {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoadedCookie")
            .field("header_value", &"<redacted>")
            .field("is_bilibili_login_file", &self.is_bilibili_login_file)
            .finish()
    }
}

#[derive(Debug, Clone, Default)]
pub struct DownloadCliOptions {
    pub quality: Option<String>,
    pub list_formats: bool,
    pub page: Option<usize>,
    pub force_vod: bool,
    pub force_live: bool,
}

/// 扩展下载参数（供 Wave 2 直接 `#[command(flatten)]` 挂载至 `biliup download`）。
#[derive(clap::Args, Debug, Clone, Default)]
pub struct DownloadExtraArgs {
    /// 仅下载音频（优先纯音频轨；仅有合流且存在 FFmpeg 时自动分离音频）
    #[arg(long)]
    pub audio_only: bool,
    /// 仅下载视频封面图
    #[arg(long)]
    pub cover_only: bool,
    /// 仅下载视频字幕（输出为 SRT）
    #[arg(long)]
    pub subtitle_only: bool,
    /// 下载多P视频的全部选集
    #[arg(long)]
    pub all_pages: bool,
    /// 批量下载多P视频的指定分P范围（如 `1-5`、`1,3,5-8`）
    #[arg(long)]
    pub pages: Option<String>,
    /// 指定 `--subtitle-only` 优先选择的字幕语言代码（如 `zh-CN`、`ai-zh`、`en`）
    #[arg(long)]
    pub subtitle_lang: Option<String>,
}

/// 完整下载选项（向后兼容 `DownloadCliOptions` 结构体字面量构造）。
#[derive(Debug, Clone, Default)]
pub struct ExtendedDownloadOptions {
    pub quality: Option<String>,
    pub list_formats: bool,
    pub page: Option<usize>,
    pub force_vod: bool,
    pub force_live: bool,
    pub audio_only: bool,
    pub cover_only: bool,
    pub subtitle_only: bool,
    pub all_pages: bool,
    pub pages: Option<String>,
    pub subtitle_lang: Option<String>,
}

impl From<DownloadCliOptions> for ExtendedDownloadOptions {
    fn from(base: DownloadCliOptions) -> Self {
        Self {
            quality: base.quality,
            list_formats: base.list_formats,
            page: base.page,
            force_vod: base.force_vod,
            force_live: base.force_live,
            ..Default::default()
        }
    }
}

impl DownloadCliOptions {
    pub fn with_extra(self, extra: DownloadExtraArgs) -> ExtendedDownloadOptions {
        ExtendedDownloadOptions {
            quality: self.quality,
            list_formats: self.list_formats,
            page: self.page,
            force_vod: self.force_vod,
            force_live: self.force_live,
            audio_only: extra.audio_only,
            cover_only: extra.cover_only,
            subtitle_only: extra.subtitle_only,
            all_pages: extra.all_pages,
            pages: extra.pages,
            subtitle_lang: extra.subtitle_lang,
        }
    }
}

impl ExtendedDownloadOptions {
    fn has_vod_only_mode(&self) -> bool {
        self.list_formats
            || self.force_vod
            || self.audio_only
            || self.cover_only
            || self.subtitle_only
            || self.all_pages
            || self.pages.is_some()
    }
}

/// 解析多P分P范围字符串（支持 `all`、`1-5`、`1,3,5-8`），校验 `1..=total_pages` 并去重保序。
pub fn parse_page_spec(spec: &str, total_pages: usize) -> AppResult<Vec<usize>> {
    if total_pages == 0 {
        return Err(Report::new(AppError::Custom("视频不包含有效分P".into())));
    }
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(Report::new(AppError::Custom("--pages 不能为空".into())));
    }
    if trimmed.eq_ignore_ascii_case("all") {
        return Ok((1..=total_pages).collect());
    }
    let mut selected = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for part in trimmed.split([',', '，']) {
        let token = part.trim();
        if token.is_empty() {
            continue;
        }
        if let Some((lhs, rhs)) = token.split_once('-') {
            let start: usize = lhs.trim().parse().map_err(|_| {
                Report::new(AppError::Custom(format!("无效的分P起始编号: `{token}`")))
            })?;
            let end: usize = rhs.trim().parse().map_err(|_| {
                Report::new(AppError::Custom(format!("无效的分P结束编号: `{token}`")))
            })?;
            if start == 0 || end == 0 || start > end || end > total_pages {
                return Err(Report::new(AppError::Custom(format!(
                    "分P范围 `{token}` 越界（有效范围 1..={total_pages}）"
                ))));
            }
            for p in start..=end {
                if seen.insert(p) {
                    selected.push(p);
                }
            }
        } else {
            let p: usize = token.parse().map_err(|_| {
                Report::new(AppError::Custom(format!("无效的分P编号: `{token}`")))
            })?;
            if p == 0 || p > total_pages {
                return Err(Report::new(AppError::Custom(format!(
                    "分P编号 {p} 越界（有效范围 1..={total_pages}）"
                ))));
            }
            if seen.insert(p) {
                selected.push(p);
            }
        }
    }
    if selected.is_empty() {
        return Err(Report::new(AppError::Custom("未解析到任何有效分P编号".into())));
    }
    Ok(selected)
}

pub async fn download_with_cli_options(
    url: &str,
    output: String,
    split_size: Option<u64>,
    split_time: Option<humantime::Duration>,
    user_cookie: Option<&Path>,
    proxy: Option<&str>,
    cli_opts: DownloadCliOptions,
) -> AppResult<()> {
    download_with_extended_options(
        url,
        output,
        split_size,
        split_time,
        user_cookie,
        proxy,
        cli_opts.into(),
    )
    .await
}

/// Probes a VOD URL and returns `(structured_vod_info, human_table)` for
/// `biliup --json download <url> --list-formats`.
pub async fn probe_vod_formats_structured(
    url: &str,
    user_cookie: Option<&Path>,
    proxy: Option<&str>,
    page: Option<usize>,
) -> AppResult<(Value, String)> {
    if page == Some(0) {
        return Err(Report::new(AppError::Custom(
            "[INVALID_ARGUMENT] --page 必须从 1 开始".to_string(),
        )));
    }
    let check_client = build_stateless_client(HeaderMap::new(), proxy)?;
    let info = try_probe_vod(check_client.client, url, user_cookie, page.or(Some(1)))
        .await
        .map_err(|err| Report::new(AppError::Custom(err.to_string())))?;
    let table = format_vod_table(&info);
    let data = serde_json::to_value(&info).change_context(AppError::Unknown)?;
    Ok((data, table))
}

pub async fn download_with_extended_options(
    url: &str,
    output: String,
    split_size: Option<u64>,
    split_time: Option<humantime::Duration>,
    user_cookie: Option<&Path>,
    proxy: Option<&str>,
    cli_opts: ExtendedDownloadOptions,
) -> AppResult<()> {
    if cli_opts.page == Some(0) {
        return Err(Report::new(AppError::Custom(
            "--page 必须从 1 开始".to_string(),
        )));
    }
    if cli_opts.force_vod && cli_opts.force_live {
        return Err(Report::new(AppError::Custom(
            "--vod 与 --live 不能同时指定".to_string(),
        )));
    }
    if cli_opts.force_live
        && (cli_opts.list_formats
            || cli_opts.quality.is_some()
            || cli_opts.page.is_some()
            || cli_opts.audio_only
            || cli_opts.cover_only
            || cli_opts.subtitle_only
            || cli_opts.all_pages
            || cli_opts.pages.is_some())
    {
        return Err(Report::new(AppError::Custom(
            "--live 不能与 VOD 专属参数（--list-formats/--quality/--page/--audio-only/--cover-only/--subtitle-only/--all-pages/--pages）同时指定"
                .to_string(),
        )));
    }
    let special_count =
        usize::from(cli_opts.audio_only) + usize::from(cli_opts.cover_only) + usize::from(cli_opts.subtitle_only);
    if special_count > 1 {
        return Err(Report::new(AppError::Custom(
            "--audio-only、--cover-only 与 --subtitle-only 不能同时指定".to_string(),
        )));
    }
    if cli_opts.page.is_some() && (cli_opts.all_pages || cli_opts.pages.is_some()) {
        return Err(Report::new(AppError::Custom(
            "--page 不能与 --all-pages 或 --pages 同时指定".to_string(),
        )));
    }

    let check_client = build_stateless_client(HeaderMap::new(), proxy)?;

    if cli_opts.has_vod_only_mode() {
        return run_vod_download(
            check_client.client,
            url,
            &output,
            user_cookie,
            proxy,
            &cli_opts,
        )
        .await;
    }

    if !cli_opts.force_live && matches_specific_vod_url(url) {
        match try_probe_vod(check_client.client.clone(), url, user_cookie, cli_opts.page).await {
            Ok(info) => {
                return download_probed_vod_with_opts(
                    check_client.client,
                    info,
                    &output,
                    user_cookie,
                    proxy,
                    &cli_opts,
                )
                .await;
            }
            Err(VodError::UnsupportedUrl(reason)) => {
                let has_dedicated_live = builtin_plugins()
                    .into_iter()
                    .any(|plugin| plugin.name() != "General" && plugin.matches(url));
                if !has_dedicated_live {
                    return Err(Report::new(AppError::Custom(
                        VodError::UnsupportedUrl(reason).to_string(),
                    )));
                }
                info!(
                    url = %url,
                    reason = %reason,
                    "VOD 解析判定并非点播视频，自动回退直播插件检测"
                );
            }
            Err(err) => {
                return Err(Report::new(AppError::Custom(err.to_string())));
            }
        }
    }

    let live_plugin = builtin_plugins()
        .into_iter()
        .find(|plugin| (cli_opts.force_live || plugin.name() != "General") && plugin.matches(url));

    let Some(plugin) = live_plugin else {
        if !cli_opts.force_live
            && builtin_vod_plugins()
                .into_iter()
                .any(|plugin| plugin.matches(url))
        {
            match try_probe_vod(check_client.client.clone(), url, user_cookie, cli_opts.page).await
            {
                Ok(info) => {
                    return download_probed_vod(
                        check_client.client,
                        info,
                        &output,
                        cli_opts.quality.as_deref(),
                    )
                    .await;
                }
                Err(vod_err) => {
                    if let Some(general_plugin) = builtin_plugins()
                        .into_iter()
                        .find(|p| p.name() == "General" && p.matches(url))
                        && let Ok(true) = try_live_plugin_download(
                            general_plugin,
                            &check_client.client,
                            url,
                            &output,
                            split_size,
                            split_time,
                            user_cookie,
                            proxy,
                        )
                        .await
                    {
                        return Ok(());
                    }
                    return Err(Report::new(AppError::Custom(vod_err.to_string())));
                }
            }
        }
        warn!("not find extractor for {url}");
        return Ok(());
    };

    let segmentable = Segmentable::new(split_time.map(|t| t.into()), split_size);
    let loaded_cookie = load_user_cookie(user_cookie, url);
    let mut options = LiveOptions::default();
    options.youtube.proxy = proxy.map(str::to_string);
    let mut credentials = LiveCredentials::default();
    apply_cookie_to_plugin(
        plugin.name(),
        user_cookie,
        loaded_cookie.as_ref(),
        &mut options,
        &mut credentials,
    );

    let request = LiveRequest {
        client: check_client.client.clone(),
        url: url.to_string(),
        name: url.to_string(),
        options,
        credentials,
    };

    let status = plugin
        .check_stream(request)
        .await
        .map_err(|err| Report::new(AppError::Custom(err.to_string())))?;
    let LiveStatus::Live { mut stream } = status else {
        if !cli_opts.force_live
            && builtin_vod_plugins()
                .into_iter()
                .any(|plugin| plugin.matches(url))
        {
            match try_probe_vod(check_client.client.clone(), url, user_cookie, cli_opts.page).await
            {
                Ok(info) if !info.formats.is_empty() => {
                    return download_probed_vod(
                        check_client.client,
                        info,
                        &output,
                        cli_opts.quality.as_deref(),
                    )
                    .await;
                }
                Ok(_) | Err(_) => {}
            }
        }
        warn!("stream is offline: {url}");
        return Ok(());
    };

    if plugin.name() != "Bilibili"
        && let Some(cookie) = loaded_cookie.as_ref().filter(|c| !c.is_bilibili_login_file)
        && !has_cookie_header(&stream.stream_headers)
        && same_host(url, &stream.raw_stream_url)
    {
        stream
            .stream_headers
            .insert("cookie".to_string(), cookie.header_value.clone());
    }

    match stream.downloader_hint {
        DownloaderHint::StreamGears | DownloaderHint::Ffmpeg => {
            download_stream(
                &stream.raw_stream_url,
                &stream.stream_headers,
                &stream.title,
                &output,
                segmentable,
                proxy,
            )
            .await
        }
        DownloaderHint::NativeVod => {
            let vod_url = match stream.runtime_options.as_ref() {
                Some(biliup::downloader::live::RuntimeOptions::YtDlp(opts)) => opts
                    .download_url
                    .as_deref()
                    .filter(|u| !u.trim().is_empty())
                    .or_else(|| (!opts.webpage_url.trim().is_empty()).then_some(opts.webpage_url.as_str()))
                    .unwrap_or(url),
                _ if !stream.raw_stream_url.trim().is_empty() => stream.raw_stream_url.as_str(),
                _ => url,
            };
            let info = try_probe_vod(
                check_client.client.clone(),
                vod_url,
                user_cookie,
                cli_opts.page,
            )
            .await
            .map_err(|err| Report::new(AppError::Custom(err.to_string())))?;
            if info.formats.is_empty() {
                return Err(Report::new(AppError::Custom(format!(
                    "内置点播引擎未解析到可下载格式: {vod_url}"
                ))));
            }
            download_probed_vod(
                check_client.client,
                info,
                &output,
                cli_opts.quality.as_deref(),
            )
            .await
        }
        DownloaderHint::Streamlink | DownloaderHint::YtDlp => {
            if !crate::tools::can_spawn_subprocesses() {
                return Err(Report::new(AppError::Custom(format!(
                    "当前运行环境不支持 {} 的外部 {:?} 子进程下载，请改用内置点播/直播引擎",
                    stream.platform, stream.downloader_hint
                ))));
            }
            Err(Report::new(AppError::Custom(format!(
                "biliup download 不支持 {} 的 {:?} 运行时下载，请使用服务端录制链路",
                stream.platform, stream.downloader_hint
            ))))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn try_live_plugin_download(
    plugin: Arc<dyn live::LivePlugin>,
    client: &reqwest::Client,
    url: &str,
    output: &str,
    split_size: Option<u64>,
    split_time: Option<humantime::Duration>,
    user_cookie: Option<&Path>,
    proxy: Option<&str>,
) -> AppResult<bool> {
    let segmentable = Segmentable::new(split_time.map(|t| t.into()), split_size);
    let loaded_cookie = load_user_cookie(user_cookie, url);
    let mut options = LiveOptions::default();
    options.youtube.proxy = proxy.map(str::to_string);
    let mut credentials = LiveCredentials::default();
    apply_cookie_to_plugin(
        plugin.name(),
        user_cookie,
        loaded_cookie.as_ref(),
        &mut options,
        &mut credentials,
    );
    let request = LiveRequest {
        client: client.clone(),
        url: url.to_string(),
        name: url.to_string(),
        options,
        credentials,
    };
    let status = plugin
        .check_stream(request)
        .await
        .map_err(|err| Report::new(AppError::Custom(err.to_string())))?;
    let LiveStatus::Live { mut stream } = status else {
        return Ok(false);
    };
    if plugin.name() != "Bilibili"
        && let Some(cookie) = loaded_cookie.as_ref().filter(|c| !c.is_bilibili_login_file)
        && !has_cookie_header(&stream.stream_headers)
        && same_host(url, &stream.raw_stream_url)
    {
        stream
            .stream_headers
            .insert("cookie".to_string(), cookie.header_value.clone());
    }
    match stream.downloader_hint {
        DownloaderHint::StreamGears | DownloaderHint::Ffmpeg => {
            download_stream(
                &stream.raw_stream_url,
                &stream.stream_headers,
                &stream.title,
                output,
                segmentable,
                proxy,
            )
            .await?;
            Ok(true)
        }
        DownloaderHint::NativeVod | DownloaderHint::Streamlink | DownloaderHint::YtDlp => Ok(false),
    }
}

async fn try_probe_vod(
    client: reqwest::Client,
    url: &str,
    user_cookie: Option<&Path>,
    page: Option<usize>,
) -> biliup::downloader::vod::VodResult<VodInfo> {
    let loaded = load_user_cookie(user_cookie, url);
    let mut credentials = VodCredentials::default();
    apply_cookie_to_vod_credentials(url, user_cookie, loaded.as_ref(), &mut credentials);
    probe_vod(VodRequest {
        client,
        url: url.to_string(),
        page,
        credentials,
    })
    .await
}

async fn run_vod_download(
    client: reqwest::Client,
    url: &str,
    output: &str,
    user_cookie: Option<&Path>,
    proxy: Option<&str>,
    cli_opts: &ExtendedDownloadOptions,
) -> AppResult<()> {
    let first_page = cli_opts.page.or(Some(1));
    let info = try_probe_vod(client.clone(), url, user_cookie, first_page)
        .await
        .map_err(|err| Report::new(AppError::Custom(err.to_string())))?;
    if cli_opts.list_formats {
        println!("{}", format_vod_table(&info));
        return Ok(());
    }

    let total_pages = info.pages.len().max(1);
    let target_pages: Option<Vec<usize>> = if let Some(ref spec) = cli_opts.pages {
        Some(parse_page_spec(spec, total_pages)?)
    } else if cli_opts.all_pages {
        Some((1..=total_pages).collect())
    } else {
        None
    };

    if let Some(pages) = target_pages {
        if pages.len() == 1 && pages[0] == info.current_page.unwrap_or(1) {
            return download_probed_vod_with_opts(
                client,
                info,
                output,
                user_cookie,
                proxy,
                cli_opts,
            )
            .await;
        }
        let multi = pages.len() > 1;
        for (idx, page_num) in pages.iter().copied().enumerate() {
            info!(
                page = page_num,
                progress = format!("{}/{}", idx + 1, pages.len()),
                "开始批量下载多P分P"
            );
            let page_info = if page_num == info.current_page.unwrap_or(1) {
                info.clone()
            } else {
                try_probe_vod(client.clone(), url, user_cookie, Some(page_num))
                    .await
                    .map_err(|err| Report::new(AppError::Custom(err.to_string())))?
            };
            let page_output = if multi {
                make_page_output_template(output, page_num)
            } else {
                output.to_string()
            };
            download_probed_vod_with_opts(
                client.clone(),
                page_info,
                &page_output,
                user_cookie,
                proxy,
                cli_opts,
            )
            .await?;
        }
        return Ok(());
    }

    download_probed_vod_with_opts(client, info, output, user_cookie, proxy, cli_opts).await
}

fn make_page_output_template(output: &str, page_num: usize) -> String {
    if output.contains("{page}") {
        return output.replace("{page}", &format!("P{page_num:02}"));
    }
    if output == "{title}" {
        return format!("{{title}}_P{page_num:02}");
    }
    let path = Path::new(output);
    match (
        path.file_stem().and_then(|s| s.to_str()),
        path.extension().and_then(|e| e.to_str()),
    ) {
        (Some(stem), Some(ext)) => {
            let file_name = format!("{stem}_P{page_num:02}.{ext}");
            path.with_file_name(file_name)
                .to_string_lossy()
                .into_owned()
        }
        _ => format!("{output}_P{page_num:02}"),
    }
}

async fn download_probed_vod_with_opts(
    client: reqwest::Client,
    info: VodInfo,
    output: &str,
    user_cookie: Option<&Path>,
    proxy: Option<&str>,
    cli_opts: &ExtendedDownloadOptions,
) -> AppResult<()> {
    if cli_opts.cover_only {
        return download_vod_cover(&client, &info, output).await;
    }
    if cli_opts.subtitle_only {
        return download_vod_subtitle(
            &client,
            &info,
            output,
            user_cookie,
            proxy,
            cli_opts.subtitle_lang.as_deref(),
        )
        .await;
    }
    if cli_opts.audio_only {
        return download_vod_audio_only(client, info, output).await;
    }
    download_probed_vod(client, info, output, cli_opts.quality.as_deref()).await
}

async fn read_response_bytes_bounded(
    mut resp: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> AppResult<Vec<u8>> {
    if let Some(declared) = resp.content_length()
        && declared > max_bytes as u64
    {
        return Err(Report::new(AppError::Custom(format!(
            "{label}响应体过大 ({declared} bytes > {max_bytes} bytes)"
        ))));
    }
    let initial = resp
        .content_length()
        .map_or(0, |n| n.min(max_bytes as u64).min(64 * 1024) as usize);
    let mut out = Vec::with_capacity(initial);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| AppError::Custom(format!("读取{label}响应体失败: {e}")))?
    {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(Report::new(AppError::Custom(format!(
                "{label}响应体超过最大允许上限 ({max_bytes} bytes)"
            ))));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

async fn download_vod_cover(
    client: &reqwest::Client,
    info: &VodInfo,
    output: &str,
) -> AppResult<()> {
    const MAX_COVER_BYTES: usize = 32 * 1024 * 1024;
    let cover_url = info
        .cover_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::Custom("该视频未提供封面链接".to_string()))?;
    let resp = client
        .get(cover_url)
        .header(
            reqwest::header::USER_AGENT,
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36",
        )
        .send()
        .await
        .map_err(|e| AppError::Custom(format!("下载封面失败: {e}")))?;
    if !resp.status().is_success() {
        return Err(Report::new(AppError::Custom(format!(
            "下载封面返回 HTTP {}",
            resp.status()
        ))));
    }
    let ext = guess_image_ext(
        cover_url,
        resp.headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
    );
    let bytes = read_response_bytes_bounded(resp, MAX_COVER_BYTES, "封面").await?;
    if bytes.is_empty() {
        return Err(Report::new(AppError::Custom("封面文件为空 (0 bytes)".into())));
    }
    let out_path = resolve_asset_output_path(output, &info.title, ext);
    if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        tokio::fs::create_dir_all(parent)
            .await
            .change_context_lazy(|| AppError::Custom(format!("无法创建输出目录: {}", parent.display())))?;
    }
    tokio::fs::write(&out_path, &bytes)
        .await
        .change_context_lazy(|| AppError::Custom(format!("写入封面失败: {}", out_path.display())))?;
    info!(output = %out_path.display(), bytes = bytes.len(), "封面下载完成");
    Ok(())
}

async fn download_vod_audio_only(
    client: reqwest::Client,
    info: VodInfo,
    output: &str,
) -> AppResult<()> {
    // 1. 优先选择纯音频流（如 DASH 独立音轨）
    if select_format(&info.formats, Some("audio")).is_ok() {
        return download_probed_vod(client, info, output, Some("audio")).await;
    }
    // 2. 若源只有音视频合流且本机存在 FFmpeg，先下合流到临时文件再提取音频
    if !crate::tools::ffmpeg_status().await.available {
        return Err(Report::new(AppError::Custom(
            "该视频没有独立纯音频轨，且当前环境未找到 FFmpeg，无法从合流中提取音频".into(),
        )));
    }
    let final_audio_path = resolve_vod_output_path(output, &info.title, "m4a");
    let temp_dir = tempfile::tempdir()
        .map_err(|e| AppError::Custom(format!("创建临时目录失败: {e}")))?;
    let tmp_video_template = temp_dir.path().join("source_video").to_string_lossy().into_owned();
    let best = select_format(&info.formats, Some("best"))
        .map_err(|e| Report::new(AppError::Custom(e.to_string())))?;
    let tmp_video_path = resolve_vod_output_path(&tmp_video_template, &info.title, &best.ext);
    download_probed_vod(
        client,
        info,
        &tmp_video_path.to_string_lossy(),
        Some("best"),
    )
    .await?;

    if let Some(parent) = final_audio_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
    {
        tokio::fs::create_dir_all(parent)
            .await
            .change_context_lazy(|| AppError::Custom(format!("无法创建输出目录: {}", parent.display())))?;
    }
    // 优先无损流拷贝音频；容器不兼容时回退 AAC 重编码
    for codec in ["copy", "aac"] {
        let res = crate::tools::ffmpeg_command()
            .args(["-y", "-i"])
            .arg(safe_ffmpeg_path_arg(&tmp_video_path))
            .args(["-vn", "-c:a", codec])
            .arg(safe_ffmpeg_path_arg(&final_audio_path))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|e| AppError::Custom(format!("启动 FFmpeg 提取音频失败: {e}")))?;
        if res.status.success() {
            info!(output = %final_audio_path.display(), codec, "已从合流视频提取纯音频");
            return Ok(());
        }
    }
    Err(Report::new(AppError::Custom(
        "FFmpeg 从合流视频中提取音频失败".into(),
    )))
}

fn validate_bilibili_subtitle_cdn_url(raw_sub_url: &str) -> AppResult<url::Url> {
    let trimmed = raw_sub_url.trim();
    let normalized = if trimmed.starts_with("//") {
        format!("https:{trimmed}")
    } else {
        trimmed.to_string()
    };
    let parsed = url::Url::parse(&normalized)
        .map_err(|e| AppError::Custom(format!("无效的字幕链接 `{raw_sub_url}`: {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(Report::new(AppError::Custom(format!(
            "拒绝非法的字幕链接协议或内嵌凭据: `{raw_sub_url}`"
        ))));
    }
    let Some(host) = parsed.host_str() else {
        return Err(Report::new(AppError::Custom(format!(
            "字幕链接缺少主机名: `{raw_sub_url}`"
        ))));
    };
    let host_norm = host.trim_end_matches('.').to_ascii_lowercase();
    const ALLOWED_CDN_DOMAINS: &[&str] =
        &["hdslb.com", "bilibili.com", "bilivideo.com", "biliimg.com"];
    let allowed = ALLOWED_CDN_DOMAINS
        .iter()
        .any(|d| host_norm == *d || host_norm.ends_with(&format!(".{d}")));
    if !allowed {
        return Err(Report::new(AppError::Custom(format!(
            "拒绝请求非 B 站字幕 CDN 域名 `{host}`（仅允许 *.hdslb.com / *.bilibili.com / *.bilivideo.com / *.biliimg.com）"
        ))));
    }
    Ok(parsed)
}

fn build_unauth_subtitle_cdn_client(proxy: Option<&str>) -> AppResult<reqwest::Client> {
    let mut builder = biliup::http_client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(30))
        .connect_timeout(std::time::Duration::from_secs(10));
    if let Some(p) = proxy.map(str::trim).filter(|s| !s.is_empty()) {
        builder = builder.proxy(
            reqwest::Proxy::all(p)
                .map_err(|e| AppError::Custom(format!("无效的代理地址 `{p}`: {e}")))?,
        );
    }
    builder
        .build()
        .map_err(|e| Report::new(AppError::Custom(format!("初始化字幕下载客户端失败: {e}"))))
}

async fn download_vod_subtitle(
    client: &reqwest::Client,
    info: &VodInfo,
    output: &str,
    user_cookie: Option<&Path>,
    proxy: Option<&str>,
    lang: Option<&str>,
) -> AppResult<()> {
    const MAX_SUBTITLE_BYTES: usize = 16 * 1024 * 1024;
    if !info.platform.eq_ignore_ascii_case("bilibili") {
        return Err(Report::new(AppError::Custom(format!(
            "当前 `--subtitle-only` 仅内置支持 B 站字幕提取（当前平台: {}）",
            info.platform
        ))));
    }
    let loaded = load_user_cookie(user_cookie, &info.webpage_url);
    let mut headers = HeaderMap::new();
    headers.insert(
        reqwest::header::USER_AGENT,
        HeaderValue::from_static(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/126.0.0.0 Safari/537.36",
        ),
    );
    headers.insert(
        reqwest::header::REFERER,
        HeaderValue::from_static("https://www.bilibili.com/"),
    );
    if let Some(cookie) = loaded.as_ref()
        && let Ok(hv) = HeaderValue::from_str(&cookie.header_value)
    {
        headers.insert(reqwest::header::COOKIE, hv);
    }

    // 1. 查 view 获取 aid 和对应分P的 cid
    let view_query = if info.id.starts_with("BV") {
        ("bvid", info.id.clone())
    } else {
        ("aid", info.id.trim_start_matches("av").to_string())
    };
    let view_resp = client
        .get("https://api.bilibili.com/x/web-interface/view")
        .headers(headers.clone())
        .query(&[view_query])
        .send()
        .await
        .map_err(|e| AppError::Custom(format!("获取视频详情失败: {e}")))?;
    if !view_resp.status().is_success() {
        return Err(Report::new(AppError::Custom(format!(
            "获取视频详情返回 HTTP {}",
            view_resp.status()
        ))));
    }
    let view: Value = view_resp
        .json()
        .await
        .map_err(|e| AppError::Custom(format!("解析视频详情失败: {e}")))?;
    let aid = view
        .pointer("/data/aid")
        .and_then(Value::as_u64)
        .ok_or_else(|| AppError::Custom("无法解析视频 aid".into()))?;
    let page_idx = info.current_page.unwrap_or(1).saturating_sub(1);
    let cid = view
        .pointer("/data/pages")
        .and_then(Value::as_array)
        .and_then(|pages| pages.get(page_idx))
        .and_then(|p| p.get("cid"))
        .and_then(Value::as_u64)
        .or_else(|| view.pointer("/data/cid").and_then(Value::as_u64))
        .ok_or_else(|| AppError::Custom("无法解析视频 cid".into()))?;

    // 2. 查 player/v2 获取字幕轨列表
    let player_resp = client
        .get("https://api.bilibili.com/x/player/v2")
        .headers(headers)
        .query(&[("aid", aid.to_string()), ("cid", cid.to_string())])
        .send()
        .await
        .map_err(|e| AppError::Custom(format!("获取字幕列表失败: {e}")))?;
    if !player_resp.status().is_success() {
        return Err(Report::new(AppError::Custom(format!(
            "获取字幕列表返回 HTTP {}",
            player_resp.status()
        ))));
    }
    let player: Value = player_resp
        .json()
        .await
        .map_err(|e| AppError::Custom(format!("解析字幕列表失败: {e}")))?;
    let tracks = player
        .pointer("/data/subtitle/subtitles")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if tracks.is_empty() {
        return Err(Report::new(AppError::Custom(
            "该视频没有可用字幕轨（部分 AI 字幕需要携带有效登录 Cookie）".into(),
        )));
    }
    let chosen = lang
        .and_then(|wanted| {
            tracks.iter().find(|t| {
                t.get("lan")
                    .and_then(Value::as_str)
                    .is_some_and(|l| l.eq_ignore_ascii_case(wanted))
            })
        })
        .unwrap_or(&tracks[0]);
    let raw_sub_url = chosen
        .get("subtitle_url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::Custom("字幕轨缺少 subtitle_url".into()))?;
    let validated_sub_url = validate_bilibili_subtitle_cdn_url(raw_sub_url)?;
    // 拉取字幕 CDN 使用独立无 Cookie + 禁重定向客户端，彻底杜绝 SESSDATA 跨站泄漏与重定向 SSRF。
    let sub_client = build_unauth_subtitle_cdn_client(proxy)?;
    let sub_resp = sub_client
        .get(validated_sub_url)
        .header(
            reqwest::header::USER_AGENT,
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/126.0.0.0 Safari/537.36",
        )
        .header(reqwest::header::REFERER, "https://www.bilibili.com/")
        .send()
        .await
        .map_err(|e| AppError::Custom(format!("下载字幕内容失败: {}", e.without_url())))?;
    if !sub_resp.status().is_success() {
        return Err(Report::new(AppError::Custom(format!(
            "下载字幕内容返回 HTTP {}",
            sub_resp.status()
        ))));
    }
    let sub_bytes = read_response_bytes_bounded(sub_resp, MAX_SUBTITLE_BYTES, "字幕").await?;
    let bcc: Value = serde_json::from_slice(&sub_bytes)
        .map_err(|e| AppError::Custom(format!("解析 BCC 字幕 JSON 失败: {e}")))?;
    let srt = bcc_json_to_srt(&bcc)?;
    let out_path = resolve_asset_output_path(output, &info.title, "srt");
    if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        tokio::fs::create_dir_all(parent)
            .await
            .change_context_lazy(|| AppError::Custom(format!("无法创建输出目录: {}", parent.display())))?;
    }
    tokio::fs::write(&out_path, srt.as_bytes())
        .await
        .change_context_lazy(|| AppError::Custom(format!("写入字幕文件失败: {}", out_path.display())))?;
    info!(output = %out_path.display(), "字幕下载完成");
    Ok(())
}

/// 纯 Rust 将 B 站 BCC 字幕 JSON 转换为标准 SRT 文本。
pub fn bcc_json_to_srt(bcc: &Value) -> AppResult<String> {
    let body = bcc
        .get("body")
        .and_then(Value::as_array)
        .ok_or_else(|| AppError::Custom("BCC 字幕 JSON 缺少 body 数组".into()))?;
    let mut out = String::new();
    let mut seq = 0usize;
    for item in body {
        let from = item.get("from").and_then(Value::as_f64).unwrap_or(0.0);
        let to = item.get("to").and_then(Value::as_f64).unwrap_or(from);
        let content = item
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if content.is_empty() {
            continue;
        }
        seq += 1;
        out.push_str(&format!(
            "{}\n{} --> {}\n{}\n\n",
            seq,
            format_srt_time(from),
            format_srt_time(to),
            content
        ));
    }
    Ok(out)
}

fn format_srt_time(secs: f64) -> String {
    let clamped = if secs.is_finite() && secs >= 0.0 {
        secs
    } else {
        0.0
    };
    let total_ms = (clamped * 1000.0).round() as u64;
    let ms = total_ms % 1000;
    let total_s = total_ms / 1000;
    let s = total_s % 60;
    let m = (total_s / 60) % 60;
    let h = total_s / 3600;
    format!("{h:02}:{m:02}:{s:02},{ms:03}")
}

fn guess_image_ext(url: &str, content_type: Option<&str>) -> &'static str {
    if let Some(ct) = content_type.map(str::to_ascii_lowercase) {
        if ct.contains("png") {
            return "png";
        }
        if ct.contains("webp") {
            return "webp";
        }
    }
    let clean = url.split(['?', '#']).next().unwrap_or(url).to_ascii_lowercase();
    if clean.ends_with(".png") {
        "png"
    } else if clean.ends_with(".webp") {
        "webp"
    } else {
        "jpg"
    }
}

fn resolve_asset_output_path(output: &str, title: &str, ext: &str) -> PathBuf {
    let expanded = expand_download_output(output, title);
    let formatted = biliup::downloader::util::format_filename(&expanded);
    let path = PathBuf::from(&formatted);
    let has_target_ext = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case(ext));
    if has_target_ext {
        path
    } else {
        PathBuf::from(format!("{}.{ext}", formatted.trim_end_matches('.')))
    }
}

async fn download_probed_vod(
    client: reqwest::Client,
    info: VodInfo,
    output: &str,
    quality: Option<&str>,
) -> AppResult<()> {
    let selected = select_format(&info.formats, quality)
        .map_err(|err| Report::new(AppError::Custom(err.to_string())))?
        .clone();
    let output_path = resolve_vod_output_path(output, &info.title, &selected.ext);
    if let Some(parent) = output_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        tokio::fs::create_dir_all(parent)
            .await
            .change_context_lazy(|| AppError::Custom(format!("无法创建输出目录: {}", parent.display())))?;
    }

    info!(
        platform = %info.platform,
        title = %info.title,
        format_id = %selected.format_id,
        quality = %selected.label,
        output = %output_path.display(),
        "开始下载 VOD 视频"
    );

    let pb = ProgressBar::new(selected.filesize.unwrap_or(0));
    if let Ok(style) = ProgressStyle::with_template(
        "{spinner:.green} [{elapsed_precise}] {msg} [{wide_bar:.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec}, ETA {eta})",
    ) {
        pb.set_style(style.progress_chars("#>-"));
    }
    pb.set_message("准备中");

    let pb_cb = pb.clone();
    let mut opts = VodDownloadOptions::new(output_path.clone());
    opts.on_progress = Some(Arc::new(move |progress| {
        let stage_label = match progress.stage {
            VodStage::Probing => "解析中",
            VodStage::DownloadingVideo => "下载视频",
            VodStage::DownloadingAudio => "下载音频",
            VodStage::DownloadingSegments => "下载分片",
            VodStage::Muxing => "封装中",
            VodStage::Completed => "已完成",
        };
        if let (Some(done), Some(total)) = (progress.segments_done, progress.segments_total) {
            pb_cb.set_message(format!("{stage_label} ({done}/{total})"));
        } else {
            pb_cb.set_message(stage_label);
        }
        if let Some(total) = progress.total_bytes
            && total > 0
        {
            pb_cb.set_length(total);
        }
        pb_cb.set_position(progress.downloaded_bytes);
    }));
    opts.external_mux = resolve_ffmpeg_external_mux_hook(false).await;

    let result = download_format(&client, &selected, opts).await;
    match result {
        Ok(done) => {
            pb.finish_with_message(format!("下载完成: {}", done.output_path.display()));
            info!(
                output = %done.output_path.display(),
                bytes = done.bytes_written,
                muxed_in_process = done.muxed_in_process,
                "VOD 下载完成"
            );
            Ok(())
        }
        Err(err) => {
            pb.abandon_with_message(format!("下载失败: {err}"));
            Err(Report::new(AppError::Custom(err.to_string())))
        }
    }
}

pub(crate) fn format_vod_table(info: &VodInfo) -> String {
    let mut out = String::new();
    out.push_str(&format!("平台: {} | 标题: {}\n", info.platform, info.title));
    if let Some(uploader) = info.uploader.as_deref().filter(|s| !s.is_empty()) {
        out.push_str(&format!("作者: {uploader}\n"));
    }
    if info.pages.len() > 1 {
        out.push_str(&format!(
            "分P: {} P（当前第 {} P）\n",
            info.pages.len(),
            info.current_page.unwrap_or(1)
        ));
    }
    out.push_str("ID | 清晰度 | 分辨率 | 编码 | 大小 | 类型\n");
    for fmt in &info.formats {
        let res = match (fmt.width, fmt.height) {
            (Some(w), Some(h)) => format!("{w}x{h}"),
            (None, Some(h)) => format!("{h}p"),
            _ => "-".to_string(),
        };
        let codec = match (fmt.vcodec.as_deref(), fmt.acodec.as_deref()) {
            (Some(v), Some(a)) => format!("{v}/{a}"),
            (Some(v), None) => v.to_string(),
            (None, Some(a)) => a.to_string(),
            (None, None) => "-".to_string(),
        };
        let size = fmt
            .filesize
            .map(human_bytes)
            .unwrap_or_else(|| "-".to_string());
        let kind = if fmt.audio_only {
            "audio"
        } else {
            match fmt.kind {
                VodStreamKind::Progressive { .. } => "progressive",
                VodStreamKind::Dash { .. } => "dash",
                VodStreamKind::Hls { .. } => "hls",
            }
        };
        out.push_str(&format!(
            "{} | {} | {} | {} | {} | {}\n",
            fmt.format_id, fmt.label, res, codec, size, kind
        ));
    }
    out.trim_end_matches('\n').to_string()
}

fn human_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

pub(crate) fn resolve_vod_output_path(output: &str, title: &str, ext: &str) -> PathBuf {
    let expanded = expand_download_output(output, title);
    let formatted = biliup::downloader::util::format_filename(&expanded);
    let clean_ext = ext
        .trim()
        .trim_start_matches('.')
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase();
    let clean_ext = if clean_ext.is_empty() {
        "mp4".to_string()
    } else {
        clean_ext
    };
    let path = PathBuf::from(&formatted);
    let already_has_media_ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .is_some_and(|e| {
            e == clean_ext
                || matches!(
                    e.as_str(),
                    "mp4" | "mkv" | "webm" | "flv" | "ts" | "m4a" | "mp3" | "aac" | "opus" | "flac"
                )
        });
    if already_has_media_ext {
        path
    } else {
        PathBuf::from(format!("{}.{clean_ext}", formatted.trim_end_matches('.')))
    }
}

pub(crate) fn apply_cookie_to_vod_credentials(
    target_url: &str,
    cookie_path: Option<&Path>,
    loaded: Option<&LoadedCookie>,
    credentials: &mut VodCredentials,
) {
    let matched_id = builtin_vod_plugins()
        .into_iter()
        .find(|p| p.matches(target_url))
        .map(|p| p.meta().id);
    if matched_id == Some("bilibili") {
        if let Some(path) = cookie_path.filter(|p| p.is_file()) {
            credentials.bilibili_cookie_file = Some(path.to_path_buf());
        }
        if let Some(cookie) = loaded {
            credentials.bilibili_cookie = Some(cookie.header_value.clone());
        }
        return;
    }
    let Some(cookie) = loaded.filter(|c| !c.is_bilibili_login_file) else {
        return;
    };
    let val = cookie.header_value.clone();
    match matched_id {
        Some("youtube") => credentials.youtube_cookie = Some(val),
        Some("douyin") => credentials.douyin_cookie = Some(val),
        Some("tiktok") => credentials.tiktok_cookie = Some(val),
        Some("kuaishou") => credentials.kuaishou_cookie = Some(val),
        Some("xiaohongshu") => credentials.xiaohongshu_cookie = Some(val),
        Some("weibo") => credentials.weibo_cookie = Some(val),
        Some("twitter") => credentials.twitter_cookie = Some(val),
        Some("twitch") => credentials.twitch_cookie = Some(val),
        Some("acfun") => credentials.acfun_cookie = Some(val),
        _ => credentials.raw_cookie = Some(val),
    }
}

pub(crate) fn safe_ffmpeg_path_arg(path: &Path) -> PathBuf {
    if path.is_relative() && !path.starts_with(".") {
        Path::new(".").join(path)
    } else {
        path.to_path_buf()
    }
}

pub(crate) fn build_mux_temp_path(output_path: &Path) -> PathBuf {
    let stem = output_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("vod");
    let ext = output_path
        .extension()
        .and_then(|e| e.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("mp4");
    let tmp_name = format!("{stem}.muxing.{ext}");
    match output_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    }
}

struct TempMuxGuard(Option<PathBuf>);

impl TempMuxGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempMuxGuard {
    fn drop(&mut self) {
        if let Some(ref path) = self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn utf8_tail_snippet(text: &str, max_chars: usize) -> &str {
    if max_chars == 0 {
        return "";
    }
    match text.char_indices().rev().nth(max_chars.saturating_sub(1)) {
        Some((start, _)) => &text[start..],
        None => text,
    }
}

pub(crate) async fn resolve_ffmpeg_external_mux_hook(low_priority: bool) -> Option<ExternalMuxHook> {
    if !crate::tools::can_spawn_subprocesses() || !crate::tools::ffmpeg_status().await.available {
        return None;
    }
    Some(Arc::new(
        move |video_path: PathBuf, audio_path: Option<PathBuf>, output_path: PathBuf| {
            Box::pin(async move {
                let mux_tmp_path = build_mux_temp_path(&output_path);
                let _ = tokio::fs::remove_file(&mux_tmp_path).await;
                let mut temp_guard = TempMuxGuard(Some(mux_tmp_path.clone()));

                let mut cmd = if low_priority {
                    crate::tools::low_priority_ffmpeg_command()
                } else {
                    crate::tools::ffmpeg_command()
                };
                cmd.arg("-y")
                    .arg("-i")
                    .arg(safe_ffmpeg_path_arg(&video_path));
                if let Some(audio) = &audio_path {
                    cmd.arg("-i").arg(safe_ffmpeg_path_arg(audio));
                }
                cmd.arg("-c")
                    .arg("copy")
                    .arg(safe_ffmpeg_path_arg(&mux_tmp_path))
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true);
                let output = cmd.output().await.map_err(|err| {
                    VodError::Mux(format!("启动 FFmpeg 失败: {err}"))
                })?;
                if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    let tail = stderr.trim();
                    let snippet = utf8_tail_snippet(tail, 400);
                    return Err(VodError::Mux(format!(
                        "FFmpeg 封装退出码 {}: {}",
                        output.status, snippet
                    )));
                }
                tokio::fs::rename(&mux_tmp_path, &output_path)
                    .await
                    .map_err(VodError::Io)?;
                temp_guard.disarm();
                Ok(())
            })
        },
    ))
}

pub(crate) fn load_user_cookie(user_cookie: Option<&Path>, target_url: &str) -> Option<LoadedCookie> {
    let path = user_cookie?;
    if !path.exists() {
        if path != Path::new("cookies.json") {
            warn!("指定的 Cookie 文件不存在: {}", path.display());
        }
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    parse_cookie_content(&text, target_url)
}

pub(crate) fn parse_cookie_content(raw: &str, target_url: &str) -> Option<LoadedCookie> {
    let trimmed = raw.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return None;
    }

    let target_host = url::Url::parse(target_url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()));

    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        if let Some(cookies) = value
            .get("cookie_info")
            .and_then(|info| info.get("cookies"))
            .and_then(Value::as_array)
        {
            let header_value = cookies
                .iter()
                .filter_map(|item| {
                    let name = item.get("name")?.as_str()?.trim();
                    let val = item.get("value")?.as_str()?.trim();
                    (!name.is_empty()).then(|| format!("{name}={val}"))
                })
                .collect::<Vec<_>>()
                .join("; ");
            return (!header_value.is_empty()).then_some(LoadedCookie {
                header_value,
                is_bilibili_login_file: true,
            });
        }

        if let Some(items) = value.as_array() {
            let header_value = items
                .iter()
                .filter(|item| {
                    match (
                        target_host.as_deref(),
                        item.get("domain").and_then(Value::as_str),
                    ) {
                        (Some(host), Some(domain)) => cookie_domain_matches(host, domain),
                        _ => true,
                    }
                })
                .filter_map(|item| {
                    let name = item.get("name")?.as_str()?.trim();
                    let val = item.get("value")?.as_str()?.trim();
                    (!name.is_empty()).then(|| format!("{name}={val}"))
                })
                .collect::<Vec<_>>()
                .join("; ");
            return (!header_value.is_empty()).then_some(LoadedCookie {
                header_value,
                is_bilibili_login_file: false,
            });
        }

        if let Some(map) = value.as_object()
            && !map.is_empty()
            && map.values().all(Value::is_string)
        {
            let mut pairs = Vec::with_capacity(map.len());
            for (k, v) in map {
                let name = k.trim();
                let val = v.as_str()?.trim();
                if name.is_empty()
                    || name.contains([';', '=', '\r', '\n'])
                    || val.contains([';', '\r', '\n'])
                {
                    return None;
                }
                pairs.push(format!("{name}={val}"));
            }
            let header_value = pairs.join("; ");
            if !header_value.is_empty() && HeaderValue::from_str(&header_value).is_ok() {
                return Some(LoadedCookie {
                    header_value,
                    is_bilibili_login_file: false,
                });
            }
        }
        return None;
    }

    // Netscape cookies.txt format (7 tab-separated columns).
    if trimmed.lines().any(|line| {
        let line = line.strip_prefix("#HttpOnly_").unwrap_or(line);
        !line.starts_with('#') && line.split('\t').count() >= 7
    }) {
        let pairs: Vec<String> = trimmed
            .lines()
            .filter_map(|line| {
                let line = line.trim();
                let line = line.strip_prefix("#HttpOnly_").unwrap_or(line);
                if line.is_empty() || line.starts_with('#') {
                    return None;
                }
                let cols: Vec<&str> = line.split('\t').collect();
                if cols.len() < 7 {
                    return None;
                }
                if let Some(host) = target_host.as_deref()
                    && !cookie_domain_matches(host, cols[0])
                {
                    return None;
                }
                let name = cols[5].trim();
                let val = cols[6].trim();
                (!name.is_empty()).then(|| format!("{name}={val}"))
            })
            .collect();
        return (!pairs.is_empty()).then_some(LoadedCookie {
            header_value: pairs.join("; "),
            is_bilibili_login_file: false,
        });
    }

    // Raw single-line Cookie header string.
    let single_line = trimmed
        .strip_prefix("Cookie:")
        .or_else(|| trimmed.strip_prefix("cookie:"))
        .unwrap_or(trimmed)
        .trim();
    if !single_line.is_empty()
        && !single_line.contains('\n')
        && !single_line.contains('\r')
        && !single_line.contains('\t')
        && !single_line.starts_with('{')
        && !single_line.starts_with('[')
        && single_line.contains('=')
        && HeaderValue::from_str(single_line).is_ok()
    {
        return Some(LoadedCookie {
            header_value: single_line.to_string(),
            is_bilibili_login_file: false,
        });
    }

    None
}

fn cookie_domain_matches(host: &str, cookie_domain: &str) -> bool {
    let domain = cookie_domain
        .trim()
        .trim_start_matches('.')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if domain.is_empty() {
        return false;
    }
    let clean_host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    let matches_one =
        |h: &str| h == domain || h.ends_with(&format!(".{domain}"));
    if matches_one(&clean_host) {
        return true;
    }
    if let Some(alias) = cookie_host_alias(&clean_host) {
        return matches_one(alias);
    }
    false
}

fn cookie_host_alias(host: &str) -> Option<&'static str> {
    if host == "b23.tv" || host.ends_with(".b23.tv") {
        Some("www.bilibili.com")
    } else if host == "youtu.be" || host.ends_with(".youtu.be") {
        Some("www.youtube.com")
    } else if host == "v.douyin.com"
        || host == "iesdouyin.com"
        || host.ends_with(".iesdouyin.com")
    {
        Some("www.douyin.com")
    } else if host == "vm.tiktok.com" || host == "vt.tiktok.com" {
        Some("www.tiktok.com")
    } else if host == "xhslink.com" || host.ends_with(".xhslink.com") {
        Some("www.xiaohongshu.com")
    } else if host == "x.com" || host.ends_with(".x.com") {
        Some("twitter.com")
    } else if host == "twitter.com" || host.ends_with(".twitter.com") {
        Some("x.com")
    } else if host == "v.kuaishou.com" {
        Some("www.kuaishou.com")
    } else {
        None
    }
}

fn same_host(a: &str, b: &str) -> bool {
    let (Ok(ua), Ok(ub)) = (url::Url::parse(a), url::Url::parse(b)) else {
        return false;
    };
    match (ua.host_str(), ub.host_str()) {
        (Some(ha), Some(hb)) => ha.eq_ignore_ascii_case(hb),
        _ => false,
    }
}

fn has_cookie_header(headers: &HashMap<String, String>) -> bool {
    headers.keys().any(|k| k.eq_ignore_ascii_case("cookie"))
}

fn apply_cookie_to_plugin(
    plugin_name: &str,
    cookie_path: Option<&Path>,
    loaded: Option<&LoadedCookie>,
    options: &mut LiveOptions,
    credentials: &mut LiveCredentials,
) {
    match plugin_name {
        "Bilibili" => {
            if let Some(path) = cookie_path.filter(|p| p.is_file()) {
                credentials.bilibili_cookie_file = Some(path.to_path_buf());
            }
            if let Some(cookie) = loaded {
                credentials.bilibili_cookie = Some(cookie.header_value.clone());
            }
        }
        "Youtube" => {
            if let Some(path) = cookie_path.filter(|p| p.is_file())
                && loaded.is_none_or(|c| !c.is_bilibili_login_file)
            {
                credentials.youtube_cookie = Some(path.to_path_buf());
            }
        }
        _ => {
            let Some(cookie) = loaded.filter(|c| !c.is_bilibili_login_file) else {
                return;
            };
            let val = cookie.header_value.clone();
            match plugin_name {
                "Douyin" => credentials.douyin_cookie = Some(val),
                "Douyu" => credentials.douyu_cookie = Some(val),
                "TwitCasting" => credentials.twitcasting_cookie = Some(val),
                "Twitch" | "TwitchVideos" => credentials.twitch_cookie = Some(val),
                "Kuaishou" => options.kuaishou.cookie = Some(val),
                _ => {}
            }
        }
    }
}

async fn download_stream(
    url: &str,
    headers: &HashMap<String, String>,
    title: &str,
    output: &str,
    segmentable: Segmentable,
    proxy: Option<&str>,
) -> AppResult<()> {
    let output = expand_download_output(output, title);
    let headers = construct_headers(headers).map_err(|err| Report::new(AppError::Custom(err)))?;
    let mut client = build_stateless_client(headers.clone(), proxy)?;
    client.headers = headers;

    match live::media_ext_from_url(url).as_deref() {
        Some("m3u8" | "ts") => {
            let file = LifecycleFile::new(&output, "ts");
            hls::download(url, &client, file, segmentable, None)
                .await
                .change_context_lazy(|| AppError::Unknown)
        }
        _ => {
            client
                .headers
                .append(ACCEPT_ENCODING, HeaderValue::from_static("gzip, deflate"));
            let response = client
                .retryable(url)
                .await
                .change_context_lazy(|| AppError::Unknown)?;
            let mut connection = Connection::new(response);
            let flv_header = connection
                .read_frame(9)
                .await
                .change_context_lazy(|| AppError::Unknown)?;
            map_parse_err(header(&flv_header), "flv header")
                .change_context_lazy(|| AppError::Unknown)?;
            let file = LifecycleFile::new(&output, "flv");
            httpflv::download_with_result(connection, file, segmentable, None)
                .await
                .change_context_lazy(|| AppError::Unknown)
        }
    }
}

pub fn generate_json(mut file_name: PathBuf) -> AppResult<()> {
    // let args: Vec<String> = env::args().collect();
    // let file_name = &args[1];
    let flv_file = std::fs::File::open(&file_name).change_context_lazy(|| AppError::Unknown)?;
    let buf_reader = BufReader::new(flv_file);
    let mut reader = Reader::new(buf_reader);

    let mut script_tag_count = 0;
    let mut audio_tag_count = 0;
    let mut video_tag_count = 0;
    let mut tag_count = 0;
    let _err_count = 0;
    let flv_header = reader
        .read_required_frame(9)
        .change_context_lazy(|| AppError::Unknown)?;
    // file_name.parent().and_then(|p|p + file_name.file_name()+".json");
    // Vec::clear()
    let (_, header) = map_parse_err(header(&flv_header), "flv header")
        .change_context_lazy(|| AppError::Unknown)?;
    file_name = json_output_path(&file_name);
    // file_name.extend(".json");
    // file_name.with_extension()
    let file = std::fs::File::options()
        .create_new(true)
        .write(true)
        .open(&file_name)
        .change_context_lazy(|| AppError::Custom(format!("file name: {}", file_name.display())))?;
    let mut writer = BufWriter::new(file);
    flv_writer::to_json(&mut writer, &header).change_context_lazy(|| AppError::Unknown)?;
    loop {
        let _previous_tag_size = reader
            .read_required_frame(4)
            .change_context_lazy(|| AppError::Unknown)?;

        let t_header = reader
            .read_frame(11)
            .change_context_lazy(|| AppError::Unknown)?;
        if t_header.is_empty() {
            break;
        }
        let (_, tag_header) =
            map_parse_err(tag_header(&t_header), "tag header").change_context(AppError::Unknown)?;
        tag_count += 1;
        let bytes = reader
            .read_required_frame(tag_header.data_size as usize)
            .change_context_lazy(|| AppError::Unknown)?;
        let (i, flv_tag_data) = map_parse_err(
            tag_data(tag_header.tag_type, tag_header.data_size as usize)(&bytes),
            "tag data",
        )
        .change_context(AppError::Unknown)?;

        let flv_tag = match flv_tag_data {
            TagData::Audio(audio_data) => {
                audio_tag_count += 1;

                let packet_type = if audio_data.sound_format == SoundFormat::AAC {
                    let (_, packet_header) = map_parse_err(
                        aac_audio_packet_header(audio_data.sound_data),
                        "AAC packet header",
                    )
                    .change_context(AppError::Unknown)?;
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
                video_tag_count += 1;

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
                script_tag_count += 1;

                let (_, tag_data) = map_parse_err(script_data(i), "script data")
                    .change_context(AppError::Unknown)?;

                FlvTag {
                    header: tag_header,
                    data: TagDataHeader::Script(tag_data),
                }
            }
        };
        flv_writer::to_json(&mut writer, &flv_tag).change_context_lazy(|| AppError::Unknown)?;
    }
    writer.flush().change_context(AppError::Unknown)?;
    info!("tag count: {tag_count}");
    info!("script tag count: {script_tag_count}");
    info!("audio tag count: {audio_tag_count}");
    info!("video tag count: {video_tag_count}");
    Ok(())
}

pub(crate) fn sanitize_download_title(title: &str) -> String {
    let mut sanitized = String::with_capacity(title.len());
    for ch in title.chars() {
        match ch {
            '/' | '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*' => sanitized.push('_'),
            c if c.is_control() => sanitized.push('_'),
            _ => sanitized.push(ch),
        }
    }
    while sanitized.contains("..") {
        sanitized = sanitized.replace("..", "_");
    }
    let trimmed = sanitized.trim_start().trim_end_matches([' ', '.']);
    if trimmed.is_empty() || trimmed == "." {
        return "_".to_string();
    }
    if trimmed.starts_with('-') || crate::tools::is_windows_reserved_device_name(trimmed) {
        return format!("_{trimmed}");
    }
    trimmed.to_string()
}

fn expand_download_output(output: &str, title: &str) -> String {
    if !output.contains("{title}") {
        return output.to_string();
    }
    let safe_title = sanitize_download_title(title).replace('%', "%%");
    output.replace("{title}", &safe_title)
}

fn json_output_path(file_name: &std::path::Path) -> PathBuf {
    let mut out = file_name.to_path_buf();
    match out.extension().filter(|ext| !ext.is_empty()) {
        Some(ext) => {
            let mut combined = ext.to_os_string();
            combined.push(".json");
            out.set_extension(combined);
        }
        None => {
            out.set_extension("json");
        }
    }
    out
}

pub struct Reader<T> {
    read: T,
    buffer: BytesMut,
}

impl<T: Read> Reader<T> {
    fn new(read: T) -> Reader<T> {
        Reader {
            read,
            buffer: BytesMut::with_capacity(8 * 1024),
        }
    }

    fn read_frame(&mut self, chunk_size: usize) -> std::io::Result<Bytes> {
        let mut buf = [0u8; 8 * 1024];
        loop {
            if chunk_size <= self.buffer.len() {
                let bytes = Bytes::copy_from_slice(&self.buffer[..chunk_size]);
                self.buffer.advance(chunk_size);
                return Ok(bytes);
            }
            // BytesMut::with_capacity(0).deref_mut()
            // tokio::fs::File::open("").read()
            // self.read_buf.
            let n = match self.read.read(&mut buf) {
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if n == 0 {
                if !self.buffer.is_empty() {
                    return Err(std::io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "truncated FLV frame",
                    ));
                }
                return Ok(self.buffer.split().freeze());
            }
            self.buffer.put_slice(&buf[..n]);
        }
    }

    fn read_required_frame(&mut self, chunk_size: usize) -> std::io::Result<Bytes> {
        let bytes = self.read_frame(chunk_size)?;
        if bytes.len() != chunk_size {
            return Err(std::io::Error::new(
                ErrorKind::UnexpectedEof,
                "missing FLV frame",
            ));
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod cli_safety_tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn sanitize_and_expand_download_title_blocks_traversal_and_illegal_filename_chars() {
        let out = expand_download_output(
            "recordings/{title}_%Y-%m-%d",
            "../../etc/passwd\\..\\1/2 决赛: <冠军?> *|\" 100%...",
        );
        assert!(!out.contains(".."), "path traversal remained: {out}");
        assert!(
            out.starts_with("recordings/"),
            "explicit output directory should be preserved: {out}"
        );
        let after_dir = out.strip_prefix("recordings/").unwrap();
        assert!(
            !after_dir.contains('/') && !after_dir.contains('\\'),
            "title injected path separator: {after_dir}"
        );
        for illegal in ['<', '>', ':', '"', '|', '?', '*'] {
            assert!(
                !after_dir.contains(illegal),
                "illegal char {illegal} in {after_dir}"
            );
        }

        // Trailing dots/spaces stripped when {title} is at the end of the template.
        let bare = expand_download_output("{title}", "room title. . .   ");
        assert_eq!(bare, "room title");

        // Degenerate and reserved device names remain safe on Windows & Unix.
        assert_eq!(sanitize_download_title(".."), "_");
        assert_eq!(sanitize_download_title("...   "), "_");
        assert_eq!(sanitize_download_title("CON"), "_CON");
        assert_eq!(sanitize_download_title("nul.flv"), "_nul.flv");

        // Escaped `%` in title survives chrono strftime formatting in LifecycleFile.
        let formatted = biliup::downloader::util::format_filename(&expand_download_output(
            "{title}_%Y",
            "50% off %",
        ));
        assert!(formatted.starts_with("50% off %_"));
    }

    #[test]
    fn dump_flv_extensionless_input_writes_single_dot_json() {
        let dir = tempfile::tempdir().unwrap();
        let valid = super::tests_flv_fixture();

        let no_ext = dir.path().join("raw_capture");
        std::fs::write(&no_ext, &valid).unwrap();
        generate_json(no_ext.clone()).unwrap();

        let expected = dir.path().join("raw_capture.json");
        let double_dot = dir.path().join("raw_capture..json");
        assert!(
            expected.is_file(),
            "expected {} to exist",
            expected.display()
        );
        assert!(
            !double_dot.exists(),
            "extensionless input must not create {}",
            double_dot.display()
        );

        assert_eq!(
            json_output_path(Path::new("trailing_dot.")),
            PathBuf::from("trailing_dot.json")
        );
        assert_eq!(
            json_output_path(Path::new("video.flv")),
            PathBuf::from("video.flv.json")
        );
    }
}

#[cfg(test)]
fn tests_flv_fixture() -> Vec<u8> {
    let payload = b"\xaf\x01";
    let mut data = b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00".to_vec();
    data.push(8);
    data.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
    data.extend_from_slice(&[0; 7]);
    data.extend_from_slice(payload);
    data.extend_from_slice(&(11 + payload.len() as u32).to_be_bytes());
    data
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn flv_with_tag(tag_type: u8, payload: &[u8]) -> Vec<u8> {
        let mut data = b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00".to_vec();
        data.push(tag_type);
        data.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
        data.extend_from_slice(&[0; 7]);
        data.extend_from_slice(payload);
        data.extend_from_slice(&(11 + payload.len() as u32).to_be_bytes());
        data
    }

    #[test]
    fn dump_flv_rejects_truncated_codec_and_script_headers_without_panicking() {
        let dir = tempfile::tempdir().unwrap();
        for (name, tag_type, payload) in [
            ("aac", 8, &b"\xaf"[..]),
            ("avc", 9, &b"\x17"[..]),
            ("script", 18, &b"\x02"[..]),
        ] {
            let path = dir.path().join(format!("{name}.flv"));
            std::fs::write(&path, flv_with_tag(tag_type, payload)).unwrap();
            assert!(
                generate_json(path).is_err(),
                "accepted malformed {name} header"
            );
        }
    }

    #[test]
    fn dump_flv_distinguishes_clean_eof_from_truncated_frames() {
        let dir = tempfile::tempdir().unwrap();
        let valid = flv_with_tag(8, b"\xaf\x01");
        let path = dir.path().join("valid.flv");
        std::fs::write(&path, &valid).unwrap();
        generate_json(path.clone()).unwrap();
        let json = std::fs::read_to_string(path.with_extension("flv.json")).unwrap();
        assert_eq!(json.lines().count(), 2);

        let path = dir.path().join("truncated.flv");
        std::fs::write(&path, &valid[..valid.len() - 2]).unwrap();
        assert!(generate_json(path).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn dump_flv_output_creation_failure_does_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input.flv");
        std::fs::write(&path, flv_with_tag(8, b"\xaf\x01")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("missing"), path.with_extension("flv.json"))
            .unwrap();
        assert!(generate_json(path).is_err());
    }

    async fn spawn_flv_server(payload: Vec<u8>) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_requests = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen_requests);

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let seen = Arc::clone(&seen_clone);
                let body = payload.clone();
                tokio::spawn(async move {
                    let mut buf = [0_u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    seen.lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&buf[..n]).into_owned());
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&body).await;
                });
            }
        });

        (format!("http://{addr}/live.flv"), seen_requests)
    }

    fn valid_minimal_flv() -> Vec<u8> {
        let mut data = Vec::new();
        // 9-byte FLV header + 4-byte PreviousTagSize0
        data.extend_from_slice(b"FLV\x01\x04\x00\x00\x00\x09\x00\x00\x00\x00");
        // Audio tag (AAC sequence header, 4 bytes payload: 0xAF 0x00 0x12 0x10)
        let payload = [0xAF_u8, 0x00, 0x12, 0x10];
        data.push(8); // Audio tag type
        data.extend_from_slice(&[0x00, 0x00, payload.len() as u8]); // DataSize = 4
        data.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]); // Timestamp = 0
        data.extend_from_slice(&[0x00, 0x00, 0x00]); // StreamID = 0
        data.extend_from_slice(&payload);
        data.extend_from_slice(&((11 + payload.len()) as u32).to_be_bytes());
        data
    }

    #[tokio::test]
    async fn flv_download_propagates_non_flv_and_corrupt_tag_errors() {
        let dir = tempfile::tempdir().unwrap();
        let out_template = dir.path().join("out").to_string_lossy().into_owned();

        // 1. Non-FLV payload must return Err (non-zero CLI exit).
        let (bad_header_url, _) = spawn_flv_server(b"<html>403 Forbidden</html>".to_vec()).await;
        let err_res = download_stream(
            &bad_header_url,
            &HashMap::new(),
            "test",
            &out_template,
            Segmentable::default(),
            None,
        )
        .await;
        assert!(err_res.is_err(), "non-FLV response must fail");

        // 2. Valid 9-byte FLV header followed by truncated tag header before any valid tag must fail via download_with_result.
        let mut corrupt_flv = b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00".to_vec();
        corrupt_flv.extend_from_slice(b"\x09\x00\x00\x10\x00"); // 5-byte truncated tag header
        let (corrupt_url, _) = spawn_flv_server(corrupt_flv).await;
        let corrupt_res = download_stream(
            &corrupt_url,
            &HashMap::new(),
            "test",
            &out_template,
            Segmentable::default(),
            None,
        )
        .await;
        assert!(
            corrupt_res.is_err(),
            "corrupted FLV stream must propagate Err instead of returning Ok"
        );
    }

    #[tokio::test]
    async fn download_stream_routes_via_http_proxy_and_sends_cookie_header() {
        let dir = tempfile::tempdir().unwrap();
        let out_prefix = dir.path().join("proxy_live").to_string_lossy().into_owned();
        let flv_bytes = valid_minimal_flv();

        // Spawn an HTTP forward proxy returning the FLV stream directly and recording the request.
        let (proxy_endpoint, seen_reqs) = spawn_flv_server(flv_bytes).await;
        let proxy_origin = proxy_endpoint.trim_end_matches("/live.flv").to_string();

        let mut headers = HashMap::new();
        headers.insert("cookie".to_string(), "sid=abc123; token=xyz".to_string());

        download_stream(
            "http://stream.origin.invalid/room/test.flv",
            &headers,
            "room",
            &out_prefix,
            Segmentable::default(),
            Some(&proxy_origin),
        )
        .await
        .expect("proxied FLV download should succeed");

        let reqs = seen_reqs.lock().unwrap();
        assert!(!reqs.is_empty(), "proxy must receive the download request");
        let raw_req = reqs[0].to_ascii_lowercase();
        assert!(
            raw_req.contains("http://stream.origin.invalid/room/test.flv"),
            "proxy should receive target URL: {}",
            reqs[0]
        );
        assert!(
            raw_req.contains("cookie: sid=abc123; token=xyz"),
            "cookie header must be forwarded: {}",
            reqs[0]
        );
    }

    #[test]
    fn user_cookie_wires_bilibili_and_platform_cookies_without_cross_site_leak() {
        let dir = tempfile::tempdir().unwrap();
        let bili_cookie_path = dir.path().join("cookies.json");
        std::fs::write(
            &bili_cookie_path,
            r#"{"cookie_info":{"cookies":[{"name":"SESSDATA","value":"secret_sess"},{"name":"bili_jct","value":"csrf123"}]}}"#,
        )
        .unwrap();

        let bili_loaded =
            load_user_cookie(Some(&bili_cookie_path), "https://live.bilibili.com/100").unwrap();
        assert!(bili_loaded.is_bilibili_login_file);
        assert_eq!(
            bili_loaded.header_value,
            "SESSDATA=secret_sess; bili_jct=csrf123"
        );

        // Bilibili plugin receives bilibili_cookie + bilibili_cookie_file.
        let mut opts = LiveOptions::default();
        let mut creds = LiveCredentials::default();
        apply_cookie_to_plugin(
            "Bilibili",
            Some(&bili_cookie_path),
            Some(&bili_loaded),
            &mut opts,
            &mut creds,
        );
        assert_eq!(
            creds.bilibili_cookie.as_deref(),
            Some("SESSDATA=secret_sess; bili_jct=csrf123")
        );
        assert_eq!(
            creds.bilibili_cookie_file.as_deref(),
            Some(bili_cookie_path.as_path())
        );

        // Non-Bilibili plugin must NOT receive Bilibili SESSDATA from default cookies.json!
        let mut other_opts = LiveOptions::default();
        let mut other_creds = LiveCredentials::default();
        apply_cookie_to_plugin(
            "Douyu",
            Some(&bili_cookie_path),
            Some(&bili_loaded),
            &mut other_opts,
            &mut other_creds,
        );
        assert!(other_creds.douyu_cookie.is_none());

        // Raw Cookie file wires cleanly to Douyin / Douyu / Kuaishou.
        let raw_cookie_path = dir.path().join("douyin_cookie.txt");
        std::fs::write(&raw_cookie_path, "Cookie: ttwid=1%7Cabc; odin_tt=xyz\n").unwrap();
        let raw_loaded =
            load_user_cookie(Some(&raw_cookie_path), "https://live.douyin.com/123").unwrap();
        assert!(!raw_loaded.is_bilibili_login_file);
        let mut dy_opts = LiveOptions::default();
        let mut dy_creds = LiveCredentials::default();
        apply_cookie_to_plugin(
            "Douyin",
            Some(&raw_cookie_path),
            Some(&raw_loaded),
            &mut dy_opts,
            &mut dy_creds,
        );
        assert_eq!(
            dy_creds.douyin_cookie.as_deref(),
            Some("ttwid=1%7Cabc; odin_tt=xyz")
        );
    }

    #[test]
    fn vod_table_and_output_path_and_credentials_work_safely() {
        let info = VodInfo {
            platform: "bilibili".into(),
            id: "BV1xx411c7mD".into(),
            title: "测试/视频:100% v1.2".into(),
            uploader: Some("UP主".into()),
            duration_secs: Some(120.0),
            cover_url: None,
            webpage_url: "https://www.bilibili.com/video/BV1xx411c7mD".into(),
            description: None,
            current_page: Some(1),
            pages: vec![],
            formats: vec![biliup::downloader::vod::VodFormat {
                format_id: "80".into(),
                label: "1080P 高清".into(),
                quality_rank: 108030,
                width: Some(1920),
                height: Some(1080),
                fps: Some(30.0),
                vcodec: Some("AVC".into()),
                acodec: Some("AAC".into()),
                bitrate_kbps: Some(4000),
                filesize: Some(10 * 1024 * 1024),
                ext: "mp4".into(),
                kind: VodStreamKind::Dash {
                    video_url: "https://example.invalid/v.m4s".into(),
                    video_backup_urls: vec![],
                    audio_url: Some("https://example.invalid/a.m4s".into()),
                    audio_backup_urls: vec![],
                },
                headers: HashMap::new(),
                requires_login: false,
                audio_only: false,
            }],
        };

        let table = format_vod_table(&info);
        assert!(table.contains("ID | 清晰度 | 分辨率 | 编码 | 大小 | 类型"));
        assert!(table.contains("80 | 1080P 高清 | 1920x1080 | AVC/AAC | 10.0 MiB | dash"));

        let out = resolve_vod_output_path("{title}", &info.title, "mp4");
        assert_eq!(out, PathBuf::from("测试_视频_100% v1.2.mp4"));

        let out_with_ext = resolve_vod_output_path("out/custom.mp4", &info.title, "mp4");
        assert_eq!(out_with_ext, PathBuf::from("out/custom.mp4"));

        let bili_cookie = LoadedCookie {
            header_value: "SESSDATA=abc".into(),
            is_bilibili_login_file: true,
        };
        let mut creds = VodCredentials::default();
        apply_cookie_to_vod_credentials(
            "https://www.bilibili.com/video/BV1xx411c7mD",
            None,
            Some(&bili_cookie),
            &mut creds,
        );
        assert_eq!(creds.bilibili_cookie.as_deref(), Some("SESSDATA=abc"));

        let mut other_creds = VodCredentials::default();
        apply_cookie_to_vod_credentials(
            "https://www.douyin.com/video/123456",
            None,
            Some(&bili_cookie),
            &mut other_creds,
        );
        assert!(other_creds.douyin_cookie.is_none());
        assert!(other_creds.raw_cookie.is_none());
    }

    #[test]
    fn leading_dash_title_and_ffmpeg_arg_and_mux_temp_path_safety() {
        assert_eq!(sanitize_download_title("-vcodec copy"), "_-vcodec copy");
        assert_eq!(sanitize_download_title("   -i evil.mp4"), "_-i evil.mp4");

        let rel_dash = safe_ffmpeg_path_arg(Path::new("-injected.webm"));
        let rel_dash_str = rel_dash.to_string_lossy();
        assert!(
            rel_dash_str.starts_with("./") || rel_dash_str.starts_with(".\\"),
            "expected leading ./ or .\\ prefix, got {rel_dash_str}"
        );
        assert!(!rel_dash_str.starts_with('-'));

        let already_prefixed = safe_ffmpeg_path_arg(Path::new("./normal.webm"));
        assert_eq!(already_prefixed, PathBuf::from("./normal.webm"));

        assert_eq!(
            build_mux_temp_path(Path::new("downloads/clip.webm")),
            PathBuf::from("downloads/clip.muxing.webm")
        );
        assert_eq!(
            build_mux_temp_path(Path::new("-dash.mkv")),
            PathBuf::from("-dash.muxing.mkv")
        );
    }

    #[test]
    fn short_link_cookie_domains_match_and_loaded_cookie_debug_redacts_secrets() {
        let cases = [
            ("https://b23.tv/abc123", ".bilibili.com", "SESSDATA=bili_ok"),
            ("https://youtu.be/dQw4w9WgXcQ", ".youtube.com", "LOGIN_INFO=yt_ok"),
            ("https://v.douyin.com/iJ123/", ".douyin.com", "sessionid=dy_ok"),
            (
                "https://www.iesdouyin.com/share/video/123/",
                ".douyin.com",
                "sessionid=ies_ok",
            ),
            ("https://vm.tiktok.com/ZM123/", ".tiktok.com", "sessionid=tt_ok"),
            ("https://vt.tiktok.com/ZS123/", ".tiktok.com", "sessionid=vt_ok"),
            (
                "https://xhslink.com/a/xyz",
                ".xiaohongshu.com",
                "web_session=xhs_ok",
            ),
            ("https://x.com/user/status/1", ".twitter.com", "auth_token=tw_ok"),
            (
                "https://twitter.com/user/status/1",
                ".x.com",
                "auth_token=x_ok",
            ),
            ("https://v.kuaishou.com/abc", ".kuaishou.com", "userId=ks_ok"),
        ];

        for (target_url, domain, expected_pair) in cases {
            let (name, val) = expected_pair.split_once('=').unwrap();
            let json_export = format!(
                r#"[{{"domain":"{domain}","name":"{name}","value":"{val}"}}]"#
            );
            let parsed = parse_cookie_content(&json_export, target_url)
                .unwrap_or_else(|| panic!("expected domain {domain} to match {target_url}"));
            assert_eq!(parsed.header_value, expected_pair);
            let debug_repr = format!("{parsed:?}");
            assert!(
                !debug_repr.contains(val),
                "LoadedCookie Debug leaked secret: {debug_repr}"
            );
            assert!(debug_repr.contains("<redacted>"));
        }

        // Cross-site JSON export with 0 matching domains must return None.
        let bili_json = r#"[{"domain":".bilibili.com","name":"SESSDATA","value":"topsecret"}]"#;
        assert!(parse_cookie_content(bili_json, "https://www.youtube.com/watch?v=abc").is_none());
        assert!(parse_cookie_content(bili_json, "https://example.com/video.mp4").is_none());
    }

    #[tokio::test]
    async fn cli_auto_routes_direct_mp4_to_direct_vod_and_rejects_live_vod_flag_conflicts() {
        let dir = tempfile::tempdir().unwrap();

        // Programmatic conflict guards when force_live == true.
        for bad_opts in [
            DownloadCliOptions {
                force_live: true,
                list_formats: true,
                ..Default::default()
            },
            DownloadCliOptions {
                force_live: true,
                quality: Some("1080p".into()),
                ..Default::default()
            },
            DownloadCliOptions {
                force_live: true,
                page: Some(2),
                ..Default::default()
            },
        ] {
            let res = download_with_cli_options(
                "https://live.bilibili.com/1",
                "{title}".into(),
                None,
                None,
                None,
                None,
                bad_opts,
            )
            .await;
            assert!(res.is_err(), "expected conflict error for live + vod option");
        }

        // Spawn a local HTTP MP4 server and verify unforced auto-routing reaches DirectVod!
        let mp4_payload = b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom\x00\x00\x00\x08mdat".to_vec();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body_clone = mp4_payload.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let data = body_clone.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req_line = String::from_utf8_lossy(&buf[..n]);
                    let is_head = req_line.starts_with("HEAD ");
                    let headers = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        data.len()
                    );
                    let _ = stream.write_all(headers.as_bytes()).await;
                    if !is_head {
                        let _ = stream.write_all(&data).await;
                    }
                });
            }
        });

        let out_file = dir.path().join("auto_direct.mp4");
        download_with_cli_options(
            &format!("http://{addr}/sample_clip.mp4"),
            out_file.to_string_lossy().into_owned(),
            None,
            None,
            None,
            None,
            DownloadCliOptions::default(),
        )
        .await
        .expect("direct .mp4 URL should auto-route to DirectVod without --vod");

        assert_eq!(std::fs::read(&out_file).unwrap(), mp4_payload);
    }

    #[test]
    fn parse_page_spec_and_bcc_to_srt_handle_valid_and_invalid_inputs() {
        assert_eq!(parse_page_spec("all", 4).unwrap(), vec![1, 2, 3, 4]);
        assert_eq!(parse_page_spec("1-3,5,2", 5).unwrap(), vec![1, 2, 3, 5]);
        assert!(parse_page_spec("0-2", 5).is_err());
        assert!(parse_page_spec("4-2", 5).is_err());
        assert!(parse_page_spec("1-6", 5).is_err());
        assert!(parse_page_spec("", 5).is_err());

        let bcc = serde_json::json!({
            "body": [
                {"from": 1.25, "to": 3.5, "content": "大家好"},
                {"from": 65.0, "to": 70.125, "content": "欢迎收看"}
            ]
        });
        let srt = bcc_json_to_srt(&bcc).unwrap();
        assert!(srt.contains("00:00:01,250 --> 00:00:03,500\n大家好"));
        assert!(srt.contains("00:01:05,000 --> 00:01:10,125\n欢迎收看"));
    }

    #[tokio::test]
    async fn extended_download_rejects_conflicting_modes_and_downloads_cover() {
        // Conflicting special flags
        let err = download_with_extended_options(
            "https://www.bilibili.com/video/BV1xx411c7mD",
            "{title}".into(),
            None,
            None,
            None,
            None,
            ExtendedDownloadOptions {
                audio_only: true,
                cover_only: true,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("--audio-only"));

        // Cover-only download via local mock server
        let jpeg_bytes = b"\xFF\xD8\xFF\xE0fakejpeg".to_vec();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body = jpeg_bytes.clone();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&body).await;
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let out_base = dir.path().join("my_cover").to_string_lossy().into_owned();
        let info = VodInfo {
            platform: "bilibili".into(),
            id: "BV1test".into(),
            title: "CoverTest".into(),
            uploader: None,
            duration_secs: None,
            cover_url: Some(format!("http://{addr}/cover.jpg")),
            webpage_url: "https://www.bilibili.com/video/BV1test".into(),
            description: None,
            current_page: Some(1),
            pages: vec![],
            formats: vec![],
        };
        let client = biliup::http_client();
        download_vod_cover(&client, &info, &out_base).await.unwrap();
        assert_eq!(std::fs::read(dir.path().join("my_cover.jpg")).unwrap(), jpeg_bytes);
    }

    #[test]
    fn utf8_tail_snippet_bcc_contiguous_numbering_and_subtitle_cdn_whitelist() {
        // Multibyte Chinese string >400 bytes and >400 chars must never panic.
        let chinese_err = "错误路径/中文标题_".repeat(60);
        assert!(chinese_err.len() > 400);
        let snippet = utf8_tail_snippet(&chinese_err, 400);
        assert_eq!(snippet.chars().count(), 400);
        assert!(chinese_err.ends_with(snippet));

        // Short multibyte string (<400 chars but >400 bytes) returns full text safely.
        let medium_chinese = "中".repeat(200); // 600 bytes, 200 chars
        assert_eq!(utf8_tail_snippet(&medium_chinese, 400), medium_chinese);

        // BCC with empty cues must produce contiguous SRT indices 1, 2 (not 1, 3).
        let bcc = serde_json::json!({
            "body": [
                {"from": 0.5, "to": 1.5, "content": "第一句"},
                {"from": 2.0, "to": 3.0, "content": "   "},
                {"from": 4.0, "to": 5.0, "content": ""},
                {"from": 6.0, "to": 7.5, "content": "第二句"}
            ]
        });
        let srt = bcc_json_to_srt(&bcc).unwrap();
        assert!(srt.starts_with("1\n00:00:00,500 --> 00:00:01,500\n第一句\n\n2\n00:00:06,000 --> 00:00:07,500\n第二句\n\n"));
        assert!(!srt.contains("\n3\n"));
        assert!(!srt.contains("\n4\n"));

        // Subtitle CDN whitelist allows Bilibili CDN domains and blocks external/internal hosts.
        assert!(validate_bilibili_subtitle_cdn_url("//aisubtitle.hdslb.com/bfs/ai_subtitle/prod/1.json").is_ok());
        assert!(validate_bilibili_subtitle_cdn_url("https://i0.hdslb.com/sub.json").is_ok());
        assert!(validate_bilibili_subtitle_cdn_url("https://api.bilibili.com/sub.json").is_ok());
        assert!(validate_bilibili_subtitle_cdn_url("https://upos.bilivideo.com/sub.json").is_ok());
        assert!(validate_bilibili_subtitle_cdn_url("https://static.biliimg.com/sub.json").is_ok());
        assert!(validate_bilibili_subtitle_cdn_url("https://evil.example/sub.json").is_err());
        assert!(validate_bilibili_subtitle_cdn_url("https://hdslb.com.evil.example/sub.json").is_err());
        assert!(validate_bilibili_subtitle_cdn_url("http://127.0.0.1:8080/sub.json").is_err());
        assert!(validate_bilibili_subtitle_cdn_url("http://169.254.169.254/latest/meta-data").is_err());
    }

    #[test]
    fn parse_cookie_content_strips_utf8_bom_and_supports_flat_json_object() {
        let bom_netscape = "\u{feff}# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t1999999999\tSAPISID\tabc\n";
        let parsed = parse_cookie_content(bom_netscape, "https://www.youtube.com/watch?v=1").unwrap();
        assert_eq!(parsed.header_value, "SAPISID=abc");
        assert!(!parsed.is_bilibili_login_file);

        let bom_flat_json = "\u{feff}{\"SESSDATA\":\"sess123\",\"bili_jct\":\"jct456\"}";
        let parsed = parse_cookie_content(bom_flat_json, "https://www.bilibili.com/video/BV1xx").unwrap();
        assert!(parsed.header_value.contains("SESSDATA=sess123"));
        assert!(parsed.header_value.contains("bili_jct=jct456"));
        assert!(!parsed.is_bilibili_login_file);

        // Nested / non-scalar JSON objects must not be treated as flat KV cookies.
        assert!(parse_cookie_content(r#"{"nested":{"a":"b"}}"#, "https://example.com").is_none());
        // Values containing CRLF or semicolons are rejected.
        assert!(parse_cookie_content(r#"{"a":"1\r\nEvil: 2"}"#, "https://example.com").is_none());
    }

    #[tokio::test]
    async fn download_vod_cover_rejects_oversized_response_stream() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                // Declare Content-Length > 32 MiB without needing to send 33 MiB.
                let head = "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: 40000000\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(head.as_bytes()).await;
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let out_base = dir.path().join("huge_cover").to_string_lossy().into_owned();
        let info = VodInfo {
            platform: "bilibili".into(),
            id: "BV1test".into(),
            title: "HugeCover".into(),
            uploader: None,
            duration_secs: None,
            cover_url: Some(format!("http://{addr}/huge.jpg")),
            webpage_url: "https://www.bilibili.com/video/BV1test".into(),
            description: None,
            current_page: Some(1),
            pages: vec![],
            formats: vec![],
        };
        let client = biliup::http_client();
        let err = download_vod_cover(&client, &info, &out_base)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("过大") || err.to_string().contains("上限"));
    }
}
