//! 节点端：`biliup node join / leave / status` 与 `biliup server` 里的节点代理。

use super::accounts;
use super::events;
use super::guard::ManagedHandle;
use super::ha::Link;
use super::ha::agent::{self as ha_agent, NodeHa};
use super::ha::outbox::{self, PairFile};
use super::protocol::{
    self, CloseCode, ControllerMessage, Event, HEARTBEAT_INTERVAL, Heartbeat, Hello, JoinProof,
    NodeMessage, PROTOCOL_MINOR, PoolUsage, Pools, ToolStatus, Tools,
};
use super::reconcile::{self, Reconciler};
use super::relay::{DENY_REVOKED, DENY_TOKEN_INVALID, DENY_UNKNOWN};
use super::revoked::RevokedHandle;
use super::store::{hex, parse_hex};
use super::ticket::JoinTicket;
use super::{bind_endpoint, close_with, now_ms};
use crate::server::api::redact;
use crate::server::errors::{AppError, AppResult};
use crate::server::infrastructure::context::WorkerStatus;
use crate::server::infrastructure::service_register::ServiceRegister;
use error_stack::{Report, ResultExt, bail};
use iroh::endpoint::{ConnectionError, RecvStream, SendStream};
use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayConfig, RelayMap, RelayUrl, SecretKey, Watcher,
};
use iroh_tickets::Ticket;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tracing::{debug, error, info, warn};

pub const NODE_FILE_VERSION: u32 = 1;
pub(super) const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const REPLY_TIMEOUT: Duration = Duration::from_secs(15);
const BACKOFF_MIN: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// 备机重连的退避上限：主机（控制面）重启后等备机上报的时限按它算（`ha::primary::STARTUP_WAIT_MS`）
pub(super) const STANDBY_BACKOFF_MAX: Duration = Duration::from_secs(2);
/// 被同一把钥匙的新连接顶掉后，等这么久再试，免得两个进程来回互顶
const SUPERSEDED_WAIT: Duration = Duration::from_secs(30);
/// 探测 relay 地址 TCP 端口的超时
const RELAY_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const SHUTDOWN_WAIT: Duration = Duration::from_secs(5);
/// 对账里停一个正在录的房间要等下载器收尾，多给一点时间
const SHUTDOWN_GRACE: Duration = Duration::from_secs(30);

/// `data/node.json`（0600）
#[derive(Clone, Serialize, Deserialize)]
pub struct NodeFile {
    pub version: u32,
    /// 控制面 EndpointId（十六进制）
    pub controller: String,
    /// 控制面最近一次下发的 relay 地址
    pub relays: Vec<String>,
    pub node_id: i64,
    /// 节点 iroh 私钥（十六进制）：节点的长期凭据
    pub secret_key: String,
    pub allow_hooks: bool,
    pub joined_at: i64,
    /// 控制面进程内嵌的「本机」节点（`data/local-node.json`，见 [`super::local`]）
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub local: bool,
}

impl fmt::Debug for NodeFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NodeFile")
            .field("controller", &self.controller)
            .field("relays", &self.relays)
            .field("node_id", &self.node_id)
            .field("secret_key", &"[redacted]")
            .field("allow_hooks", &self.allow_hooks)
            .field("local", &self.local)
            .finish()
    }
}

impl NodeFile {
    pub fn new(
        controller: EndpointId,
        relays: Vec<String>,
        node_id: i64,
        secret: &SecretKey,
        allow_hooks: bool,
    ) -> Self {
        NodeFile {
            version: NODE_FILE_VERSION,
            controller: controller.to_string(),
            relays,
            node_id,
            secret_key: hex(&secret.to_bytes()),
            allow_hooks,
            joined_at: now_ms(),
            local: false,
        }
    }

    pub fn load(path: &Path) -> AppResult<Self> {
        let text = std::fs::read_to_string(path)
            .change_context(AppError::Unknown)
            .attach_with(|| format!("could not read {}", path.display()))?;
        let file: NodeFile = serde_json::from_str(&text)
            .change_context(AppError::Unknown)
            .attach_with(|| format!("{} is not a valid node file", path.display()))?;
        if file.version != NODE_FILE_VERSION {
            bail!(AppError::Custom(format!(
                "{} has unsupported version {}",
                path.display(),
                file.version
            )));
        }
        file.secret()?;
        file.controller_id()?;
        Ok(file)
    }

    /// 先写临时文件再改名；Unix 上创建时就是 0600，私钥不会有一刻对其他用户可读。
    pub fn save(&self, path: &Path) -> AppResult<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).change_context(AppError::Unknown)?;
        }
        let tmp = path.with_extension("json.tmp");
        let body = serde_json::to_vec_pretty(self).change_context(AppError::Unknown)?;
        {
            use std::io::Write;
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options
                .open(&tmp)
                .change_context(AppError::Unknown)
                .attach_with(|| format!("could not write {}", tmp.display()))?;
            file.write_all(&body).change_context(AppError::Unknown)?;
            file.sync_all().change_context(AppError::Unknown)?;
        }
        std::fs::rename(&tmp, path)
            .change_context(AppError::Unknown)
            .attach_with(|| format!("could not write {}", path.display()))
    }

    pub fn secret(&self) -> AppResult<SecretKey> {
        parse_hex::<32>(&self.secret_key)
            .map(|bytes| SecretKey::from_bytes(&bytes))
            .ok_or_else(|| Report::new(AppError::Custom("node.json: invalid secret_key".into())))
    }

    pub fn controller_id(&self) -> AppResult<EndpointId> {
        self.controller
            .parse()
            .change_context(AppError::Custom("node.json: invalid controller id".into()))
    }

    fn relay_urls(&self) -> Vec<RelayUrl> {
        self.relays
            .iter()
            .filter_map(|relay| relay.parse().ok())
            .collect()
    }
}

fn relay_map(relays: &[RelayUrl], auth_token: Option<&str>) -> RelayMap {
    RelayMap::from_iter(relays.iter().map(|url| {
        let config = RelayConfig::new(url.clone(), None);
        match auth_token {
            Some(token) => config.with_auth_token(token),
            None => config,
        }
    }))
}

/// 票据里的 relay 地址通常是同一个内嵌 relay 的几个别名（控制面的各个网卡地址）。iroh 会对每个地址各连一次，
/// 同一把密钥的连接在 relay 上互相顶掉，所以只用一个：按票据顺序（公网在前）取第一个 TCP 连得上的。
/// 只有一个地址时不探测；一个都连不上时返回 `None`，由调用方决定用哪个。
async fn pick_relay(relays: &[RelayUrl]) -> Option<RelayUrl> {
    if relays.len() <= 1 {
        return relays.first().cloned();
    }
    let probes = relays.iter().map(|url| async move {
        let (Some(host), Some(port)) = (url.host(), url.port_or_known_default()) else {
            return false;
        };
        let host = match host {
            url::Host::Domain(domain) => domain.to_string(),
            url::Host::Ipv4(ip) => ip.to_string(),
            url::Host::Ipv6(ip) => ip.to_string(),
        };
        let connect = tokio::net::TcpStream::connect((host.as_str(), port));
        matches!(timeout(RELAY_PROBE_TIMEOUT, connect).await, Ok(Ok(_)))
    });
    let reachable = futures::future::join_all(probes).await;
    relays
        .iter()
        .zip(reachable)
        .find_map(|(url, ok)| ok.then(|| url.clone()))
}

/// 写进 node.json 的 relay：这次连通的那个排第一（票据里可能有控制面自己列不出的地址，
/// 例如「添加节点」里填的候选地址，Welcome 里永远不会有），后面跟控制面 Welcome 给的；Welcome 没给就用票据里的。
/// 加入时与之后每次重连收到 Welcome / Relays 都这样存，否则第一次重连后候选地址就被 Welcome 覆盖掉了。
fn saved_relays(joined_via: &[RelayUrl], welcome: Vec<String>, ticket: &[String]) -> Vec<String> {
    let rest = if welcome.is_empty() {
        ticket.to_vec()
    } else {
        welcome
    };
    let mut saved: Vec<String> = joined_via.iter().map(ToString::to_string).collect();
    for relay in rest {
        let joined = relay
            .parse::<RelayUrl>()
            .is_ok_and(|url| joined_via.contains(&url));
        if !joined && !saved.contains(&relay) {
            saved.push(relay);
        }
    }
    saved
}

