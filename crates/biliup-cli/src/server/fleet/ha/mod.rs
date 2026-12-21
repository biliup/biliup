//! 一主一备（HA Pair，ha-pair 方案 H1）。
//!
//! 主机 = 控制面 + 「本机」节点（F5），备机 = 一台被指定为备机的普通节点。主机「本机」持有的房间与模板
//! 自动镜像给备机；两台对每一场直播交换场次消息，决定「这一场谁投」，保证不出重复稿件、主机离线时不漏投。
//! H2 起两台双向同步设置（[`member`]），上传主备也可以对调：对调后节点进程跑 [`primary`]、控制面进程跑备机，
//! 控制面的身份与房间归属不变。
//!
//! 录制与投稿流程里只有几行调用（`core/monitor.rs`、`common/download.rs`、`common/upload.rs`）。
//! 主机的一侧在 [`primary`]，备机的决策在 [`standby`]、接线在 [`agent`]。
//! 没有配对时 [`ROLE`] 是空的，每处调用只读一次原子变量就返回（开录前多读一个「有没有正在加入配对的主播」）：
//! 不分配、不记日志、不改任何状态。

pub mod adopt;
pub mod agent;
pub mod capture;
pub mod handback;
#[cfg(test)]
mod harness;
pub mod key;
pub mod member;
pub mod outbox;
pub mod pairing;
pub mod params;
pub mod primary;
pub mod rooms;
pub mod standby;
pub mod store;
pub mod sync;
pub mod upload;
pub mod wire;

use crate::server::config::{Config, ConfigPatch};
use crate::server::core::downloader::DownloaderType;
use crate::server::fleet::model::{DesiredRoom, DesiredTemplate};
use crate::server::fleet::protocol::{ControllerMessage, NodeMessage};
use crate::server::infrastructure::context::Context;
use crate::server::infrastructure::service_register::ServiceRegister;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, RwLock};
use struct_patch::Patch;
use tokio::sync::{mpsc, watch};

/// 场次对齐窗口（毫秒），按配置的 `live_merge_minutes` 换算。
pub(super) fn merge_window_ms(services: &ServiceRegister) -> i64 {
    let minutes = services.config.read().unwrap().live_merge_minutes;
    i64::try_from(minutes.saturating_mul(60_000)).unwrap_or(i64::MAX)
}

/// 文件最后修改时间（Unix 毫秒）；读不到时返回 `None`。
pub(super) fn modified_ms(path: &Path) -> Option<i64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let since = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    i64::try_from(since.as_millis()).ok()
}

/// 把 `kept` 房间与它们引用的模板去重追加到期望状态里，返回 `kept` 的房间 id 列表。
pub(super) fn merge_desired_subset(
    kept: Vec<DesiredRoom>,
    source_templates: Vec<DesiredTemplate>,
    rooms: &mut Vec<DesiredRoom>,
    templates: &mut Vec<DesiredTemplate>,
) -> Vec<i64> {
    let used: BTreeSet<i64> = kept.iter().filter_map(|room| room.template_id).collect();
    for template in source_templates {
        if used.contains(&template.id) && !templates.iter().any(|t| t.id == template.id) {
            templates.push(template);
        }
    }
    let ids = kept.iter().map(|room| room.id).collect();
    for room in kept {
        if !rooms.iter().any(|r| r.id == room.id) {
            rooms.push(room);
        }
    }
    ids
}

/// 发往配对对端的帧：控制面这一侧发 `ControllerMessage`，节点这一侧发 `NodeMessage`。
/// 场次消息与同步消息走同一条通道，先后不乱
#[derive(Debug, Clone)]
pub enum Link {
    Controller(mpsc::UnboundedSender<ControllerMessage>),
    Node(mpsc::UnboundedSender<NodeMessage>),
}

impl Link {
    pub fn ha(&self, message: wire::HaMessage) -> bool {
        match self {
            Link::Controller(frames) => frames.send(ControllerMessage::Ha(message)).is_ok(),
            Link::Node(frames) => frames.send(NodeMessage::Ha(message)).is_ok(),
        }
    }

    pub fn pair(&self, message: sync::PairMessage) -> bool {
        match self {
            Link::Controller(frames) => frames.send(ControllerMessage::Pair(message)).is_ok(),
            Link::Node(frames) => frames.send(NodeMessage::Pair(message)).is_ok(),
        }
    }

