//! 控制面：接受节点的 iroh 连接，维护在线状态与最近 5 分钟的曲线，按分派给节点下发期望状态。

mod alerting;
mod configuration;
mod dispatch;
mod removal;
mod work_stealing;

pub use alerting::{AlertList, FleetSummary, OFFLINE_ALERT_AFTER_MS};
pub use configuration::{CONTROLLER_VERSION, NodeConfigState, version_older};
pub use dispatch::{
    CreateRoom, DispatchError, RoomStatus, RoomView, UpdateRoom, check_room_spec, strip_hooks,
};
pub use removal::{REMOVAL_WAIT, Release, Removal, RemovalState, RemovedRoom};

use super::alerts::Alerts;
use super::assignments;
use super::config_store;
use super::ha::pairing::Pairing;
use super::local::LocalNode;
use super::model::Account;
use super::protocol::{
    self, Ack, CONFIG_SINCE, CloseCode, ConfigAck, ControllerMessage, DESIRED_STATE_SINCE,
    DesiredState, Heartbeat, Hello, NodeMessage, OFFLINE_AFTER, Summary, Tools,
};
use super::relay::EmbeddedRelay;
use super::store::{self, NodeRow, Redeem};
use super::{bind_endpoint, close_with, now_ms};
use crate::server::common::system_stats::Sample;
use crate::server::errors::{AppError, AppResult};
use crate::server::infrastructure::connection_pool::ConnectionPool;
use error_stack::ResultExt;
use iroh::endpoint::{Connection, Incoming, RecvStream, SendStream};
use iroh::{Endpoint, EndpointId, RelayConfig, RelayMap, SecretKey};
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tracing::{debug, info, warn};
use url::Url;

/// 心跳曲线在内存里留多久，与 `SystemMonitor` 同口径
const CURVE_WINDOW_MS: i64 = 5 * 60 * 1000;
/// 单次心跳与内存窗口保留的最大采样点数（5 分钟 / 2s = 150 条，预留突发余量同时防止异常包膨胀内存）
const MAX_HEARTBEAT_SAMPLES: usize = 360;
/// 节点系统时钟经 NTP 大幅回拨的判定阈值：检测到回拨时重置采样基线，防止曲线长期冻结
const NTP_STEP_BACK_MS: i64 = 30 * 1000;
/// 单条会话发送队列上限（超出且无法折叠时主动断开慢消费者并重同步，防止无界堆积内存）
const SESSION_OUTBOX_CAPACITY: usize = 256;
/// 在线节点的 `last_seen_at` / `last_summary` 至多这么久落一次盘
const PERSIST_EVERY_MS: i64 = 60 * 1000;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
pub(crate) const MAX_PENDING_HANDSHAKES: usize = 64;
const FRAME_LOG_TARGET: &str = "biliup_cli::server::fleet::frames";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreAuth {
    KnownNode,
    JoinCandidate,
}

/// 控制面给出的 relay 地址来源
#[derive(Debug, Clone)]
pub struct RelaySetup {
    /// 控制面自己连的 relay
    pub local: Vec<Url>,
    /// 写进票据、下发给节点的 relay；为空表示按网卡地址现列
    pub advertised: Vec<Url>,
    /// 内嵌 relay 监听的端口；用外部 relay 时为 `None`
    pub embedded_port: Option<u16>,
}

struct LiveNode {
    seq: u64,
    connection: Connection,
    connected_at: i64,
    last_message_at: i64,
    last_persisted_at: i64,
    version: String,
    /// `Hello` 里的协议次版本号
    proto: u32,
    tools: Option<Tools>,
    summary: Option<Summary>,
    interval_ms: u64,
    samples: VecDeque<Sample>,
    rooms: Vec<serde_json::Value>,
    /// 最近一次心跳的到达时间（控制面时钟），`rooms` 就是那时的
    heartbeat_at: i64,
    /// 心跳里带的 `min_free_space`（次版本 ≥ 3 且节点设了才有）
    min_free_space: Option<u64>,
    /// 发往这条连接的帧；写帧的循环在 `session` 里
    outbox: mpsc::UnboundedSender<ControllerMessage>,
    /// 最近一次下发的期望状态版本号
    pushed_version: Option<u64>,
    /// 节点最近一次 `Ack` 的版本号、持有的房间（id → epoch）与落地失败的房间
    acked_version: Option<u64>,
    held: HashMap<i64, i64>,
    failed: HashMap<i64, String>,
    /// 最近一次 `Ack` 里的配置应答（次版本 ≥ 2）
    config_ack: Option<ConfigAck>,
}

fn apply_heartbeat_samples(samples: &mut VecDeque<Sample>, heartbeat: &Heartbeat) {
    let skip = heartbeat
        .stats
        .samples
        .len()
        .saturating_sub(MAX_HEARTBEAT_SAMPLES);
    let incoming = &heartbeat.stats.samples[skip..];
    let ref_ts = incoming
        .last()
        .map(|sample| sample.ts)
        .or((heartbeat.stats.ts > 0).then_some(heartbeat.stats.ts));
    if let (Some(newest), Some(ref_ts)) = (samples.back().map(|s| s.ts), ref_ts)
        && ref_ts < newest.saturating_sub(NTP_STEP_BACK_MS)
    {
        samples.clear();
    }
    let mut cursor = samples.back().map_or(i64::MIN, |sample| sample.ts);
    for sample in incoming {
        if sample.ts > cursor {
            cursor = sample.ts;
            samples.push_back(*sample);
        }
    }
    // 采样时刻是节点的时钟，按最新一条往前截，不受两台机器的时钟差影响
    if let Some(latest) = samples.back().map(|sample| sample.ts) {
        while samples
            .front()
            .is_some_and(|sample| sample.ts <= latest.saturating_sub(CURVE_WINDOW_MS))
        {
            samples.pop_front();
        }
    }
    while samples.len() > MAX_HEARTBEAT_SAMPLES {
        samples.pop_front();
    }
}

impl LiveNode {
    fn accepts_desired_state(&self) -> bool {
        self.proto >= DESIRED_STATE_SINCE
    }

    fn apply_ack(&mut self, ack: &Ack, now: i64) {
        self.acked_version = Some(ack.version);
        self.held = ack.held.iter().map(|room| (room.id, room.epoch)).collect();
        self.failed = ack
            .failed
            .iter()
            .map(|room| (room.id, room.error.clone()))
            .collect();
        self.config_ack = ack.config.clone();
        self.last_message_at = now;
    }

    fn apply(&mut self, heartbeat: Heartbeat, now: i64) {
        self.summary = Some(Summary::of(&heartbeat));
        self.interval_ms = heartbeat.stats.interval_ms;
        apply_heartbeat_samples(&mut self.samples, &heartbeat);
        self.rooms = heartbeat.rooms;
        self.min_free_space = heartbeat.min_free_space;
        self.heartbeat_at = now;
        self.last_message_at = now;
    }

    fn online(&self, now: i64) -> bool {
        now - self.last_message_at < OFFLINE_AFTER.as_millis() as i64
    }

    fn path(&self) -> Option<&'static str> {
        let paths = self.connection.paths();
        let selected = paths.iter().find(|path| path.is_selected())?;
        Some(if selected.is_relay() {
            "relay"
        } else {
            "direct"
        })
    }
}

/// `GET /v1/fleet/nodes` 里的一台节点
#[derive(Debug, Serialize)]
pub struct NodeView {
    pub id: i64,
    pub name: String,
    pub endpoint_id: String,
    pub labels: Vec<String>,
    pub allow_hooks: bool,
    pub trust_room_settings: bool,
    pub created_at: i64,
    pub last_seen_at: Option<i64>,
    pub version: Option<String>,
    /// 在线时 `Hello` 里的协议次版本号；低于 1 的节点收不了房间
    pub proto: Option<u32>,
    /// 在线时节点上外部工具的可用情况
    pub tools: Option<Tools>,
    pub online: bool,
    pub connected_at: Option<i64>,
    /// 当前走的路径：`relay` 或 `direct`；离线为 `null`
    pub path: Option<&'static str>,
    /// 在线时是最新心跳的摘要，离线时是最后落盘的摘要
    pub summary: Option<Summary>,
    pub interval_ms: Option<u64>,
    /// 最近 5 分钟的采样（节点时钟）；离线为空
    pub samples: Vec<Sample>,
    /// 分派给它的房间数（含迁移中、还没交给它的）
    pub assigned_rooms: i64,
    /// 节点上报的 B 站账号（只有 mid 与昵称）
    pub accounts: Vec<Account>,
    /// 最近一次下发的期望状态它是否已经确认
    pub synced: Option<bool>,
    /// 配置的同步情况、版本是否过旧与覆盖了哪些键
    pub config: NodeConfigState,
    /// 正在「移除并自动改派」，等它确认释放房间
    pub removing: bool,
    /// 控制面进程内嵌的「本机」节点
    pub local: bool,
}

