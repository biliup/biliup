//! `GET /v1/streamers/{id}/live`：把正在录制的那一路流旁路给页面内的播放器。
//!
//! 响应是 chunked 的 `video/x-flv` / `video/mp2t` / `video/mp4` 字节流：先发「文件头 + 序列头 +
//! 最近几秒的 GOP」的快照，再持续转发与写盘同步的实时分块。慢客户端落后到广播缓冲被覆盖
//! （`Lagged`）时不断开，而是在同一条响应里从最近的关键帧重新对齐（再要一份不含文件头的快照）；
//! 写入端换代（断流重试 / 换直链）时结束响应，由播放器重连。
//!
//! 服务端看不出客户端是否还在看——经过会替客户端读完上游的代理 / 隧道时，关掉播放器 TCP
//! 也不断（#1750）。所以每条预览都挂在页面的租约上（[`lease`]）：页面用码率 WebSocket 心跳，
//! 心跳断了、或 45 s 内一直没有心跳（`curl` 之类没带会话的客户端），响应就结束；播放器销毁时
//! 还会 `DELETE /v1/streamers/{id}/live?conn=` 立即释放。
//!
//! 兜底：连接数每路 [`crate::server::common::download::PREVIEW_MAX_SUBSCRIBERS_PER_ROOM`]、
//! 进程 [`MAX_PREVIEW_CONNECTIONS`]，都是固定槽位，满了时新打开的预览挤掉（该直播间 / 全进程）
//! 最早的那条；只有播放器自动重连（`?reconnect=1`）才在满员时得到 429，免得几个真在看的页面
//! 互相挤来挤去。每条连接另有最长寿命（配置 `preview_max_minutes`），到点结束响应。
//! 路由注册在 `router()` 里，`--auth` 时与 `/v1/streamers` 同一道登录校验。

pub mod lease;

use crate::server::core::download_manager::DownloadManager;
use crate::server::core::live::live_request;
use crate::server::infrastructure::context::WorkerStatus;
use crate::server::infrastructure::dto::DirectCapability;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use biliup::downloader::live::{LiveStatus, strip_ws_expire_override};
use biliup::downloader::preview::{
    Evicted, PreviewFormat, PreviewHub, PreviewSlot, PreviewSlots, PreviewTicket, SlotScope,
    SubscribeError, Subscription, TicketEnd,
};
use bytes::{Bytes, BytesMut};
use danmaku_client::DanmakuEvent;
use lease::{LeaseBinding, leases, valid_id};
use std::collections::{HashMap, VecDeque};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, broadcast};
use tokio::time::Sleep;
use tracing::{debug, info, warn};

/// 进程内同时允许的预览连接总数（所有直播间合计）。
pub const MAX_PREVIEW_CONNECTIONS: usize = 16;
/// 等待写入端给出关键帧对齐快照的最长时间，需长于一个 GOP / 一个 HLS 分片。
pub const SUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(20);

fn connection_slots() -> &'static PreviewSlots {
    static SLOTS: OnceLock<PreviewSlots> = OnceLock::new();
    SLOTS.get_or_init(|| PreviewSlots::new(SlotScope::Process, MAX_PREVIEW_CONNECTIONS))
}

#[derive(Debug, Default, serde::Deserialize)]
pub struct LiveQuery {
    /// 起播快照回溯多少毫秒的已完成 GOP（见 `PreviewHub::subscribe_with_depth`）：
    /// 播放器按自己要维持的缓冲深度来要；不带则给整个保留窗口（`SNAPSHOT_WINDOW`）
    pub snapshot_ms: Option<u64>,
    /// `1`：播放器断开后的自动重连。满员时返回 429 而不挤掉别人——被挤掉的页面若也去挤，
    /// 几个真在看的页面就会轮流把对方挤掉；用户手动打开 / 重试不带它，总能挤进来。
    pub reconnect: Option<String>,
    /// 页面的会话号，与码率 WebSocket 的 `session` 相同，见 [`lease`]
    pub session: Option<String>,
    /// 这条预览的连接号，`DELETE …/live?conn=` 用它释放，见 [`lease`]
    pub conn: Option<String>,
}

impl LiveQuery {
    fn may_evict(&self) -> bool {
        !matches!(self.reconnect.as_deref(), Some("1" | "true"))
    }
}

fn id_param(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|v| valid_id(v))
}

/// 满员被拒时的 429；正文由前端原样显示，所以写清是哪一级满了。
fn too_many_response(scope: SlotScope, capacity: usize) -> Response {
    let message = match scope {
        SlotScope::Room => SubscribeError::TooManySubscribers(capacity).to_string(),
        SlotScope::Process => format!("预览连接数已达上限（进程内最多 {capacity} 路）"),
    };
    (StatusCode::TOO_MANY_REQUESTS, message).into_response()
}

fn log_eviction(id: i64, conn: u64, scope: SlotScope, capacity: usize, evicted: Evicted) {
    info!(
        id,
        conn,
        evicted_conn = evicted.id,
        evicted_age_secs = evicted.age.as_secs(),
        capacity,
        "{}预览连接已满，挤掉最早的一条",
        scope.as_str()
    );
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PreviewOwner {
    user_id: Option<i64>,
    session: Option<String>,
}

impl PreviewOwner {
    fn from_request(
        subject: &crate::server::infrastructure::policy::Subject,
        session: Option<&str>,
    ) -> Self {
        Self {
            user_id: subject.user_id,
            session: session.map(str::to_owned),
        }
    }

    fn may_evict_peer(&self, existing: &Self) -> bool {
        match (self.user_id, existing.user_id) {
            (Some(me), Some(other)) => me == other,
            (None, None) => self.session.is_some() && self.session == existing.session,
            _ => false,
        }
    }
}

struct OwnedPreviewEntry {
    ticket: PreviewTicket,
    room_id: i64,
    owner: PreviewOwner,
}

#[derive(Clone, Default)]
struct PreviewOwnerRegistry {
    entries: Arc<std::sync::Mutex<VecDeque<OwnedPreviewEntry>>>,
}

impl PreviewOwnerRegistry {
    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<OwnedPreviewEntry>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn register(&self, ticket: &PreviewTicket, room_id: i64, owner: PreviewOwner) -> OwnerGuard {
        let mut entries = self.lock();
        entries.retain(|e| e.ticket.ended_by().is_none());
        entries.push_back(OwnedPreviewEntry {
            ticket: ticket.clone(),
            room_id,
            owner,
        });
        OwnerGuard {
            registry: self.clone(),
            ticket_id: ticket.id(),
        }
    }

    fn evict_for(
        &self,
        requester: &PreviewOwner,
        room_id: Option<i64>,
        scope: SlotScope,
    ) -> Option<Evicted> {
        let mut entries = self.lock();
        entries.retain(|e| e.ticket.ended_by().is_none());
        let same_session_idx = requester.session.as_ref().and_then(|sess| {
            entries.iter().position(|e| {
                room_id.is_none_or(|rid| e.room_id == rid)
                    && requester.may_evict_peer(&e.owner)
                    && e.owner.session.as_ref() == Some(sess)
            })
        });
        let idx = same_session_idx.or_else(|| {
            entries.iter().position(|e| {
                room_id.is_none_or(|rid| e.room_id == rid) && requester.may_evict_peer(&e.owner)
            })
        })?;
        let victim = entries.remove(idx)?;
        victim.ticket.end(TicketEnd::Evicted(scope));
        Some(Evicted {
            id: victim.ticket.id(),
            age: victim.ticket.age(),
        })
    }
}

struct OwnerGuard {
    registry: PreviewOwnerRegistry,
    ticket_id: u64,
}

impl Drop for OwnerGuard {
    fn drop(&mut self) {
        let mut entries = self.registry.lock();
        if let Some(pos) = entries.iter().position(|e| e.ticket.id() == self.ticket_id) {
            entries.remove(pos);
        }
    }
}

fn preview_owners() -> &'static PreviewOwnerRegistry {
    static OWNERS: OnceLock<PreviewOwnerRegistry> = OnceLock::new();
    OWNERS.get_or_init(PreviewOwnerRegistry::default)
}

struct OwnedBodyStream<S> {
    inner: S,
    _owner: OwnerGuard,
}

impl<S: futures::Stream + Unpin> futures::Stream for OwnedBodyStream<S> {
    type Item = S::Item;

    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        Pin::new(&mut self.inner).poll_next(cx)
    }
}

fn attach_owner_guard(response: Response, owner: OwnerGuard) -> Response {
    let (parts, body) = response.into_parts();
    let stream = OwnedBodyStream {
        inner: body.into_data_stream(),
        _owner: owner,
    };
    Response::from_parts(parts, Body::from_stream(stream))
}

fn reserve_room_for_owner(
    hub: &PreviewHub,
    owners: &PreviewOwnerRegistry,
    ticket: &PreviewTicket,
    room_id: i64,
    owner: &PreviewOwner,
    may_evict_own: bool,
) -> Result<(PreviewSlot, Option<Evicted>), SubscribeError> {
    match hub.reserve(ticket, false) {
        Ok(ok) => Ok(ok),
        Err(SubscribeError::TooManySubscribers(capacity)) => {
            if !may_evict_own {
                return Err(SubscribeError::TooManySubscribers(capacity));
            }
            let Some(evicted) = owners.evict_for(owner, Some(room_id), SlotScope::Room) else {
                return Err(SubscribeError::TooManySubscribers(capacity));
            };
            let (slot, _) = hub.reserve(ticket, false)?;
            Ok((slot, Some(evicted)))
        }
        Err(other) => Err(other),
    }
}

fn acquire_process_for_owner(
    slots: &PreviewSlots,
    owners: &PreviewOwnerRegistry,
    ticket: &PreviewTicket,
    owner: &PreviewOwner,
    may_evict_own: bool,
) -> Result<(PreviewSlot, Option<Evicted>), usize> {
    match slots.acquire(ticket, false) {
        Ok(ok) => Ok(ok),
        Err(occupied) => {
            if !may_evict_own {
                return Err(occupied);
            }
            let Some(evicted) = owners.evict_for(owner, None, SlotScope::Process) else {
                return Err(occupied);
            };
            let (slot, _) = slots.acquire(ticket, false)?;
            Ok((slot, Some(evicted)))
        }
    }
}

/// `GET /v1/streamers/{id}/live?snapshot_ms=2000&session=…&conn=…[&reconnect=1]`
pub async fn get_live_stream(
    caller: crate::server::api::access::Caller,
    State(managers): State<Arc<DownloadManager>>,
    Path(id): Path<i64>,
    Query(query): Query<LiveQuery>,
) -> Response {
    let depth = query.snapshot_ms.map(Duration::from_millis);
    let evict = query.may_evict();
    let owner = PreviewOwner::from_request(&caller.subject, id_param(&query.session));
    let Some(worker) = managers.get_room_by_id(id).await else {
        return (StatusCode::NOT_FOUND, "直播间不存在").into_response();
    };
    // 只取 hub 句柄，不把状态锁带过 await
    let hub: PreviewHub = match &*worker.downloader_status.read().unwrap() {
        WorkerStatus::Working(task) => task.preview().clone(),
        _ => return (StatusCode::NOT_FOUND, "直播间未在录制").into_response(),
    };
    let lifetime = worker.get_config().preview_max_lifetime();
    let ticket = PreviewTicket::new();
    let owners = preview_owners();
    // 先占直播间一级：只允许淘汰当前用户自己的旧预览连接，绝不抢占其他用户的预览租约
    let slot = match reserve_room_for_owner(&hub, owners, &ticket, id, &owner, evict) {
        Ok((slot, evicted)) => {
            if let Some(evicted) = evicted {
                log_eviction(
                    id,
                    ticket.id(),
                    SlotScope::Room,
                    hub.max_subscribers(),
                    evicted,
                );
            }
            slot
        }
        Err(SubscribeError::TooManySubscribers(capacity)) => {
            info!(
                id,
                occupied = hub.subscribers(),
                capacity,
                "该直播间预览连接已满，拒绝挤占其他用户连接（429）"
            );
            return too_many_response(SlotScope::Room, capacity);
        }
        Err(error) => return subscribe_error_response(id, error),
    };
    let global = match acquire_process_for_owner(connection_slots(), owners, &ticket, &owner, evict)
    {
        Ok((global, evicted)) => {
            if let Some(evicted) = evicted {
                log_eviction(
                    id,
                    ticket.id(),
                    SlotScope::Process,
                    MAX_PREVIEW_CONNECTIONS,
                    evicted,
                );
            }
            global
        }
        Err(occupied) => {
            info!(
                id,
                occupied,
                capacity = MAX_PREVIEW_CONNECTIONS,
                "进程内预览连接已满，拒绝挤占其他用户连接（429）"
            );
            return too_many_response(SlotScope::Process, MAX_PREVIEW_CONNECTIONS);
        }
    };
    match hub.subscribe_reserved(slot, depth, SUBSCRIBE_TIMEOUT).await {
        Ok(subscription) => {
            let owner_guard = owners.register(&ticket, id, owner);
            let lease = leases().bind(id_param(&query.session), id_param(&query.conn), &ticket);
            info!(
                id,
                conn = ticket.id(),
                client_conn = lease.conn(),
                leased = lease.has_session(),
                format = subscription.format.as_str(),
                snapshot_ms = depth.map(|d| d.as_millis() as u64),
                snapshot_chunks = subscription.snapshot.len(),
                snapshot_bytes = subscription.snapshot.iter().map(Bytes::len).sum::<usize>(),
                room_subscribers = hub.subscribers(),
                process_subscribers = connection_slots().occupied(),
                max_lifetime_secs = lifetime.map(|d| d.as_secs()),
                reconnect = !evict,
                "开始直播预览"
            );
            let response = live_response(
                id,
                hub,
                subscription,
                LiveGuard {
                    ticket,
                    lease,
                    _global: global,
                },
                lifetime,
            );
            attach_owner_guard(response, owner_guard)
        }
        Err(error) => subscribe_error_response(id, error),
    }
}

