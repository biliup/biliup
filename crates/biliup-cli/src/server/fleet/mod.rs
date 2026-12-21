//! biliup Fleet：一台控制面管理多台录播节点（#1744）。
//!
//! `biliup server` 默认准备好控制面；已有 `data/node.json` 或加入票据时作为节点启动。
//! 没有其他节点时，本机直播间、模板与配置仍由原来的单机流程管理，不自动迁移或接管。
//! 控制面与节点之间只有 iroh QUIC 连接，连接一律由节点发起，
//! 两端都经控制面内嵌的 relay 中转、能打洞时转直连。
//!
//! 房间与投稿模板的真身在控制面，按期望状态整份下发给节点（F2）；配置按「Fleet 全局 ⊕ 节点覆盖」
//! 随期望状态下发，节点叠上本机密钥后生效，Cookie、密码等白名单外的键不出节点（F3）。
//! 被移除的节点把原受管主播转成本地并暂停，等管理员确认后恢复（[`revoked`]）。
//! 控制面自己也可以在「节点」页启用一个「本机」节点，与远端节点一样接收分派（[`local`]，F5）。

#[cfg(feature = "fleet-net")]
pub mod accounts;
#[cfg(feature = "fleet-net")]
pub mod alerts;
#[cfg(feature = "fleet-net")]
pub mod assignments;
#[cfg(feature = "fleet-net")]
pub mod config_store;
#[cfg(feature = "fleet-net")]
pub mod controller;
#[cfg(all(test, feature = "fleet-net"))]
mod e2e_tests;
pub mod events;
#[cfg(feature = "fleet-net")]
pub mod guard;
#[cfg(feature = "fleet-net")]
pub mod ha;
#[cfg(feature = "fleet-net")]
pub mod intake;
#[cfg(feature = "fleet-net")]
pub mod labels;
#[cfg(feature = "fleet-net")]
pub mod layers;
#[cfg(feature = "fleet-net")]
pub mod local;
#[cfg(feature = "fleet-net")]
pub mod model;
#[cfg(feature = "fleet-net")]
pub mod net;
#[cfg(feature = "fleet-net")]
pub mod node;
#[cfg(feature = "fleet-net")]
pub mod node_config;
#[cfg(feature = "fleet-net")]
pub(crate) mod outbox;
#[cfg(feature = "fleet-net")]
pub(crate) mod persist;
#[cfg(feature = "fleet-net")]
pub mod placement;
#[cfg(feature = "fleet-net")]
pub mod protocol;
#[cfg(feature = "fleet-net")]
pub mod reconcile;
#[cfg(feature = "fleet-net")]
pub mod relay;
#[cfg(feature = "fleet-net")]
pub mod revoked;
#[cfg(feature = "fleet-net")]
pub mod store;
#[cfg(all(test, feature = "fleet-net"))]
pub(crate) mod test_support;
#[cfg(feature = "fleet-net")]
pub mod ticket;

#[cfg(not(feature = "fleet-net"))]
pub mod ha {
    //! 无 `fleet-net` 构建（如 iOS 单机版）下的 HA 空实现：单机不参与主备配对，全部钩子零开销放行。

    use crate::server::core::downloader::SegmentInfo;
    use crate::server::errors::AppResult;
    use crate::server::infrastructure::context::Context;
    use crate::server::infrastructure::models::upload_streamer::UploadStreamer;
    use async_channel::Receiver;
    use futures::stream::Inspect;

    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct UnitOutput {
        pub seen: usize,
        pub sent: usize,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Hold {
        pub reason: String,
        pub quick: bool,
    }

    pub struct Plan;

    impl Plan {
        pub async fn run<F>(
            self,
            _rx: Inspect<Receiver<SegmentInfo>, F>,
            _ctx: &Context,
            _upload_config: &UploadStreamer,
        ) -> AppResult<()>
        where
            F: FnMut(&SegmentInfo),
        {
            Ok(())
        }
    }

    pub fn config_changed() {}

    pub fn hold_recording(_url: &str) -> Option<Hold> {
        None
    }

    pub fn unit_started(_ctx: &Context) {}

    pub fn unit_ended(_ctx: &Context, _output: UnitOutput) {}

    pub fn yield_recording(_ctx: &Context) -> bool {
        false
    }

    pub async fn stop_requested(_ctx: &Context) {
        std::future::pending::<()>().await;
    }

    pub fn auto_clip_allowed(_ctx: &Context) -> bool {
        true
    }

    pub async fn upload_plan(_ctx: &Context) -> Option<Plan> {
        None
    }

    #[cfg(test)]
    pub(crate) async fn test_guard() -> tokio::sync::MutexGuard<'static, ()> {
        static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        LOCK.lock().await
    }
}

