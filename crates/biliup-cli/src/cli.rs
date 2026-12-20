use biliup::uploader::bilibili::{ArchiveEdit, Studio, Vid};
use biliup::uploader::util::SubmitOption;
use clap::{Args, Parser, Subcommand};

use crate::UploadLine;
use crate::agent::{
    AuthCmd, CommandsListArgs, ContextCmd, DoctorArgs, GlobalAgentFlags, SchemaArgs, SelfCmd,
};
use crate::agent_domains_community::{
    AnalyticsArgs, CommentArgs, DanmakuArgs, DynamicArgs, FavoriteArgs, HistoryArgs, MessageArgs,
    WatchlaterArgs,
};
use crate::agent_domains_creator::config_cli::{ConfigArgs, ServerStatusArgs};
use crate::agent_domains_creator::live_cli::LiveArgs;
use crate::agent_domains_creator::media_cli::MediaArgs;
use crate::agent_domains_creator::record_cli::RecordArgs;
use crate::agent_domains_creator::task_cli::TaskArgs;
use crate::agent_domains_creator::template_cli::TemplateArgs;
use crate::agent_domains_creator::video_write_cli::VideoWriteAction;
use crate::agent_domains_discovery::{SearchArgs, TrendingArgs, UserSubcommand, VideoSubcommand};
use crate::agent_ext::assistant::AgentArgs;
use crate::agent_ext::events::EventsArgs;
use crate::agent_ext::mcp::McpArgs;
use crate::agent_ext::plugin::PluginArgs;
use crate::agent_ext::workflow::WorkflowArgs;
use crate::agent_skill_cli::SkillArgs;
use crate::downloader::DownloadExtraArgs;
use crate::season_cli::SeasonArgs;
use crate::server::fleet::RelayListen;
use std::ffi::OsString;
use std::path::PathBuf;
use url::Url;

/// Backward-compatible alias for `biliup user ...` subcommands.
/// Preserves legacy WebUI admin subcommands (`list`, `reset-password`) alongside Bilibili user queries.
pub type UserAction = UserSubcommand;

/// 扩展路径中的 ~ 为用户主目录
pub fn expand_path(path: PathBuf) -> PathBuf {
    if let Some(path_str) = path.to_str() {
        let expanded = shellexpand::tilde(path_str);
        return PathBuf::from(expanded.as_ref());
    }
    path
}

#[derive(Parser)]
#[command(author, version, about)]
pub struct Cli {
    #[clap(subcommand)]
    pub command: Commands,

    /// 配置代理
    #[arg(short, long, default_value = None)]
    pub proxy: Option<String>,

    /// 登录信息文件
    #[arg(short, long, default_value = "cookies.json")]
    pub user_cookie: PathBuf,

    /// 日志过滤规则，如 debug；不指定时读取环境变量 RUST_LOG，都没有则为 tower_http=debug,info
    #[arg(long)]
    pub rust_log: Option<String>,

    /// 全局 Agent 协议、账号/上下文与写操作安全门控标志（仅长参数，无短标志冲突）
    #[command(flatten)]
    pub agent: GlobalAgentFlags,
}

/// 统一 `biliup video ...` 参数，合并视频内容理解读接口与视频投稿管理写接口。
#[derive(Args)]
pub struct UnifiedVideoArgs {
    #[command(subcommand)]
    pub action: UnifiedVideoSubcommand,
}

#[derive(Subcommand)]
pub enum UnifiedVideoSubcommand {
    #[command(flatten)]
    Read(VideoSubcommand),
    #[command(flatten)]
    Write(VideoWriteAction),
}

/// `biliup server` 可选子命令（省略子命令时按原参数启动 Web 服务）。
#[derive(Subcommand, Debug, Clone)]
pub enum ServerAction {
    /// 探测本机或远端 biliup server 运行状态、FFmpeg 能力、SQLite 与主机资源
    Status(ServerStatusArgs),
}