#[derive(Debug, Default, serde::Deserialize)]
pub struct ReleaseQuery {
    pub conn: Option<String>,
}

/// `DELETE /v1/streamers/{id}/live?conn=…`（页面关闭时 `sendBeacon` 发同一路径的 POST）：
/// 播放器销毁、切档位、关弹层时立即结束这条预览、释放许可，不必等 TCP 断开或租约到期。
/// 找不到（已经结束）也回 204，重复释放无害。
pub async fn release_live_stream(
    Path(id): Path<i64>,
    Query(query): Query<ReleaseQuery>,
) -> Response {
    let Some(conn) = id_param(&query.conn) else {
        return (StatusCode::BAD_REQUEST, "缺少合法的 conn").into_response();
    };
    let found = leases().release(conn);
    debug!(id, conn, found, "客户端释放直播预览");
    StatusCode::NO_CONTENT.into_response()
}

fn subscribe_error_response(id: i64, error: SubscribeError) -> Response {
    debug!(id, %error, "直播预览订阅失败");
    let (status, message) = match &error {
        SubscribeError::Unavailable(reason) => (StatusCode::UNSUPPORTED_MEDIA_TYPE, reason.clone()),
        SubscribeError::TooManySubscribers(_) => (StatusCode::TOO_MANY_REQUESTS, error.to_string()),
        SubscribeError::NotAttached => (
            StatusCode::SERVICE_UNAVAILABLE,
            "录制尚未开始拉流或正在重连，请稍后重试".to_string(),
        ),
        SubscribeError::Timeout => (
            StatusCode::SERVICE_UNAVAILABLE,
            "等待关键帧超时（流可能已停滞），请稍后重试".to_string(),
        ),
    };
    let mut response = (status, message).into_response();
    if status == StatusCode::SERVICE_UNAVAILABLE {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("3"));
    }
    response
}

/// 浏览器能否直连 CDN 拉这一路——按各平台 CDN 的跨域放行实测（PR #1712 review 1 / 2）。
///
/// 直连**不复用录制那条直链**而是向平台另取一条（新 token），所以「同一直链两条连接」的限制
/// （斗鱼一 token 一连接、部分虎牙节点对第二条连接只给 GOP 缓存即断）不再是问题——实测新 token
/// 的斗鱼 / 虎牙直链各读 25 s 稳定，录制那条不受影响。容器不影响判定：FLV 走 mpegts.js，
/// HLS（TS / fMP4 分片，`.m3u8`）走 hls.js。HLS 实测：B 站 fMP4 的 m3u8 / init / `.m4s` 同域同 `ACAO: *`；
/// 抖音 TS 的主清单（`pull-hls-*.douyinliving.com`）与媒体清单 + 分片（`*.100ycdn.com`）不同域，都 `*`；
/// 虎牙 TS 的 m3u8 与分片同域，回显 Origin（清单轮询有边缘节点间歇 403，靠重取 / 回落）。
///
/// | 平台 | 跨域 | 判定 |
/// | --- | --- | --- |
/// | B 站 / 抖音 / 虎牙 / 斗鱼 | FLV 与 HLS 的清单、分片都放行 | 能 |
/// | Twitch | usher 主清单无 ACAO；媒体清单 / 分片虽带 `ACAO: *`，但清单服务器按 Origin 白名单放行（只有 twitch.tv 与 localhost），其它站点 403 | 不能 |
///
/// 其它平台没实测，按不能处理，回落中转。
pub fn direct_capability(platform: &str) -> DirectCapability {
    let no = |reason: &str| DirectCapability {
        capable: false,
        reason: Some(reason.to_string()),
    };
    match platform {
        "bilibili" | "douyin" | "huya" | "douyu" => DirectCapability {
            capable: true,
            reason: None,
        },
        "twitch" => no(
            "Twitch 的清单服务器按 Origin 白名单放行（只有 twitch.tv 与 localhost），其它站点跨域请求 403",
        ),
        _ => no("该平台的 CDN 跨域放行未验证"),
    }
}

/// 直链在浏览器里该用哪个播放器：`.flv` → mpegts.js，`.m3u8` → hls.js，其它猜不出。
pub fn direct_format(stream_url: &str) -> Option<&'static str> {
    let path = stream_url.split('?').next().unwrap_or("");
    if path.ends_with(".flv") {
        Some("flv")
    } else if path.ends_with(".m3u8") {
        Some("hls")
    } else {
        None
    }
}

/// 从直链的查询参数里估计过期时间（Unix 秒）。B 站 `expires=`、抖音 `expire=` 是十进制 Unix 秒；
/// 虎牙 `wsTime=`、腾讯云 `txTime=` 是十六进制。斗鱼 `expire=300` 这类相对秒数不算。
pub fn estimate_expiry(stream_url: &str) -> Option<i64> {
    let query = stream_url.split_once('?')?.1;
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let parsed = match key {
            "expires" | "expire" | "exp" => value.parse::<i64>().ok(),
            "wsTime" | "txTime" => i64::from_str_radix(value, 16).ok(),
            _ => None,
        };
        // 小于 2001 年的数当作相对秒数或别的东西，不算
        if let Some(ts) = parsed
            && ts > 1_000_000_000
        {
            return Some(ts);
        }
    }
    None
}

/// `GET /v1/streamers/{id}/live-url` 的响应：当前录制中那条流的 CDN 直链。
#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct LiveUrlResponse {
    /// 向平台新取的直链，含 CDN 参数；与录制那条不是同一个 token
    pub url: String,
    /// 浏览器该用哪个播放器：`flv`（mpegts.js）/ `hls`（hls.js，TS 或 fMP4 分片都行）；后缀猜不出为 `null`
    pub format: Option<&'static str>,
    pub platform: String,
    /// 过期时间估计（Unix 秒）；直链里没有可识别的过期参数时为 `null`
    pub expires_at: Option<i64>,
    pub direct: DirectCapability,
    /// 这条是 [`LIVE_URL_DEBOUNCE`] 内复用的上一次结果（同一房间短时间内重复打开），不是新取的
    pub cached: bool,
}

/// 同一房间两次 `live-url` 之间少于这个间隔就复用上一次的直链，不再打平台 API
/// （StrictMode 双调用、连点、同一房间几个小窗同时打开）。播放失败后的重取带 `?fresh=1` 绕过它。
pub const LIVE_URL_DEBOUNCE: Duration = Duration::from_secs(5);

/// 同一房间 `?fresh=1` 强制重取的最小冷却间隔，防止只读账号高频打爆平台鉴权接口。
pub const FRESH_LIVE_URL_COOLDOWN: Duration = Duration::from_secs(3);
/// 进程内同时向直播平台拉取预览直链的并发上限。
pub const MAX_CONCURRENT_LIVE_URL_FETCHES: usize = 4;

#[derive(Debug, Default, serde::Deserialize)]
pub struct LiveUrlQuery {
    /// 为 `1` / `true` 时忽略去抖缓存，一定向平台新取（前端播放失败后的重取用）
    #[serde(default)]
    pub fresh: Option<String>,
}

impl LiveUrlQuery {
    fn wants_fresh(&self) -> bool {
        matches!(self.fresh.as_deref(), Some("1") | Some("true"))
    }
}

type LiveUrlFetchError = (StatusCode, &'static str);
type LiveUrlFlightRx = tokio::sync::watch::Receiver<Option<Result<LiveUrlResponse, LiveUrlFetchError>>>;

struct LiveUrlState {
    cached: HashMap<i64, (Instant, LiveUrlResponse)>,
    last_fresh_at: HashMap<i64, Instant>,
    in_flight: HashMap<i64, LiveUrlFlightRx>,
}

struct LiveUrlCoordinator {
    state: Arc<std::sync::Mutex<LiveUrlState>>,
    semaphore: Arc<Semaphore>,
    debounce: Duration,
    fresh_cooldown: Duration,
}

struct InFlightCleanup {
    state: Arc<std::sync::Mutex<LiveUrlState>>,
    id: i64,
}

impl Drop for InFlightCleanup {
    fn drop(&mut self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.in_flight.remove(&self.id);
    }
}

impl LiveUrlCoordinator {
    fn new(debounce: Duration, fresh_cooldown: Duration, max_concurrent: usize) -> Self {
        Self {
            state: Arc::new(std::sync::Mutex::new(LiveUrlState {
                cached: HashMap::new(),
                last_fresh_at: HashMap::new(),
                in_flight: HashMap::new(),
            })),
            semaphore: Arc::new(Semaphore::new(max_concurrent)),
            debounce,
            fresh_cooldown,
        }
    }

    fn recent(&self, id: i64, now: Instant) -> Option<LiveUrlResponse> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .cached
            .get(&id)
            .filter(|(at, _)| now.saturating_duration_since(*at) < self.debounce)
            .map(|(_, response)| LiveUrlResponse {
                cached: true,
                ..response.clone()
            })
    }

    fn remember(&self, id: i64, now: Instant, response: &LiveUrlResponse) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .cached
            .retain(|_, (at, _)| now.saturating_duration_since(*at) < Duration::from_secs(60));
        state
            .last_fresh_at
            .retain(|_, at| now.saturating_duration_since(*at) < Duration::from_secs(60));
        state.cached.insert(id, (now, response.clone()));
    }

    async fn wait_flight(mut rx: LiveUrlFlightRx) -> Result<LiveUrlResponse, LiveUrlFetchError> {
        loop {
            let ready = rx.borrow_and_update().clone();
            if let Some(result) = ready {
                return result.map(|resp| LiveUrlResponse {
                    cached: true,
                    ..resp
                });
            }
            if rx.changed().await.is_err() {
                return Err((
                    StatusCode::SERVICE_UNAVAILABLE,
                    "向平台取新直链失败，请稍后重试",
                ));
            }
        }
    }

    async fn resolve<F, Fut>(
        &self,
        id: i64,
        wants_fresh: bool,
        fetch: F,
    ) -> Result<LiveUrlResponse, LiveUrlFetchError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<LiveUrlResponse, LiveUrlFetchError>>,
    {
        let follower = {
            let now = Instant::now();
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !wants_fresh
                && let Some((at, cached)) = state.cached.get(&id)
                && now.saturating_duration_since(*at) < self.debounce
            {
                return Ok(LiveUrlResponse {
                    cached: true,
                    ..cached.clone()
                });
            }
            if let Some(rx) = state.in_flight.get(&id) {
                Some(rx.clone())
            } else {
                if wants_fresh
                    && state
                        .last_fresh_at
                        .get(&id)
                        .is_some_and(|at| now.saturating_duration_since(*at) < self.fresh_cooldown)
                {
                    return Err((
                        StatusCode::TOO_MANY_REQUESTS,
                        "刷新直链过于频繁，请稍后重试",
                    ));
                }
                None
            }
        };

        if let Some(rx) = follower {
            return Self::wait_flight(rx).await;
        }

        let Ok(permit) = self.semaphore.clone().try_acquire_owned() else {
            return Err((
                StatusCode::TOO_MANY_REQUESTS,
                "请求预览直链过于频繁，请稍后重试",
            ));
        };

        enum AcquireAction {
            Leader(tokio::sync::watch::Sender<Option<Result<LiveUrlResponse, LiveUrlFetchError>>>),
            Follower(LiveUrlFlightRx),
        }

        let action = {
            let now = Instant::now();
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(rx) = state.in_flight.get(&id) {
                AcquireAction::Follower(rx.clone())
            } else {
                if wants_fresh {
                    if state
                        .last_fresh_at
                        .get(&id)
                        .is_some_and(|at| now.saturating_duration_since(*at) < self.fresh_cooldown)
                    {
                        return Err((
                            StatusCode::TOO_MANY_REQUESTS,
                            "刷新直链过于频繁，请稍后重试",
                        ));
                    }
                    state.last_fresh_at.insert(id, now);
                }
                let (tx, rx) = tokio::sync::watch::channel(None);
                state.in_flight.insert(id, rx);
                AcquireAction::Leader(tx)
            }
        };

        let tx = match action {
            AcquireAction::Leader(tx) => tx,
            AcquireAction::Follower(rx) => {
                drop(permit);
                return Self::wait_flight(rx).await;
            }
        };
        let _permit = permit;
        let _cleanup = InFlightCleanup {
            state: self.state.clone(),
            id,
        };

        let result = fetch().await;
        if let Ok(ref response) = result {
            self.remember(id, Instant::now(), response);
        }
        let _ = tx.send(Some(result.clone()));
        result
    }
}