/// 一次性的连接（join / leave）：探测不到就用第一个，交给 iroh 自己去试（比如本机解析不了 relay 的域名）
async fn pick_relay_or_first(relays: &[RelayUrl]) -> Vec<RelayUrl> {
    pick_relay(relays)
        .await
        .or_else(|| relays.first().cloned())
        .into_iter()
        .collect()
}

/// 把运行中端点的 relay map 从 `current` 换成 `relays`
async fn use_relays(endpoint: &Endpoint, current: &mut Vec<RelayUrl>, relays: Vec<RelayUrl>) {
    for url in relays.iter().filter(|url| !current.contains(url)) {
        endpoint
            .insert_relay(url.clone(), Arc::new(RelayConfig::new(url.clone(), None)))
            .await;
    }
    for url in current.iter().filter(|url| !relays.contains(url)) {
        endpoint.remove_relay(url).await;
    }
    *current = relays;
}

fn controller_addr(controller: EndpointId, relays: &[RelayUrl]) -> EndpointAddr {
    relays
        .iter()
        .fold(EndpointAddr::new(controller), |addr, url| {
            addr.with_relay_url(url.clone())
        })
}

/// join / leave / 节点代理共用的 `Hello`；账号、工具与已持有的房间只有节点代理才填
fn hello(allow_hooks: bool) -> Hello {
    Hello {
        proto: PROTOCOL_MINOR,
        version: env!("CARGO_PKG_VERSION").to_string(),
        name: host_name(),
        allow_hooks,
        ..Hello::default()
    }
}

async fn tools() -> Tools {
    let ffmpeg = crate::tools::ffmpeg_status().await;
    Tools {
        ffmpeg: ToolStatus {
            available: ffmpeg.available,
            version: ffmpeg.version,
        },
    }
}

/// 本机界面上「由控制面 xxx 管理」里的 xxx：relay 地址的主机名，没有就用控制面 id 的短写；
/// 控制面自己的「本机」节点就是「本机」
fn controller_label(file: &NodeFile) -> String {
    if file.local {
        return super::local::LOCAL_NODE_NAME.to_string();
    }
    file.relays
        .iter()
        .find_map(|relay| {
            url::Url::parse(relay)
                .ok()
                .and_then(|url| url.host_str().map(str::to_string))
        })
        .or_else(|| {
            file.controller_id()
                .ok()
                .map(|id| id.fmt_short().to_string())
        })
        .unwrap_or_else(|| file.controller.chars().take(10).collect())
}

pub(crate) fn host_name() -> String {
    sysinfo::System::host_name()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "node".to_string())
}