pub struct Controller {
    pool: ConnectionPool,
    endpoint: Endpoint,
    relays: RelaySetup,
    relay: tokio::sync::Mutex<Option<EmbeddedRelay>>,
    live: Mutex<HashMap<i64, LiveNode>>,
    next_seq: AtomicU64,
    handshake_permits: Arc<tokio::sync::Semaphore>,
    accept_task: Mutex<Option<JoinHandle<()>>>,
    /// 期望状态版本号：毫秒时钟与「上一个 + 1」取大，重启后也不会倒退
    version: AtomicU64,
    /// 改分派与下发期望状态互斥：同一台节点收到的快照按版本号递增，改动之后生成的快照一定看得到改动
    pub(crate) dispatch: tokio::sync::Mutex<()>,
    /// 进行中与最近结束的「移除并自动改派」，按节点 id
    removals: Mutex<HashMap<i64, Removal>>,
    /// 节点确认释放了房间或掉线时通知等待中的移除
    released: tokio::sync::Notify,
    /// 界面告警，只在内存里（见 [`super::alerts`]）
    alerts: Mutex<Alerts>,
    started_at: i64,
    alert_task: Mutex<Option<JoinHandle<()>>>,
    /// 「本机」节点（[`super::local`]）；测试里的控制面没有
    local: OnceLock<Arc<LocalNode>>,
    /// 一主一备（[`super::ha`]）；测试里的控制面没有
    ha: OnceLock<Arc<Pairing>>,
}

impl Controller {
    pub async fn start(
        pool: ConnectionPool,
        secret: SecretKey,
        relays: RelaySetup,
        relay: Option<EmbeddedRelay>,
    ) -> AppResult<Arc<Self>> {
        Self::start_with_handshake_limit(pool, secret, relays, relay, MAX_PENDING_HANDSHAKES).await
    }

    async fn start_with_handshake_limit(
        pool: ConnectionPool,
        secret: SecretKey,
        relays: RelaySetup,
        relay: Option<EmbeddedRelay>,
        max_pending_handshakes: usize,
    ) -> AppResult<Arc<Self>> {
        let map = RelayMap::from_iter(
            relays
                .local
                .iter()
                .map(|url| RelayConfig::new(url.clone().into(), None)),
        );
        let endpoint = bind_endpoint(secret, map, true)
            .await
            .attach("could not bind the fleet controller endpoint")?;
        info!(
            endpoint_id = %endpoint.id(),
            relays = ?relays.local.iter().map(Url::as_str).collect::<Vec<_>>(),
            "fleet controller endpoint ready"
        );
        let controller = Arc::new(Controller {
            pool,
            endpoint,
            relays,
            relay: tokio::sync::Mutex::new(relay),
            live: Mutex::default(),
            next_seq: AtomicU64::new(1),
            handshake_permits: Arc::new(tokio::sync::Semaphore::new(max_pending_handshakes.max(1))),
            accept_task: Mutex::default(),
            version: AtomicU64::new(0),
            dispatch: tokio::sync::Mutex::new(()),
            removals: Mutex::default(),
            released: tokio::sync::Notify::new(),
            alerts: Mutex::default(),
            started_at: now_ms(),
            alert_task: Mutex::default(),
            local: OnceLock::new(),
            ha: OnceLock::new(),
        });
        let task = tokio::spawn(accept_loop(
            Arc::downgrade(&controller),
            controller.endpoint.clone(),
        ));
        *controller.accept_task.lock().unwrap() = Some(task);
        let task = tokio::spawn(alerting::alert_loop(Arc::downgrade(&controller)));
        *controller.alert_task.lock().unwrap() = Some(task);
        Ok(controller)
    }

    pub fn endpoint_id(&self) -> EndpointId {
        self.endpoint.id()
    }

    pub fn pool(&self) -> &ConnectionPool {
        &self.pool
    }

    pub fn attach_local(&self, local: Arc<LocalNode>) {
        let _ = self.local.set(local);
    }

    pub fn local(&self) -> Option<&Arc<LocalNode>> {
        self.local.get()
    }

    pub fn attach_ha(&self, pairing: Arc<Pairing>) {
        let _ = self.ha.set(pairing);
    }

    pub fn ha(&self) -> Option<&Arc<Pairing>> {
        self.ha.get()
    }

    /// Real workers on this host and the last heartbeat of each registered remote host.
    pub async fn source_inventory(&self) -> AppResult<Vec<(i64, bool, super::intake::Monitor)>> {
        let mut out = Vec::new();
        if let Some(local) = self.local() {
            out.extend(
                super::intake::local_monitors(local.services())
                    .await
                    .into_iter()
                    .map(|m| (0, true, m)),
            );
        }
        let rows = store::list_nodes(&self.pool).await?;
        let live = self.live.lock().unwrap();
        for row in rows {
            if self.is_local(row.id) {
                continue;
            }
            let report = live
                .get(&row.id)
                .filter(|n| n.heartbeat_at > 0 && n.online(now_ms()))
                .and_then(|n| n.summary.as_ref());
            let cached = if report.is_none() {
                row.last_summary
                    .as_deref()
                    .and_then(|v| serde_json::from_str::<Summary>(v).ok())
            } else {
                None
            };
            if let Some(s) = report.or(cached.as_ref()) {
                out.extend(
                    s.inventory
                        .iter()
                        .cloned()
                        .map(|m| (row.id, report.is_some(), m)),
                );
            }
        }
        Ok(out)
    }

    /// 启用中的「本机」节点 id
    pub fn local_node_id(&self) -> Option<i64> {
        self.local.get().and_then(|local| local.node_id())
    }

    pub fn is_local(&self, node: i64) -> bool {
        self.local_node_id() == Some(node)
    }

    /// 在线节点的协议次版本与发往它的帧
    pub(crate) fn node_link(
        &self,
        node: i64,
    ) -> Option<(u32, mpsc::UnboundedSender<ControllerMessage>)> {
        let live = self.live.lock().unwrap();
        live.get(&node)
            .map(|live| (live.proto, live.outbox.clone()))
    }

    /// 「本机」节点连的 relay：控制面自己连的那些（内嵌 relay 时是回环地址）
    pub fn local_relays(&self) -> Vec<String> {
        self.relays.local.iter().map(Url::to_string).collect()
    }

    /// 写进票据、下发给节点的 relay 地址
    pub fn advertised_relays(&self) -> Vec<Url> {
        if !self.relays.advertised.is_empty() {
            return self.relays.advertised.clone();
        }
        match self.relays.embedded_port {
            Some(port) => super::net::interface_relay_urls(port),
            None => self.relays.local.clone(),
        }
    }

    /// 内嵌 relay 的端口；界面拿它和浏览器地址栏里的主机名拼候选地址
    pub fn relay_port(&self) -> Option<u16> {
        self.relays.embedded_port
    }

    /// 写进票据的 relay：`--relay-url` 在前，然后是界面补充的地址（`extra`），
    /// 没有 `--relay-url` 时最后是按网卡地址列的
    pub fn ticket_relays(&self, extra: &[Url]) -> Vec<Url> {
        let mut relays = self.relays.advertised.clone();
        let rest = if self.relays.advertised.is_empty() {
            self.advertised_relays()
        } else {
            Vec::new()
        };
        for url in extra.iter().chain(&rest) {
            if !relays.contains(url) {
                relays.push(url.clone());
            }
        }
        relays
    }

    fn advertised_strings(&self) -> Vec<String> {
        self.advertised_relays()
            .into_iter()
            .map(|url| url.to_string())
            .collect()
    }