#[derive(Subcommand)]
pub enum Commands {
    // -----------------------------------------------------------------------
    // Agent-first & Multi-domain Unified Commands (Issue #1963)
    // -----------------------------------------------------------------------
    /// 多账号凭据管理（status / list / login / switch / refresh / logout / import / export-meta）
    Auth(AuthCmd),
    /// 本地与远程执行上下文管理（list / show / set / use / delete）
    Context(ContextCmd),
    /// B 站多维度搜索、热搜、联想与相似内容检索
    Search(SearchArgs),
    /// B 站热门、分区排行榜、每周必看与入站必刷
    Trending(TrendingArgs),
    /// 视频详情/字幕/文稿/章节/AI总结与分离上传/投稿/草稿/审核状态/稿件生命周期管理
    Video(UnifiedVideoArgs),
    /// 投稿模板管理（list / get / create / update / delete / export）
    Template(TemplateArgs),
    /// 观看历史查询、导出与本地全文检索索引
    History(HistoryArgs),
    /// 收藏夹增删改查、稿件移动与失效视频清理
    Favorite(FavoriteArgs),
    /// 稍后再看队列查询、增删与清理已观看
    Watchlater(WatchlaterArgs),
    /// 评论与楼中楼查询、增删置顶、收件箱、导出与回复草稿箱
    Comment(CommentArgs),
    /// 弹幕查询、历史弹幕、XML/ASS/JSON 导出、高能密度分析与发送
    Danmaku(DanmakuArgs),
    /// 动态时间线、空间动态、详情、发布、转发与删除
    Dynamic(DynamicArgs),
    /// 未读通知、回复/赞/@、私信会话与发送
    Message(MessageArgs),
    /// 创作者数据概览、单稿/多稿对比、本地快照趋势与报表导出
    Analytics(AnalyticsArgs),
    /// 直播间查询、关注开播列表、直播分区/热门/回放与本人开播管理
    Live(LiveArgs),
    /// 录制监控房间增删改查、暂停/恢复、单次录制、历史场次与过期文件清理
    Record(RecordArgs),
    /// 本地媒体工具箱（info / repair / remux / clip / split / concat / mux / danmaku / transcribe / highlights）
    Media(MediaArgs),
    /// 统一任务管理（VOD 下载 / 合成渲染 / 自动切片 / 投稿队列）
    Task(TaskArgs),
    /// 服务配置与独立配置文件查询、修改、校验与初始化（默认脱敏）
    Config(ConfigArgs),
    /// 本地事件总线查询、实时监听与 Webhook 推送
    Events(EventsArgs),
    /// YAML/TOML 多步骤自动化工作流校验、预览、执行与审批恢复
    Workflow(WorkflowArgs),
    /// AI 创作者与运营助手数据层（账号人设 Profile / 本地知识库 KB / 上下文包 / 人工审批队列）
    Agent(AgentArgs),
    /// 插件生命周期管理、安全校验与沙箱执行
    Plugin(PluginArgs),
    /// Agent Skills（SKILL.md）列表、查看、安装、更新、移除与 CLI 校验
    Skill(SkillArgs),
    /// 标准 MCP（Model Context Protocol）Stdio JSON-RPC 2.0 服务
    Mcp(McpArgs),
    /// 一键诊断 CLI、FFmpeg、字体、配置、登录态、SQLite、远端上下文、插件与磁盘空间
    Doctor(DoctorArgs),
    /// CLI 自管理（版本信息、Shell 补全脚本、更新检查）
    #[command(name = "self")]
    SelfCmd(SelfCmd),
    /// 运行时动态命令发现（含已安装插件扩展命令）
    Commands(CommandsListArgs),
    /// 输出任意命令的自描述参数与安全治理 Schema
    Schema(SchemaArgs),