/// relay 拒绝了我们时给出拒绝原因；一直没被拒绝就永远不返回。
async fn relay_denial(endpoint: &Endpoint) -> String {
    let mut watcher = endpoint.home_relay_status();
    loop {
        if let Some(reason) = watcher
            .get()
            .iter()
            .find_map(|status| status.auth_denied_reason().map(str::to_string))
        {
            return reason;
        }
        if watcher.updated().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

fn relay_connected(endpoint: &Endpoint) -> bool {
    endpoint
        .home_relay_status()
        .get()
        .iter()
        .any(|status| status.is_connected())
}

fn close_code(error: &ConnectionError) -> Option<CloseCode> {
    match error {
        ConnectionError::ApplicationClosed(close) => {
            CloseCode::from_code(close.error_code.into_inner())
        }
        _ => None,
    }
}

enum Dial {
    Connected(iroh::endpoint::Connection, SendStream, RecvStream),
    Denied(String),
    Unreachable(String),
}

async fn dial(endpoint: &Endpoint, controller: EndpointAddr, hello: &Hello) -> Dial {
    let connect = async {
        let connection = endpoint
            .connect(controller, protocol::ALPN)
            .await
            .map_err(|e| e.to_string())?;
        let (mut send, recv) = connection.open_bi().await.map_err(|e| e.to_string())?;
        protocol::write_frame(&mut send, &NodeMessage::Hello(hello.clone()))
            .await
            .map_err(|e| e.to_string())?;
        Ok::<_, String>((connection, send, recv))
    };
    tokio::select! {
        result = timeout(CONNECT_TIMEOUT, connect) => match result {
            Ok(Ok((connection, send, recv))) => Dial::Connected(connection, send, recv),
            Ok(Err(e)) => Dial::Unreachable(e),
            Err(_) => Dial::Unreachable("timed out".into()),
        },
        reason = relay_denial(endpoint) => Dial::Denied(reason),
    }
}

/// 等控制面对 `Hello` 的应答。连接被关掉时给出关闭码。
async fn read_welcome(
    connection: &iroh::endpoint::Connection,
    recv: &mut RecvStream,
) -> Result<(i64, Vec<String>), Option<CloseCode>> {
    let frame = tokio::select! {
        frame = timeout(REPLY_TIMEOUT, protocol::read_frame::<_, ControllerMessage>(recv)) => frame,
        reason = connection.closed() => return Err(close_code(&reason)),
    };
    match frame {
        Ok(Ok(Some(ControllerMessage::Welcome { node_id, relays }))) => Ok((node_id, relays)),
        Ok(Ok(Some(_))) => Err(Some(CloseCode::Protocol)),
        _ => Err(connection.close_reason().as_ref().and_then(close_code)),
    }
}

fn unreachable_message(relays: &[String]) -> String {
    format!(
        "连不上控制面的 relay {}：控制面需要一个本机能访问的 TCP 端口，见部署说明",
        relays.join(", ")
    )
}

fn denial_message(reason: &str) -> String {
    if reason.contains(DENY_TOKEN_INVALID) {
        "控制面拒绝了这张票据：已被使用、已过期或已作废，请在控制面重新生成".into()
    } else if reason.contains(DENY_REVOKED) {
        "这台节点已被控制面移除".into()
    } else if reason.contains(DENY_UNKNOWN) {
        "控制面不认识这台节点的密钥（节点已被移除，或控制面的数据被重置）".into()
    } else {
        format!("控制面的 relay 拒绝了连接：{reason}")
    }
}

/// `biliup node join <票据>`：生成节点密钥，向控制面出示票据里的秘密，拿到节点 id 后写 `data/node.json` 并退出。
pub async fn join(ticket: &str, allow_hooks: bool, node_file: &Path) -> AppResult<NodeFile> {
    let ticket = JoinTicket::decode_string(ticket.trim())
        .map_err(|e| Report::new(AppError::Custom(format!("票据无效：{e}"))))?;
    if node_file.exists() {
        bail!(AppError::Custom(format!(
            "本机已经加入了控制面（{} 已存在）。要换控制面，先执行 `biliup node leave`",
            node_file.display()
        )));
    }
    if ticket.expires_at <= now_ms() {
        bail!(AppError::Custom(
            "票据已过期，请在控制面重新生成".to_string()
        ));
    }
    let relays: Vec<RelayUrl> = ticket
        .relays
        .iter()
        .filter_map(|relay| relay.parse().ok())
        .collect();
    if relays.is_empty() {
        bail!(AppError::Custom("票据里没有可用的 relay 地址".into()));
    }
    let relays = pick_relay_or_first(&relays).await;

    let secret = SecretKey::generate();
    let endpoint = bind_endpoint(
        secret.clone(),
        relay_map(&relays, Some(&ticket.token)),
        false,
    )
    .await
    .attach("could not bind the fleet node endpoint")?;
    let hello = Hello {
        join: Some(JoinProof {
            token: ticket.token.clone(),
            secret: hex(&ticket.secret),
        }),
        ..hello(allow_hooks)
    };
    info!(controller = %ticket.controller.fmt_short(), relays = ?ticket.relays, "joining fleet controller");
    let result = async {
        let (connection, _send, mut recv) =
            match dial(&endpoint, controller_addr(ticket.controller, &relays), &hello).await {
                Dial::Connected(connection, send, recv) => (connection, send, recv),
                Dial::Denied(reason) => bail!(AppError::Custom(denial_message(&reason))),
                Dial::Unreachable(e) => {
                    debug!(error = %e, relay_connected = relay_connected(&endpoint), "join dial failed");
                    bail!(AppError::Custom(unreachable_message(&ticket.relays)))
                }
            };
        let reply = read_welcome(&connection, &mut recv).await;
        let joined_via = &relays;
        let outcome = match reply {
            Ok((node_id, relays)) => {
                let file = NodeFile::new(
                    ticket.controller,
                    saved_relays(joined_via, relays, &ticket.relays),
                    node_id,
                    &secret,
                    allow_hooks,
                );
                file.save(node_file).map(|()| file)
            }
            Err(Some(CloseCode::Unauthorized)) => Err(Report::new(AppError::Custom(
                "控制面拒绝了这张票据：已被使用、已过期或已作废，请在控制面重新生成".into(),
            ))),
            Err(Some(CloseCode::Revoked)) => Err(Report::new(AppError::Custom(
                "控制面拒绝加入：这把密钥已被移除".into(),
            ))),
            Err(code) => Err(Report::new(AppError::Custom(format!(
                "控制面没有完成加入（{}）",
                code.map_or("连接中断", CloseCode::as_str)
            )))),
        };
        close_with(&connection, CloseCode::Normal);
        outcome
    }
    .await;
    endpoint.close().await;
    result
}

/// `biliup node leave`：通知控制面把自己移出节点表，然后删掉本地凭据。
/// 控制面不可达时只删本地凭据，并提示去控制面手动移除。
pub async fn leave(node_file: &Path) -> AppResult<bool> {
    let file = NodeFile::load(node_file)?;
    let relays = pick_relay_or_first(&file.relay_urls()).await;
    let endpoint = bind_endpoint(file.secret()?, relay_map(&relays, None), false)
        .await
        .attach("could not bind the fleet node endpoint")?;
    let hello = hello(file.allow_hooks);
    let notified = match dial(
        &endpoint,
        controller_addr(file.controller_id()?, &relays),
        &hello,
    )
    .await
    {
        Dial::Connected(connection, mut send, mut recv) => {
            let acknowledged = match read_welcome(&connection, &mut recv).await {
                Ok(_) => {
                    let sent = protocol::write_frame(&mut send, &NodeMessage::Leave)
                        .await
                        .is_ok();
                    sent && timeout(REPLY_TIMEOUT, connection.closed()).await.is_ok()
                }
                // 已经被移除了，等于离开成功
                Err(Some(CloseCode::Revoked)) => true,
                Err(_) => false,
            };
            close_with(&connection, CloseCode::Normal);
            acknowledged
        }
        Dial::Denied(reason) => reason.contains(DENY_REVOKED),
        Dial::Unreachable(e) => {
            debug!(error = %e, "leave dial failed");
            false
        }
    };
    endpoint.close().await;
    std::fs::remove_file(node_file)
        .change_context(AppError::Unknown)
        .attach_with(|| format!("could not remove {}", node_file.display()))?;
    // 托管的房间与模板留在本机库里，从此是本地的
    reconcile::forget(&reconcile::state_path(node_file));
    ha_agent::forget(&ha_agent::state_path(node_file));
    if let Some(dir) = node_file.parent() {
        PairFile::forget(&outbox::path_in(dir));
    }
    Ok(notified)
}

/// `biliup node status`：只读本地 `data/node.json`，不连控制面（免得顶掉正在运行的节点代理）。
pub fn status(node_file: &Path) -> AppResult<Option<serde_json::Value>> {
    if !node_file.exists() {
        return Ok(None);
    }
    let file = NodeFile::load(node_file)?;
    Ok(Some(serde_json::json!({
        "node_id": file.node_id,
        "endpoint_id": file.secret()?.public().to_string(),
        "controller": file.controller,
        "relays": file.relays,
        "allow_hooks": file.allow_hooks,
        "joined_at": file.joined_at,
    })))
}

/// `biliup server` 里的节点代理：按 `data/node.json` 连控制面，每 10 s 发一次心跳，断了就退避重连。
pub struct NodeAgent {
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl NodeAgent {
    pub async fn start(
        node_file: PathBuf,
        services: ServiceRegister,
        managed: ManagedHandle,
        revoked: RevokedHandle,
    ) -> AppResult<Self> {
        Self::start_with_heartbeat(node_file, services, managed, revoked, HEARTBEAT_INTERVAL).await
    }

    async fn start_with_heartbeat(
        node_file: PathBuf,
        services: ServiceRegister,
        managed: ManagedHandle,
        revoked: RevokedHandle,
        heartbeat_interval: Duration,
    ) -> AppResult<Self> {
        let file = NodeFile::load(&node_file)?;
        // relay 在每次连接前现挑（见 `pick_relay`），启动时不等探测
        let endpoint = bind_endpoint(file.secret()?, RelayMap::empty(), false)
            .await
            .attach("could not bind the fleet node endpoint")?;
        info!(
            node = file.node_id,
            endpoint_id = %endpoint.id(),
            controller = %file.controller_id()?.fmt_short(),
            "fleet node agent started"
        );
        let reconciler = Reconciler::resume(
            reconcile::state_path(&node_file),
            &file.controller,
            controller_label(&file),
            file.allow_hooks,
            file.local,
            services.clone(),
            managed,
        )
        .await;
        let (stop, stopped) = watch::channel(false);
        let task = tokio::spawn(run_agent(
            endpoint,
            node_file,
            file,
            services,
            reconciler,
            revoked,
            stopped,
            heartbeat_interval,
        ));
        Ok(NodeAgent { stop, task })
    }

    /// 在停录制调度之前调用（REC-23）：对账做到一半时等它做完，免得调度先停、对账还在往里加房间
    pub async fn shutdown(mut self) {
        let _ = self.stop.send(true);
        if timeout(SHUTDOWN_WAIT, &mut self.task).await.is_err() {
            warn!("fleet node agent is still applying the desired state, waiting for it");
            if timeout(SHUTDOWN_GRACE, &mut self.task).await.is_err() {
                self.task.abort();
                let _ = self.task.await;
            }
        }
    }

    /// 节点代理已经停了（被移除、凭据被删或收到了停止信号）
    pub fn is_finished(&self) -> bool {
        self.task.is_finished()
    }
}

enum Outcome {
    /// 连上过，之后断开
    Dropped,
    /// 没连上
    Failed,
    Superseded,
    /// 被控制面移除（`revoked`）：不再重连，托管的主播转本地并暂停
    Revoked(String),
    /// 密钥不被承认（控制面不认识它，例如数据被重置）：不再重连，托管的主播转本地接着录
    Rejected(String),
    Stopped,
}

#[allow(clippy::too_many_arguments)]
async fn run_agent(
    endpoint: Endpoint,
    node_file: PathBuf,
    mut file: NodeFile,
    services: ServiceRegister,
    mut reconciler: Reconciler,
    revoked: RevokedHandle,
    mut stopped: watch::Receiver<bool>,
    heartbeat_interval: Duration,
) {
    // 在代理的整个生命周期里持有：断线期间的事件留在通道里，重连后接着发
    let mut events = events::subscribe();
    let mut ha = NodeHa::resume(
        &node_file,
        &file.controller,
        file.local,
        services.clone(),
        reconciler.state(),
    )
    .await;
    ha.resume_pair().await;
    let ha = Arc::new(tokio::sync::RwLock::new(ha));
    let mut backoff = BACKOFF_MIN;
    let mut relays = Vec::new();
    loop {
        if *stopped.borrow() {
            break;
        }
        if !node_file.exists() {
            info!("{} removed, fleet node agent stops", node_file.display());
            reconciler.release();
            break;
        }
        let (outcome, returned_reconciler) = session(
            &endpoint,
            &mut relays,
            &node_file,
            &mut file,
            &services,
            reconciler,
            &mut stopped,
            &mut events,
            &ha,
            heartbeat_interval,
        )
        .await;
        reconciler = returned_reconciler;
        ha.read().await.link_down();
        let rejoin = if file.local {
            "要再用请到「节点」页重新启用本机节点"
        } else {
            "重新加入请先执行 `biliup node leave`，再用新票据 join"
        };
        let wait = match outcome {
            Outcome::Stopped => break,
            // 「本机」节点是在节点页上主动关闭的，房间已先交出；没交出的由 LocalNode::retire 收尾
            Outcome::Revoked(_) if file.local && node_file.exists() => {
                let paused = reconciler.release_revoked(&revoked).await;
                if paused > 0 {
                    warn!(
                        paused,
                        "「本机」节点已关闭，没能在关闭前交出的房间已转为本地直播间并暂停，确认后在「直播管理」手动恢复"
                    );
                } else {
                    info!("「本机」节点已关闭，节点代理停止");
                }
                break;
            }
            // `biliup node leave` 先让控制面移除自己再删 node.json，这期间重连会被当成吊销：那是主动离开，照常录
            Outcome::Revoked(message) if node_file.exists() => {
                ha.write().await.forget_pair();
                let paused = reconciler.release_revoked(&revoked).await;
                if paused > 0 {
                    error!(
                        "{message}；节点代理停止重连。控制面分派的 {paused} 个房间已转为本机房间并暂停：控制面可能已把它们改派给别的节点，接着录会重复录制、重复投稿。确认后在本机「直播管理」手动恢复。{rejoin}"
                    );
                } else {
                    error!("{message}；节点代理停止重连。{rejoin}");
                }
                break;
            }
            Outcome::Revoked(message) | Outcome::Rejected(message) => {
                ha.write().await.forget_pair();
                error!("{message}；节点代理停止重连，控制面分派的房间转为本机房间继续录。{rejoin}");
                reconciler.release();
                break;
            }
            Outcome::Superseded => {
                warn!("另一个进程用同一把节点密钥连上了控制面，{SUPERSEDED_WAIT:?} 后再试");
                backoff = BACKOFF_MIN;
                SUPERSEDED_WAIT
            }
            Outcome::Dropped => {
                backoff = BACKOFF_MIN;
                BACKOFF_MIN
            }
            Outcome::Failed => {
                let wait = backoff;
                let max = {
                    let guard = ha.read().await;
                    if guard.is_standby() || guard.is_primary() {
                        STANDBY_BACKOFF_MAX
                    } else {
                        BACKOFF_MAX
                    }
                };
                backoff = (backoff * 2).min(max);
                wait
            }
        };
        debug!(?wait, "fleet node reconnecting");
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = stopped.changed() => break,
        }
    }
    ha.write().await.shutdown().await;
    endpoint.close().await;
}

struct ReconcileSlot {
    pending: std::sync::Mutex<Option<super::protocol::DesiredState>>,
    notify: tokio::sync::Notify,
    closed: std::sync::atomic::AtomicBool,
}

impl ReconcileSlot {
    fn new() -> Self {
        Self {
            pending: std::sync::Mutex::new(None),
            notify: tokio::sync::Notify::new(),
            closed: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// 放入最新一份期望状态；尚未开始落地的中间快照自动合并覆盖，保留待停源房间列表。
    fn push(&self, mut desired: super::protocol::DesiredState) {
        let mut slot = self.pending.lock().unwrap();
        if self.closed.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        if let Some(older) = slot.take() {
            let mut merged = older.source_stops;
            for (id, url) in desired.source_stops {
                if !merged.iter().any(|(existing, _)| *existing == id) {
                    merged.push((id, url));
                }
            }
            desired.source_stops = merged;
        }
        *slot = Some(desired);
        drop(slot);
        self.notify.notify_one();
    }

    fn close(&self) {
        self.closed
            .store(true, std::sync::atomic::Ordering::Release);
        self.pending.lock().unwrap().take();
        self.notify.notify_waiters();
    }
}

async fn reconcile_worker(
    slot: Arc<ReconcileSlot>,
    services: ServiceRegister,
    mut reconciler: Reconciler,
    ha: Arc<tokio::sync::RwLock<NodeHa>>,
    link: Link,
    drain_tx: mpsc::Sender<tokio::sync::oneshot::Sender<bool>>,
    state_tx: watch::Sender<reconcile::FleetState>,
) -> Reconciler {
    loop {
        let notified = slot.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let desired = slot.pending.lock().unwrap().take();
        let Some(mut desired) = desired else {
            if slot.closed.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            notified.await;
            continue;
        };
        if slot.closed.load(std::sync::atomic::Ordering::Acquire) {
            break;
        }
        for (id, url) in std::mem::take(&mut desired.source_stops) {
            if !reconciler.state().rooms.values().any(|r| r.local_id == id)
                && let Err(e) = crate::server::services::streamers::set_monitor_pause(
                    &services.managers,
                    id,
                    Some(&url),
                    Some(true),
                )
                .await
            {
                warn!(error = ?e, "could not stop source monitor");
            }
        }
        {
            let mut guard = ha.write().await;
            if slot.closed.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            guard.pair(&desired, &link).await;
            if let Some(report) = guard
                .assign(desired.ha.clone(), &desired.rooms, &link)
                .await
            {
                link.ha(report);
            }
        }
        // 同步队列与备机的上报先于落地房间进入发送队列，严格排在 Ack 之前
        if !flush_node_link(&drain_tx).await {
            break;
        }
        let ack = {
            let guard = ha.read().await;
            guard.reconcile(desired, &mut reconciler).await
        };
        {
            let mut guard = ha.write().await;
            guard.set_rooms(reconciler.state());
        }
        let _ = state_tx.send(reconciler.state().clone());
        if let Link::Node(tx) = &link {
            let _ = tx.send(NodeMessage::Ack(ack));
        }
    }
    reconciler
}

#[allow(clippy::too_many_arguments)]
async fn session(
    endpoint: &Endpoint,
    relays: &mut Vec<RelayUrl>,
    node_file: &Path,
    file: &mut NodeFile,
    services: &ServiceRegister,
    reconciler: Reconciler,
    stopped: &mut watch::Receiver<bool>,
    events: &mut broadcast::Receiver<Event>,
    ha: &Arc<tokio::sync::RwLock<NodeHa>>,
    heartbeat_interval: Duration,
) -> (Outcome, Reconciler) {
    let Ok(controller) = file.controller_id() else {
        return (
            Outcome::Rejected("node.json 里的控制面 id 无效".into()),
            reconciler,
        );
    };
    let mut reported_accounts = accounts::public(&accounts::scan(&services.pool).await);
    let hello = Hello {
        accounts: reported_accounts.clone(),
        tools: Some(tools().await),
        rooms: reconciler.held(),
        state_version: reconciler.state_version(),
        ..hello(file.allow_hooks)
    };
    let connect = async {
        let listed = file.relay_urls();
        // 都连不上（断网、控制面在重启）时沿用上次挑中的，别把所有别名都塞回去
        let picked = match pick_relay(&listed).await {
            Some(url) => vec![url],
            None if relays.is_empty() => listed.first().cloned().into_iter().collect(),
            None => relays.clone(),
        };
        use_relays(endpoint, relays, picked).await;
        dial(endpoint, controller_addr(controller, relays), &hello).await
    };
    let dialed = tokio::select! {
        dialed = connect => dialed,
        _ = stopped.changed() => return (Outcome::Stopped, reconciler),
    };
    let (connection, mut send, mut recv) = match dialed {
        Dial::Connected(connection, send, recv) => (connection, send, recv),
        Dial::Denied(reason) => {
            let message = denial_message(&reason);
            if reason.contains(DENY_REVOKED) {
                return (Outcome::Revoked(message), reconciler);
            }
            if reason.contains(DENY_UNKNOWN) {
                return (Outcome::Rejected(message), reconciler);
            }
            warn!("{message}");
            return (Outcome::Failed, reconciler);
        }
        Dial::Unreachable(e) => {
            warn!(error = %e, "{}", unreachable_message(&file.relays));
            return (Outcome::Failed, reconciler);
        }
    };
    let connected = relays.clone();
    match read_welcome(&connection, &mut recv).await {
        Ok((node_id, relays)) => {
            info!(node = node_id, "connected to fleet controller");
            update_relays(node_file, file, &connected, relays);
        }
        Err(code) => return (closed_outcome(code, false), reconciler),
    }

    // 这条连接上的场次消息、同步消息与后台对账 Ack；连接断了随它一起丢，重连后先发同步队列、再发 `StandbyReport`
    let (link_frames, frames) = mpsc::unbounded_channel();
    let link = Link::Node(link_frames);
    let outbox = SharedNodeOutbox::new(SESSION_OUTBOX_CAPACITY);
    let (drain_tx, drain_rx) = mpsc::channel(4);
    let pump_outbox = outbox.clone();
    let link_pump = pump_node_link(frames, drain_rx, pump_outbox);
    let writer_outbox = outbox.clone();
    let wire_writer = async {
        loop {
            match writer_outbox.pop().await {
                Ok(Some(message)) => {
                    if let Err(e) = protocol::write_frame(&mut send, &message).await {
                        debug!(error = %e, "fleet write frame failed");
                        return Err(NodeWriteExit::Io);
                    }
                }
                Ok(None) => return Ok(()),
                Err(()) => return Err(NodeWriteExit::Overflow),
            }
        }
    };
    let (state_tx, state_rx) = watch::channel(reconciler.state().clone());
    let slot = Arc::new(ReconcileSlot::new());
    let worker = tokio::spawn(reconcile_worker(
        slot.clone(),
        services.clone(),
        reconciler,
        ha.clone(),
        link.clone(),
        drain_tx,
        state_tx,
    ));
    let mut since = None;
    let mut intake: Option<Vec<super::intake::Ticket>> = None;
    let mut ticker = tokio::time::interval(heartbeat_interval);
    // 读帧不能在 `select!` 里每轮重建：别的分支先就绪时，读了一半的长度或正文随它丢掉，之后的字节就对不上帧边界了
    let mut reading = Box::pin(next_frame(recv));
    let session_loop = async {
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    if let Some(tickets) = &intake {
                        let current_state = state_rx.borrow().clone();
                        match super::intake::report(services, &current_state, tickets).await {
                            Ok(messages) => {
                                for msg in messages {
                                    if outbox.enqueue(NodeMessage::Intake(msg)).is_err() {
                                        close_with(&connection, CloseCode::Normal);
                                        return Outcome::Dropped;
                                    }
                                }
                            }
                            Err(e) => warn!(error = ?e, "could not offer standalone rooms"),
                        }
                    }
                    let mut heartbeat = heartbeat(services, &mut since).await;
                    let current = accounts::public(&accounts::scan(&services.pool).await);
                    if current != reported_accounts {
                        heartbeat.accounts = Some(current.clone());
                        reported_accounts = current;
                    }
                    if outbox.enqueue(NodeMessage::Heartbeat(heartbeat)).is_err() {
                        close_with(&connection, CloseCode::Normal);
                        return Outcome::Dropped;
                    }
                }
                (rest, frame) = &mut reading => {
                    reading.set(next_frame(rest));
                    match frame {
                        Ok(Some(ControllerMessage::Relays { relays })) => {
                            update_relays(node_file, file, &connected, relays)
                        }
                        Ok(Some(ControllerMessage::DesiredState(mut desired))) => {
                            intake = desired.intake.take();
                            slot.push(desired);
                        }
                        Ok(Some(ControllerMessage::Welcome { .. })) => {}
                        Ok(Some(ControllerMessage::Ha(message))) => ha.read().await.message(message),
                        Ok(Some(ControllerMessage::Pair(message))) => {
                            ha.read().await.pair_message(message, &link).await
                        }
                        Ok(None) | Err(_) => {
                            let reason = connection.closed().await;
                            return closed_outcome(close_code(&reason), true);
                        }
                    }
                }
                Some(event) = next_event(events) => {
                    if outbox.enqueue(NodeMessage::Event(event)).is_err() {
                        close_with(&connection, CloseCode::Normal);
                        return Outcome::Dropped;
                    }
                }
                reason = connection.closed() => return closed_outcome(close_code(&reason), true),
                _ = stopped.changed() => {
                    close_with(&connection, CloseCode::Normal);
                    return Outcome::Stopped;
                }
            }
        }
    };
    let outcome = tokio::select! {
        outcome = session_loop => outcome,
        res = link_pump => match res {
            Err(()) => {
                warn!("fleet node outbox overflowed, disconnecting to resync");
                close_with(&connection, CloseCode::Normal);
                Outcome::Dropped
            }
            Ok(()) => {
                let reason = connection.closed().await;
                closed_outcome(close_code(&reason), true)
            }
        },
        res = wire_writer => match res {
            Err(NodeWriteExit::Overflow) => {
                warn!("fleet node outbox overflowed, disconnecting to resync");
                close_with(&connection, CloseCode::Normal);
                Outcome::Dropped
            }
            _ => {
                let reason = connection.closed().await;
                closed_outcome(close_code(&reason), true)
            }
        },
    };
    slot.close();
    ha.read().await.link_down();
    let reconciler = match worker.await {
        Ok(reconciler) => reconciler,
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        Err(_) => unreachable!("reconcile worker is never aborted inside session"),
    };
    (outcome, reconciler)
}

/// 读控制面的下一帧，读取端一起交回，接着读下一帧
async fn next_frame(
    mut recv: RecvStream,
) -> (
    RecvStream,
    Result<Option<ControllerMessage>, protocol::FrameError>,
) {
    let frame = protocol::read_frame(&mut recv).await;
    (recv, frame)
}

/// 下一条要上报的事件；攒得太多被挤掉的记一笔跳过
async fn next_event(events: &mut broadcast::Receiver<Event>) -> Option<Event> {
    loop {
        match events.recv().await {
            Ok(event) => return Some(event),
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                warn!(
                    skipped,
                    "fleet events dropped while the controller was unreachable"
                );
            }
            Err(broadcast::error::RecvError::Closed) => return None,
        }
    }
}