    pub async fn nodes(&self) -> AppResult<Vec<NodeView>> {
        let rows = store::list_nodes(&self.pool).await?;
        let counts = assignments::assigned_counts(&self.pool).await?;
        let mut overrides = config_store::node_overrides(&self.pool).await?;
        let mut accounts: HashMap<i64, Vec<Account>> = HashMap::new();
        for account in assignments::list_accounts(&self.pool).await? {
            accounts.entry(account.node_id).or_default().push(Account {
                mid: account.mid,
                uname: account.uname,
            });
        }
        let now = now_ms();
        let local = self.local_node_id();
        let removing: Vec<i64> = rows
            .iter()
            .map(|row| row.id)
            .filter(|id| self.is_removing(*id))
            .collect();
        let live = self.live.lock().unwrap();
        Ok(rows
            .into_iter()
            .map(|row| {
                let id = row.id;
                let mut view = view(row, live.get(&id), now);
                if let Some(s) = view.summary.as_mut() {
                    s.inventory.clear();
                }
                view.removing = removing.contains(&id);
                if local == Some(id) {
                    view.local = true;
                    view.config = view.config.local();
                }
                view.assigned_rooms = counts.get(&id).copied().unwrap_or(0);
                view.accounts = accounts.remove(&id).unwrap_or_default();
                view.config.override_keys = overrides
                    .remove(&id)
                    .map(|patch| patch.into_iter().map(|(key, _)| key).collect())
                    .unwrap_or_default();
                view
            })
            .collect())
    }

    /// 移除节点：吊销公钥，在线的连接当场以 `revoked` 关闭。
    /// 分派给它的房间变成未分派；它发现被吊销后把这些房间转成本地房间并暂停，等它的管理员确认后恢复。
    pub async fn revoke(&self, id: i64) -> AppResult<bool> {
        let guard = self.dispatch.lock().await;
        let Some(endpoint_id) = store::revoke_node(&self.pool, id, now_ms()).await? else {
            return Ok(false);
        };
        let connected = match self.live.lock().unwrap().remove(&id) {
            Some(node) => {
                close_with(&node.connection, CloseCode::Revoked);
                true
            }
            None => false,
        };
        // An explicit removal without reassignment also opts these rooms out of future claims.
        let reassign = self
            .removals
            .lock()
            .unwrap()
            .get(&id)
            .is_some_and(|r| r.reassign);
        let affected = assignments::unassign_node(&self.pool, id, now_ms(), reassign).await?;
        drop(guard);
        if let Ok(endpoint) = endpoint_id.parse::<EndpointId>() {
            self.evict_relay_endpoint(endpoint).await;
        }
        info!(node = id, %endpoint_id, rooms = affected.len(), "fleet node revoked");
        // 「本机」节点就在本进程里：确认它停下、托管行转走之后再返回，调用方接着改派时不会两边同时录
        if let Some(local) = self.local.get().filter(|local| local.node_id() == Some(id)) {
            local
                .retire(&self.endpoint_id().to_string(), connected)
                .await;
        }
        if let Some(pairing) = self.ha() {
            pairing.node_removed(self, id).await;
        }
        // 等它释放的房间不再等，交给各自的新节点
        self.push_all().await;
        Ok(true)
    }

    fn next_version(&self) -> u64 {
        let now = u64::try_from(now_ms()).unwrap_or_default();
        let mut current = self.version.load(Ordering::Relaxed);
        loop {
            let next = now.max(current + 1);
            match self.version.compare_exchange_weak(
                current,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return next,
                Err(actual) => current = actual,
            }
        }
    }

    /// 改分派时记下的版本号：之后下发的快照版本号都比它大
    fn current_version(&self) -> i64 {
        i64::try_from(self.version.load(Ordering::Relaxed)).unwrap_or(i64::MAX)
    }

    /// 给一台在线节点下发它此刻完整的期望状态。离线或太旧（收不了 `DesiredState`）的节点跳过，
    /// 它连上来时会收到。
    pub async fn push(&self, node: i64) {
        self.rescan_pair(&[node]).await;
        let _guard = self.dispatch.lock().await;
        self.push_locked(node).await;
    }

    /// 要给配对里的一台下发时，先认出配对里房间与模板在控制面上的改动（不能拿着分派锁调）
    async fn rescan_pair(&self, nodes: &[i64]) {
        if let Some(pairing) = self.ha()
            && pairing.involves(nodes)
        {
            pairing.rescan(self).await;
        }
    }

    async fn push_locked(&self, node: i64) {
        let proto = self
            .live
            .lock()
            .unwrap()
            .get(&node)
            .filter(|live| live.accepts_desired_state())
            .map(|live| live.proto);
        let Some(proto) = proto else {
            return;
        };
        let version = self.next_version();
        let (mut rooms, mut templates) = match assignments::desired_state(&self.pool, node).await {
            Ok(desired) => desired,
            Err(e) => {
                warn!(node, error = ?e, "could not build the desired state");
                return;
            }
        };
        let (ha, pair, handback) = match self.ha() {
            Some(pairing) => {
                match pairing
                    .desired(self, node, proto, &mut rooms, &mut templates)
                    .await
                {
                    Ok(ha) => ha,
                    Err(e) => {
                        warn!(node, error = ?e, "could not build the HA part of the desired state");
                        return;
                    }
                }
            }
            None => (None, None, None),
        };
        // 次版本 1 的节点照常收房间，配置不发；「本机」节点用控制面自己的配置，也不发；
        // 与控制面双向同步的配对节点，配置随同步走（H2），也不发
        let config = if proto >= CONFIG_SINCE && !self.is_local(node) && pair.is_none() {
            match self.desired_config(node).await {
                Ok(config) => Some(config),
                Err(e) => {
                    warn!(node, error = ?e, "could not build the desired config");
                    return;
                }
            }
        } else {
            None
        };
        if let (Some(pairing), Some(handback)) = (self.ha(), &handback) {
            pairing.handback_sent(node, handback, version);
        }
        let idle_releases = match assignments::idle_releases(&self.pool, node).await {
            Ok(ids) if ids.is_empty() || proto >= protocol::AUTO_ROOMS_SINCE => ids,
            // A downgraded donor cannot interpret a conditional release. Never send it a stop.
            Ok(_) => return,
            Err(e) => {
                warn!(node, error=?e, "could not read idle handoffs");
                return;
            }
        };
        let intake = if proto >= protocol::INTAKE_SINCE
            && !self.is_local(node)
            && pair.is_none()
            && ha.is_none()
            && handback.is_none()
        {
            match self.intake_tickets(node).await {
                Ok(t) => Some(t),
                Err(e) => {
                    warn!(error=?e,"read intake tickets");
                    return;
                }
            }
        } else {
            None
        };
        let origin_rows = if proto >= protocol::INTAKE_SINCE {
            match sqlx::query_as::<_, (i64,i64)>("SELECT id,origin_local_id FROM fleet_rooms WHERE node_id=? AND epoch=1 AND origin_local_id IS NOT NULL AND deleted_at IS NULL").bind(node).fetch_all(&self.pool).await {
                Ok(rows) => rows,
                Err(e) => { warn!(node,error=?e,"could not read original room assignments"); return; }
            }
        } else {
            Default::default()
        };
        let message = ControllerMessage::DesiredState(DesiredState {
            source_stops: if proto >= protocol::SOURCE_STOP_SINCE && !self.is_local(node) {
                match self.source_stops(node).await {
                    Ok(v) => v,
                    Err(e) => {
                        warn!(error=?e,"read source stops");
                        return;
                    }
                }
            } else {
                Vec::new()
            },
            origin_rows,
            intake,
            idle_releases,
            version,
            rooms,
            templates,
            config,
            ha,
            pair,
            handback: handback.map(Box::new),
        });
        if let Some(live) = self.live.lock().unwrap().get_mut(&node)
            && live.outbox.send(message).is_ok()
        {
            live.pushed_version = Some(version);
        }
    }

    pub async fn push_many(&self, nodes: impl IntoIterator<Item = Option<i64>>) {
        let mut nodes: Vec<i64> = nodes.into_iter().flatten().collect();
        if let Some(pairing) = self.ha() {
            let targets = pairing.mirror_target(&nodes);
            nodes.extend(targets);
        }
        nodes.sort_unstable();
        nodes.dedup();
        self.rescan_pair(&nodes).await;
        let _guard = self.dispatch.lock().await;
        for node in nodes {
            self.push_locked(node).await;
        }
    }

    pub async fn push_all(&self) {
        let nodes: Vec<i64> = self.live.lock().unwrap().keys().copied().collect();
        self.push_many(nodes.into_iter().map(Some)).await;
    }

    pub async fn shutdown(&self) {
        if let Some(task) = self.accept_task.lock().unwrap().take() {
            task.abort();
        }
        if let Some(task) = self.alert_task.lock().unwrap().take() {
            task.abort();
        }
        let live: Vec<LiveNode> = self.live.lock().unwrap().drain().map(|(_, n)| n).collect();
        for node in &live {
            close_with(&node.connection, CloseCode::Normal);
        }
        self.endpoint.close().await;
        if let Some(relay) = self.relay.lock().await.take() {
            relay.shutdown().await;
        }
    }