    // -----------------------------------------------------------------------
    // Legacy Top-Level Commands (100% Backward Compatible)
    // -----------------------------------------------------------------------
    /// 登录B站并保存登录信息
    Login,
    /// 手动验证并刷新登录信息
    Renew,
    /// 上传视频
    Upload {
        /// 提交接口
        #[arg(long)]
        submit: Option<SubmitOption>,

        /// 需要上传的视频路径,若指定配置文件投稿不需要此参数
        #[arg()]
        video_path: Vec<PathBuf>,

        /// Sets a custom config file
        #[arg(short, long, value_name = "FILE")]
        config: Option<PathBuf>,

        /// 选择上传线路
        #[arg(short, long, value_enum)]
        line: Option<UploadLine>,

        /// 单视频文件最大并发数
        #[arg(long, default_value = "3")]
        limit: usize,

        /// 上传分片大小，支持 K/M/G 后缀；不填时使用服务端返回值
        #[arg(long, value_parser = human_size_usize)]
        chunk_size: Option<usize>,

        #[command(flatten)]
        studio: Studio,
    },
    /// 是否要对某稿件追加视频
    Append {
        /// 提交接口
        #[arg(long)]
        submit: Option<SubmitOption>,

        /// vid为稿件 av 或 bv 号
        #[arg(short, long)]
        vid: Vid,
        /// 需要上传的视频路径,若指定配置文件投稿不需要此参数
        #[arg()]
        video_path: Vec<PathBuf>,

        /// 选择上传线路
        #[arg(short, long, value_enum)]
        line: Option<UploadLine>,

        /// 单视频文件最大并发数
        #[arg(long, default_value = "3")]
        limit: usize,

        /// 上传分片大小，支持 K/M/G 后缀；不填时使用服务端返回值
        #[arg(long, value_parser = human_size_usize)]
        chunk_size: Option<usize>,

        #[command(flatten)]
        studio: Studio,
    },
    /// 打印视频详情
    Show {
        /// vid为稿件 av 或 bv 号
        vid: Vid,
    },
    /// 编辑已有稿件，只修改显式指定的字段
    Edit {
        /// vid为稿件 av 或 bv 号
        vid: Vid,

        #[command(flatten)]
        changes: ArchiveEdit,

        /// 把定时稿件排到定时队列末尾，即比其余定时稿件中最晚的一个再晚一天
        #[arg(
            long,
            conflicts_with = "dtime",
            required_unless_present = "ArchiveEdit"
        )]
        to_end: bool,
    },
    /// 查看视频评论
    Comments {
        /// vid为稿件 av 或 bv 号
        vid: Vid,

        /// 排序方式，0为按时间，2为按热度
        #[arg(long, default_value = "0")]
        sort: u8,

        /// 页码
        #[arg(long, default_value = "1")]
        pn: u32,

        /// 每页条数
        #[arg(long, default_value = "20")]
        ps: u32,
    },
    /// 回复视频评论，默认只打印将要回复的内容
    Reply {
        /// vid为稿件 av 或 bv 号
        vid: Vid,

        /// 评论 rpid
        rpid: u64,

        /// 回复内容
        message: String,

        /// 实际发送回复
        #[arg(long)]
        execute: bool,
    },
    /// 输出flv元数据
    DumpFlv {
        #[arg()]
        file_name: PathBuf,
    },
    /// 下载视频
    Download {
        url: String,

        /// Output filename template. e.p. "./video/%Y-%m-%dT%H_%M_%S{title}"
        #[arg(short, long, default_value = "{title}")]
        output: String,

        /// 按照大小分割视频
        #[arg(long, value_parser = human_size)]
        split_size: Option<u64>,

        /// 按照时间分割视频
        #[arg(long)]
        split_time: Option<humantime::Duration>,

        /// 选择清晰度，如 best、4k、1080p、720p、audio 或具体 format_id
        #[arg(short, long, conflicts_with = "live")]
        quality: Option<String>,

        /// 仅列出可用清晰度与格式信息后退出
        #[arg(short = 'l', long, alias = "list-qualities", conflicts_with = "live")]
        list_formats: bool,

        /// 多 P 视频的分 P 序号（从 1 开始）
        #[arg(short, long, conflicts_with = "live")]
        page: Option<usize>,

        /// 强制使用通用视频 (VOD) 下载链路
        #[arg(long, conflicts_with = "live")]
        vod: bool,

        /// 强制使用直播流下载链路
        #[arg(long, conflicts_with = "vod")]
        live: bool,

        /// 扩展下载参数（纯音频、封面、字幕、批量选集）
        #[command(flatten)]
        extra: DownloadExtraArgs,
    },
    /// 启动web服务（默认端口19159），或通过 `biliup server status` 探测服务状态
    Server {
        /// 可选子命令（如 `status`）；不传时启动 Web 服务
        #[command(subcommand)]
        action: Option<ServerAction>,

        /// Specify bind address
        #[arg(short, long, default_value = "127.0.0.1")]
        bind: String,

        /// Port to use
        #[arg(short, long, default_value = "19159")]
        port: u16,

        /// 开启登录密码认证
        #[arg(long, default_value = "false")]
        auth: bool,

        /// 为会话 Cookie 附加 Secure 属性。仅当通过 HTTPS 反向代理访问 Web UI 时开启；
        /// 直接通过 HTTP 远程访问时开启会导致浏览器丢弃登录态
        #[arg(long, default_value = "false")]
        secure_session_cookie: bool,

        /// 使用 biliup 1.0.7 风格配置文件启动录制
        #[arg(short, long, value_name = "FILE")]
        config: Option<PathBuf>,

        /// 显式以 Fleet 控制面运行（默认自动开启；已有节点身份时作为节点运行）
        #[arg(long)]
        controller: bool,

        /// 控制面内嵌 relay 的 TCP 监听地址（默认 0.0.0.0:19160），节点必须能连到它；
        /// off 表示不起内嵌 relay，此时必须用 --relay-url 指定外部 relay。作为节点运行时忽略
        #[arg(long, value_name = "ADDR|off")]
        relay_listen: Option<RelayListen>,

        /// 写进加入票据的 relay 地址，可重复；不给时自动列出本机网卡地址。
        /// 用于域名、端口转发、反向代理或外部 relay。作为节点运行时忽略
        #[arg(long, value_name = "URL")]
        relay_url: Vec<Url>,
    },
    /// 管理自己的合集：列合集、查小节、加入 / 移出稿件、排序
    Season(SeasonArgs),
    /// B 站用户与社交关系查询（me / get / videos / following...）及 WebUI 管理账号（list / reset-password）
    User {
        #[command(subcommand)]
        action: UserAction,
    },
    /// 把这台机器加入 Fleet 控制面或退出（在 biliup 服务的工作目录下执行，读写 data/node.json）
    Node {
        #[command(subcommand)]
        action: NodeAction,
    },
    /// 列出所有已上传的视频
    List {
        /// 只包含进行中的视频
        #[arg(long)]
        is_pubing: bool,

        /// 只包含已通过的视频
        #[arg(long)]
        pubed: bool,

        /// 只包含未通过的视频
        #[arg(long)]
        not_pubed: bool,

        /// 从第几页开始获取
        #[arg(short, long, default_value = "1")]
        from_page: u32,

        /// 最大获取页数
        #[arg(short, long)]
        max_pages: Option<u32>,
    },
    /// 外部命令插件扩展子命令（自动路由到已启用的 `<config_dir>/plugins/` command 插件）
    #[command(external_subcommand)]
    External(Vec<OsString>),
}