fn closed_outcome(code: Option<CloseCode>, was_connected: bool) -> Outcome {
    match code {
        Some(CloseCode::Revoked) => Outcome::Revoked("这台节点已被控制面移除".into()),
        Some(CloseCode::Unauthorized) => Outcome::Rejected(
            "控制面不认识这台节点的密钥（节点已被移除，或控制面的数据被重置）".into(),
        ),
        Some(CloseCode::Superseded) => Outcome::Superseded,
        Some(CloseCode::Protocol) => {
            warn!("控制面以 protocol 关闭了连接：两端版本可能不兼容，请升级到同一版本");
            Outcome::Failed
        }
        _ if was_connected => Outcome::Dropped,
        _ => Outcome::Failed,
    }
}

fn update_relays(
    node_file: &Path,
    file: &mut NodeFile,
    connected: &[RelayUrl],
    welcome: Vec<String>,
) {
    if welcome.is_empty() {
        return;
    }
    let relays = saved_relays(connected, welcome, &[]);
    if relays == file.relays {
        return;
    }
    info!(?relays, "fleet controller relays changed");
    file.relays = relays;
    if let Err(e) = file.save(node_file) {
        warn!(error = ?e, "could not update {}", node_file.display());
    }
}

fn status_name(status: &WorkerStatus) -> &'static str {
    match status {
        WorkerStatus::Working(_) => "Working",
        WorkerStatus::Pending => "Pending",
        WorkerStatus::Idle => "Idle",
        WorkerStatus::Pause => "Pause",
    }
}