    async fn has_open_join_token(&self, now: i64) -> AppResult<bool> {
        let open: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM fleet_join_tokens WHERE used_at IS NULL AND expires_at > ? LIMIT 1",
        )
        .bind(now)
        .fetch_optional(&self.pool)
        .await
        .change_context(AppError::Custom(
            "fleet database: check open join tokens".into(),
        ))?;
        Ok(open.is_some())
    }

    async fn precheck_peer(&self, remote: EndpointId) -> AppResult<Result<PreAuth, CloseCode>> {
        match store::node_by_endpoint(&self.pool, &remote.to_string()).await? {
            Some(node) if node.revoked_at.is_none() => Ok(Ok(PreAuth::KnownNode)),
            Some(_) => {
                info!(remote = %remote.fmt_short(), "fleet connection from a revoked node");
                Ok(Err(CloseCode::Revoked))
            }
            None => {
                if self.has_open_join_token(now_ms()).await? {
                    Ok(Ok(PreAuth::JoinCandidate))
                } else {
                    warn!(remote = %remote.fmt_short(), "fleet connection from an unknown key");
                    Ok(Err(CloseCode::Unauthorized))
                }
            }
        }
    }

    async fn handle(
        self: Arc<Self>,
        incoming: Incoming,
        permit: tokio::sync::OwnedSemaphorePermit,
    ) {
        let connection = match timeout(HANDSHAKE_TIMEOUT, incoming).await {
            Ok(Ok(connection)) => connection,
            Ok(Err(e)) => {
                debug!(error = %e, "fleet handshake failed");
                return;
            }
            Err(_) => {
                debug!("fleet handshake timed out");
                return;
            }
        };
        let remote = connection.remote_id();
        let preauth = match self.precheck_peer(remote).await {
            Ok(Ok(preauth)) => preauth,
            Ok(Err(code)) => {
                close_with(&connection, code);
                self.evict_relay_endpoint(remote).await;
                return;
            }
            Err(e) => {
                warn!(remote = %remote.fmt_short(), error = ?e, "fleet pre-auth check failed");
                close_with(&connection, CloseCode::Normal);
                return;
            }
        };
        let streams = timeout(HANDSHAKE_TIMEOUT, async {
            let (send, mut recv) = connection.accept_bi().await.ok()?;
            let body =
                protocol::read_frame_bytes_bounded(&mut recv, protocol::MAX_HANDSHAKE_FRAME_BYTES)
                    .await
                    .ok()??;
            Some((send, recv, body))
        })
        .await;
        let Ok(Some((send, recv, body))) = streams else {
            debug!(remote = %remote.fmt_short(), "fleet peer sent no hello");
            close_with(&connection, CloseCode::Protocol);
            return;
        };
        log_frame(None, remote, &body);
        let hello = match protocol::decode::<NodeMessage>(&body) {
            Ok(NodeMessage::Hello(hello)) => hello,
            _ => {
                warn!(remote = %remote.fmt_short(), "fleet peer did not start with hello");
                close_with(&connection, CloseCode::Protocol);
                return;
            }
        };
        let result = if hello.join.is_some() {
            let _permit = permit;
            self.join(connection.clone(), send, remote, hello).await
        } else if preauth == PreAuth::JoinCandidate {
            warn!(remote = %remote.fmt_short(), "fleet connection from an unknown key");
            close_with(&connection, CloseCode::Unauthorized);
            self.evict_relay_endpoint(remote).await;
            return;
        } else {
            self.session(connection.clone(), send, recv, remote, hello, permit)
                .await
        };
        if let Err(e) = result {
            warn!(remote = %remote.fmt_short(), error = ?e, "fleet connection failed");
            close_with(&connection, CloseCode::Normal);
        }
    }

    async fn join(
        &self,
        connection: Connection,
        mut send: SendStream,
        remote: EndpointId,
        hello: Hello,
    ) -> AppResult<()> {
        let proof = hello.join.expect("checked by caller");
        let secret = store::parse_hex::<{ super::ticket::SECRET_LEN }>(&proof.secret);
        let outcome = match secret {
            Some(secret) => {
                store::redeem_token(
                    &self.pool,
                    &proof.token,
                    &secret,
                    &remote.to_string(),
                    hello.name.trim(),
                    hello.allow_hooks,
                    now_ms(),
                )
                .await?
            }
            None => Redeem::InvalidToken,
        };
        match outcome {
            Redeem::Joined(node) => {
                self.evict_relay_token(&proof.token, Some(remote)).await;
                info!(
                    node = node.id,
                    name = %node.name,
                    endpoint_id = %remote,
                    token = %proof.token,
                    "fleet node joined"
                );
                let welcome = ControllerMessage::Welcome {
                    node_id: node.id,
                    relays: self.advertised_strings(),
                };
                protocol::write_frame(&mut send, &welcome)
                    .await
                    .change_context(AppError::Unknown)?;
                let _ = send.finish();
                // 节点写完 node.json 会自己关连接
                let _ = timeout(HANDSHAKE_TIMEOUT, connection.closed()).await;
            }
            Redeem::InvalidToken => {
                warn!(remote = %remote.fmt_short(), token = %proof.token, "fleet join rejected: invalid or used token");
                close_with(&connection, CloseCode::Unauthorized);
                self.evict_relay_endpoint(remote).await;
            }
            Redeem::Revoked => {
                warn!(remote = %remote.fmt_short(), "fleet join rejected: key was revoked");
                close_with(&connection, CloseCode::Revoked);
                self.evict_relay_endpoint(remote).await;
            }
        }
        Ok(())
    }

    async fn session(
        &self,
        connection: Connection,
        mut send: SendStream,
        mut recv: RecvStream,
        remote: EndpointId,
        hello: Hello,
        permit: tokio::sync::OwnedSemaphorePermit,
    ) -> AppResult<()> {
        let row = store::node_by_endpoint(&self.pool, &remote.to_string()).await?;
        let node = match row {
            Some(node) if node.revoked_at.is_none() => node,
            Some(_) => {
                info!(remote = %remote.fmt_short(), "fleet connection from a revoked node");
                close_with(&connection, CloseCode::Revoked);
                self.evict_relay_endpoint(remote).await;
                return Ok(());
            }
            None => {
                warn!(remote = %remote.fmt_short(), "fleet connection from an unknown key");
                close_with(&connection, CloseCode::Unauthorized);
                self.evict_relay_endpoint(remote).await;
                return Ok(());
            }
        };
        let id = node.id;
        if hello.proto >= 1 {
            // 节点自己的意愿以它此刻的 node.json 为准；账号每次连上整份替换
            if hello.allow_hooks != node.allow_hooks {
                store::set_allow_hooks(&self.pool, id, hello.allow_hooks).await?;
            }
            assignments::replace_accounts(&self.pool, id, &hello.accounts, now_ms()).await?;
        }
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let now = now_ms();
        let (outbox, frames) = mpsc::unbounded_channel();
        let ha_outbox = outbox.clone();
        let previous = self.live.lock().unwrap().insert(
            id,
            LiveNode {
                seq,
                connection: connection.clone(),
                connected_at: now,
                last_message_at: now,
                last_persisted_at: now,
                version: hello.version.clone(),
                proto: hello.proto,
                tools: hello.tools.clone(),
                summary: node
                    .last_summary
                    .as_deref()
                    .and_then(|s| serde_json::from_str(s).ok()),
                interval_ms: 0,
                samples: VecDeque::new(),
                rooms: Vec::new(),
                heartbeat_at: 0,
                min_free_space: None,
                outbox,
                pushed_version: None,
                acked_version: None,
                held: HashMap::new(),
                failed: HashMap::new(),
                config_ack: None,
            },
        );
        if let Some(previous) = previous {
            close_with(&previous.connection, CloseCode::Superseded);
        }
        // 已完成节点身份校验与在线登记，释放握手并发槽位，避免长连接会话占用握手配额
        drop(permit);
        info!(node = id, name = %node.name, version = %hello.version, "fleet node online");
        // 已经进了在线表：记不下「最近在线」只是少一笔展示用的记录（与心跳落盘一样），不能在这里返回，
        // 否则这一条连同没人收的发帧通道留在在线表里，配对也接不上这条连接
        if let Err(e) = store::record_seen(&self.pool, id, now, &hello.version, None).await {
            warn!(node = id, error = ?e, "could not record the fleet node as seen");
        }
        if let Some(pairing) = self.ha() {
            pairing.node_connected(id, hello.proto, &ha_outbox);
        }

        let welcome = ControllerMessage::Welcome {
            node_id: id,
            relays: self.advertised_strings(),
        };
        let result = async {
            protocol::write_frame(&mut send, &welcome)
                .await
                .change_context(AppError::Unknown)?;
            if hello.proto >= DESIRED_STATE_SINCE {
                self.log_stale_rooms(id, &hello).await;
                // 连上就按当前分派下发一次完整的期望状态；节点据此停掉不该再录的（epoch 对账）
                self.push(id).await;
            }
            let (wire_tx, mut wire_rx) = mpsc::channel::<ControllerMessage>(1);
            let pump = pump_controller_outbox(frames, wire_tx, SESSION_OUTBOX_CAPACITY);
            let wire_writer = async {
                while let Some(message) = wire_rx.recv().await {
                    log_outgoing(id, remote, &message);
                    if let Err(e) = protocol::write_frame(&mut send, &message).await {
                        debug!(node = id, error = %e, "could not write fleet frame");
                        break;
                    }
                }
            };
            let writer = async {
                tokio::select! {
                    res = pump => {
                        if res.is_err() {
                            warn!(node = id, "fleet session outbox overflowed, disconnecting slow peer");
                            close_with(&connection, CloseCode::Normal);
                        }
                    }
                    () = wire_writer => {}
                }
            };
            tokio::select! {
                result = self.read_loop(&connection, &mut recv, remote, id, seq) => result,
                () = writer => Ok(()),
            }
        }
        .await;

        let removed = {
            let mut live = self.live.lock().unwrap();
            if live.get(&id).is_some_and(|node| node.seq == seq) {
                live.remove(&id)
            } else {
                None
            }
        };
        if let Some(node) = removed {
            let summary = node
                .summary
                .as_ref()
                .and_then(|s| serde_json::to_string(s).ok());
            let _ = store::record_seen(
                &self.pool,
                id,
                node.last_message_at,
                &node.version,
                summary.as_deref(),
            )
            .await;
            info!(node = id, "fleet node offline");
            if let Some(pairing) = self.ha() {
                pairing.node_offline(id);
            }
            self.wake_removals();
        }
        result
    }

    async fn read_loop(
        &self,
        connection: &Connection,
        recv: &mut RecvStream,
        remote: EndpointId,
        id: i64,
        seq: u64,
    ) -> AppResult<()> {
        let mut intake_changed = false;
        loop {
            let frame = tokio::select! {
                frame = timeout(OFFLINE_AFTER, protocol::read_frame_bytes(recv)) => frame,
                reason = connection.closed() => {
                    debug!(node = id, %reason, "fleet connection closed");
                    return Ok(());
                }
            };
            let body = match frame {
                Err(_) => {
                    info!(node = id, "no heartbeat for {:?}, closing", OFFLINE_AFTER);
                    close_with(connection, CloseCode::Normal);
                    return Ok(());
                }
                Ok(Ok(Some(body))) => body,
                Ok(Ok(None)) | Ok(Err(protocol::FrameError::Io(_))) => return Ok(()),
                Ok(Err(e)) => {
                    warn!(node = id, error = %e, "bad fleet frame");
                    close_with(connection, CloseCode::Protocol);
                    return Ok(());
                }
            };
            log_frame(Some(id), remote, &body);
            let message = match protocol::decode::<NodeMessage>(&body) {
                Ok(message) => message,
                Err(e) => {
                    warn!(node = id, error = %e, "bad fleet frame");
                    close_with(connection, CloseCode::Protocol);
                    return Ok(());
                }
            };
            match message {
                NodeMessage::Heartbeat(heartbeat) => {
                    self.heartbeat(id, seq, heartbeat).await;
                    if std::mem::take(&mut intake_changed) {
                        self.push(id).await;
                    }
                }
                NodeMessage::Event(event) => {
                    self.touch(id, seq);
                    self.record_event(id, event).await;
                }
                NodeMessage::Ack(ack) => self.ack(id, seq, ack).await,
                NodeMessage::Ha(message) => {
                    self.touch(id, seq);
                    match self.ha() {
                        Some(pairing) => pairing.node_message(id, message),
                        None => debug!(node = id, kind = message.kind(), "HA frame without a pair"),
                    }
                }
                NodeMessage::Pair(message) => {
                    self.touch(id, seq);
                    match self.ha() {
                        Some(pairing) => pairing.pair_message(self, id, message).await,
                        None => debug!(node = id, op = message.op(), "pair frame without a pair"),
                    }
                }
                NodeMessage::Intake(msg) => {
                    if !self.is_local(id)
                        && !self.ha().is_some_and(|p| p.involves(&[id]))
                        && self.intake_message(id, msg).await?
                    {
                        intake_changed = true;
                    }
                }
                NodeMessage::Leave => {
                    {
                        let _guard = self.dispatch.lock().await;
                        store::revoke_node(&self.pool, id, now_ms()).await?;
                        // Voluntary leave keeps recording locally. Never hand that room to a second node.
                        assignments::unassign_node(&self.pool, id, now_ms(), false).await?;
                    }
                    info!(node = id, "fleet node left");
                    close_with(connection, CloseCode::Normal);
                    self.evict_relay_endpoint(remote).await;
                    // 与移除（`revoke`）一样：它在配对里就解除配对，交还给它的行不再交还
                    if let Some(pairing) = self.ha() {
                        pairing.node_removed(self, id).await;
                    }
                    self.push_all().await;
                    return Ok(());
                }
                NodeMessage::Hello(_) => {
                    close_with(connection, CloseCode::Protocol);
                    return Ok(());
                }
            }
        }
    }

    /// 节点 `Hello` 里带来的、按本地缓存持有的房间与当前分派对不上的，记一笔；
    /// 紧接着下发的期望状态会让节点停掉它们。
    async fn log_stale_rooms(&self, id: i64, hello: &Hello) {
        if hello.rooms.is_empty() {
            return;
        }
        let current = match assignments::desired_state(&self.pool, id).await {
            Ok((rooms, _)) => rooms,
            Err(_) => return,
        };
        for held in &hello.rooms {
            match current.iter().find(|room| room.id == held.id) {
                Some(room) if room.epoch == held.epoch => {}
                Some(room) => debug!(
                    node = id,
                    room = held.id,
                    held = held.epoch,
                    current = room.epoch,
                    "node holds an older epoch of a room that is still assigned to it"
                ),
                None => info!(
                    node = id,
                    room = held.id,
                    epoch = held.epoch,
                    "node still holds a room that is no longer assigned to it, releasing"
                ),
            }
        }
    }

    async fn ack(&self, id: i64, seq: u64, ack: Ack) {
        let now = now_ms();
        {
            let mut live = self.live.lock().unwrap();
            let Some(node) = live.get_mut(&id).filter(|node| node.seq == seq) else {
                return;
            };
            node.apply_ack(&ack, now);
        }
        if let Some(pairing) = self.ha() {
            pairing.node_acked(self, id, ack.version).await;
        }
        let held: Vec<i64> = ack.held.iter().map(|room| room.id).collect();
        let version = i64::try_from(ack.version).unwrap_or(i64::MAX);
        let confirmed = {
            let _guard = self.dispatch.lock().await;
            match assignments::confirm_releases(&self.pool, id, version, &held, now).await {
                Ok(confirmed) => confirmed,
                Err(e) => {
                    warn!(node = id, error = ?e, "could not confirm fleet room releases");
                    return;
                }
            }
        };
        if confirmed.is_empty() {
            return;
        }
        info!(node = id, rooms = ?confirmed, "fleet rooms released");
        self.wake_removals();
        let mut targets = Vec::new();
        for room in confirmed {
            if let Ok(Some(room)) = assignments::room(&self.pool, room).await {
                targets.push(room.node_id);
            }
        }
        self.push_many(targets).await;
    }

    fn touch(&self, id: i64, seq: u64) {
        if let Some(node) = self.live.lock().unwrap().get_mut(&id)
            && node.seq == seq
        {
            node.last_message_at = now_ms();
        }
    }

    async fn heartbeat(&self, id: i64, seq: u64, mut heartbeat: Heartbeat) {
        let now = now_ms();
        if let Some(accounts) = heartbeat.accounts.take()
            && let Err(e) = assignments::replace_accounts(&self.pool, id, &accounts, now).await
        {
            warn!(node = id, error = ?e, "could not record fleet node accounts");
        }
        let persist = {
            let mut live = self.live.lock().unwrap();
            let Some(node) = live.get_mut(&id).filter(|node| node.seq == seq) else {
                return;
            };
            let previous = node.summary.take();
            node.apply(heartbeat, now);
            let inventory_changed = previous.as_ref().map(|s| &s.inventory)
                != node.summary.as_ref().map(|s| &s.inventory);
            if inventory_changed || now - node.last_persisted_at >= PERSIST_EVERY_MS {
                node.last_persisted_at = now;
                Some((
                    node.version.clone(),
                    node.summary
                        .as_ref()
                        .and_then(|s| serde_json::to_string(s).ok()),
                ))
            } else {
                None
            }
        };
        if let Some((version, summary)) = persist
            && let Err(e) =
                store::record_seen(&self.pool, id, now, &version, summary.as_deref()).await
        {
            warn!(node = id, error = ?e, "could not persist fleet heartbeat");
        }
        if let Err(e) = self.claim_on_heartbeat(id, seq).await {
            warn!(node=id, error=?e, "could not claim fleet rooms");
        }
    }

    async fn evict_relay_endpoint(&self, _endpoint: EndpointId) {
        if let Some(relay) = self.relay.lock().await.as_ref() {
            relay.schedule_evict_revoked(Duration::from_millis(250));
        }
    }

    async fn evict_relay_token(&self, token_id: &str, except: Option<EndpointId>) {
        if let Some(relay) = self.relay.lock().await.as_ref() {
            relay.disconnect_token(token_id, except);
        }
    }
}