fn live_url_coordinator() -> &'static LiveUrlCoordinator {
    static COORD: OnceLock<LiveUrlCoordinator> = OnceLock::new();
    COORD.get_or_init(|| {
        LiveUrlCoordinator::new(
            LIVE_URL_DEBOUNCE,
            FRESH_LIVE_URL_COOLDOWN,
            MAX_CONCURRENT_LIVE_URL_FETCHES,
        )
    })
}

/// 去抖窗口内有没有可复用的直链。
pub fn recent_live_url(id: i64, now: Instant) -> Option<LiveUrlResponse> {
    live_url_coordinator().recent(id, now)
}

/// 记下这次取到的直链；顺手清掉过期很久的条目。
pub fn remember_live_url(id: i64, now: Instant, response: &LiveUrlResponse) {
    live_url_coordinator().remember(id, now, response);
}

fn live_url_error_response((status, message): LiveUrlFetchError) -> Response {
    let mut response = (status, message).into_response();
    if matches!(
        status,
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
    ) {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("3"));
    }
    response
}

fn scrub_upstream_live_url_error(id: i64, error: &impl std::fmt::Debug) -> LiveUrlFetchError {
    warn!(id, ?error, "向平台取预览直链失败");
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "向平台取新直链失败，请稍后重试",
    )
}

/// `GET /v1/streamers/{id}/live-url`：浏览器直连模式用。
///
/// **不复用录制那条直链**，而是向平台重新取一条（ForgQi，#1712）：斗鱼 CDN 一个 token 只允许一条连接、
/// 部分虎牙节点对同一直链的第二条连接只给 GOP 缓存即断——都是「同一直链两条连接」的问题，
/// 浏览器拿自己的 token 就绕开了，也不会挤掉录制。只在录制中可用（404 否则）；向平台取新直链
/// 失败时 503，由前端回落中转。
pub async fn get_live_url(
    State(managers): State<Arc<DownloadManager>>,
    Path(id): Path<i64>,
    Query(query): Query<LiveUrlQuery>,
) -> Response {
    let Some(worker) = managers.get_room_by_id(id).await else {
        return (StatusCode::NOT_FOUND, "直播间不存在").into_response();
    };
    let source = match &*worker.downloader_status.read().unwrap() {
        WorkerStatus::Working(task) => task.live_source(),
        _ => return (StatusCode::NOT_FOUND, "直播间未在录制").into_response(),
    };
    let capability = direct_capability(&source.platform);
    if !capability.capable {
        // 不能直连就不去平台多要一条，直接把原因给前端回落
        let response = LiveUrlResponse {
            direct: capability,
            expires_at: None,
            format: direct_format(&source.url),
            platform: source.platform,
            url: String::new(),
            cached: false,
        };
        return no_store(axum::Json(response).into_response());
    }
    let wants_fresh = query.wants_fresh();
    let managers = managers.clone();
    let result = live_url_coordinator()
        .resolve(id, wants_fresh, || async move {
            let room_url = worker.get_streamer().url.clone();
            let Some(plugin) = managers.plugin_for(&room_url).await else {
                return Err((StatusCode::SERVICE_UNAVAILABLE, "找不到该直播间的平台插件"));
            };
            let fresh = match plugin.check_stream(live_request(&worker)).await {
                Ok(LiveStatus::Live { stream }) => stream,
                Ok(LiveStatus::Offline) => {
                    return Err((
                        StatusCode::SERVICE_UNAVAILABLE,
                        "平台返回未开播，取不到新直链",
                    ));
                }
                Err(e) => return Err(scrub_upstream_live_url_error(id, &e)),
            };
            // 浏览器那边没有 403 兜底，直连照旧给原直链
            let url = strip_ws_expire_override(&fresh.raw_stream_url)
                .map(str::to_owned)
                .unwrap_or(fresh.raw_stream_url);
            Ok(LiveUrlResponse {
                direct: direct_capability(&fresh.platform),
                expires_at: estimate_expiry(&url),
                format: direct_format(&url),
                platform: fresh.platform,
                url,
                cached: false,
            })
        })
        .await;
    match result {
        Ok(response) => {
            if !response.cached {
                info!(id, fresh = wants_fresh, "已向平台取到预览直链");
            } else {
                debug!(id, fresh = wants_fresh, "预览直链复用单飞或去抖结果");
            }
            no_store(axum::Json(response).into_response())
        }
        Err(err) => live_url_error_response(err),
    }
}

#[cfg(test)]
mod p2_03_tests {
    use super::*;
    use crate::server::infrastructure::permissions::Role;
    use crate::server::infrastructure::policy::Subject;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn live_stream_without_reconnect_never_evicts_other_users_leases() {
        let hub = PreviewHub::new(2);
        let process = PreviewSlots::new(SlotScope::Process, 2);
        let owners = PreviewOwnerRegistry::default();

        let alice = PreviewOwner::from_request(&Subject::user(1, Role::Admin), Some("s-alice"));
        let bob = PreviewOwner::from_request(&Subject::user(2, Role::Viewer), Some("s-bob"));

        let t1 = PreviewTicket::new();
        let (_r1, _) = reserve_room_for_owner(&hub, &owners, &t1, 10, &alice, true).unwrap();
        let (_p1, _) = acquire_process_for_owner(&process, &owners, &t1, &alice, true).unwrap();
        let _g1 = owners.register(&t1, 10, alice.clone());

        let t2 = PreviewTicket::new();
        let (_r2, _) = reserve_room_for_owner(&hub, &owners, &t2, 10, &alice, true).unwrap();
        let (_p2, _) = acquire_process_for_owner(&process, &owners, &t2, &alice, true).unwrap();
        let _g2 = owners.register(&t2, 10, alice.clone());

        // Bob (Viewer, different user_id) requests `/live` WITHOUT `reconnect=1`: must get 429 and NOT evict Alice!
        let t_bob = PreviewTicket::new();
        assert!(matches!(
            reserve_room_for_owner(&hub, &owners, &t_bob, 10, &bob, true),
            Err(SubscribeError::TooManySubscribers(2))
        ));
        assert!(acquire_process_for_owner(&process, &owners, &t_bob, &bob, true).is_err());
        assert_eq!(t1.ended_by(), None);
        assert_eq!(t2.ended_by(), None);

        // Alice herself opens a new preview WITHOUT `reconnect=1`: evicts ONLY her own oldest ticket `t1`!
        let t3 = PreviewTicket::new();
        let (_r3, evicted) = reserve_room_for_owner(&hub, &owners, &t3, 10, &alice, true).unwrap();
        assert_eq!(evicted.map(|e| e.id), Some(t1.id()));
        assert_eq!(t1.ended_by(), Some(TicketEnd::Evicted(SlotScope::Room)));
        assert_eq!(t2.ended_by(), None);
        let (_p3, _) = acquire_process_for_owner(&process, &owners, &t3, &alice, true).unwrap();
        let _g3 = owners.register(&t3, 10, alice.clone());

        // With `reconnect=1` (`may_evict_own = false`), even Alice does not evict her own active tab
        let t4 = PreviewTicket::new();
        assert!(matches!(
            reserve_room_for_owner(&hub, &owners, &t4, 10, &alice, false),
            Err(SubscribeError::TooManySubscribers(2))
        ));
        assert_eq!(t2.ended_by(), None);
        assert_eq!(t3.ended_by(), None);
    }

    #[tokio::test]
    async fn fresh_live_url_enforces_cooldown_singleflight_concurrency_cap_and_error_scrubbing() {
        let coord = Arc::new(LiveUrlCoordinator::new(
            Duration::from_secs(5),
            Duration::from_millis(80),
            2,
        ));
        let sample = |n: usize| LiveUrlResponse {
            url: format!("https://cdn.example.com/live-{n}.flv"),
            format: Some("flv"),
            platform: "douyu".into(),
            expires_at: None,
            direct: DirectCapability {
                capable: true,
                reason: None,
            },
            cached: false,
        };

        // 1. Concurrent `?fresh=1` burst on the same room coalesces via singleflight into 1 upstream call
        let calls = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();
        for _ in 0..6 {
            let coord = coord.clone();
            let calls = calls.clone();
            tasks.push(tokio::spawn(async move {
                coord
                    .resolve(42, true, || async move {
                        let seq = calls.fetch_add(1, Ordering::SeqCst) + 1;
                        tokio::time::sleep(Duration::from_millis(25)).await;
                        Ok(sample(seq))
                    })
                    .await
            }));
        }
        for task in tasks {
            let res = task.await.unwrap().unwrap();
            assert_eq!(res.url, "https://cdn.example.com/live-1.flv");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // 2. Immediate repeat `?fresh=1` within cooldown is rejected with 429 without calling upstream
        let blocked = coord
            .resolve(42, true, || async {
                panic!("must not call upstream during fresh cooldown")
            })
            .await
            .unwrap_err();
        assert_eq!(blocked.0, StatusCode::TOO_MANY_REQUESTS);

        // After cooldown expires, `?fresh=1` succeeds again
        tokio::time::sleep(Duration::from_millis(95)).await;
        let refreshed = coord
            .resolve(42, true, || async { Ok(sample(2)) })
            .await
            .unwrap();
        assert_eq!(refreshed.url, "https://cdn.example.com/live-2.flv");

        // 3. Global concurrency cap (2 slots) rejects excess simultaneous rooms with 429
        let barrier = Arc::new(tokio::sync::Notify::new());
        let mut holders = Vec::new();
        for room in [101i64, 102i64] {
            let coord = coord.clone();
            let wait = barrier.clone();
            holders.push(tokio::spawn(async move {
                coord
                    .resolve(room, true, || async move {
                        wait.notified().await;
                        Ok(sample(room as usize))
                    })
                    .await
            }));
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
        let capped = coord
            .resolve(103, true, || async { Ok(sample(103)) })
            .await
            .unwrap_err();
        assert_eq!(capped.0, StatusCode::TOO_MANY_REQUESTS);
        barrier.notify_waiters();
        for h in holders {
            assert!(h.await.unwrap().is_ok());
        }

        // 4. Raw upstream error details/tokens are scrubbed from HTTP response
        let scrubbed = scrub_upstream_live_url_error(42, &"secret_cookie=sess123; internal stack");
        assert_eq!(scrubbed.0, StatusCode::SERVICE_UNAVAILABLE);
        assert!(!scrubbed.1.contains("secret_cookie"));
        assert!(!scrubbed.1.contains("sess123"));
    }
}

fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// 进程内同时允许的实时弹幕连接总数。弹幕是文本流，比视频便宜得多，上限放宽一些。
pub const MAX_DANMAKU_CONNECTIONS: usize = 32;

fn danmaku_connection_limit() -> &'static Arc<Semaphore> {
    static LIMIT: OnceLock<Arc<Semaphore>> = OnceLock::new();
    LIMIT.get_or_init(|| Arc::new(Semaphore::new(MAX_DANMAKU_CONNECTIONS)))
}

/// SSE 里的一条弹幕事件，字段面向播放器弹幕层。
#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct DanmakuFrame {
    /// 直播间 id：一条 SSE 可以复用给多个直播间（监视器），前端按它分发
    pub id: i64,
    /// `danmaku` / `gift` / `super_chat` / `guard_buy`
    pub kind: &'static str,
    /// 显示文本（礼物 / 上舰会拼成一句话）
    pub text: String,
    pub name: Option<String>,
    /// RGB 整数（白 16777215）
    pub color: u32,
    /// 消息时间，Unix 毫秒
    pub ts: i64,
}