    /// 同一条连接
    pub fn same(&self, other: &Link) -> bool {
        match (self, other) {
            (Link::Controller(a), Link::Controller(b)) => a.same_channel(b),
            (Link::Node(a), Link::Node(b)) => a.same_channel(b),
            _ => false,
        }
    }
}

/// 本进程在配对里的角色；没配对时为空
#[derive(Clone)]
pub(crate) enum Role {
    Primary(Arc<primary::Primary>),
    Standby(Arc<agent::Standby>),
}

static ACTIVE: AtomicBool = AtomicBool::new(false);
static ROLE: RwLock<Option<Role>> = RwLock::new(None);

pub(crate) fn set_role(role: Option<Role>) {
    let mut current = ROLE.write().unwrap();
    ACTIVE.store(role.is_some(), Ordering::Release);
    *current = role;
}

fn role() -> Option<Role> {
    if !ACTIVE.load(Ordering::Acquire) {
        return None;
    }
    ROLE.read().unwrap().clone()
}

/// 本进程是备机时的备机（节点本地的 `/v1/node/ha`）；配对解除后留着的不算
pub(crate) fn standby() -> Option<Arc<agent::Standby>> {
    match role()? {
        Role::Standby(standby) if !standby.retired() => Some(standby),
        Role::Standby(_) | Role::Primary(_) => None,
    }
}

/// 本进程是上传主机时的主机（上传主机换到节点之后，节点本地的 `/v1/node/ha`）
pub(crate) fn primary() -> Option<Arc<primary::Primary>> {
    match role()? {
        Role::Primary(primary) => Some(primary),
        Role::Standby(_) => None,
    }
}

/// 本进程有没有做到一半的场次：有就不能换上传主机，返回其中一场的说明
pub(crate) fn busy() -> Option<String> {
    match role()? {
        Role::Primary(primary) => primary.busy(),
        Role::Standby(standby) if !standby.retired() => standby.busy(),
        Role::Standby(_) => None,
    }
}

static CONFIG: LazyLock<watch::Sender<u64>> = LazyLock::new(|| watch::channel(0).0);

/// 本机的配置改了（`services::configuration::apply_config`）。配对中的主机据此重新判断哪些房间边录边传、
/// 给备机重发镜像；没配对时只读一次原子变量
pub fn config_changed() {
    if ACTIVE.load(Ordering::Acquire) {
        CONFIG.send_modify(|version| *version = version.wrapping_add(1));
    }
}

pub(crate) fn config_changes() -> watch::Receiver<u64> {
    CONFIG.subscribe()
}

/// 边录边传（sync-downloader）的房间不纳入配对（§5.1）：它一开播就建稿件、边录边追加，两台同时录必然两份稿件。
/// 按这台机器的配置叠上房间的覆写判断
pub(crate) fn sync_downloader(config: &Config, override_cfg: Option<ConfigPatch>) -> bool {
    let mut config = config.clone();
    if let Some(patch) = override_cfg {
        config.apply(patch);
    }
    config.downloader == Some(DownloaderType::SyncDownloader)
}

/// 角色是整个进程共用的，设置角色的测试先拿这把锁
#[cfg(test)]
pub(crate) async fn test_guard() -> tokio::sync::MutexGuard<'static, ()> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    LOCK.lock().await
}

/// 一次拉流任务（`DownloadTask::execute`）录下的一段：房间地址 + 检测到开播的时刻。
/// 投稿流程拿到的 [`Context`] 是同一个的克隆，按它就能认回是哪一段
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Unit {
    pub url: String,
    /// 检测到开播的时刻（`LiveStream::date`，Unix 毫秒）
    pub started_at: i64,
    /// 切片工作台的场次 id（`stream_sessions.id`）
    pub session: i64,
}

impl Unit {
    fn of(ctx: &Context) -> Self {
        Unit {
            url: ctx.live_streamer().url.clone(),
            started_at: ctx.live_stream().date.timestamp_millis(),
            session: ctx.id(),
        }
    }
}

/// 这一段交给投稿流程的情况（`SegmentEventProcessor` 数的）
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UnitOutput {
    /// 录完的分段数
    pub seen: usize,
    /// 没被过滤、交给了投稿流程的分段数
    pub sent: usize,
}

/// 暂不开录的原因
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hold {
    pub reason: String,
    /// 很快就会放开（等备机上报，有时限）：监控循环按快速轮换再看，不睡一整个检测周期
    pub quick: bool,
}

/// 只有要投稿的房间才需要决定「谁投」
fn uploads(ctx: &Context) -> bool {
    ctx.upload_config()
        .as_ref()
        .is_some_and(|config| !config.is_noop_uploader())
}