#[derive(Subcommand)]
pub enum NodeAction {
    /// 用控制面「添加节点」给出的票据加入；成功后重启 biliup server 生效
    Join {
        /// 以 bfleet 开头的加入票据
        ticket: String,
        /// 允许控制面下发的房间使用钩子（各 *processor 与 ffmpeg 参数，等于允许在本机执行命令）
        #[arg(long)]
        allow_hooks: bool,
    },
    /// 通知控制面移除本节点，并删除本地凭据 data/node.json
    Leave,
    /// 查看本机的节点凭据（不连控制面）
    Status,
}

fn human_size(s: &str) -> Result<u64, String> {
    let ret = match s.as_bytes() {
        [init @ .., b'K'] => parse_u8(init)? * 1000.0,
        [init @ .., b'M'] => parse_u8(init)? * 1000.0 * 1000.0,
        [init @ .., b'G'] => parse_u8(init)? * 1000.0 * 1000.0 * 1000.0,
        init => parse_u8(init)?,
    };
    if !ret.is_finite() || ret < 1.0 || ret >= u64::MAX as f64 {
        return Err(format!(
            "{s} must be a positive size below {} bytes",
            u64::MAX
        ));
    }
    Ok(ret as u64)
}

fn human_size_usize(s: &str) -> Result<usize, String> {
    let bytes = human_size(s)?;
    usize::try_from(bytes).map_err(|_| format!("{s} exceeds the platform size limit"))
}

fn parse_u8(string: &[u8]) -> Result<f64, String> {
    let string = String::from_utf8_lossy(string);
    string
        .parse()
        .map_err(|e| format!("{string} is not ascii digit. {:?}", e))
}

#[cfg(test)]
mod tests {
    use super::{Cli, Commands, ServerAction, UnifiedVideoSubcommand};
    use crate::agent_domains_creator::video_write_cli::VideoWriteAction;
    use crate::agent_domains_discovery::{UserSubcommand, VideoSubcommand};
    use clap::{CommandFactory, Parser};
    use std::path::Path;

    #[test]
    fn full_unified_cli_command_tree_has_zero_clap_conflicts() {
        Cli::command().debug_assert();
    }