const SESSION_OUTBOX_CAPACITY: usize = 256;
const NTP_STEP_BACK_MS: i64 = 30 * 1000;

enum NodeWriteExit {
    Io,
    Overflow,
}

struct NodeOutboxState {
    entries: std::collections::VecDeque<NodeMessage>,
    capacity: usize,
    closed: bool,
    overflowed: bool,
}

#[derive(Clone)]
struct SharedNodeOutbox {
    state: Arc<std::sync::Mutex<NodeOutboxState>>,
    notify: Arc<tokio::sync::Notify>,
}

impl SharedNodeOutbox {
    fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            state: Arc::new(std::sync::Mutex::new(NodeOutboxState {
                entries: std::collections::VecDeque::with_capacity(cap.min(64)),
                capacity: cap,
                closed: false,
                overflowed: false,
            })),
            notify: Arc::new(tokio::sync::Notify::new()),
        }
    }

    fn enqueue(&self, message: NodeMessage) -> Result<(), ()> {
        let mut guard = self.state.lock().unwrap();
        if guard.closed || guard.overflowed {
            return Err(());
        }
        match message {
            NodeMessage::Heartbeat(hb) => {
                if let Some(slot) = guard.entries.iter_mut().find_map(|item| match item {
                    NodeMessage::Heartbeat(existing) => Some(existing),
                    _ => None,
                }) {
                    *slot = hb;
                    return Ok(());
                }
                if guard.entries.len() >= guard.capacity {
                    guard.overflowed = true;
                    drop(guard);
                    self.notify.notify_waiters();
                    return Err(());
                }
                guard.entries.push_back(NodeMessage::Heartbeat(hb));
            }
            NodeMessage::Ha(super::ha::wire::HaMessage::UploadProgress {
                key,
                room,
                bytes,
                at,
            }) => {
                if let Some(slot) = guard.entries.iter_mut().find(|item| {
                    matches!(
                        item,
                        NodeMessage::Ha(super::ha::wire::HaMessage::UploadProgress {
                            key: existing_key,
                            ..
                        }) if *existing_key == key
                    )
                }) {
                    *slot = NodeMessage::Ha(super::ha::wire::HaMessage::UploadProgress {
                        key,
                        room,
                        bytes,
                        at,
                    });
                    return Ok(());
                }
                if guard.entries.len() >= guard.capacity {
                    guard.overflowed = true;
                    drop(guard);
                    self.notify.notify_waiters();
                    return Err(());
                }
                guard.entries.push_back(NodeMessage::Ha(
                    super::ha::wire::HaMessage::UploadProgress {
                        key,
                        room,
                        bytes,
                        at,
                    },
                ));
            }
            other => {
                if guard.entries.len() >= guard.capacity {
                    guard.overflowed = true;
                    drop(guard);
                    self.notify.notify_waiters();
                    return Err(());
                }
                guard.entries.push_back(other);
            }
        }
        drop(guard);
        self.notify.notify_one();
        Ok(())
    }

    async fn pop(&self) -> Result<Option<NodeMessage>, ()> {
        loop {
            let notified = self.notify.notified();
            {
                let mut guard = self.state.lock().unwrap();
                if guard.overflowed {
                    return Err(());
                }
                if let Some(msg) = guard.entries.pop_front() {
                    return Ok(Some(msg));
                }
                if guard.closed {
                    return Ok(None);
                }
            }
            notified.await;
        }
    }
}