use crate::server::errors::{AppError, AppResult};
#[cfg(feature = "fleet-net")]
use crate::server::infrastructure::connection_pool::ConnectionManager;
use crate::server::infrastructure::service_register::ServiceRegister;
#[cfg(feature = "fleet-net")]
use controller::{Controller, RelaySetup};
#[cfg(feature = "fleet-net")]
use error_stack::ResultExt;
use error_stack::bail;
#[cfg(feature = "fleet-net")]
use guard::ManagedHandle;
#[cfg(feature = "fleet-net")]
use iroh::endpoint::{Connection, PortmapperConfig, QuicTransportConfig, VarInt, presets};
#[cfg(feature = "fleet-net")]
use iroh::{Endpoint, RelayMap, RelayMode, SecretKey};
#[cfg(feature = "fleet-net")]
use protocol::CloseCode;
#[cfg(feature = "fleet-net")]
use relay::{EmbeddedRelay, FleetAccess};
#[cfg(feature = "fleet-net")]
use revoked::{Revoked, RevokedHandle};
#[cfg(feature = "fleet-net")]
use sqlx::migrate::Migrator;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
#[cfg(feature = "fleet-net")]
use std::path::PathBuf;
use std::str::FromStr;
#[cfg(feature = "fleet-net")]
use std::sync::{Arc, Mutex};
#[cfg(feature = "fleet-net")]
use std::time::Duration;
#[cfg(feature = "fleet-net")]
use tracing::{error, info, warn};
#[cfg(not(feature = "fleet-net"))]
use tracing::info;
use url::Url;

/// 控制面独立库的迁移，与主库 `migrations/` 各自编号
#[cfg(feature = "fleet-net")]
pub static FLEET_MIGRATOR: Migrator = sqlx::migrate!("./fleet_migrations");

pub const FLEET_DB: &str = "data/fleet.sqlite3";
pub const NODE_FILE: &str = "data/node.json";
pub const DEFAULT_RELAY_PORT: u16 = 19160;
/// 容器首次启动时自动 join 用的票据
pub const JOIN_TICKET_ENV: &str = "BILIUP_JOIN_TICKET";
/// 配合 [`JOIN_TICKET_ENV`]：为 `1` / `true` 时等同 `biliup node join --allow-hooks`
pub const JOIN_ALLOW_HOOKS_ENV: &str = "BILIUP_JOIN_ALLOW_HOOKS";

#[cfg(feature = "fleet-net")]
const KEEP_ALIVE: Duration = Duration::from_secs(5);
#[cfg(feature = "fleet-net")]
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// `--relay-listen <addr|off>`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayListen {
    Addr(SocketAddr),
    Off,
}

impl Default for RelayListen {
    fn default() -> Self {
        RelayListen::Addr(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            DEFAULT_RELAY_PORT,
        ))
    }
}

impl FromStr for RelayListen {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.eq_ignore_ascii_case("off") {
            return Ok(RelayListen::Off);
        }
        if let Ok(port) = value.parse::<u16>() {
            return Ok(RelayListen::Addr(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                port,
            )));
        }
        value
            .parse()
            .map(RelayListen::Addr)
            .map_err(|_| format!("expected <ip:port>, <port> or off, got {value}"))
    }
}

/// `biliup server` 的 Fleet 参数
#[derive(Debug, Clone, Default)]
pub struct FleetOptions {
    /// `--controller`：显式要求控制面角色；默认自动选择，已有节点身份优先。
    pub controller: bool,
    /// `--relay-listen`；`None` 为默认的 `0.0.0.0:19160`
    pub relay_listen: Option<RelayListen>,
    /// `--relay-url`（可重复）：写进票据的 relay 地址，覆盖自动列出的网卡地址
    pub relay_urls: Vec<Url>,
}