    #[test]
    fn unified_video_user_server_download_and_external_parse_cleanly() {
        let cli = Cli::try_parse_from([
            "biliup",
            "--json",
            "--fields",
            "bvid,title",
            "video",
            "get",
            "BV1xx411c7mD",
        ])
        .unwrap();
        assert!(cli.agent.json);
        assert_eq!(cli.agent.fields.as_deref(), Some("bvid,title"));
        assert!(matches!(
            cli.command,
            Commands::Video(v) if matches!(v.action, UnifiedVideoSubcommand::Read(VideoSubcommand::Get { .. }))
        ));

        let cli = Cli::try_parse_from(["biliup", "video", "show", "BV1xx411c7mD"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Video(v) if matches!(v.action, UnifiedVideoSubcommand::Write(VideoWriteAction::Status { .. }))
        ));

        let cli = Cli::try_parse_from(["biliup", "--json", "user", "me"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::User {
                action: UserSubcommand::Me
            }
        ));

        let cli = Cli::try_parse_from([
            "biliup",
            "--json",
            "server",
            "status",
            "--url",
            "http://127.0.0.1:19159",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Commands::Server {
                action: Some(ServerAction::Status(ref s)),
                ..
            } if s.url.as_ref().map(|u| u.as_str()) == Some("http://127.0.0.1:19159/")
        ));

        let cli = Cli::try_parse_from([
            "biliup",
            "download",
            "https://www.bilibili.com/video/BV1xx411c7mD",
            "--audio-only",
            "--all-pages",
            "--subtitle-lang",
            "zh-CN",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Commands::Download { ref extra, .. }
                if extra.audio_only
                    && extra.all_pages
                    && extra.subtitle_lang.as_deref() == Some("zh-CN")
        ));

        let cli = Cli::try_parse_from(["biliup", "self", "version", "--json"]).unwrap();
        assert!(cli.agent.json);
        assert!(matches!(cli.command, Commands::SelfCmd(_)));

        let cli = Cli::try_parse_from(["biliup", "my-ext-plugin", "--flag", "val"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::External(ref argv) if argv.len() == 3 && argv[0] == "my-ext-plugin"
        ));
    }