struct ControllerOutboxQueue {
    entries: VecDeque<ControllerMessage>,
    capacity: usize,
}

impl ControllerOutboxQueue {
    fn new(capacity: usize) -> Self {
        Self {
            entries: VecDeque::with_capacity(capacity.min(64)),
            capacity: capacity.max(1),
        }
    }

    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn pop_front(&mut self) -> Option<ControllerMessage> {
        self.entries.pop_front()
    }

    fn push(&mut self, message: ControllerMessage) -> Result<(), ()> {
        match message {
            ControllerMessage::DesiredState(desired) => {
                if let Some(slot) = self.entries.iter_mut().find_map(|item| match item {
                    ControllerMessage::DesiredState(existing) => Some(existing),
                    _ => None,
                }) {
                    *slot = desired;
                    return Ok(());
                }
                if self.entries.len() >= self.capacity {
                    return Err(());
                }
                self.entries
                    .push_back(ControllerMessage::DesiredState(desired));
                Ok(())
            }
            ControllerMessage::Relays { relays } => {
                if let Some(slot) = self.entries.iter_mut().find_map(|item| match item {
                    ControllerMessage::Relays { relays: existing } => Some(existing),
                    _ => None,
                }) {
                    *slot = relays;
                    return Ok(());
                }
                if self.entries.len() >= self.capacity {
                    return Err(());
                }
                self.entries.push_back(ControllerMessage::Relays { relays });
                Ok(())
            }
            ControllerMessage::Ha(super::ha::wire::HaMessage::UploadProgress {
                key,
                room,
                bytes,
                at,
            }) => {
                if let Some(slot) = self.entries.iter_mut().find(|item| {
                    matches!(
                        item,
                        ControllerMessage::Ha(super::ha::wire::HaMessage::UploadProgress {
                            key: existing_key,
                            ..
                        }) if *existing_key == key
                    )
                }) {
                    *slot = ControllerMessage::Ha(super::ha::wire::HaMessage::UploadProgress {
                        key,
                        room,
                        bytes,
                        at,
                    });
                    return Ok(());
                }
                if self.entries.len() >= self.capacity {
                    return Err(());
                }
                self.entries.push_back(ControllerMessage::Ha(
                    super::ha::wire::HaMessage::UploadProgress {
                        key,
                        room,
                        bytes,
                        at,
                    },
                ));
                Ok(())
            }
            other => {
                if self.entries.len() >= self.capacity {
                    return Err(());
                }
                self.entries.push_back(other);
                Ok(())
            }
        }
    }
}