/// A config-file restart must not recreate monitors already transferred to the cluster.
#[cfg(feature = "fleet-net")]
pub async fn persisted_room_mode() -> AppResult<bool> {
    if !Path::new(FLEET_DB)
        .try_exists()
        .change_context(AppError::Unknown)?
    {
        return Ok(false);
    }
    let pool = ConnectionManager::new_pool_with(FLEET_DB, &FLEET_MIGRATOR).await?;
    if let Ok(file) = node::NodeFile::load(Path::new(local::LOCAL_NODE_FILE)) {
        local::recognize_local(&pool, &file).await?;
    }
    let result = sqlx::query_scalar(MODE_SQL)
        .fetch_one(&pool)
        .await
        .change_context(AppError::Unknown);
    pool.close().await;
    result
}

/// `/v1/me` 里的能力标记，前端据此显示任务平台中的节点管理与托管提示
#[cfg(feature = "fleet-net")]
#[derive(Debug, Clone, Default)]
pub struct FleetCapability {
    pub controller: bool,
    pool: Option<crate::server::infrastructure::connection_pool::ConnectionPool>,
    /// 节点进程与控制面进程才有：此刻托管在本机的行（控制面上是「本机」节点的）
    pub node: Option<ManagedHandle>,
    /// 被控制面移除过、还有主播等管理员确认恢复时才有（节点进程与控制面进程总有）
    pub revoked: Option<RevokedHandle>,
}

#[cfg(feature = "fleet-net")]
const MODE_SQL: &str = "SELECT EXISTS(SELECT 1 FROM fleet_nodes WHERE revoked_at IS NULL AND local_member=0) OR EXISTS(SELECT 1 FROM fleet_rooms) OR EXISTS(SELECT 1 FROM fleet_room_intake)";

#[cfg(feature = "fleet-net")]
impl FleetCapability {
    /// Registration, not connectivity: the last offline worker still belongs to the fleet.
    pub async fn rooms_managed(&self) -> Result<bool, sqlx::Error> {
        match &self.pool {
            Some(pool) => sqlx::query_scalar(MODE_SQL).fetch_one(pool).await,
            None => Ok(self
                .node
                .as_ref()
                .is_some_and(|n| n.read().unwrap().is_some())),
        }
    }

    /// 一主一备配对中的节点：配对里的直播间与控制面双向同步（H2），允许通过本机 `/v1/streamers*` 新建与管理。
    pub fn is_paired_node(&self) -> bool {
        !self.controller
            && self.pool.is_none()
            && self.node.as_ref().is_some_and(|n| {
                n.read()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|managed| managed.pair.is_some())
            })
    }

    /// `/v1/me` 的 `fleet_node`；没有被控制面托管时为 `None`，响应里不出现这个键。
    /// 配对里的节点另带 `pair.primary`：本机此刻是不是上传主机
    pub fn managed_view(&self) -> Option<serde_json::Value> {
        let node = self.node.as_ref()?;
        let managed = node.read().unwrap();
        let mut view = managed.as_ref().map(guard::Managed::view)?;
        view["name"] = node::host_name().into();
        // 上传主备两台都在线时随时能对调，对账状态里不记，按此刻的角色给
        if let Some(pair) = view.get_mut("pair") {
            pair["primary"] = ha::primary().is_some().into();
        }
        Some(view)
    }

    /// `/v1/me` 的 `fleet_revoked`；没有等确认的主播时为 `None`，响应里不出现这个键
    pub fn revoked_view(&self) -> Option<serde_json::Value> {
        self.revoked.as_ref()?.view()
    }
}

/// 本进程在 Fleet 里的角色，以及被移除后等确认恢复的主播
#[cfg(feature = "fleet-net")]
#[derive(Clone, Default)]
pub struct Fleet {
    role: Role,
    revoked: Option<RevokedHandle>,
    /// 控制面进程与节点进程的服务（配对同步认出本机接口上的改动用）；单机没有
    services: Option<ServiceRegister>,
}