    #[test]
    fn edit_requires_changes_and_only_conflicts_on_schedule_choices() {
        let parse = |args: &[&str]| {
            Cli::try_parse_from(
                ["biliup", "edit", "av123"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )
        };
        for args in [
            &[][..],
            &["--to-end", "--dtime", "2000000000", "--title", "标题"],
            &["--no-reprint", "2"],
        ] {
            assert!(parse(args).is_err(), "accepted {args:?}");
        }
        for args in [
            &["--to-end"][..],
            &["--dtime", "2000000000"],
            &["--desc", ""],
            &["--title", "标题", "--to-end"],
            &["--title", "标题", "--dtime", "2000000000"],
        ] {
            assert!(parse(args).is_ok(), "rejected {args:?}");
        }
        let cli = parse(&["--title", "新标题", "--hires", "0"]).unwrap();
        let Commands::Edit {
            changes, to_end, ..
        } = cli.command
        else {
            panic!()
        };
        assert_eq!(changes.title.as_deref(), Some("新标题"));
        assert_eq!(changes.lossless_music, Some(0));
        assert!(changes.desc.is_none() && changes.dtime.is_none() && !to_end);
    }

    #[test]
    fn download_vod_flags_parse_and_conflict_correctly() {
        Cli::command().debug_assert();

        let cli = Cli::try_parse_from([
            "biliup",
            "download",
            "https://www.bilibili.com/video/BV1xx411c7mD",
            "-q",
            "1080p",
            "-p",
            "2",
            "--vod",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Commands::Download {
                ref quality,
                list_formats: false,
                page: Some(2),
                vod: true,
                live: false,
                ..
            } if quality.as_deref() == Some("1080p")
        ));

        let cli = Cli::try_parse_from([
            "biliup",
            "-p",
            "http://127.0.0.1:7890",
            "download",
            "https://www.bilibili.com/video/BV1xx411c7mD",
            "--quality",
            "4k",
            "--page",
            "3",
            "--list-qualities",
        ])
        .unwrap();
        assert_eq!(cli.proxy.as_deref(), Some("http://127.0.0.1:7890"));
        assert!(matches!(
            cli.command,
            Commands::Download {
                ref quality,
                list_formats: true,
                page: Some(3),
                vod: false,
                live: false,
                ..
            } if quality.as_deref() == Some("4k")
        ));

        for conflicting in [
            &["biliup", "download", "https://www.bilibili.com/video/BV1xx411c7mD", "--vod", "--live"][..],
            &["biliup", "download", "https://www.bilibili.com/video/BV1xx411c7mD", "-l", "--live"][..],
            &["biliup", "download", "https://www.bilibili.com/video/BV1xx411c7mD", "--list-qualities", "--live"][..],
            &["biliup", "download", "https://www.bilibili.com/video/BV1xx411c7mD", "-q", "1080p", "--live"][..],
            &["biliup", "download", "https://www.bilibili.com/video/BV1xx411c7mD", "-p", "2", "--live"][..],
        ] {
            assert!(
                Cli::try_parse_from(conflicting).is_err(),
                "expected conflict error for {conflicting:?}"
            );
        }
    }

    #[test]
    fn download_rejects_sizes_that_would_silently_become_zero_or_overflow() {
        for size in [
            "NaN",
            "inf",
            "-1",
            "0",
            "0.5",
            "1e100",
            "18446744073709551616",
        ] {
            assert!(
                Cli::try_parse_from([
                    "biliup",
                    "download",
                    "https://example.invalid/live.flv",
                    "--split-size",
                    size,
                ])
                .is_err(),
                "accepted size {size}"
            );
        }
        assert_eq!(super::human_size("1.5M").unwrap(), 1_500_000);
    }

    #[test]
    fn upload_chunk_size_parses() {
        let cli =
            Cli::try_parse_from(["biliup", "upload", "video.mp4", "--chunk-size", "100M"]).unwrap();

        assert!(matches!(
            cli.command,
            Commands::Upload {
                chunk_size: Some(100_000_000),
                ..
            }
        ));
    }

    #[test]
    fn server_defaults_to_loopback_and_default_cookie_file() {
        let cli = Cli::try_parse_from(["biliup", "server"]).unwrap();

        assert_eq!(cli.user_cookie, Path::new("cookies.json"));
        assert!(matches!(
            cli.command,
            Commands::Server {
                action: None,
                ref bind,
                auth: false,
                secure_session_cookie: false,
                ..
            } if bind == "127.0.0.1"
        ));
    }

    #[test]
    fn fleet_server_flags_parse() {
        use crate::server::fleet::RelayListen;
        let cli = Cli::try_parse_from(["biliup", "server"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Server {
                action: None,
                controller: false,
                relay_listen: None,
                ref relay_url,
                ..
            } if relay_url.is_empty()
        ));
        let cli = Cli::try_parse_from([
            "biliup",
            "server",
            "--controller",
            "--relay-listen",
            "off",
            "--relay-url",
            "http://relay.example.com:19160",
            "--relay-url",
            "http://10.0.0.2:19160",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Commands::Server {
                action: None,
                controller: true,
                relay_listen: Some(RelayListen::Off),
                ref relay_url,
                ..
            } if relay_url.len() == 2
        ));
        assert!(Cli::try_parse_from(["biliup", "server", "--relay-listen", "nope"]).is_err());
    }

    #[test]
    fn node_subcommands_parse() {
        let cli =
            Cli::try_parse_from(["biliup", "node", "join", "bfleetabc", "--allow-hooks"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Node {
                action: super::NodeAction::Join { ref ticket, allow_hooks: true }
            } if ticket == "bfleetabc"
        ));
        for (name, leave) in [("leave", true), ("status", false)] {
            let cli = Cli::try_parse_from(["biliup", "node", name]).unwrap();
            let Commands::Node { action } = cli.command else {
                panic!("not a node command")
            };
            assert_eq!(matches!(action, super::NodeAction::Leave), leave);
        }
    }

    #[test]
    fn user_subcommands_parse() {
        let cli = Cli::try_parse_from(["biliup", "user", "reset-password", "biliup"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::User {
                action: super::UserAction::ResetPassword { ref username }
            } if username == "biliup"
        ));
        let cli = Cli::try_parse_from(["biliup", "user", "list"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::User {
                action: super::UserAction::List
            }
        ));
    }

    #[test]
    fn server_preserves_an_explicit_cookie_file() {
        let cli = Cli::try_parse_from([
            "biliup",
            "--user-cookie",
            "/tmp/private-account.json",
            "server",
        ])
        .unwrap();

        assert_eq!(cli.user_cookie, Path::new("/tmp/private-account.json"));
    }
}