async fn pump_node_link(
    mut frames: mpsc::UnboundedReceiver<NodeMessage>,
    mut barriers: mpsc::Receiver<tokio::sync::oneshot::Sender<bool>>,
    outbox: SharedNodeOutbox,
) -> Result<(), ()> {
    loop {
        tokio::select! {
            biased;
            Some(done) = barriers.recv() => {
                let mut ok = true;
                while let Ok(frame) = frames.try_recv() {
                    if outbox.enqueue(frame).is_err() {
                        ok = false;
                        break;
                    }
                }
                let _ = done.send(ok);
                if !ok {
                    return Err(());
                }
            }
            incoming = frames.recv() => {
                match incoming {
                    Some(frame) => {
                        outbox.enqueue(frame)?;
                        while let Ok(more) = frames.try_recv() {
                            outbox.enqueue(more)?;
                        }
                    }
                    None => return Ok(()),
                }
            }
        }
    }
}

async fn flush_node_link(barriers: &mpsc::Sender<tokio::sync::oneshot::Sender<bool>>) -> bool {
    let (done, wait) = tokio::sync::oneshot::channel();
    if barriers.send(done).await.is_err() {
        return false;
    }
    wait.await.unwrap_or(false)
}

async fn heartbeat(services: &ServiceRegister, since: &mut Option<i64>) -> Heartbeat {
    let mut stats = services.system.snapshot(*since);
    if let Some(prev) = *since
        && stats.ts > 0
        && stats.ts < prev.saturating_sub(NTP_STEP_BACK_MS)
    {
        *since = None;
        stats = services.system.snapshot(None);
    }
    if let Some(last) = stats.samples.last() {
        *since = Some(last.ts);
    }
    let managers = &services.managers;
    let workers = managers.get_rooms().await;
    let mut recording = 0;
    let rooms = workers
        .iter()
        .map(|worker| {
            let downloader = worker.downloader_status.read().unwrap();
            if matches!(*downloader, WorkerStatus::Working(_)) {
                recording += 1;
            }
            let mut room = serde_json::json!({
                "downloader_status": status_name(&downloader),
                "uploader_status": status_name(&worker.uploader_status.read().unwrap()),
                "live_streamer": worker.live_streamer,
                "upload_streamer": worker.upload_streamer,
            });
            redact::streamer_hooks(&mut room["live_streamer"]);
            redact::upload_template(&mut room["upload_streamer"]);
            room
        })
        .collect();
    Heartbeat {
        stats,
        pools: Pools {
            download: PoolUsage {
                capacity: managers.download_pool_size(),
                occupied: managers.download_pool_occupied(),
            },
            upload: PoolUsage {
                capacity: managers.upload_pool_size(),
                occupied: managers.upload_pool_occupied(),
            },
        },
        rooms,
        recording,
        accounts: None,
        min_free_space: services
            .config
            .read()
            .unwrap()
            .min_free_space
            .filter(|bytes| *bytes > 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_relay_used_to_join_is_kept_first() {
        let via: Vec<RelayUrl> = vec!["http://nas.example:19160".parse().unwrap()];
        let welcome = vec![
            "http://172.17.0.2:19160/".to_string(),
            "http://nas.example:19160/".to_string(),
        ];
        assert_eq!(
            saved_relays(&via, welcome, &[]),
            ["http://nas.example:19160/", "http://172.17.0.2:19160/"]
        );
        let ticket = ["http://10.0.0.5:19160/".to_string()];
        assert_eq!(
            saved_relays(&via, Vec::new(), &ticket),
            ["http://nas.example:19160/", "http://10.0.0.5:19160/"]
        );
    }

    #[test]
    fn reconnecting_through_a_candidate_address_keeps_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node.json");
        let mut file = NodeFile {
            relays: vec![
                "http://nas.example:19160/".into(),
                "http://192.168.1.2:19160/".into(),
            ],
            ..sample()
        };
        file.save(&path).unwrap();
        let via: Vec<RelayUrl> = vec!["http://nas.example:19160".parse().unwrap()];
        update_relays(
            &path,
            &mut file,
            &via,
            vec!["http://192.168.1.2:19160/".into()],
        );
        let expected = ["http://nas.example:19160/", "http://192.168.1.2:19160/"];
        assert_eq!(file.relays, expected);
        assert_eq!(NodeFile::load(&path).unwrap().relays, expected);

        update_relays(&path, &mut file, &via, Vec::new());
        assert_eq!(file.relays, expected);
    }

    fn sample() -> NodeFile {
        NodeFile::new(
            SecretKey::generate().public(),
            vec!["http://192.168.1.2:19160/".into()],
            3,
            &SecretKey::generate(),
            false,
        )
    }

    #[test]
    fn node_file_round_trips_with_owner_only_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data/node.json");
        let file = sample();
        file.save(&path).unwrap();
        let loaded = NodeFile::load(&path).unwrap();
        assert_eq!(loaded.secret_key, file.secret_key);
        assert_eq!(loaded.node_id, 3);
        assert!(!path.with_extension("json.tmp").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn only_the_local_node_file_carries_the_local_flag() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node.json");
        let file = sample();
        file.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("\"local\""), "{text}");
        assert!(!NodeFile::load(&path).unwrap().local);
        assert_eq!(controller_label(&file), "192.168.1.2");

        let local = NodeFile {
            local: true,
            ..sample()
        };
        local.save(&path).unwrap();
        assert!(NodeFile::load(&path).unwrap().local);
        assert_eq!(controller_label(&local), "本机");
    }

    #[test]
    fn debug_and_status_never_show_the_private_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node.json");
        let file = sample();
        file.save(&path).unwrap();
        assert!(!format!("{file:?}").contains(&file.secret_key));
        let shown = status(&path).unwrap().unwrap().to_string();
        assert!(!shown.contains(&file.secret_key));
        assert!(shown.contains(&file.secret().unwrap().public().to_string()));
        assert!(status(&dir.path().join("missing.json")).unwrap().is_none());
    }

    #[test]
    fn close_codes_decide_whether_to_reconnect() {
        assert!(matches!(
            closed_outcome(Some(CloseCode::Revoked), true),
            Outcome::Revoked(_)
        ));
        assert!(matches!(
            closed_outcome(Some(CloseCode::Revoked), false),
            Outcome::Revoked(_)
        ));
        assert!(matches!(
            closed_outcome(Some(CloseCode::Unauthorized), true),
            Outcome::Rejected(_)
        ));
        assert!(matches!(
            closed_outcome(Some(CloseCode::Superseded), true),
            Outcome::Superseded
        ));
        assert!(matches!(closed_outcome(None, true), Outcome::Dropped));
        assert!(matches!(closed_outcome(None, false), Outcome::Failed));
        assert!(matches!(
            closed_outcome(Some(CloseCode::Normal), true),
            Outcome::Dropped
        ));
    }

    #[tokio::test]
    async fn one_reachable_relay_is_picked_in_ticket_order() {
        let live = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = |listener: &tokio::net::TcpListener| -> RelayUrl {
            format!("http://{}/", listener.local_addr().unwrap())
                .parse()
                .unwrap()
        };
        let (live_url, other_url, closed_url) = (url(&live), url(&other), url(&closed));
        drop(closed);

        let picked = pick_relay(&[closed_url.clone(), live_url.clone(), other_url.clone()]).await;
        assert_eq!(picked.as_ref(), Some(&live_url));
        let picked = pick_relay(&[other_url.clone(), live_url.clone()]).await;
        assert_eq!(picked.as_ref(), Some(&other_url));
        let unreachable = [closed_url.clone(), other_url.clone()];
        drop(other);
        assert_eq!(pick_relay(&unreachable).await, None);
        assert_eq!(pick_relay_or_first(&unreachable).await, unreachable[..1]);
        // 只有一个地址时不探测
        assert_eq!(
            pick_relay(std::slice::from_ref(&closed_url)).await,
            Some(closed_url)
        );
    }

    #[test]
    fn relay_denials_map_to_actionable_messages() {
        assert!(denial_message(DENY_TOKEN_INVALID).contains("重新生成"));
        assert!(denial_message(DENY_REVOKED).contains("移除"));
        assert!(
            unreachable_message(&["http://10.0.0.2:19160/".into()])
                .starts_with("连不上控制面的 relay http://10.0.0.2:19160/")
        );
    }

    #[test]
    fn reconcile_slot_coalesces_intermediate_versions_and_preserves_source_stops() {
        use super::super::protocol::DesiredState;

        let slot = ReconcileSlot::new();
        slot.push(DesiredState {
            version: 10,
            source_stops: vec![(1, "https://stuck.example/1".into())],
            ..DesiredState::default()
        });
        slot.push(DesiredState {
            version: 11,
            source_stops: vec![
                (1, "https://stuck.example/1".into()),
                (2, "https://stuck.example/2".into()),
            ],
            ..DesiredState::default()
        });
        slot.push(DesiredState {
            version: 12,
            source_stops: vec![(3, "https://stuck.example/3".into())],
            ..DesiredState::default()
        });

        let taken = slot.pending.lock().unwrap().take().unwrap();
        assert_eq!(taken.version, 12);
        assert_eq!(
            taken.source_stops,
            vec![
                (1, "https://stuck.example/1".to_string()),
                (2, "https://stuck.example/2".to_string()),
                (3, "https://stuck.example/3".to_string()),
            ]
        );

        slot.close();
        slot.push(DesiredState {
            version: 13,
            ..DesiredState::default()
        });
        assert!(slot.pending.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn slow_reconcile_never_starves_heartbeats_events_or_migration_acks() {
        use crate::server::config::Config;
        use crate::server::core::download_manager::DownloadManager;
        use crate::server::fleet::model::{DesiredRoom, RoomSpec};
        use crate::server::fleet::protocol::DesiredState;
        use crate::server::fleet::relay::{EmbeddedRelay, FleetAccess};
        use crate::server::fleet::revoked::Revoked;
        use crate::server::fleet::{FLEET_MIGRATOR, net, store as fleet_store};
        use crate::server::infrastructure::connection_pool::ConnectionManager;
        use async_trait::async_trait;
        use biliup::downloader::live::{LivePlugin, LiveRequest, LiveResult, LiveStatus};
        use std::sync::RwLock;
        use tracing_subscriber::{EnvFilter, reload};

        struct IdlePlugin;

        #[async_trait]
        impl LivePlugin for IdlePlugin {
            fn name(&self) -> &'static str {
                "stuck"
            }

            fn matches(&self, url: &str) -> bool {
                url.starts_with("https://stuck.example/")
            }

            async fn check_stream(&self, _req: LiveRequest) -> LiveResult<LiveStatus> {
                Ok(LiveStatus::Offline)
            }
        }

        fn desired_room(id: i64, url: &str) -> DesiredRoom {
            DesiredRoom {
                id,
                epoch: 1,
                spec: RoomSpec {
                    url: url.into(),
                    remark: format!("room-{id}"),
                    ..RoomSpec::default()
                },
                template_id: None,
                paused: false,
            }
        }

        let _events_guard = events::test_guard().await;
        let dir = tempfile::tempdir().unwrap();
        let fleet_pool = ConnectionManager::new_pool_with(
            dir.path().join("fleet.sqlite3").to_str().unwrap(),
            &FLEET_MIGRATOR,
        )
        .await
        .unwrap();
        let ctrl_secret = fleet_store::identity(&fleet_pool, now_ms()).await.unwrap();
        let relay = EmbeddedRelay::spawn(
            "127.0.0.1:0".parse().unwrap(),
            FleetAccess::new(ctrl_secret.public(), fleet_pool.clone()),
        )
        .await
        .unwrap();
        let relay_url = net::local_relay_url(relay.addr());
        let ctrl_relays = RelayMap::from_iter([RelayConfig::new(relay_url.clone().into(), None)]);
        let ctrl_endpoint = bind_endpoint(ctrl_secret.clone(), ctrl_relays, true)
            .await
            .unwrap();

        let node_secret = SecretKey::generate();
        let now = now_ms();
        let (token, join_secret) = fleet_store::create_token(&fleet_pool, None, now, now + 60_000)
            .await
            .unwrap();
        let fleet_store::Redeem::Joined(node_row) = fleet_store::redeem_token(
            &fleet_pool,
            &token.id,
            &join_secret,
            &node_secret.public().to_string(),
            "slow-reconcile-node",
            false,
            now,
        )
        .await
        .unwrap() else {
            panic!("join token was not redeemed");
        };

        let node_dir = dir.path().join("node");
        std::fs::create_dir_all(&node_dir).unwrap();
        let node_file = node_dir.join("data/node.json");
        NodeFile::new(
            ctrl_secret.public(),
            vec![relay_url.to_string()],
            node_row.id,
            &node_secret,
            false,
        )
        .save(&node_file)
        .unwrap();

        let node_pool =
            ConnectionManager::new_pool(node_dir.join("data.sqlite3").to_str().unwrap())
                .await
                .unwrap();
        let config = Config::default();
        let managers =
            DownloadManager::new(config.pool1_size, config.pool2_size, node_pool.clone());
        managers.add_plugin(Arc::new(IdlePlugin)).await;
        let (_layer, log_handle) = reload::Layer::new(EnvFilter::new("info"));
        let services = ServiceRegister::new(
            node_pool,
            Arc::new(RwLock::new(config)),
            managers,
            log_handle,
        )
        .await;
        let revoked = Arc::new(Revoked::load(
            node_file.with_file_name("fleet-revoked.json"),
            services.clone(),
        ));

        let hb_interval = Duration::from_millis(60);
        let agent = NodeAgent::start_with_heartbeat(
            node_file,
            services.clone(),
            ManagedHandle::default(),
            revoked,
            hb_interval,
        )
        .await
        .unwrap();

        let connection = timeout(Duration::from_secs(15), async {
            ctrl_endpoint.accept().await.unwrap().await.unwrap()
        })
        .await
        .expect("node did not connect");
        let (mut send, mut recv) = connection.accept_bi().await.unwrap();
        let hello = protocol::read_frame::<_, NodeMessage>(&mut recv)
            .await
            .unwrap();
        assert!(matches!(hello, Some(NodeMessage::Hello(_))), "{hello:?}");
        protocol::write_frame(
            &mut send,
            &ControllerMessage::Welcome {
                node_id: node_row.id,
                relays: Vec::new(),
            },
        )
        .await
        .unwrap();

        // 1) 先下发第 1 版分派房间 1，等 Ack(1)
        protocol::write_frame(
            &mut send,
            &ControllerMessage::DesiredState(DesiredState {
                version: 1,
                rooms: vec![desired_room(1, "https://stuck.example/1")],
                ..DesiredState::default()
            }),
        )
        .await
        .unwrap();
        timeout(Duration::from_secs(5), async {
            loop {
                if let Some(NodeMessage::Ack(ack)) = protocol::read_frame(&mut recv).await.unwrap()
                    && ack.version == 1
                {
                    assert_eq!(ack.held.len(), 1);
                    break;
                }
            }
        })
        .await
        .expect("did not receive Ack(1)");

        let local_id: i64 = sqlx::query_scalar(
            "SELECT id FROM livestreamers WHERE url = 'https://stuck.example/1'",
        )
        .fetch_one(&services.pool)
        .await
        .unwrap();

        // 2) 锁住房间 1 的编辑锁以模拟慢停流收尾（阻塞 delete_streamer），期间连续跨越 >5 个心跳周期（远超 3x OFFLINE_AFTER 等效阈值）
        let slow_stop_guard = services.managers.lock_room_edit(local_id).await;
        protocol::write_frame(
            &mut send,
            &ControllerMessage::DesiredState(DesiredState {
                version: 2,
                rooms: Vec::new(),
                ..DesiredState::default()
            }),
        )
        .await
        .unwrap();
        // 给后台 reconcile_worker 一点调度时间进入阻塞中的 delete_streamer，随后连续下发第 3、4 版验证合并
        tokio::time::sleep(Duration::from_millis(20)).await;
        protocol::write_frame(
            &mut send,
            &ControllerMessage::DesiredState(DesiredState {
                version: 3,
                rooms: vec![desired_room(99, "https://stuck.example/99")],
                ..DesiredState::default()
            }),
        )
        .await
        .unwrap();
        protocol::write_frame(
            &mut send,
            &ControllerMessage::DesiredState(DesiredState {
                version: 4,
                rooms: vec![desired_room(2, "https://stuck.example/2")],
                ..DesiredState::default()
            }),
        )
        .await
        .unwrap();
        events::inject(Event {
            kind: "slow_reconcile_probe".into(),
            at: 42,
            detail: serde_json::Value::Null,
        });

        // 在 reconcile(2) 全程阻塞期间，断言心跳持续按周期发出（至少收到 4 次心跳）且事件帧零阻塞送达，且 Ack(2) 尚未发出
        let mut heartbeats_during_block = 0usize;
        let mut saw_probe_event = false;
        timeout(Duration::from_secs(5), async {
            while heartbeats_during_block < 4 || !saw_probe_event {
                let frame = protocol::read_frame::<_, NodeMessage>(&mut recv)
                    .await
                    .unwrap()
                    .expect("session must stay connected during slow reconcile");
                match frame {
                    NodeMessage::Heartbeat(_) => heartbeats_during_block += 1,
                    NodeMessage::Event(ev) if ev.kind == "slow_reconcile_probe" && ev.at == 42 => {
                        saw_probe_event = true;
                    }
                    NodeMessage::Ack(ack) => {
                        panic!(
                            "unexpected Ack({:?}) while slow stop is still blocked",
                            ack.version
                        );
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("heartbeats or events were starved while reconcile blocked");

        // 3) 释放慢停流锁：同一条连接不断连，先收到迁移释放 Ack(2)，随后中间第 3 版被合并跳过、直接收到最新 Ack(4)
        drop(slow_stop_guard);
        let mut ack_versions = Vec::new();
        let mut final_held = Vec::new();
        timeout(Duration::from_secs(5), async {
            loop {
                let frame = protocol::read_frame::<_, NodeMessage>(&mut recv)
                    .await
                    .unwrap()
                    .expect("session closed before delivering Acks");
                if let NodeMessage::Ack(ack) = frame {
                    ack_versions.push(ack.version);
                    if ack.version == 4 {
                        final_held = ack.held;
                        break;
                    }
                }
            }
        })
        .await
        .expect("did not receive Ack(2) and Ack(4) after slow stop finished");

        assert_eq!(ack_versions, vec![2, 4]);
        assert_eq!(final_held.len(), 1);
        assert_eq!(final_held[0].id, 2);

        agent.shutdown().await;
        ctrl_endpoint.close().await;
        relay.shutdown().await;
    }

    #[tokio::test]
    async fn node_outbox_coalesces_heartbeats_and_progress_and_bounds_backlog() {
        use crate::server::common::system_stats::SystemStats;
        use crate::server::fleet::ha::wire::HaMessage;
        use crate::server::fleet::protocol::{PoolUsage, Pools};

        let make_hb = |ts: i64| {
            NodeMessage::Heartbeat(Heartbeat {
                stats: SystemStats {
                    ts,
                    interval_ms: 2_000,
                    history_ms: 300_000,
                    cpu: None,
                    memory: None,
                    disk: None,
                    interfaces: Vec::new(),
                    samples: Vec::new(),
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
            })
        };

        let outbox = SharedNodeOutbox::new(3);
        for step in 1..=20_u64 {
            outbox.enqueue(make_hb((step * 1_000) as i64)).unwrap();
            outbox
                .enqueue(NodeMessage::Ha(HaMessage::UploadProgress {
                    key: "u1".into(),
                    room: 1,
                    bytes: step * 100,
                    at: step as i64,
                }))
                .unwrap();
        }
        assert_eq!(outbox.state.lock().unwrap().entries.len(), 2);

        let Some(NodeMessage::Heartbeat(hb)) = outbox.pop().await.unwrap() else {
            panic!("expected coalesced Heartbeat");
        };
        assert_eq!(hb.stats.ts, 20_000);
        let Some(NodeMessage::Ha(HaMessage::UploadProgress { bytes, .. })) =
            outbox.pop().await.unwrap()
        else {
            panic!("expected coalesced UploadProgress");
        };
        assert_eq!(bytes, 2_000);

        // 超出有界容量的不同场次不可折叠消息触发背压溢出 Err(())
        for idx in 0..4 {
            let res = outbox.enqueue(NodeMessage::Ha(HaMessage::SessionEnded {
                key: format!("s-{idx}"),
                room: 1,
                started_at: 0,
                at: idx,
                produced: true,
            }));
            if idx < 3 {
                assert!(res.is_ok());
            } else {
                assert!(res.is_err());
            }
        }
        assert!(outbox.pop().await.is_err());
    }
}