#[cfg(feature = "fleet-net")]
#[derive(Clone, Default)]
enum Role {
    #[default]
    Standalone,
    Controller(Arc<Controller>, ManagedHandle),
    Node(Arc<Mutex<Option<node::NodeAgent>>>, ManagedHandle),
}

#[cfg(feature = "fleet-net")]
impl Fleet {
    /// 控制面：「本机」节点随时可能被启用、关闭，被移除清单与它共用并一直挂着，
    /// 运行中关闭「本机」时暂停的主播马上出现在 `/v1/me` 与「全部恢复」里，不用等重启
    pub(super) fn controller(
        controller: Arc<Controller>,
        local: Arc<local::LocalNode>,
        managed: ManagedHandle,
        revoked: RevokedHandle,
    ) -> Self {
        let services = Some(local.services().clone());
        controller.attach_local(local);
        Fleet {
            role: Role::Controller(controller, managed),
            revoked: Some(revoked),
            services,
        }
    }

    #[cfg(test)]
    pub(super) fn node_for_test(
        services: ServiceRegister,
        managed: ManagedHandle,
        revoked: Option<RevokedHandle>,
    ) -> Self {
        Fleet {
            role: Role::Node(Arc::new(Mutex::new(None)), managed),
            revoked,
            services: Some(services),
        }
    }

    pub fn capability(&self) -> FleetCapability {
        FleetCapability {
            controller: matches!(self.role, Role::Controller(..)),
            pool: match &self.role {
                Role::Controller(c, _) => Some(c.pool().clone()),
                _ => None,
            },
            node: match &self.role {
                Role::Node(_, managed) | Role::Controller(_, managed) => Some(managed.clone()),
                Role::Standalone => None,
            },
            revoked: self.revoked.clone(),
        }
    }

    /// 节点进程（与启用了「本机」节点的控制面）上拒绝本机改动托管行（D7）；
    /// 被移除过时跟踪本机对暂停中主播的恢复与删除；配对中把本机接口上的改动交给配对同步（[`ha::capture`]）
    pub fn guard(&self, mut router: axum::Router<()>) -> axum::Router<()> {
        if let Some(revoked) = &self.revoked {
            router = router.layer(axum::middleware::from_fn_with_state(
                revoked.clone(),
                revoked::track,
            ));
        }
        if let Some(services) = &self.services {
            router = router.layer(axum::middleware::from_fn_with_state(
                services.clone(),
                ha::capture::capture,
            ));
        }
        router = router.layer(axum::middleware::from_fn_with_state(
            self.capability(),
            guard::room_management,
        ));
        match &self.role {
            Role::Node(_, managed) | Role::Controller(_, managed) => router.layer(
                axum::middleware::from_fn_with_state(managed.clone(), guard::guard),
            ),
            Role::Standalone => router,
        }
    }

    /// 控制面的 `/v1/fleet/*` 路由；节点的 `/v1/node/ha*`（在配对里时才有）；
    /// 被移除过的节点（与控制面的「本机」）的 `/v1/node/revoked*`
    pub fn router(&self) -> Option<axum::Router<()>> {
        let controller = match &self.role {
            Role::Controller(controller, _) => {
                Some(crate::server::api::fleet::router(controller.clone()))
            }
            Role::Node(_, managed) => self.services.clone().map(|s| {
                crate::server::api::fleet_ha::node_router(s.clone()).merge(
                    crate::server::api::fleet_rooms::pending_router(s, managed.clone()),
                )
            }),
            Role::Standalone => None,
        };
        let revoked = self.revoked.clone().map(|revoked| {
            let router = crate::server::api::fleet::revoked_router(revoked.clone());
            match self.role {
                Role::Controller(..) => router.route_layer(axum::middleware::from_fn_with_state(
                    revoked,
                    revoked::pending_only,
                )),
                _ => router,
            }
        });
        match (controller, revoked) {
            (Some(controller), Some(revoked)) => Some(controller.merge(revoked)),
            (controller, revoked) => controller.or(revoked),
        }
    }