impl DanmakuFrame {
    /// 进场消息与无法识别的原始数据不进预览。
    pub fn from_event(id: i64, event: &DanmakuEvent) -> Option<Self> {
        Some(match event {
            DanmakuEvent::Chat(m) => Self {
                id,
                kind: "danmaku",
                text: m.content.clone(),
                name: m.name.clone(),
                color: m.color,
                ts: m.timestamp.timestamp_millis(),
            },
            DanmakuEvent::Gift(m) => Self {
                id,
                kind: "gift",
                text: if m.content.is_empty() {
                    format!("{} 送出 {} ×{}", m.name, m.gift_name, m.num)
                } else {
                    m.content.clone()
                },
                name: Some(m.name.clone()),
                color: 0xff_a5_00,
                ts: m.timestamp.timestamp_millis(),
            },
            DanmakuEvent::SuperChat(m) => Self {
                id,
                kind: "super_chat",
                text: m.content.clone(),
                name: Some(m.name.clone()),
                color: 0xff_69_b4,
                ts: m.timestamp.timestamp_millis(),
            },
            DanmakuEvent::GuardBuy(m) => Self {
                id,
                kind: "guard_buy",
                text: format!("{} 开通了 {} ×{}", m.name, m.gift_name, m.num),
                name: Some(m.name.clone()),
                color: 0x87_ce_eb,
                ts: m.timestamp.timestamp_millis(),
            },
            DanmakuEvent::Enter(_) | DanmakuEvent::Other { .. } => return None,
        })
    }
}

#[derive(Debug, Default, serde::Deserialize)]
pub struct DanmakuLeaseQuery {
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub conn: Option<String>,
    #[serde(default)]
    pub reconnect: Option<String>,
}

/// `GET /v1/streamers/{id}/danmaku`：正在录制的直播间的实时弹幕，Server-Sent Events。
///
/// 每条事件是一个 [`DanmakuFrame`] 的 JSON；掉队时跳过丢掉的那几条继续（弹幕丢几条无妨），
/// 录制任务结束时流结束。房间不存在 / 未录制 404，平台没有弹幕客户端 415，连接数超限 429。
pub async fn get_live_danmaku(
    State(managers): State<Arc<DownloadManager>>,
    Path(id): Path<i64>,
    headers: axum::http::HeaderMap,
    peer: Option<axum::Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    Query(lease): Query<DanmakuLeaseQuery>,
) -> Response {
    let Some(worker) = managers.get_room_by_id(id).await else {
        return (StatusCode::NOT_FOUND, "直播间不存在").into_response();
    };
    let rx = match &*worker.downloader_status.read().unwrap() {
        WorkerStatus::Working(task) => match task.subscribe_danmaku() {
            Some(rx) => rx,
            None => {
                return (
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "该平台没有弹幕客户端，无法提供实时弹幕",
                )
                    .into_response();
            }
        },
        _ => return (StatusCode::NOT_FOUND, "直播间未在录制").into_response(),
    };
    let peer_addr = peer.map(|axum::Extension(axum::extract::ConnectInfo(addr))| addr);
    let client_key = danmaku_client_key(&headers, peer_addr, lease.session.as_deref());
    let is_reconnect = matches!(
        lease.reconnect.as_deref().map(str::trim),
        Some("1") | Some("true")
    );
    let conn_id = lease
        .conn
        .as_deref()
        .filter(|c| lease::valid_id(c))
        .map(str::to_owned);
    let Some((permit, guard)) = acquire_danmaku_lease(
        danmaku_connection_limit(),
        danmaku_leases(),
        client_key,
        conn_id,
        is_reconnect,
    ) else {
        return danmaku_limit_reached();
    };
    info!(id, "开始实时弹幕");
    danmaku_response_with_options(
        vec![(id, rx)],
        permit,
        Some(guard),
        DANMAKU_KEEPALIVE_INTERVAL,
        DANMAKU_SEND_TIMEOUT,
        MAX_DANMAKU_STREAM_LIFETIME,
    )
}

/// 一条 SSE 里最多复用多少个直播间的弹幕。
pub const MAX_DANMAKU_ROOMS_PER_CONNECTION: usize = 16;
/// 单个客户端会话最多同时持有的实时弹幕 SSE 连接数（超出自动淘汰自身最老的一路）。
pub const PER_CLIENT_DANMAKU_LIMIT: usize = 4;
/// 实时弹幕 SSE 心跳注释帧间隔（即使直播间无人发弹幕也定期探测下游写入是否畅通）。
pub const DANMAKU_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
/// 单帧弹幕或心跳注释向客户端/反代写出的超时上限；超时立即释放全局弹幕连接槽位。
pub const DANMAKU_SEND_TIMEOUT: Duration = Duration::from_secs(15);
/// 单条实时弹幕 SSE 连接的最长生命周期。
pub const MAX_DANMAKU_STREAM_LIFETIME: Duration = Duration::from_secs(6 * 3600);

#[derive(Debug, serde::Deserialize)]
pub struct DanmakuQuery {
    /// 逗号分隔的直播间 id
    pub ids: String,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub conn: Option<String>,
    #[serde(default)]
    pub reconnect: Option<String>,
}

/// `GET /v1/danmaku?ids=1,3,9`：多个直播间的实时弹幕复用一条 SSE，事件里带 `id`。
///
/// 监视器同屏 N 路时用它：浏览器对同一主机的 HTTP/1.1 并发连接只有 6 个，N 路视频已经占了
/// N 个，弹幕不能再每路一条。没有弹幕客户端 / 未在录制的 id 静默跳过；一个都没有时 404。
pub async fn get_live_danmaku_multi(
    State(managers): State<Arc<DownloadManager>>,
    headers: axum::http::HeaderMap,
    peer: Option<axum::Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    Query(query): Query<DanmakuQuery>,
) -> Response {
    let ids: Vec<i64> = query
        .ids
        .split(',')
        .filter_map(|s| s.trim().parse().ok())
        .take(MAX_DANMAKU_ROOMS_PER_CONNECTION)
        .collect();
    let mut receivers = Vec::new();
    for id in ids {
        let Some(worker) = managers.get_room_by_id(id).await else {
            continue;
        };
        if let WorkerStatus::Working(task) = &*worker.downloader_status.read().unwrap()
            && let Some(rx) = task.subscribe_danmaku()
        {
            receivers.push((id, rx));
        }
    }
    if receivers.is_empty() {
        return (StatusCode::NOT_FOUND, "这些直播间都没有可用的实时弹幕").into_response();
    }
    let peer_addr = peer.map(|axum::Extension(axum::extract::ConnectInfo(addr))| addr);
    let client_key = danmaku_client_key(&headers, peer_addr, query.session.as_deref());
    let is_reconnect = matches!(
        query.reconnect.as_deref().map(str::trim),
        Some("1") | Some("true")
    );
    let conn_id = query
        .conn
        .as_deref()
        .filter(|c| lease::valid_id(c))
        .map(str::to_owned);
    let Some((permit, guard)) = acquire_danmaku_lease(
        danmaku_connection_limit(),
        danmaku_leases(),
        client_key,
        conn_id,
        is_reconnect,
    ) else {
        return danmaku_limit_reached();
    };
    info!(
        ids = ?receivers.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        "开始实时弹幕（复用）"
    );
    danmaku_response_with_options(
        receivers,
        permit,
        Some(guard),
        DANMAKU_KEEPALIVE_INTERVAL,
        DANMAKU_SEND_TIMEOUT,
        MAX_DANMAKU_STREAM_LIFETIME,
    )
}

fn danmaku_client_key(
    headers: &axum::http::HeaderMap,
    peer: Option<std::net::SocketAddr>,
    query_session: Option<&str>,
) -> Option<String> {
    use sha2::{Digest, Sha256};

    let session_tok = query_session.filter(|s| lease::valid_id(s));
    for header_val in headers.get_all(header::COOKIE) {
        let Ok(raw) = header_val.to_str() else {
            continue;
        };
        for part in raw.split(';') {
            if let Some(sid) = part.trim().strip_prefix("biliup.sid=")
                && !sid.is_empty()
            {
                let mut hasher = Sha256::new();
                hasher.update(b"danmaku-sid:");
                hasher.update(sid.as_bytes());
                if let Some(tok) = session_tok {
                    hasher.update(b":");
                    hasher.update(tok.as_bytes());
                }
                let digest = hasher.finalize();
                let mut hex = String::with_capacity(36);
                hex.push_str("sid:");
                for b in &digest[..16] {
                    use std::fmt::Write as _;
                    let _ = write!(&mut hex, "{b:02x}");
                }
                return Some(hex);
            }
        }
    }
    match (peer, session_tok) {
        (Some(addr), Some(tok)) => Some(format!("ip:{}:s:{tok}", addr.ip().to_canonical())),
        (Some(addr), None) => Some(format!("ip:{}", addr.ip().to_canonical())),
        (None, Some(tok)) => Some(format!("s:{tok}")),
        (None, None) => None,
    }
}

#[derive(Clone)]
struct SharedDanmakuPermit(Arc<std::sync::Mutex<Option<OwnedSemaphorePermit>>>);

impl SharedDanmakuPermit {
    fn new(permit: OwnedSemaphorePermit) -> Self {
        Self(Arc::new(std::sync::Mutex::new(Some(permit))))
    }

    fn release(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .is_some()
    }

    fn is_held(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }
}

struct DanmakuLeaseEntry {
    id: u64,
    client: String,
    conn: Option<String>,
    cancel: tokio_util::sync::CancellationToken,
    permit: SharedDanmakuPermit,
}

impl DanmakuLeaseEntry {
    fn evict(&self) {
        self.permit.release();
        self.cancel.cancel();
    }
}

#[derive(Clone, Default)]
struct DanmakuLeases {
    inner: Arc<std::sync::Mutex<(u64, Vec<DanmakuLeaseEntry>)>>,
}

fn danmaku_leases() -> &'static DanmakuLeases {
    static LEASES: OnceLock<DanmakuLeases> = OnceLock::new();
    LEASES.get_or_init(DanmakuLeases::default)
}

struct DanmakuLeaseRegistration {
    leases: DanmakuLeases,
    lease_id: Option<u64>,
    cancel: tokio_util::sync::CancellationToken,
    permit: SharedDanmakuPermit,
}

impl Drop for DanmakuLeaseRegistration {
    fn drop(&mut self) {
        self.permit.release();
        self.cancel.cancel();
        if let Some(id) = self.lease_id {
            let mut guard = self
                .leases
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.1.retain(|e| e.id != id && e.permit.is_held());
        }
    }
}

fn acquire_danmaku_lease(
    limit: &Arc<Semaphore>,
    leases: &DanmakuLeases,
    client_key: Option<String>,
    conn_id: Option<String>,
    is_reconnect: bool,
) -> Option<(SharedDanmakuPermit, DanmakuLeaseRegistration)> {
    if let Some(client) = client_key.as_deref() {
        let mut guard = leases
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.1.retain(|e| e.permit.is_held());

        let mut evicted_by_conn = false;
        if let Some(conn) = conn_id.as_deref() {
            let mut matched = Vec::new();
            guard.1.retain(|e| {
                if e.client == client && e.conn.as_deref() == Some(conn) {
                    matched.push((e.permit.clone(), e.cancel.clone()));
                    false
                } else {
                    true
                }
            });
            for (permit, cancel) in &matched {
                permit.release();
                cancel.cancel();
            }
            evicted_by_conn = !matched.is_empty();
        }

        if !evicted_by_conn {
            let client_count = guard.1.iter().filter(|e| e.client == client).count();
            if (is_reconnect || client_count >= PER_CLIENT_DANMAKU_LIMIT)
                && let Some(pos) = guard.1.iter().position(|e| e.client == client)
            {
                guard.1.remove(pos).evict();
            }
        }
    }

    let permit = match limit.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            // 全局 32 路已满时，若当前客户端自身仍持有旧连接（如 EventSource 自动重连），优先回收自己的旧槽位
            if let Some(client) = client_key.as_deref() {
                let mut guard = leases
                    .inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.1.retain(|e| e.permit.is_held());
                if let Some(pos) = guard.1.iter().position(|e| e.client == client) {
                    guard.1.remove(pos).evict();
                }
            }
            limit.clone().try_acquire_owned().ok()?
        }
    };

    let shared = SharedDanmakuPermit::new(permit);
    let cancel = tokio_util::sync::CancellationToken::new();
    let lease_id = client_key.map(|client| {
        let mut guard = leases
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.0 += 1;
        let id = guard.0;
        guard.1.push(DanmakuLeaseEntry {
            id,
            client,
            conn: conn_id,
            cancel: cancel.clone(),
            permit: shared.clone(),
        });
        id
    });
    Some((
        shared.clone(),
        DanmakuLeaseRegistration {
            leases: leases.clone(),
            lease_id,
            cancel,
            permit: shared,
        },
    ))
}