async fn pump_controller_outbox(
    mut rx: mpsc::UnboundedReceiver<ControllerMessage>,
    wire_tx: mpsc::Sender<ControllerMessage>,
    capacity: usize,
) -> Result<(), ()> {
    let mut queue = ControllerOutboxQueue::new(capacity);
    loop {
        if queue.is_empty() {
            let Some(first) = rx.recv().await else {
                return Ok(());
            };
            queue.push(first)?;
            while let Ok(more) = rx.try_recv() {
                queue.push(more)?;
            }
            continue;
        }
        tokio::select! {
            biased;
            incoming = rx.recv() => {
                match incoming {
                    Some(msg) => {
                        queue.push(msg)?;
                        while let Ok(more) = rx.try_recv() {
                            queue.push(more)?;
                        }
                    }
                    None => {
                        while let Some(msg) = queue.pop_front() {
                            if wire_tx.send(msg).await.is_err() {
                                break;
                            }
                        }
                        return Ok(());
                    }
                }
            }
            permit = wire_tx.reserve() => {
                match permit {
                    Ok(permit) => {
                        if let Some(msg) = queue.pop_front() {
                            permit.send(msg);
                        }
                    }
                    Err(_) => return Ok(()),
                }
            }
        }
    }
}

fn view(row: NodeRow, live: Option<&LiveNode>, now: i64) -> NodeView {
    let labels = super::labels::parse(&row.labels);
    let stored_summary = row
        .last_summary
        .as_deref()
        .and_then(|s| serde_json::from_str::<Summary>(s).ok());
    let config = NodeConfigState::of(
        live,
        live.map(|node| node.version.as_str())
            .or(row.last_version.as_deref()),
    );
    match live {
        Some(node) => NodeView {
            id: row.id,
            name: row.name,
            endpoint_id: row.endpoint_id,
            labels,
            allow_hooks: row.allow_hooks,
            trust_room_settings: row.trust_room_settings,
            created_at: row.created_at,
            last_seen_at: Some(node.last_message_at),
            version: Some(node.version.clone()),
            proto: Some(node.proto),
            tools: node.tools.clone(),
            online: node.online(now),
            connected_at: Some(node.connected_at),
            path: node.path(),
            summary: node.summary.clone().or(stored_summary),
            interval_ms: (node.interval_ms > 0).then_some(node.interval_ms),
            samples: node.samples.iter().copied().collect(),
            assigned_rooms: 0,
            accounts: Vec::new(),
            synced: node.accepts_desired_state().then(|| {
                node.pushed_version.is_some() && node.pushed_version == node.acked_version
            }),
            config,
            removing: false,
            local: false,
        },
        None => NodeView {
            id: row.id,
            name: row.name,
            endpoint_id: row.endpoint_id,
            labels,
            allow_hooks: row.allow_hooks,
            trust_room_settings: row.trust_room_settings,
            created_at: row.created_at,
            last_seen_at: row.last_seen_at,
            version: row.last_version,
            proto: None,
            tools: None,
            online: false,
            connected_at: None,
            path: None,
            summary: stored_summary,
            interval_ms: None,
            samples: Vec::new(),
            assigned_rooms: 0,
            accounts: Vec::new(),
            synced: None,
            config,
            removing: false,
            local: false,
        },
    }
}

/// 在控制面侧记录解密后的帧（debug 级别，单独的 target），用来核对帧里没有白名单外的字段。
/// join 秘密在记录前抹掉。
fn log_frame(node: Option<i64>, remote: EndpointId, body: &[u8]) {
    if !tracing::enabled!(target: FRAME_LOG_TARGET, tracing::Level::DEBUG) {
        return;
    }
    debug!(
        target: FRAME_LOG_TARGET,
        node,
        remote = %remote.fmt_short(),
        bytes = body.len(),
        frame = %redacted_frame(body),
        "fleet frame"
    );
}

fn redacted_frame(body: &[u8]) -> String {
    match serde_json::from_slice::<serde_json::Value>(body) {
        Ok(mut value) => {
            if let Some(secret) = value.pointer_mut("/join/secret") {
                *secret = serde_json::Value::String("[redacted]".into());
            }
            redact_pair(&mut value);
            value.to_string()
        }
        Err(_) => format!("<{} bytes, not json>", body.len()),
    }
}