    pub async fn shutdown(&self) {
        match &self.role {
            Role::Standalone => {}
            Role::Controller(controller, _) => {
                if let Some(pairing) = controller.ha() {
                    pairing.shutdown();
                }
                if let Some(local) = controller.local() {
                    local.shutdown().await;
                }
                controller.shutdown().await
            }
            Role::Node(agent, _) => {
                let agent = agent.lock().unwrap().take();
                if let Some(agent) = agent {
                    agent.shutdown().await;
                }
            }
        }
    }
}

/// 默认开启控制面，已加入或正在加入其他控制面时保留节点角色。
#[cfg(feature = "fleet-net")]
pub async fn start(options: &FleetOptions, services: &ServiceRegister) -> AppResult<Fleet> {
    let allow_hooks = std::env::var(JOIN_ALLOW_HOOKS_ENV)
        .is_ok_and(|value| matches!(value.trim(), "1" | "true" | "yes"));
    start_with(
        options,
        services,
        Path::new(NODE_FILE),
        join_ticket_env(),
        allow_hooks,
    )
    .await
}

// Explicit paths also let startup be exercised without changing the process working directory.
#[cfg(feature = "fleet-net")]
async fn start_with(
    options: &FleetOptions,
    services: &ServiceRegister,
    node_file: &Path,
    ticket: Option<String>,
    allow_hooks: bool,
) -> AppResult<Fleet> {
    let revoked_file = revoked::revoked_path(node_file);
    let data = node_file.parent().unwrap_or(Path::new("."));
    let standalone = |revoked: Option<RevokedHandle>| Fleet {
        role: Role::Standalone,
        revoked,
        services: None,
    };
    if options.controller {
        if node_file.exists() {
            bail!(AppError::Custom(format!(
                "--controller 与 {NODE_FILE} 不能同时使用：这台机器已经作为节点加入了别的控制面，先执行 `biliup node leave`"
            )));
        }
        return start_controller_role(options, services, data, revoked_file).await;
    }
    if !node_file.exists() {
        let Some(ticket) = ticket else {
            // 离开时进程没在跑、之后又手动删了 node.json：托管行留作本地行
            let stale = reconcile::state_path(node_file);
            // The controller's local node shares fleet-state.json; its cached mapping must survive restart.
            if stale.exists() && !data.join("local-node.json").exists() {
                reconcile::forget(&stale);
            }
            return start_controller_role(options, services, data, revoked_file).await;
        };
        info!("{JOIN_TICKET_ENV} is set and {NODE_FILE} is missing, joining the fleet controller");
        match node::join(&ticket, allow_hooks, node_file).await {
            Ok(file) => info!(node = file.node_id, "joined the fleet controller"),
            Err(e) => {
                error!(error = ?e, "自动加入控制面失败，本次以单机模式运行");
                return Ok(standalone(
                    Revoked::resume_if_present(revoked_file, services).await,
                ));
            }
        }
    }
    if options.relay_listen.is_some() || !options.relay_urls.is_empty() {
        warn!("本机作为节点运行，已忽略控制面的 --relay-listen / --relay-url");
    }
    // 节点随时可能被移除，清单一直挂着；启动时先按清单暂停，再连控制面
    let revoked = Arc::new(Revoked::load(revoked_file, services.clone()));
    revoked.apply().await;
    let managed = ManagedHandle::default();
    match node::NodeAgent::start(
        node_file.to_path_buf(),
        services.clone(),
        managed.clone(),
        revoked.clone(),
    )
    .await
    {
        Ok(agent) => Ok(Fleet {
            role: Role::Node(Arc::new(Mutex::new(Some(agent))), managed),
            revoked: Some(revoked),
            services: Some(services.clone()),
        }),
        Err(e) => {
            error!(error = ?e, "节点代理没能启动，本次以单机模式运行");
            Ok(standalone((!revoked.is_empty()).then_some(revoked)))
        }
    }
}

#[cfg(feature = "fleet-net")]
fn join_ticket_env() -> Option<String> {
    std::env::var(JOIN_TICKET_ENV)
        .ok()
        .filter(|ticket| !ticket.trim().is_empty())
}