/// 监控循环检测到开播、开录之前（`core/monitor.rs`）。正在加入配对（[`adopt`]）、解除配对后正在交还的主播
/// （[`handback`]）先挡着
pub fn hold_recording(url: &str) -> Option<Hold> {
    if let Some(hold) = adopt::holding(url) {
        return Some(hold);
    }
    match role()? {
        Role::Primary(primary) => primary.hold(url),
        Role::Standby(standby) => standby.hold(url),
    }
}

/// 一次拉流任务开始录（`common/download.rs`）
pub fn unit_started(ctx: &Context) {
    let Some(role) = role() else {
        return;
    };
    if !uploads(ctx) {
        return;
    }
    match role {
        // 按开录这一刻的配置：房间刚改成边录边传、还没来得及从配对里去掉时，主机当它不在配对里
        Role::Primary(_) if ctx.config().downloader == Some(DownloaderType::SyncDownloader) => {}
        Role::Primary(primary) => primary.unit_started(&Unit::of(ctx)),
        Role::Standby(standby) => standby.unit_started(&Unit::of(ctx), ctx),
    }
}

/// 一次拉流任务录完（`common/download.rs`，场次收尾之后）
pub fn unit_ended(ctx: &Context, output: UnitOutput) {
    let Some(role) = role() else {
        return;
    };
    match role {
        Role::Primary(primary) => primary.unit_ended(&Unit::of(ctx), output),
        Role::Standby(standby) => standby.unit_ended(&Unit::of(ctx), output),
    }
}

/// 拉流中断、重连之前（`common/download.rs`）：模式 2 里备机已接手这个房间时主机不续录，返回真时结束这一段
pub fn yield_recording(ctx: &Context) -> bool {
    match role() {
        Some(Role::Primary(primary)) => primary.retrying(&Unit::of(ctx)),
        Some(Role::Standby(_)) | None => false,
    }
}

/// 一次拉流进行中（`common/download.rs`）：就绪时调用方停掉这次拉流——模式 2 里备机接手了这个房间，
/// 而主机这段在断线期间重连过、录像有缺口。没有配对或不是配对里的房间时永远不就绪
pub async fn stop_requested(ctx: &Context) {
    if let Some(Role::Primary(primary)) = role() {
        primary.stop_requested(&Unit::of(ctx)).await;
    } else {
        std::future::pending::<()>().await;
    }
}

/// 场次收尾后要不要立刻在下载收尾处跑自动切片（`common/download.rs`）：
/// - 主机或单机照常跑；
/// - 备机上的非镜像本地房间照常跑；
/// - 备机上的镜像房间：若带投稿模板，等备机真正承担本场兜底投稿或模式 2 接管投稿/追加分 P 时在投后清理前触发
///   （[`trigger_standby_auto_clip`]），避免模式 1 主机正常投成时双端重复跑；若无投稿模板（纯录制）且主机失联由备机接管录下，则在场次收尾直接放行。
pub fn auto_clip_allowed(ctx: &Context) -> bool {
    match role() {
        Some(Role::Standby(standby)) => {
            if !standby.mirrors(&ctx.live_streamer().url) {
                return true;
            }
            !uploads(ctx) && !standby.linked()
        }
        Some(Role::Primary(_)) | None => true,
    }
}

/// 备机真正接手完成本场投稿（模式 1 兜底胜出、模式 2 独立接管投稿或分 P 追加）后，在执行投后 `retention::remove` 之前调用：
/// 经 `session_finished` 同步完成 `MEDIA_LIFECYCLE` 读锁下的自动切片任务入队与 `segment_pins` 引用建立，并后台预估与唤醒调度，
/// 确保即使 `retention_hours == 0` 也不会在清理阶段误删自动切片所需的源分段文件。
pub async fn trigger_standby_auto_clip(ctx: &Context) {
    crate::server::auto_clip::runner::session_finished(
        ctx.pool(),
        &ctx.config(),
        ctx.live_streamer(),
        ctx.id(),
    )
    .await;
}

/// 投稿流程开始时（`common/upload.rs`）：配对里的房间走 [`upload::Plan`]，其余返回 `None` 照常投
pub async fn upload_plan(ctx: &Context) -> Option<upload::Plan> {
    match role()? {
        Role::Primary(primary) => primary.plan(&Unit::of(ctx)),
        Role::Standby(standby) => standby.plan(&Unit::of(ctx)),
    }
}