/// 配对两台之间的同步帧（H2）带着配置值与凭据原文：记录前把值抹掉，只留键名与版本
fn redact_pair(value: &mut serde_json::Value) {
    if value.get("type").and_then(serde_json::Value::as_str) == Some("intake") {
        *value = serde_json::json!({"type":"intake","payload":"[redacted]"});
        return;
    }
    if value.get("type").and_then(serde_json::Value::as_str) != Some("pair") {
        return;
    }
    for field in ["value", "content"] {
        if let Some(inner) = value.get_mut(field) {
            *inner = serde_json::Value::String("[redacted]".into());
        }
    }
}

/// 控制面发出的帧同样按 [`FRAME_LOG_TARGET`] 记下，用来核对下发的期望状态里没有凭据
fn log_outgoing(node: i64, remote: EndpointId, message: &ControllerMessage) {
    if !tracing::enabled!(target: FRAME_LOG_TARGET, tracing::Level::DEBUG) {
        return;
    }
    let mut value = serde_json::to_value(message).unwrap_or_default();
    redact_pair(&mut value);
    let body = value.to_string();
    debug!(
        target: FRAME_LOG_TARGET,
        node,
        remote = %remote.fmt_short(),
        bytes = body.len(),
        direction = "out",
        frame = %body,
        "fleet frame"
    );
}