/// 已加入（或即将按 [`JOIN_TICKET_ENV`] 加入）控制面的节点不能用 `--config` 启动：
/// 房间与模板归控制面管，配置文件里的主播会与托管行打架（D7）。
#[cfg(feature = "fleet-net")]
pub fn reject_config_file(config_path: Option<&Path>) -> AppResult<()> {
    let Some(path) = config_path else {
        return Ok(());
    };
    let node_file = PathBuf::from(NODE_FILE);
    if node_file.exists() {
        bail!(AppError::Custom(format!(
            "这台机器已作为节点加入控制面（{NODE_FILE} 存在），不能再用 --config {} 启动：房间与模板由控制面管理。\
             去掉 --config 启动；要回到单机，先执行 `biliup node leave`",
            path.display()
        )));
    }
    if join_ticket_env().is_some() {
        bail!(AppError::Custom(format!(
            "设置了 {JOIN_TICKET_ENV}（启动时加入控制面）就不能再用 --config {} 启动：房间与模板由控制面管理",
            path.display()
        )));
    }
    Ok(())
}

/// 控制面，以及启用过的「本机」节点。没启用时 [`local::LocalNode`] 只是个空壳，不读写任何文件。
#[cfg(feature = "fleet-net")]
async fn start_controller_role(
    options: &FleetOptions,
    services: &ServiceRegister,
    data: &Path,
    revoked_file: PathBuf,
) -> AppResult<Fleet> {
    // 没有文件时清单是空的，不写任何东西
    let revoked = Arc::new(Revoked::load(revoked_file, services.clone()));
    revoked.apply().await;
    let controller = start_controller(options, &data.join("fleet.sqlite3")).await?;
    // 先挂上配对：之前就连上来的备机等配对载入完再收期望状态，不会先收到一份不带配对的而解除
    let pairing = Arc::new(ha::pairing::Pairing::new(services.clone(), data));
    controller.attach_ha(pairing.clone());
    let managed = ManagedHandle::default();
    let local = Arc::new(local::LocalNode::new(
        data.join("local-node.json"),
        services.clone(),
        managed.clone(),
        revoked.clone(),
    ));
    local.resume(&controller).await;
    pairing.resume(&controller, local.node_id()).await;
    Ok(Fleet::controller(controller, local, managed, revoked))
}

#[cfg(feature = "fleet-net")]
async fn start_controller(options: &FleetOptions, database: &Path) -> AppResult<Arc<Controller>> {
    let pool = ConnectionManager::new_pool_with(&database.to_string_lossy(), &FLEET_MIGRATOR)
        .await
        .attach("could not open the fleet database")?;
    let secret = store::identity(&pool, now_ms()).await?;
    let listen = options.relay_listen.unwrap_or_default();
    let (relay, relays) = match listen {
        RelayListen::Addr(addr) => {
            let relay = match EmbeddedRelay::spawn(
                addr,
                FleetAccess::new(secret.public(), pool.clone()),
            )
            .await
            {
                Ok(relay) => relay,
                Err(error)
                    if !options.controller
                        && options.relay_listen.is_none()
                        && options.relay_urls.is_empty() =>
                {
                    // A second local installation must not lose recording because the default relay port is busy.
                    warn!(error = ?error, "默认 relay 端口不可用，改用自动分配端口；加入票据会包含实际端口");
                    EmbeddedRelay::spawn(
                        SocketAddr::new(addr.ip(), 0),
                        FleetAccess::new(secret.public(), pool.clone()),
                    )
                    .await?
                }
                Err(error) => return Err(error),
            };
            let bound = relay.addr();
            let advertised = if !options.relay_urls.is_empty() {
                options.relay_urls.clone()
            } else if bound.ip().is_unspecified() {
                // 空着表示每次按网卡地址现列
                Vec::new()
            } else {
                vec![net::relay_url(bound.ip(), bound.port())]
            };
            let setup = RelaySetup {
                local: vec![net::local_relay_url(bound)],
                advertised,
                embedded_port: Some(bound.port()),
            };
            (Some(relay), setup)
        }
        RelayListen::Off => {
            if options.relay_urls.is_empty() {
                bail!(AppError::Custom(
                    "--relay-listen off 时必须用 --relay-url 指定外部 relay".into()
                ));
            }
            let setup = RelaySetup {
                local: options.relay_urls.clone(),
                advertised: options.relay_urls.clone(),
                embedded_port: None,
            };
            (None, setup)
        }
    };
    Controller::start(pool, secret, relays, relay).await
}