fn danmaku_limit_reached() -> Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        format!("实时弹幕连接数已达上限（进程内最多 {MAX_DANMAKU_CONNECTIONS} 路）"),
    )
        .into_response()
}

/// 把一路弹幕广播编成 SSE 事件流；掉队跳过，发送端 drop 后结束。
fn danmaku_events(
    id: i64,
    rx: tokio::sync::broadcast::Receiver<DanmakuEvent>,
) -> impl futures::Stream<Item = Result<Event, std::convert::Infallible>> {
    futures::stream::unfold(rx, move |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(event) => {
                    let Some(frame) = DanmakuFrame::from_event(id, &event) else {
                        continue;
                    };
                    let Ok(json) = serde_json::to_string(&frame) else {
                        continue;
                    };
                    return Some((Ok(Event::default().event(frame.kind).data(json)), rx));
                }
                Err(RecvError::Lagged(skipped)) => {
                    debug!(id, skipped, "实时弹幕订阅者掉队，跳过");
                }
                Err(RecvError::Closed) => return None,
            }
        }
    })
}

/// 把若干路弹幕广播合成一条 SSE。许可随响应体活，客户端断开即释放；
/// 所有路的录制都结束后流结束。
pub fn danmaku_response(
    receivers: Vec<(i64, tokio::sync::broadcast::Receiver<DanmakuEvent>)>,
    permit: OwnedSemaphorePermit,
) -> Response {
    let shared = SharedDanmakuPermit::new(permit);
    danmaku_response_with_options(
        receivers,
        shared,
        None,
        DANMAKU_KEEPALIVE_INTERVAL,
        DANMAKU_SEND_TIMEOUT,
        MAX_DANMAKU_STREAM_LIFETIME,
    )
}

fn danmaku_response_with_options(
    receivers: Vec<(i64, tokio::sync::broadcast::Receiver<DanmakuEvent>)>,
    shared_permit: SharedDanmakuPermit,
    lease_guard: Option<DanmakuLeaseRegistration>,
    keepalive_interval: Duration,
    send_timeout: Duration,
    max_lifetime: Duration,
) -> Response {
    let mut merged = futures::stream::select_all(
        receivers
            .into_iter()
            .map(|(id, rx)| Box::pin(danmaku_events(id, rx))),
    );
    let cancel = lease_guard
        .as_ref()
        .map(|g| g.cancel.clone())
        .unwrap_or_default();
    let pump_cancel = cancel.clone();
    let pump_permit = shared_permit.clone();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Event, std::convert::Infallible>>(1);

    tokio::spawn(async move {
        use futures::StreamExt as _;

        let ka_period = keepalive_interval.max(Duration::from_millis(10));
        let mut keepalive =
            tokio::time::interval_at(tokio::time::Instant::now() + ka_period, ka_period);
        keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let deadline = tokio::time::Instant::now() + max_lifetime;

        loop {
            let next_event = tokio::select! {
                biased;
                _ = pump_cancel.cancelled() => break,
                _ = tx.closed() => break,
                _ = tokio::time::sleep_until(deadline) => break,
                maybe = merged.next() => match maybe {
                    Some(ev) => ev,
                    None => break,
                },
                _ = keepalive.tick() => Ok(Event::default().comment("keep-alive")),
            };

            let delivered = tokio::select! {
                biased;
                _ = pump_cancel.cancelled() => Err(()),
                _ = tokio::time::sleep_until(deadline) => Err(()),
                _ = tokio::time::sleep(send_timeout) => Err(()),
                res = tx.send(next_event) => res.map_err(|_| ()),
            };
            if delivered.is_err() {
                break;
            }
        }
        pump_permit.release();
    });

    let stream = HoldPermit {
        rx,
        permit: shared_permit,
        cancel,
        _lease: lease_guard,
    };
    let mut response = Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(keepalive_interval)
                .text("keep-alive"),
        )
        .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
        .headers_mut()
        .insert("X-Accel-Buffering", HeaderValue::from_static("no"));
    response
}

/// 让连接许可与租约随 SSE 流一起活；同步 drop 时立即归还许可。
struct HoldPermit {
    rx: tokio::sync::mpsc::Receiver<Result<Event, std::convert::Infallible>>,
    permit: SharedDanmakuPermit,
    cancel: tokio_util::sync::CancellationToken,
    _lease: Option<DanmakuLeaseRegistration>,
}

impl Drop for HoldPermit {
    fn drop(&mut self) {
        self.permit.release();
        self.cancel.cancel();
    }
}

impl futures::Stream for HoldPermit {
    type Item = Result<Event, std::convert::Infallible>;
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

/// 一次响应里最多容忍多少次掉队重对齐；再多说明客户端带宽长期跟不上，结束响应交给播放器
/// （它会显示原因并按自己的策略重连）。
pub const MAX_RESYNCS_PER_RESPONSE: u32 = 20;
/// 实时转发时把已经攒在广播缓冲里的多个分块合并成一个响应块的上限：客户端追赶积压时
/// 少写几次 socket / 少几个 chunked 帧；没有积压时一个分块就是一个响应块，不加任何延迟。
pub const COALESCE_BYTES: usize = 64 * 1024;

/// 一条中转预览连接在进程一级的身份与槽位，随响应体一起活。
pub struct LiveGuard {
    ticket: PreviewTicket,
    lease: LeaseBinding,
    _global: PreviewSlot,
}

/// 中转预览响应为什么结束，只用于日志。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndReason {
    /// 响应体被 drop 而流自己没结束：客户端断开（或服务退出）
    ClientGone,
    /// 满员时被新打开的预览挤掉
    Evicted(SlotScope),
    /// 客户端主动释放（播放器销毁 / 切档位 / 关弹层 / 页面关闭）
    Released,
    /// 页面的心跳连接断开或心跳超时
    LeaseLost,
    /// 一直没有心跳：没带会话的客户端，或页面的心跳连接迟迟没连上
    LeaseExpired,
    /// 到了单条连接的最长寿命
    Expired,
    /// 写入端换代（断流重试 / 换直链 / 录制结束）
    SinkClosed,
    /// 客户端长期跟不上，掉队重对齐次数超限或重对齐失败
    Lagging,
}

impl EndReason {
    fn as_str(self) -> &'static str {
        match self {
            EndReason::ClientGone => "客户端断开",
            EndReason::Evicted(SlotScope::Room) => "被挤掉（该直播间已满）",
            EndReason::Evicted(SlotScope::Process) => "被挤掉（进程内已满）",
            EndReason::Released => "客户端释放",
            EndReason::LeaseLost => "租约断开（心跳连接断开或超时）",
            EndReason::LeaseExpired => "无租约（宽限期内没有心跳）",
            EndReason::Expired => "到达最长时长",
            EndReason::SinkClosed => "录制端换代或结束",
            EndReason::Lagging => "客户端持续掉队",
        }
    }
}

struct LiveBody {
    id: i64,
    format: PreviewFormat,
    hub: PreviewHub,
    snapshot: VecDeque<Bytes>,
    /// 持有该路的连接许可；`rx` 是实时接收端。掉队重对齐时被 take 走再换新的
    subscription: Option<Subscription>,
    /// 合并分块时 `try_recv` 撞上的掉队，留到下一轮按掉队处理
    pending_lag: Option<u64>,
    resyncs: u32,
    /// 最长寿命的计时器；`None` 为不限
    deadline: Option<Pin<Box<Sleep>>>,
    opened: Instant,
    bytes_sent: u64,
    /// 流自己结束时记下原因；`None` 表示是被 drop 的（客户端断开）
    end: Option<EndReason>,
    guard: LiveGuard,
}

impl LiveBody {
    /// 结束响应：记下原因后返回 `None`，`unfold` 随即 drop 状态、释放两个许可。
    fn finish<T>(&mut self, reason: EndReason) -> Option<T> {
        self.end = Some(reason);
        None
    }
}

impl From<TicketEnd> for EndReason {
    fn from(cause: TicketEnd) -> Self {
        match cause {
            TicketEnd::Evicted(scope) => EndReason::Evicted(scope),
            TicketEnd::Released => EndReason::Released,
            TicketEnd::LeaseLost => EndReason::LeaseLost,
        }
    }
}

async fn expiry(deadline: &mut Option<Pin<Box<Sleep>>>) {
    match deadline {
        Some(sleep) => sleep.as_mut().await,
        None => std::future::pending().await,
    }
}

/// 实时分块到手后，把广播缓冲里已经攒着的后续分块（客户端在追赶积压时才会有）
/// 一起合并成一个响应块，最多 [`COALESCE_BYTES`]；缓冲空着就原样返回、不复制。
/// 途中 `try_recv` 报告掉队时停止合并，把掉队数交回调用方处理。
fn coalesce(rx: &mut broadcast::Receiver<Bytes>, first: Bytes) -> (Bytes, Option<u64>) {
    use tokio::sync::broadcast::error::TryRecvError;
    if first.len() >= COALESCE_BYTES || rx.is_empty() {
        return (first, None);
    }
    let mut out = BytesMut::with_capacity(COALESCE_BYTES);
    out.extend_from_slice(&first);
    loop {
        match rx.try_recv() {
            Ok(chunk) => {
                out.extend_from_slice(&chunk);
                if out.len() >= COALESCE_BYTES {
                    return (out.freeze(), None);
                }
            }
            Err(TryRecvError::Lagged(skipped)) => return (out.freeze(), Some(skipped)),
            Err(TryRecvError::Empty | TryRecvError::Closed) => return (out.freeze(), None),
        }
    }
}

impl Drop for LiveBody {
    /// 客户端断开、被挤掉、到期、掉队或写入端换代都走到这里：两个许可随之释放
    fn drop(&mut self) {
        info!(
            id = self.id,
            conn = self.guard.ticket.id(),
            format = self.format.as_str(),
            duration_secs = self.opened.elapsed().as_secs(),
            bytes_sent = self.bytes_sent,
            resyncs = self.resyncs,
            reason = self.end.unwrap_or(EndReason::ClientGone).as_str(),
            "直播预览结束，释放许可"
        );
    }
}

enum Next {
    Received(Result<Bytes, RecvError>),
    End(EndReason),
}