async fn accept_loop(controller: std::sync::Weak<Controller>, endpoint: Endpoint) {
    while let Some(incoming) = endpoint.accept().await {
        let Some(controller) = controller.upgrade() else {
            break;
        };
        match controller.handshake_permits.clone().try_acquire_owned() {
            Ok(permit) => {
                tokio::spawn(controller.handle(incoming, permit));
            }
            Err(_) => {
                debug!("fleet pending handshakes saturated, refusing incoming connection");
                incoming.refuse();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::fleet::FLEET_MIGRATOR;
    use crate::server::fleet::ha::sync::{PairEdit, PairMessage, PairSecret, Side, Stamp};
    use crate::server::infrastructure::connection_pool::ConnectionManager;
    use iroh::EndpointAddr;
    use iroh::endpoint::ConnectionError;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use tokio::io::AsyncWriteExt;

    async fn test_controller(
        dir: &std::path::Path,
        max_pending_handshakes: usize,
    ) -> (Arc<Controller>, ConnectionPool, EndpointAddr) {
        let pool = ConnectionManager::new_pool_with(
            dir.join("fleet.sqlite3").to_str().unwrap(),
            &FLEET_MIGRATOR,
        )
        .await
        .unwrap();
        let secret = store::identity(&pool, now_ms()).await.unwrap();
        let setup = RelaySetup {
            local: Vec::new(),
            advertised: Vec::new(),
            embedded_port: None,
        };
        let controller = Controller::start_with_handshake_limit(
            pool.clone(),
            secret,
            setup,
            None,
            max_pending_handshakes,
        )
        .await
        .unwrap();
        let port = controller
            .endpoint
            .bound_sockets()
            .into_iter()
            .find_map(|addr| addr.is_ipv4().then_some(addr.port()))
            .expect("bound IPv4 UDP socket");
        let addr = EndpointAddr::new(controller.endpoint_id())
            .with_ip_addr(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
        (controller, pool, addr)
    }

    fn app_close_code(err: &ConnectionError) -> Option<CloseCode> {
        match err {
            ConnectionError::ApplicationClosed(close) => {
                CloseCode::from_code(close.error_code.into_inner())
            }
            _ => None,
        }
    }

    #[tokio::test]
    async fn preauth_rejects_unknown_revoked_and_oversized_hello_immediately() {
        let dir = tempfile::tempdir().unwrap();
        let (controller, pool, addr) = test_controller(dir.path(), MAX_PENDING_HANDSHAKES).await;

        // 1. 无有效加入票据时，未知公钥在开流前立即以 Unauthorized 关闭
        let unknown_ep = bind_endpoint(SecretKey::generate(), RelayMap::empty(), false)
            .await
            .unwrap();
        let conn = unknown_ep
            .connect(addr.clone(), protocol::ALPN)
            .await
            .unwrap();
        let closed = timeout(Duration::from_secs(2), conn.closed())
            .await
            .expect("unknown peer must be closed immediately");
        assert_eq!(app_close_code(&closed), Some(CloseCode::Unauthorized));
        unknown_ep.close().await;

        // 2. 已吊销公钥即使在存在未过期加入票据期间重连，也立即以 Revoked 关闭且不消耗票据
        let revoked_secret = SecretKey::generate();
        let now = now_ms();
        let (token1, join_secret1) = store::create_token(&pool, None, now, now + 60_000)
            .await
            .unwrap();
        let Redeem::Joined(joined) = store::redeem_token(
            &pool,
            &token1.id,
            &join_secret1,
            &revoked_secret.public().to_string(),
            "revoked-node",
            false,
            now,
        )
        .await
        .unwrap() else {
            panic!("expected join");
        };
        store::revoke_node(&pool, joined.id, now + 1).await.unwrap();

        let (open_token, _) = store::create_token(&pool, None, now, now + 60_000)
            .await
            .unwrap();
        let revoked_ep = bind_endpoint(revoked_secret, RelayMap::empty(), false)
            .await
            .unwrap();
        let conn = revoked_ep
            .connect(addr.clone(), protocol::ALPN)
            .await
            .unwrap();
        let closed = timeout(Duration::from_secs(2), conn.closed())
            .await
            .expect("revoked peer must be closed immediately");
        assert_eq!(app_close_code(&closed), Some(CloseCode::Revoked));
        assert!(
            store::token_is_open(&pool, &open_token.id, now + 2)
                .await
                .unwrap()
        );
        revoked_ep.close().await;

        // 3. 加入窗口期间，未认证对端仅发 4 字节超限长度头（如 4 MiB）且保持流打开，
        // 控制面按 MAX_HANDSHAKE_FRAME_BYTES (64 KiB) 立即以 Protocol 关闭，绝不挂起等待 15s 或预分配 4 MiB
        for claimed_len in [
            protocol::MAX_HANDSHAKE_FRAME_BYTES + 1,
            protocol::MAX_FRAME,
        ] {
            let attacker_ep = bind_endpoint(SecretKey::generate(), RelayMap::empty(), false)
                .await
                .unwrap();
            let conn = attacker_ep
                .connect(addr.clone(), protocol::ALPN)
                .await
                .unwrap();
            let (mut send, _recv) = conn.open_bi().await.unwrap();
            send.write_all(&(claimed_len as u32).to_be_bytes())
                .await
                .unwrap();
            send.flush().await.unwrap();
            let closed = timeout(Duration::from_secs(2), conn.closed())
                .await
                .expect("oversized pre-auth frame header must fail immediately without 15s wait");
            assert_eq!(app_close_code(&closed), Some(CloseCode::Protocol));
            attacker_ep.close().await;
        }

        controller.shutdown().await;
    }

    #[tokio::test]
    async fn handshake_semaphore_bounds_stalled_peers_and_releases_on_authenticated_session() {
        let dir = tempfile::tempdir().unwrap();
        let limit = 3;
        let (controller, pool, addr) = test_controller(dir.path(), limit).await;
        let now = now_ms();
        // 开启一张未过期票据，让未知密钥可进入等待首帧阶段以测试并发上限
        let (_open_token, _) = store::create_token(&pool, None, now, now + 60_000)
            .await
            .unwrap();

        let mut stalled = Vec::new();
        for _ in 0..limit {
            let ep = bind_endpoint(SecretKey::generate(), RelayMap::empty(), false)
                .await
                .unwrap();
            let conn = ep.connect(addr.clone(), protocol::ALPN).await.unwrap();
            let (mut send, recv) = conn.open_bi().await.unwrap();
            // 发送合法小长度头但不发正文，挂住在握手读取阶段
            send.write_all(&16u32.to_be_bytes()).await.unwrap();
            send.flush().await.unwrap();
            stalled.push((ep, conn, send, recv));
        }

        let wait_saturated = async {
            while controller.handshake_permits.available_permits() > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        timeout(Duration::from_secs(2), wait_saturated)
            .await
            .expect("all handshake permits should be occupied by stalled peers");

        // 第 limit + 1 条连接应立即被 refuse，不排队也不新起任务
        let extra_ep = bind_endpoint(SecretKey::generate(), RelayMap::empty(), false)
            .await
            .unwrap();
        let extra_res = timeout(
            Duration::from_secs(2),
            extra_ep.connect(addr.clone(), protocol::ALPN),
        )
        .await
        .expect("refused connection must fail promptly without hanging");
        assert!(extra_res.is_err(), "expected connection over limit to be refused");
        extra_ep.close().await;

        // 关掉所有挂住的未认证连接后，信号量槽位全部归还
        for (ep, conn, _send, _recv) in stalled {
            close_with(&conn, CloseCode::Normal);
            ep.close().await;
        }
        timeout(Duration::from_secs(2), async {
            while controller.handshake_permits.available_permits() < limit {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("permits released when stalled connections close");

        // 已注册的合法节点完成握手进入长期在线会话后，立即释放握手信号量，不会占满配额
        let mut live_clients = Vec::new();
        for idx in 0..(limit + 1) {
            let node_secret = SecretKey::generate();
            store::insert_node(
                &pool,
                &node_secret.public().to_string(),
                &format!("node-{idx}"),
                false,
                now,
            )
            .await
            .unwrap();
            let ep = bind_endpoint(node_secret, RelayMap::empty(), false)
                .await
                .unwrap();
            let conn = ep.connect(addr.clone(), protocol::ALPN).await.unwrap();
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            let hello = NodeMessage::Hello(Hello {
                proto: protocol::PROTOCOL_MINOR,
                version: "1.0.0".into(),
                name: format!("node-{idx}"),
                allow_hooks: false,
                ..Default::default()
            });
            protocol::write_frame(&mut send, &hello).await.unwrap();
            let welcome: ControllerMessage = protocol::read_frame(&mut recv)
                .await
                .unwrap()
                .expect("expected welcome");
            assert!(matches!(welcome, ControllerMessage::Welcome { .. }));
            live_clients.push((ep, conn, send, recv));
        }
        assert_eq!(
            controller.handshake_permits.available_permits(),
            limit,
            "established sessions must not hold handshake permits"
        );

        for (ep, conn, _send, _recv) in live_clients {
            close_with(&conn, CloseCode::Normal);
            ep.close().await;
        }
        controller.shutdown().await;
    }

    /// 配对同步帧里的配置值与凭据原文在帧日志里抹掉，键名、版本与别的帧照旧
    #[test]
    fn pair_values_and_credentials_are_redacted_in_frame_logs() {
        let stamp = Stamp {
            at: 1,
            side: Side::Node,
        };
        let edit = NodeMessage::Pair(PairMessage::Edit(PairEdit {
            seq: 3,
            key: "config/user".into(),
            stamp,
            value: Some(serde_json::json!({ "bili_cookie": "SESSDATA=PLACEHOLDER" })),
            pin: false,
            returns: false,
        }));
        let logged = redacted_frame(&serde_json::to_vec(&edit).unwrap());
        assert!(!logged.contains("PLACEHOLDER"), "{logged}");
        assert!(logged.contains("config/user") && logged.contains("[redacted]"));

        let secret = ControllerMessage::Pair(PairMessage::Secret(PairSecret {
            seq: 4,
            mid: 42,
            stamp,
            content: Some(r#"{"token_info":{"access_token":"PLACEHOLDER"}}"#.into()),
        }));
        let mut value = serde_json::to_value(&secret).unwrap();
        redact_pair(&mut value);
        assert!(!value.to_string().contains("PLACEHOLDER"));
        assert_eq!(value["mid"], 42);

        let heartbeat_like =
            serde_json::json!({ "type": "event", "kind": "x", "at": 1, "value": "kept" });
        let logged = redacted_frame(heartbeat_like.to_string().as_bytes());
        assert!(logged.contains("kept"), "别的帧不动");
    }

    #[test]
    fn live_node_apply_caps_samples_and_recovers_from_ntp_step_back() {
        use crate::server::common::system_stats::SystemStats;
        use crate::server::fleet::protocol::{PoolUsage, Pools};

        let sample = |ts: i64, cpu: f32| Sample {
            ts,
            cpu,
            rx: 0,
            tx: 0,
            disk_read_bytes_per_sec: None,
            disk_write_bytes_per_sec: None,
        };
        let hb_with = |stats_ts: i64, samples: Vec<Sample>| Heartbeat {
            stats: SystemStats {
                ts: stats_ts,
                interval_ms: 2_000,
                history_ms: 300_000,
                cpu: None,
                memory: None,
                disk: None,
                interfaces: Vec::new(),
                samples,
            },
            pools: Pools {
                download: PoolUsage {
                    capacity: 4,
                    occupied: 0,
                },
                upload: PoolUsage {
                    capacity: 2,
                    occupied: 0,
                },
            },
            recording: 0,
            rooms: Vec::new(),
            accounts: None,
            min_free_space: None,
        };

        let mut samples_buf = VecDeque::new();
        let oversized: Vec<Sample> = (0..1_000)
            .map(|i| sample(10_000_000 + i * 100, 12.5))
            .collect();
        apply_heartbeat_samples(&mut samples_buf, &hb_with(10_099_900, oversized));
        assert!(samples_buf.len() <= MAX_HEARTBEAT_SAMPLES);
        assert_eq!(samples_buf.back().unwrap().ts, 10_099_900);

        // 模拟节点完成 NTP 校准，时钟大幅回拨 2 小时（7_200_000 ms > NTP_STEP_BACK_MS）
        let stepped_back_ts = 10_099_900 - 7_200_000;
        apply_heartbeat_samples(
            &mut samples_buf,
            &hb_with(
                stepped_back_ts + 2_000,
                vec![
                    sample(stepped_back_ts, 40.0),
                    sample(stepped_back_ts + 2_000, 45.0),
                ],
            ),
        );
        assert_eq!(
            samples_buf.len(),
            2,
            "NTP 大幅回拨后应清空未来旧点重新基线化"
        );
        assert_eq!(samples_buf.front().unwrap().ts, stepped_back_ts);
        assert_eq!(samples_buf.back().unwrap().ts, stepped_back_ts + 2_000);
    }

    #[tokio::test]
    async fn controller_outbox_coalesces_snapshots_and_enforces_backpressure_cap() {
        use crate::server::fleet::ha::wire::HaMessage;

        let (tx, rx) = mpsc::unbounded_channel();
        // wire_tx 容量为 1，不消费 wire_rx 以模拟慢对端发送窗口阻塞
        let (wire_tx, mut wire_rx) = mpsc::channel(1);
        let pump_handle = tokio::spawn(pump_controller_outbox(rx, wire_tx, 4));

        // 连续推送 100 次 DesiredState 与同场次 UploadProgress：应折叠而不溢出
        for ver in 1..=100 {
            tx.send(ControllerMessage::DesiredState(DesiredState {
                version: ver,
                ..DesiredState::default()
            }))
            .unwrap();
            tx.send(ControllerMessage::Ha(HaMessage::UploadProgress {
                key: "room-1:1000".into(),
                room: 1,
                bytes: ver * 1024,
                at: ver as i64,
            }))
            .unwrap();
        }
        tokio::task::yield_now().await;
        assert!(
            !pump_handle.is_finished(),
            "状态快照与同场次进度折叠后不应触发溢出"
        );

        // 读出已放进 wire_tx 的第 1 帧以及折叠后的最新 DesiredState 与最新 UploadProgress
        let mut seen_latest_desired = false;
        let mut seen_latest_progress = false;
        for _ in 0..3 {
            if let Ok(Some(msg)) =
                tokio::time::timeout(Duration::from_millis(200), wire_rx.recv()).await
            {
                match msg {
                    ControllerMessage::DesiredState(d) if d.version == 100 => {
                        seen_latest_desired = true;
                    }
                    ControllerMessage::Ha(HaMessage::UploadProgress { bytes, .. })
                        if bytes == 100 * 1024 =>
                    {
                        seen_latest_progress = true;
                    }
                    _ => {}
                }
            }
        }
        assert!(seen_latest_desired && seen_latest_progress);

        // 再停止消费 wire_rx，连续塞入超过上限的不可折叠不同场次消息，应触发背压断开 Err(())
        for idx in 0..10 {
            let _ = tx.send(ControllerMessage::Ha(HaMessage::SessionEnded {
                key: format!("s-{idx}"),
                room: 1,
                started_at: 0,
                at: idx,
                produced: true,
            }));
        }
        let res = tokio::time::timeout(Duration::from_secs(2), pump_handle)
            .await
            .expect("pump should terminate on overflow")
            .unwrap();
        assert_eq!(res, Err(()));
    }
}