/// 控制面与节点共用的 iroh 端点配置：`presets::Minimal`、不做端口映射、不用 n0 的 relay 与 DNS 发现，
/// 只连给定的 relay；keep-alive 5 s、空闲 30 s 断开。`accept` 为真时接受 `biliup/fleet/1` 连接。
#[cfg(feature = "fleet-net")]
pub(crate) async fn bind_endpoint(
    secret: SecretKey,
    relays: RelayMap,
    accept: bool,
) -> AppResult<Endpoint> {
    let idle = IDLE_TIMEOUT
        .try_into()
        .change_context(AppError::Custom("invalid idle timeout".into()))?;
    let transport = QuicTransportConfig::builder()
        .keep_alive_interval(KEEP_ALIVE)
        .max_idle_timeout(Some(idle))
        .build();
    let mut builder = Endpoint::builder(presets::Minimal)
        .secret_key(secret)
        .relay_mode(RelayMode::Custom(relays))
        .portmapper_config(PortmapperConfig::Disabled)
        .transport_config(transport)
        .dns_resolver(net::dns_resolver());
    if accept {
        builder = builder.alpns(vec![protocol::ALPN.to_vec()]);
    }
    builder
        .bind()
        .await
        .change_context(AppError::Custom("could not bind the iroh endpoint".into()))
}

#[cfg(feature = "fleet-net")]
pub(crate) fn close_with(connection: &Connection, code: CloseCode) {
    connection.close(VarInt::from_u32(code as u32), code.as_str().as_bytes());
}

#[cfg(not(feature = "fleet-net"))]
pub async fn persisted_room_mode() -> AppResult<bool> {
    Ok(false)
}

#[cfg(not(feature = "fleet-net"))]
#[derive(Debug, Clone, Default)]
pub struct FleetCapability {
    pub controller: bool,
}

#[cfg(not(feature = "fleet-net"))]
impl FleetCapability {
    pub async fn rooms_managed(&self) -> Result<bool, sqlx::Error> {
        Ok(false)
    }

    pub fn is_paired_node(&self) -> bool {
        false
    }

    pub fn managed_view(&self) -> Option<serde_json::Value> {
        None
    }

    pub fn revoked_view(&self) -> Option<serde_json::Value> {
        None
    }
}

#[cfg(not(feature = "fleet-net"))]
#[derive(Clone, Default)]
pub struct Fleet;

#[cfg(not(feature = "fleet-net"))]
impl Fleet {
    pub fn capability(&self) -> FleetCapability {
        FleetCapability::default()
    }

    pub fn guard(&self, router: axum::Router<()>) -> axum::Router<()> {
        router
    }

    pub fn router(&self) -> Option<axum::Router<()>> {
        None
    }

    pub async fn shutdown(&self) {}
}

#[cfg(not(feature = "fleet-net"))]
pub async fn start(options: &FleetOptions, _services: &ServiceRegister) -> AppResult<Fleet> {
    if options.controller {
        bail!(AppError::Custom(
            "当前构建未启用多机 Fleet 控制面功能（fleet-net）".into()
        ));
    }
    info!("fleet-net feature disabled; running in standalone single-device mode");
    Ok(Fleet)
}

#[cfg(not(feature = "fleet-net"))]
pub fn reject_config_file(_config_path: Option<&Path>) -> AppResult<()> {
    Ok(())
}