/// 把订阅编成 chunked 响应：快照分块先发，之后逐个转发实时分块；掉队时原地重对齐。
///
/// 两个许可（该路、进程）都随响应体一起活，客户端断开或响应结束即释放。响应在这些情况下
/// 主动结束（流返回 `None`，chunked 正常收尾，连接可以继续 keep-alive）：`guard` 的票被结束
/// （挤掉 / 客户端释放 / 心跳断开）、租约到期、到了 `lifetime`、写入端换代、客户端持续掉队。
pub fn live_response(
    id: i64,
    hub: PreviewHub,
    mut subscription: Subscription,
    guard: LiveGuard,
    lifetime: Option<Duration>,
) -> Response {
    let format = subscription.format;
    let state = LiveBody {
        id,
        format,
        hub,
        snapshot: VecDeque::from(std::mem::take(&mut subscription.snapshot)),
        subscription: Some(subscription),
        pending_lag: None,
        resyncs: 0,
        deadline: lifetime.map(|d| Box::pin(tokio::time::sleep(d))),
        opened: Instant::now(),
        bytes_sent: 0,
        end: None,
        guard,
    };
    let stream = futures::stream::unfold(state, move |mut state| async move {
        loop {
            if let Some(cause) = state.guard.ticket.ended_by() {
                return state.finish(cause.into());
            }
            if let Some(chunk) = state.snapshot.pop_front() {
                state.bytes_sent += chunk.len() as u64;
                return Some((Ok::<Bytes, std::io::Error>(chunk), state));
            }
            let next = match state.pending_lag.take() {
                Some(skipped) => Next::Received(Err(RecvError::Lagged(skipped))),
                None => {
                    let Some(subscription) = state.subscription.as_mut() else {
                        return state.finish(EndReason::Lagging);
                    };
                    tokio::select! {
                        biased;
                        cause = state.guard.ticket.ended() => Next::End(cause.into()),
                        _ = state.guard.lease.lapsed() => Next::End(EndReason::LeaseExpired),
                        _ = expiry(&mut state.deadline) => Next::End(EndReason::Expired),
                        received = subscription.rx.recv() => Next::Received(received),
                    }
                }
            };
            match next {
                Next::End(reason) => return state.finish(reason),
                Next::Received(Ok(chunk)) => {
                    let Some(subscription) = state.subscription.as_mut() else {
                        return state.finish(EndReason::Lagging);
                    };
                    let (chunk, lagged) = coalesce(&mut subscription.rx, chunk);
                    state.pending_lag = lagged;
                    state.bytes_sent += chunk.len() as u64;
                    return Some((Ok(chunk), state));
                }
                Next::Received(Err(RecvError::Lagged(skipped))) => {
                    // 慢客户端：丢掉的数据没法补，但不必断开——从最近的关键帧重新对齐，
                    // 快照里不再带文件头（fMP4 的 init segment 除外，MSE 接受中途再来一份）
                    state.resyncs += 1;
                    if state.resyncs > MAX_RESYNCS_PER_RESPONSE {
                        warn!(
                            id = state.id,
                            skipped,
                            resyncs = state.resyncs,
                            "预览客户端持续落后于录制进度，结束响应"
                        );
                        return state.finish(EndReason::Lagging);
                    }
                    warn!(
                        id = state.id,
                        skipped,
                        resyncs = state.resyncs,
                        "预览客户端落后于录制进度，从最近的关键帧重新对齐"
                    );
                    let Some(previous) = state.subscription.take() else {
                        return state.finish(EndReason::Lagging);
                    };
                    let again = tokio::select! {
                        biased;
                        cause = state.guard.ticket.ended() => return state.finish(cause.into()),
                        _ = state.guard.lease.lapsed() => return state.finish(EndReason::LeaseExpired),
                        _ = expiry(&mut state.deadline) => return state.finish(EndReason::Expired),
                        again = state.hub.resubscribe(previous, SUBSCRIBE_TIMEOUT) => again,
                    };
                    let Ok(again) = again else {
                        return state.finish(EndReason::Lagging);
                    };
                    state.snapshot = if format == PreviewFormat::Fmp4 {
                        again.snapshot.iter().cloned().collect()
                    } else {
                        again.snapshot_after_header().iter().cloned().collect()
                    };
                    state.subscription = Some(again);
                }
                // 写入端换代（拉流结束 / 断流重试）：新连接会拿到新的序列头
                Next::Received(Err(RecvError::Closed)) => {
                    return state.finish(EndReason::SinkClosed);
                }
            }
        }
    });
    let mut response = Body::from_stream(stream).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(format.content_type()),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    // 反向代理不要攒着再发
    headers.insert("X-Accel-Buffering", HeaderValue::from_static("no"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use biliup::downloader::preview::{ChunkKind, PreviewFormat, flv};

    /// 响应体 = 快照（文件头 + 序列头 + GOP）+ 实时分块，写入端 drop 后响应结束；
    /// 头部声明 FLV 类型、禁止缓存、不带 Content-Length（chunked）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_response_streams_snapshot_then_live_chunks_and_ends_with_the_sink() {
        let hub = PreviewHub::new(4);
        let mut sink = hub.attach(PreviewFormat::Flv);
        sink.push(ChunkKind::Header, Bytes::from_static(&flv::FILE_HEADER));
        sink.push(ChunkKind::SequenceHeader(9), Bytes::from_static(b"avc"));
        sink.push(ChunkKind::Keyframe, Bytes::from_static(b"K1"));
        let pending = tokio::spawn({
            let hub = hub.clone();
            async move { hub.subscribe(Duration::from_secs(5)).await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        sink.push(ChunkKind::Media, Bytes::from_static(b"p2"));
        let subscription = pending.await.unwrap().unwrap();
        let response = live_response(1, hub.clone(), subscription, test_guard(), None);

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "video/x-flv"
        );
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        assert!(response.headers().get(header::CONTENT_LENGTH).is_none());

        sink.push(ChunkKind::Media, Bytes::from_static(b"p3"));
        sink.push(ChunkKind::Keyframe, Bytes::from_static(b"K4"));
        drop(sink);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let mut expected = Vec::new();
        expected.extend_from_slice(&flv::FILE_HEADER);
        expected.extend_from_slice(b"avc");
        expected.extend_from_slice(b"K1");
        expected.extend_from_slice(b"p2");
        expected.extend_from_slice(b"p3");
        expected.extend_from_slice(b"K4");
        assert_eq!(&body[..], &expected[..]);
    }

    /// 掉队时不结束响应：从最近的关键帧重新对齐，续上的快照不再带 FLV 文件头，
    /// 但带序列头（掉队期间可能换过）；响应体里文件头只出现一次。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lagged_client_is_realigned_in_place_instead_of_disconnected() {
        use biliup::downloader::preview::BROADCAST_CAPACITY_FLV;
        let hub = PreviewHub::new(4);
        let mut sink = hub
            .attach(PreviewFormat::Flv)
            .with_snapshot_window(Duration::ZERO);
        sink.push(ChunkKind::Header, Bytes::from_static(&flv::FILE_HEADER));
        sink.push(ChunkKind::SequenceHeader(9), Bytes::from_static(b"avc"));
        sink.push(ChunkKind::Keyframe, Bytes::from_static(b"K1"));
        let pending = tokio::spawn({
            let hub = hub.clone();
            async move { hub.subscribe(Duration::from_secs(5)).await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        sink.push(ChunkKind::Media, Bytes::from_static(b"p2"));
        let subscription = pending.await.unwrap().unwrap();
        let response = live_response(1, hub.clone(), subscription, test_guard(), None);

        // 响应体还没被读，写入端推满缓冲再多一些：接收端必然掉队
        for _ in 0..(BROADCAST_CAPACITY_FLV + 100) {
            sink.push(ChunkKind::Media, Bytes::from_static(b"x"));
        }
        // 读取任务：先拿到快照，撞上掉队 → 向写入端要新快照（要等下一个关键帧）
        let reader = tokio::spawn(async move {
            axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        sink.push(ChunkKind::Keyframe, Bytes::from_static(b"K9"));
        tokio::time::sleep(Duration::from_millis(20)).await;
        sink.push(ChunkKind::Media, Bytes::from_static(b"p10"));
        drop(sink);
        let body = reader.await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.starts_with("FLV"), "{text}");
        assert!(
            text.ends_with("avcK9p10"),
            "resync = seq header + new GOP, got {text}"
        );
        assert_eq!(text.matches("FLV").count(), 1, "file header only once");
        assert!(
            !text.contains("xx"),
            "no stale chunks after the lag: {text}"
        );
    }

    /// 合并：缓冲里攒着的分块合成一个响应块（不超过上限）；缓冲空时原样返回；
    /// 途中掉队交回调用方。
    #[tokio::test]
    async fn coalesce_merges_backlog_and_reports_lag() {
        let (tx, mut rx) = broadcast::channel::<Bytes>(4);
        tx.send(Bytes::from_static(b"a")).unwrap();
        let first = rx.recv().await.unwrap();
        let (out, lag) = coalesce(&mut rx, first);
        assert_eq!(&out[..], b"a");
        assert!(lag.is_none());

        tx.send(Bytes::from_static(b"b")).unwrap();
        tx.send(Bytes::from_static(b"c")).unwrap();
        tx.send(Bytes::from_static(b"d")).unwrap();
        let first = rx.recv().await.unwrap();
        let (out, lag) = coalesce(&mut rx, first);
        assert_eq!(&out[..], b"bcd");
        assert!(lag.is_none());
        assert!(rx.is_empty());

        // 上限：单个大分块不合并
        let big = Bytes::from(vec![0u8; COALESCE_BYTES]);
        tx.send(big.clone()).unwrap();
        tx.send(Bytes::from_static(b"e")).unwrap();
        let first = rx.recv().await.unwrap();
        let (out, _) = coalesce(&mut rx, first);
        assert_eq!(out.len(), COALESCE_BYTES);
        assert_eq!(rx.recv().await.unwrap(), Bytes::from_static(b"e"));

        // 掉队：合并到掉队处为止，把跳过数交回
        for i in 0..8u8 {
            tx.send(Bytes::from(vec![i])).unwrap();
        }
        assert!(matches!(rx.recv().await, Err(RecvError::Lagged(_))));
        let first = rx.recv().await.unwrap();
        tx.send(Bytes::from_static(b"f")).unwrap();
        for _ in 0..6 {
            tx.send(Bytes::from_static(b"g")).unwrap();
        }
        let (out, lag) = coalesce(&mut rx, first);
        assert!(!out.is_empty());
        assert!(lag.is_some(), "lag during coalescing must be reported");
    }

    #[test]
    fn subscribe_errors_map_to_http_statuses() {
        assert_eq!(
            subscribe_error_response(1, SubscribeError::Unavailable("ffmpeg".into())).status(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );
        assert_eq!(
            subscribe_error_response(1, SubscribeError::TooManySubscribers(4)).status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        let not_attached = subscribe_error_response(1, SubscribeError::NotAttached);
        assert_eq!(not_attached.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            not_attached.headers().get(header::RETRY_AFTER).unwrap(),
            "3"
        );
        assert_eq!(
            subscribe_error_response(1, SubscribeError::Timeout).status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[test]
    fn direct_capability_follows_the_measured_platform_table() {
        for platform in ["bilibili", "douyin", "huya", "douyu"] {
            let cap = direct_capability(platform);
            assert!(cap.capable, "{platform}");
            assert!(cap.reason.is_none());
        }
        let twitch = direct_capability("twitch");
        assert!(!twitch.capable);
        assert!(twitch.reason.unwrap().contains("Origin"));
        assert!(!direct_capability("youtube").capable);
        // 容器由直链后缀决定播放器：flv → mpegts.js，m3u8 → hls.js
        assert_eq!(
            direct_format("https://x.bilivideo.com/a_2500.flv?expires=1"),
            Some("flv")
        );
        assert_eq!(
            direct_format("https://x.bilivideo.com/live-bvc/1/index.m3u8?expires=1"),
            Some("hls")
        );
        assert_eq!(
            direct_format("https://usher.ttvnw.net/api/channel/hls/x.m3u8?sig=a"),
            Some("hls")
        );
        assert_eq!(direct_format("https://x/y.mp4"), None);
    }

    /// 去抖：5 s 内同一房间复用上一次的直链（标 `cached`），不同房间互不影响，过了窗口就不复用。
    #[test]
    fn live_url_is_debounced_per_room() {
        let sample = |url: &str| LiveUrlResponse {
            url: url.into(),
            format: Some("flv"),
            platform: "douyu".into(),
            expires_at: None,
            direct: DirectCapability {
                capable: true,
                reason: None,
            },
            cached: false,
        };
        let t0 = Instant::now();
        assert!(recent_live_url(9001, t0).is_none());
        remember_live_url(9001, t0, &sample("https://cdn/a.flv?token=1"));
        let hit = recent_live_url(9001, t0 + Duration::from_secs(4)).unwrap();
        assert!(hit.cached);
        assert_eq!(hit.url, "https://cdn/a.flv?token=1");
        assert!(recent_live_url(9002, t0 + Duration::from_secs(1)).is_none());
        assert!(recent_live_url(9001, t0 + LIVE_URL_DEBOUNCE).is_none());
        // 新取的覆盖旧的
        remember_live_url(
            9001,
            t0 + Duration::from_secs(10),
            &sample("https://cdn/a.flv?token=2"),
        );
        assert_eq!(
            recent_live_url(9001, t0 + Duration::from_secs(11))
                .unwrap()
                .url,
            "https://cdn/a.flv?token=2"
        );
        assert!(
            LiveUrlQuery {
                fresh: Some("1".into())
            }
            .wants_fresh()
        );
        assert!(
            LiveUrlQuery {
                fresh: Some("true".into())
            }
            .wants_fresh()
        );
        assert!(
            !LiveUrlQuery {
                fresh: Some("0".into())
            }
            .wants_fresh()
        );
        assert!(!LiveUrlQuery::default().wants_fresh());
    }

    #[test]
    fn expiry_is_read_from_known_query_parameters() {
        assert_eq!(
            estimate_expiry("https://x.bilivideo.com/a.flv?a=1&expires=1790073449&len=0"),
            Some(1790073449)
        );
        assert_eq!(
            estimate_expiry("https://pull-flv-q11.douyincdn.com/a.flv?expire=1790678986&sign=x"),
            Some(1790678986)
        );
        // 虎牙 wsTime 是十六进制
        assert_eq!(
            estimate_expiry("https://tx.flv.huya.com/a.flv?wsSecret=x&wsTime=6ab3aa97"),
            Some(0x6ab3aa97)
        );
        // 斗鱼 expire=300 是相对秒数，不算
        assert_eq!(
            estimate_expiry("https://ws1a.douyucdn.cn/a.flv?wsAuth=x&expire=300&token=y"),
            None
        );
        assert_eq!(estimate_expiry("https://x/a.flv"), None);
        assert_eq!(estimate_expiry("https://x/a.flv?"), None);
    }

    /// 弹幕 SSE：Chat / Gift / SuperChat / GuardBuy 各成一条 `event:` + JSON `data:`，
    /// Enter / Other 不出现；掉队跳过；发送端全部 drop 后流结束。
    #[tokio::test]
    async fn danmaku_sse_maps_events_and_ends_when_the_recorder_is_gone() {
        use danmaku_client::message::EnterMessage;
        use danmaku_client::{ChatMessage, GiftMessage};
        let (tx, rx) = tokio::sync::broadcast::channel(8);
        // 各测试用自己的信号量，别和并行跑的其它测试抢全局那把
        let limit = Arc::new(Semaphore::new(1));
        let permit = limit.clone().try_acquire_owned().unwrap();
        let response = danmaku_response(vec![(7, rx)], permit);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/event-stream"
        );
        tx.send(DanmakuEvent::Chat(
            ChatMessage::new("你好".into())
                .with_name("观众A")
                .with_color(0xff0000),
        ))
        .unwrap();
        tx.send(DanmakuEvent::Enter(EnterMessage {
            name: "路人".into(),
            uid: None,
            timestamp: chrono::Utc::now(),
        }))
        .unwrap();
        tx.send(DanmakuEvent::Gift(GiftMessage {
            name: "土豪".into(),
            uid: 1,
            gift_name: "小心心".into(),
            price: 0,
            num: 3,
            content: String::new(),
            timestamp: chrono::Utc::now(),
        }))
        .unwrap();
        drop(tx);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            text.contains(
                "event: danmaku\ndata: {\"id\":7,\"kind\":\"danmaku\",\"text\":\"你好\",\"name\":\"观众A\",\"color\":16711680"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "event: gift\ndata: {\"id\":7,\"kind\":\"gift\",\"text\":\"土豪 送出 小心心 ×3\""
            ),
            "{text}"
        );
        assert!(!text.contains("路人"), "{text}");
        // 响应体读完即 drop，许可随之释放
        assert_eq!(limit.available_permits(), 1);
    }

    /// 复用：两路广播合成一条 SSE，每条事件带各自的 id；两路发送端都 drop 后流才结束。
    #[tokio::test]
    async fn multiplexed_danmaku_tags_each_event_with_its_room_id() {
        use danmaku_client::ChatMessage;
        let (tx_a, rx_a) = tokio::sync::broadcast::channel(8);
        let (tx_b, rx_b) = tokio::sync::broadcast::channel(8);
        // 各测试用自己的信号量，别和并行跑的其它测试抢全局那把
        let limit = Arc::new(Semaphore::new(1));
        let permit = limit.clone().try_acquire_owned().unwrap();
        let response = danmaku_response(vec![(1, rx_a), (3, rx_b)], permit);
        tx_a.send(DanmakuEvent::Chat(ChatMessage::new("来自1".into())))
            .unwrap();
        tx_b.send(DanmakuEvent::Chat(ChatMessage::new("来自3".into())))
            .unwrap();
        drop(tx_a);
        // a 结束了 b 还在：流不能结束
        tx_b.send(DanmakuEvent::Chat(ChatMessage::new("b还在".into())))
            .unwrap();
        drop(tx_b);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            text.contains("{\"id\":1,\"kind\":\"danmaku\",\"text\":\"来自1\""),
            "{text}"
        );
        assert!(
            text.contains("{\"id\":3,\"kind\":\"danmaku\",\"text\":\"来自3\""),
            "{text}"
        );
        assert!(text.contains("b还在"), "{text}");
        // 响应体读完即 drop，许可随之释放
        assert_eq!(limit.available_permits(), 1);
    }

    #[test]
    fn danmaku_frame_skips_enter_and_other() {
        use danmaku_client::message::EnterMessage;
        assert!(
            DanmakuFrame::from_event(
                1,
                &DanmakuEvent::Other {
                    raw_data: "x".into()
                }
            )
            .is_none()
        );
        assert!(
            DanmakuFrame::from_event(
                1,
                &DanmakuEvent::Enter(EnterMessage {
                    name: "a".into(),
                    uid: Some(1),
                    timestamp: chrono::Utc::now(),
                })
            )
            .is_none()
        );
    }

    /// 测试用的进程一级身份：各测试用自己的池，别和并行跑的其它测试抢全局那个
    fn test_guard() -> LiveGuard {
        guard_in(
            &PreviewSlots::new(SlotScope::Process, MAX_PREVIEW_CONNECTIONS),
            &PreviewTicket::new(),
        )
    }

    fn guard_in(process: &PreviewSlots, ticket: &PreviewTicket) -> LiveGuard {
        leased_guard(process, ticket, &lease::Leases::default(), Some("test"))
    }

    fn leased_guard(
        process: &PreviewSlots,
        ticket: &PreviewTicket,
        leases: &lease::Leases,
        session: Option<&str>,
    ) -> LiveGuard {
        let (global, _) = process.acquire(ticket, true).unwrap();
        let conn = format!("c{}", ticket.id());
        LiveGuard {
            ticket: ticket.clone(),
            lease: leases.bind(session, Some(&conn), ticket),
            _global: global,
        }
    }

    /// 以 `ticket` 订阅；写入端要在请求发出后再推一块才会回应，所以放进任务里
    fn open(
        hub: &PreviewHub,
        ticket: &PreviewTicket,
    ) -> tokio::task::JoinHandle<Result<Subscription, SubscribeError>> {
        let (hub, ticket) = (hub.clone(), ticket.clone());
        tokio::spawn(async move {
            let (slot, _) = hub.reserve(&ticket, true)?;
            hub.subscribe_reserved(slot, None, Duration::from_secs(5))
                .await
        })
    }

    /// 进程级槽位与该路的接收端都随响应体存在，响应体 drop 后立刻释放。
    #[tokio::test]
    async fn global_slot_is_released_with_the_response_body() {
        let process = PreviewSlots::new(SlotScope::Process, MAX_PREVIEW_CONNECTIONS);
        let hub = PreviewHub::new(4);
        let mut sink = hub.attach(PreviewFormat::MpegTs);
        sink.push(ChunkKind::Keyframe, Bytes::from_static(&[0x47, 0, 0, 0]));
        let ticket = PreviewTicket::new();
        let pending = open(&hub, &ticket);
        tokio::time::sleep(Duration::from_millis(20)).await;
        sink.push(ChunkKind::Media, Bytes::from_static(&[0x47, 1, 1, 1]));
        let subscription = pending.await.unwrap().unwrap();
        let response = live_response(
            1,
            hub.clone(),
            subscription,
            guard_in(&process, &ticket),
            None,
        );
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "video/mp2t"
        );
        assert_eq!(process.occupied(), 1);
        assert_eq!(hub.subscribers(), 1);
        assert_eq!(sink.receiver_count(), 1);
        drop(response);
        assert_eq!(process.occupied(), 0);
        assert_eq!(hub.subscribers(), 0);
        assert_eq!(sink.receiver_count(), 0);
    }

    /// 同一直播间满员时新打开的预览挤掉最早的那条：旧响应自己正常结束（不是被掐断），
    /// 两级槽位与接收端随之释放，槽位里只剩新来的。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn evicted_response_ends_and_releases_both_slots() {
        let process = PreviewSlots::new(SlotScope::Process, MAX_PREVIEW_CONNECTIONS);
        let hub = PreviewHub::new(1);
        let mut sink = hub.attach(PreviewFormat::Flv);
        sink.push(ChunkKind::Header, Bytes::from_static(&flv::FILE_HEADER));
        sink.push(ChunkKind::Keyframe, Bytes::from_static(b"K1"));
        let old = PreviewTicket::new();
        let pending = open(&hub, &old);
        tokio::time::sleep(Duration::from_millis(20)).await;
        sink.push(ChunkKind::Media, Bytes::from_static(b"p2"));
        let subscription = pending.await.unwrap().unwrap();
        let response = live_response(1, hub.clone(), subscription, guard_in(&process, &old), None);
        let reader =
            tokio::spawn(
                async move { axum::body::to_bytes(response.into_body(), usize::MAX).await },
            );
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(process.occupied(), 1);

        let newcomer = PreviewTicket::new();
        let (_slot, evicted) = hub.reserve(&newcomer, true).unwrap();
        assert_eq!(evicted.map(|e| e.id), Some(old.id()));
        let body = tokio::time::timeout(Duration::from_secs(2), reader)
            .await
            .expect("the evicted response must end on its own")
            .unwrap()
            .expect("a clean end of stream, not an error");
        assert!(body.starts_with(&flv::FILE_HEADER));
        assert_eq!(process.occupied(), 0);
        assert_eq!(
            hub.subscribers(),
            1,
            "only the newcomer holds the room slot"
        );
        assert_eq!(sink.receiver_count(), 0, "the evicted receiver is gone");
    }

    /// 到了最长寿命就结束响应，哪怕写入端还在、客户端还在读；两级槽位随之释放。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn response_ends_when_its_lifetime_runs_out() {
        let process = PreviewSlots::new(SlotScope::Process, MAX_PREVIEW_CONNECTIONS);
        let hub = PreviewHub::new(4);
        let mut sink = hub.attach(PreviewFormat::Flv);
        sink.push(ChunkKind::Header, Bytes::from_static(&flv::FILE_HEADER));
        sink.push(ChunkKind::Keyframe, Bytes::from_static(b"K1"));
        let ticket = PreviewTicket::new();
        let pending = open(&hub, &ticket);
        tokio::time::sleep(Duration::from_millis(20)).await;
        sink.push(ChunkKind::Media, Bytes::from_static(b"p2"));
        let subscription = pending.await.unwrap().unwrap();
        let started = Instant::now();
        let response = live_response(
            1,
            hub.clone(),
            subscription,
            guard_in(&process, &ticket),
            Some(Duration::from_millis(300)),
        );
        let body = tokio::time::timeout(
            Duration::from_secs(3),
            axum::body::to_bytes(response.into_body(), usize::MAX),
        )
        .await
        .expect("the response must end at its lifetime")
        .unwrap();
        assert!(started.elapsed() >= Duration::from_millis(300));
        let mut expected = flv::FILE_HEADER.to_vec();
        expected.extend_from_slice(b"K1p2");
        assert_eq!(&body[..], &expected[..]);
        assert_eq!(ticket.ended_by(), None);
        assert!(hub.is_attached(), "the sink is still there");
        assert_eq!(process.occupied(), 0);
        assert_eq!(hub.subscribers(), 0);
        drop(sink);
    }

    async fn read_to_end(response: Response) -> Bytes {
        tokio::time::timeout(
            Duration::from_secs(3),
            axum::body::to_bytes(response.into_body(), usize::MAX),
        )
        .await
        .expect("the response must end on its own")
        .expect("a clean end of stream")
    }

    /// 客户端释放（`DELETE …/live?conn=`）：那条响应立刻正常收尾，两级槽位与租约登记都清掉。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn released_response_ends_and_frees_everything() {
        let process = PreviewSlots::new(SlotScope::Process, MAX_PREVIEW_CONNECTIONS);
        let leases = lease::Leases::default();
        let hub = PreviewHub::new(4);
        let mut sink = hub.attach(PreviewFormat::Flv);
        sink.push(ChunkKind::Header, Bytes::from_static(&flv::FILE_HEADER));
        sink.push(ChunkKind::Keyframe, Bytes::from_static(b"K1"));
        let ticket = PreviewTicket::new();
        let pending = open(&hub, &ticket);
        tokio::time::sleep(Duration::from_millis(20)).await;
        sink.push(ChunkKind::Media, Bytes::from_static(b"p2"));
        let subscription = pending.await.unwrap().unwrap();
        let guard = leased_guard(&process, &ticket, &leases, Some("page"));
        let response = live_response(1, hub.clone(), subscription, guard, None);
        let reader = tokio::spawn(read_to_end(response));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(leases.counts(), (1, 1));

        let started = Instant::now();
        assert!(leases.release(&format!("c{}", ticket.id())));
        reader.await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(ticket.ended_by(), Some(TicketEnd::Released));
        assert_eq!(process.occupied(), 0);
        assert_eq!(hub.subscribers(), 0);
        assert_eq!(leases.counts(), (0, 0));
        assert!(hub.is_attached());
        drop(sink);
    }

    /// 没有心跳（`curl` 之类）：宽限期一过响应就结束，哪怕客户端一直在读、写入端还在。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn response_without_a_heartbeat_ends_when_the_lease_lapses() {
        let process = PreviewSlots::new(SlotScope::Process, MAX_PREVIEW_CONNECTIONS);
        let leases = lease::Leases::with_timeout(Duration::from_millis(300));
        let hub = PreviewHub::new(4);
        let mut sink = hub.attach(PreviewFormat::Flv);
        sink.push(ChunkKind::Header, Bytes::from_static(&flv::FILE_HEADER));
        sink.push(ChunkKind::Keyframe, Bytes::from_static(b"K1"));
        let ticket = PreviewTicket::new();
        let pending = open(&hub, &ticket);
        tokio::time::sleep(Duration::from_millis(20)).await;
        sink.push(ChunkKind::Media, Bytes::from_static(b"p2"));
        let subscription = pending.await.unwrap().unwrap();
        let started = Instant::now();
        let guard = leased_guard(&process, &ticket, &leases, None);
        let response = live_response(1, hub.clone(), subscription, guard, None);
        let body = read_to_end(response).await;
        assert!(started.elapsed() >= Duration::from_millis(300));
        assert!(body.starts_with(&flv::FILE_HEADER));
        assert_eq!(
            ticket.ended_by(),
            None,
            "ended by the lapse, not by a ticket cause"
        );
        assert_eq!(process.occupied(), 0);
        assert_eq!(hub.subscribers(), 0);
        assert_eq!(leases.counts(), (0, 0));
        drop(sink);
    }

    /// 页面的心跳连接断开：该页面的预览立刻结束；有心跳时即使超过宽限期也照常推流。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn losing_the_heartbeat_ends_the_response() {
        let process = PreviewSlots::new(SlotScope::Process, MAX_PREVIEW_CONNECTIONS);
        let leases = lease::Leases::with_timeout(Duration::from_millis(200));
        let heartbeat = leases.heartbeat("page");
        let hub = PreviewHub::new(4);
        let mut sink = hub.attach(PreviewFormat::Flv);
        sink.push(ChunkKind::Header, Bytes::from_static(&flv::FILE_HEADER));
        sink.push(ChunkKind::Keyframe, Bytes::from_static(b"K1"));
        let ticket = PreviewTicket::new();
        let pending = open(&hub, &ticket);
        tokio::time::sleep(Duration::from_millis(20)).await;
        sink.push(ChunkKind::Media, Bytes::from_static(b"p2"));
        let subscription = pending.await.unwrap().unwrap();
        let guard = leased_guard(&process, &ticket, &leases, Some("page"));
        let response = live_response(1, hub.clone(), subscription, guard, None);
        let reader = tokio::spawn(read_to_end(response));
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            !reader.is_finished(),
            "a heartbeat keeps the preview past the grace period"
        );
        assert_eq!(process.occupied(), 1);

        drop(heartbeat);
        reader.await.unwrap();
        assert_eq!(ticket.ended_by(), Some(TicketEnd::LeaseLost));
        assert_eq!(process.occupied(), 0);
        assert_eq!(hub.subscribers(), 0);
        drop(sink);
    }

    /// 429 的正文写清是哪一级满了（前端原样显示）；只有自动重连才不挤别人。
    #[tokio::test]
    async fn too_many_bodies_name_the_full_scope() {
        let room = too_many_response(SlotScope::Room, 4);
        assert_eq!(room.status(), StatusCode::TOO_MANY_REQUESTS);
        let room = axum::body::to_bytes(room.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&room),
            "该直播间的预览连接数已达上限（每个直播间最多 4 路）"
        );
        let process = too_many_response(SlotScope::Process, MAX_PREVIEW_CONNECTIONS);
        assert_eq!(process.status(), StatusCode::TOO_MANY_REQUESTS);
        let process = axum::body::to_bytes(process.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&process),
            "预览连接数已达上限（进程内最多 16 路）"
        );

        assert!(LiveQuery::default().may_evict());
        let query = |v: &str| LiveQuery {
            reconnect: Some(v.into()),
            ..LiveQuery::default()
        };
        assert!(!query("1").may_evict());
        assert!(!query("true").may_evict());
        assert!(query("0").may_evict());
    }

    /// 被挤掉的响应以 chunked 终止块正常收尾，同一条 keep-alive 连接接着能发下一个请求
    /// （不会因为流返回 `None` 卡住连接）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn keep_alive_connection_is_reusable_after_an_evicted_response() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn read_until(socket: &mut tokio::net::TcpStream, buf: &mut Vec<u8>, needle: &[u8]) {
            let found = |buf: &[u8]| buf.windows(needle.len()).any(|w| w == needle);
            tokio::time::timeout(Duration::from_secs(3), async {
                let mut chunk = [0u8; 4096];
                while !found(buf) {
                    let n = socket.read(&mut chunk).await.unwrap();
                    assert!(n > 0, "connection closed: {}", String::from_utf8_lossy(buf));
                    buf.extend_from_slice(&chunk[..n]);
                }
            })
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {needle:?}"));
        }

        let process = PreviewSlots::new(SlotScope::Process, MAX_PREVIEW_CONNECTIONS);
        let hub = PreviewHub::new(1);
        let mut sink = hub.attach(PreviewFormat::Flv);
        sink.push(ChunkKind::Header, Bytes::from_static(&flv::FILE_HEADER));
        sink.push(ChunkKind::Keyframe, Bytes::from_static(b"K1"));
        let live = {
            let (hub, process) = (hub.clone(), process.clone());
            move || async move {
                let ticket = PreviewTicket::new();
                let (slot, _) = hub.reserve(&ticket, true).unwrap();
                let subscription = hub
                    .subscribe_reserved(slot, None, Duration::from_secs(5))
                    .await
                    .unwrap();
                live_response(1, hub, subscription, guard_in(&process, &ticket), None)
            }
        };
        let app = axum::Router::new()
            .route("/live", axum::routing::get(live))
            .route("/ping", axum::routing::get(|| async { "pong" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut socket = tokio::net::TcpStream::connect(addr).await.unwrap();
        socket
            .write_all(b"GET /live HTTP/1.1\r\nHost: test\r\n\r\n")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        sink.push(ChunkKind::Media, Bytes::from_static(b"p2"));
        let mut buf = Vec::new();
        read_until(&mut socket, &mut buf, b"p2").await;
        let head = String::from_utf8_lossy(&buf).to_ascii_lowercase();
        assert!(head.starts_with("http/1.1 200"), "{head}");
        assert!(head.contains("transfer-encoding: chunked"), "{head}");

        let (_slot, evicted) = hub.reserve(&PreviewTicket::new(), true).unwrap();
        assert!(evicted.is_some());
        read_until(&mut socket, &mut buf, b"\r\n0\r\n\r\n").await;
        assert_eq!(process.occupied(), 0);

        socket
            .write_all(b"GET /ping HTTP/1.1\r\nHost: test\r\n\r\n")
            .await
            .unwrap();
        let mut next = Vec::new();
        read_until(&mut socket, &mut next, b"pong").await;
        assert!(String::from_utf8_lossy(&next).starts_with("HTTP/1.1 200"));
    }

    #[tokio::test]
    async fn danmaku_sse_evicts_same_client_orphans_and_enforces_keepalive_send_timeout_and_lifetime()
     {
        use futures::StreamExt as _;

        let limit = Arc::new(Semaphore::new(5));
        let leases = DanmakuLeases::default();

        // 1. 单客户端连续打开超过 PER_CLIENT_DANMAKU_LIMIT (4) 条 SSE 连接（如 EventSource 反复重连），
        // 自动淘汰本客户端最老连接，始终最多占 4 个全局槽位，留槽位给其它客户端
        let mut kept_a = Vec::new();
        for i in 0..6 {
            let (_tx, rx) = tokio::sync::broadcast::channel::<DanmakuEvent>(4);
            let (permit, reg) = acquire_danmaku_lease(
                &limit,
                &leases,
                Some("sid:user-a".into()),
                Some(format!("c.{i}")),
                false,
            )
            .expect("同客户端孤儿连接应自动回收复用");
            kept_a.push((rx, permit, reg));
        }
        assert_eq!(
            limit.available_permits(),
            1,
            "单客户端最多占用 PER_CLIENT_DANMAKU_LIMIT (4) 个槽位"
        );

        let (_tx_b, rx_b) = tokio::sync::broadcast::channel::<DanmakuEvent>(4);
        let (permit_b, reg_b) =
            acquire_danmaku_lease(&limit, &leases, Some("sid:user-b".into()), None, false)
                .expect("其它客户端仍能正常获得剩余槽位");
        assert_eq!(limit.available_permits(), 0);

        // 满池（5/5）下无租约的新客户端 C 请求返回 None (429)，不挤掉 A/B
        assert!(
            acquire_danmaku_lease(&limit, &leases, Some("sid:user-c".into()), None, true).is_none()
        );
        // 而已持槽位的客户端 B 重连会淘汰自己的旧连接并成功获取新槽位
        let (permit_b2, reg_b2) =
            acquire_danmaku_lease(&limit, &leases, Some("sid:user-b".into()), None, true)
                .expect("客户端 B 重连淘汰自身旧槽位");
        drop((kept_a, rx_b, permit_b, reg_b, permit_b2, reg_b2));
        assert_eq!(limit.available_permits(), 5);

        // 2. 直播间无人发弹幕时定期输出 keep-alive 注释；若下游僵死不读，send_timeout 自动释放槽位
        let (_tx_quiet, rx_quiet) = tokio::sync::broadcast::channel::<DanmakuEvent>(4);
        let (permit_ka, reg_ka) =
            acquire_danmaku_lease(&limit, &leases, Some("sid:ka".into()), None, false).unwrap();
        let response_ka = danmaku_response_with_options(
            vec![(9, rx_quiet)],
            permit_ka,
            Some(reg_ka),
            Duration::from_millis(30),
            Duration::from_millis(60),
            Duration::from_secs(60),
        );
        let mut body_stream = response_ka.into_body().into_data_stream();
        let first_ka = tokio::time::timeout(Duration::from_secs(1), body_stream.next())
            .await
            .expect("应按周期发出 SSE keep-alive 注释")
            .unwrap()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&first_ka).contains("keep-alive"),
            "{first_ka:?}"
        );
        // 停止消费 body_stream：后续 keep-alive 填满通道并在 send_timeout 后释放许可
        tokio::time::timeout(Duration::from_secs(2), async {
            while limit.available_permits() < 5 {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("下游僵死不读 keep-alive 时应在 send_timeout 后自动释放弹幕连接槽位");
        drop(body_stream);

        // 3. 到达最长寿命自动结束 SSE 流并释放许可
        let (_tx_long, rx_long) = tokio::sync::broadcast::channel::<DanmakuEvent>(4);
        let (permit_life, reg_life) =
            acquire_danmaku_lease(&limit, &leases, Some("sid:life".into()), None, false).unwrap();
        let response_life = danmaku_response_with_options(
            vec![(11, rx_long)],
            permit_life,
            Some(reg_life),
            Duration::from_secs(10),
            Duration::from_secs(10),
            Duration::from_millis(70),
        );
        let drained = tokio::time::timeout(
            Duration::from_secs(2),
            axum::body::to_bytes(response_life.into_body(), usize::MAX),
        )
        .await
        .expect("到达最长寿命后 SSE 流必须自动结束")
        .unwrap();
        assert!(drained.is_empty());
        assert_eq!(limit.available_permits(), 5);
    }
}