#[cfg(feature = "fleet-net")]
pub(crate) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_listen_parses_addresses_ports_and_off() {
        assert_eq!("off".parse::<RelayListen>(), Ok(RelayListen::Off));
        assert_eq!("OFF".parse::<RelayListen>(), Ok(RelayListen::Off));
        assert_eq!(
            "19170".parse::<RelayListen>(),
            Ok(RelayListen::Addr("0.0.0.0:19170".parse().unwrap()))
        );
        assert_eq!(
            "192.168.1.2:19160".parse::<RelayListen>(),
            Ok(RelayListen::Addr("192.168.1.2:19160".parse().unwrap()))
        );
        assert!("nope".parse::<RelayListen>().is_err());
        assert_eq!(
            RelayListen::default(),
            RelayListen::Addr("0.0.0.0:19160".parse().unwrap())
        );
    }

    /// 已发布的 Fleet 迁移同样是只读历史，规矩与主库的 `shipped_migration_checksums_are_frozen` 相同：
    /// 修 SQL 只能新增迁移文件。
    #[cfg(feature = "fleet-net")]
    #[test]
    fn shipped_fleet_migration_checksums_are_frozen() {
        const FROZEN: &[(i64, &str)] = &[
            (
                1,
                "ffd740cff5fdaeb33e832d290112ce69dbc46d8993f753d7d98acb6bd9b634cc929890bae23a4385280f18dafaabe8c1",
            ),
            (
                2,
                "647b577b8a045a666dcd6bef202e002f6f5b47124fb3e34428b2183954ac3c0c9f5515abc8db85836f5fa142cfef97c9",
            ),
            (
                3,
                "4e2c70a99c89784c8dd484b6194b435b44aec807acbd8050d26d79b45d11a03753fe1d79943e804b84fb3045a30a6112",
            ),
            (
                4,
                "46a662525e8dd5178e903abb31db633c26eeaf4c924be73ba3e3031a80f5dc0025341c635167ad28e18440ea13c2b29a",
            ),
            (
                5,
                "c23607563211161fda918092a2f7be5466a181665b80e12e7075ed4c1f2dba53a885f56987cd7c4309074547f3b1d4af",
            ),
            (
                6,
                "c0ca05edd662e1687e2c52dcf3c49842e839447b39cd1e9fc4fd22e0b36534069ba71e94282a6c401f622667c0e6cef7",
            ),
            (
                7,
                "94355800e8a52e4816853a06da63ec58152de630dd3bccc15eb65d98b853be5ec9f08c4a47a122b0855f280f6e209ea7",
            ),
            (
                8,
                "6b547ed2b422bd9988ab11e19bcd60c45fcf2b4ab0706931b2eac658ade504303ea994fda99f7eee8ac1dfce71b795ec",
            ),
            (
                9,
                "841aa2406dad9c3851a9f1c25f7171e900218bc23a2ae0393a6a22fdfccdfd4ba0319f4df1263cd96299eef030c03984",
            ),
        ];
        let embedded: Vec<(i64, String)> = FLEET_MIGRATOR
            .iter()
            .map(|migration| (migration.version, store::hex(&migration.checksum)))
            .collect();
        let frozen: Vec<(i64, String)> = FROZEN
            .iter()
            .map(|(version, checksum)| (*version, (*checksum).to_string()))
            .collect();
        assert_eq!(embedded, frozen);
    }

    #[cfg(feature = "fleet-net")]
    #[tokio::test]
    async fn fleet_database_is_separate_and_numbered_from_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fleet.sqlite3");
        let pool = ConnectionManager::new_pool_with(path.to_str().unwrap(), &FLEET_MIGRATOR)
            .await
            .unwrap();
        let versions: Vec<i64> =
            sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(versions, [1, 2, 3, 4, 5, 6, 7, 8, 9]);
        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE 'fleet_%' ORDER BY name",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            tables,
            [
                "fleet_config",
                "fleet_identity",
                "fleet_join_tokens",
                "fleet_node_accounts",
                "fleet_nodes",
                "fleet_room_intake",
                "fleet_rooms",
                "fleet_templates"
            ]
        );
        let ha: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE 'ha_%' ORDER BY name",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(ha, ["ha_pair", "ha_sessions"]);
        // 主库的表一张都不在这里
        let foreign: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM sqlite_master WHERE name IN ('livestreamers', 'web_users', 'clips')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(foreign, 0);
        pool.close().await;
        // 重开不会重复迁移
        let pool = ConnectionManager::new_pool_with(path.to_str().unwrap(), &FLEET_MIGRATOR)
            .await
            .unwrap();
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, versions.len() as i64);
    }
}
