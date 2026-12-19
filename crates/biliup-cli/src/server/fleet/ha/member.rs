//! 配对两台各自的同步端（ha-pair 方案 H2）：账本与待发队列（[`super::outbox`]）、认出本机的改动、
//! 落地对端的改动。
//!
//! 控制面进程与配对节点各有一个 [`Member`]，只在配对生效时存在；没有配对时这里什么都不做，
//! 也不建任何文件。本机的改动有三个来源：空间配置保存（[`super::config_changed`]）、HTTP 接口上的增删改
//! （[`super::capture`]）与每隔几秒一次的扫描（凭据文件被投稿时的刷新改写）。
//!
//! 对端的改动按版本判断（[`Book::judge`]）：新的落地，旧的与重放的忽略；落地失败时本机这份重新盖一个
//! 更新的版本发回去，两台收敛到本机这份，原因随应答带给对端记日志。日志里只有键名，从不写值：
//! 配置里有 Cookie、密码，凭据文件更是整份密钥。

use super::Link;
use super::adopt;
use super::outbox::{self, PairFile, Queued};
use super::rooms::{self, Arbiter, PairSet};
use super::sync::{
    ACCOUNT, Book, CONFIG, HaChange, HaResult, HaValue, PairAck, PairEdit, PairMessage, PairSecret,
    PairState, ROOM, Rejected, RoomValue, Side, Stamp, TEMPLATE, Verdict, account_key, config_key,
    digest, digest_bytes,
};
use crate::server::config::Config;
use crate::server::fleet::now_ms;
use crate::server::fleet::protocol::{Ack, DesiredState};
use crate::server::fleet::reconcile::Reconciler;
use crate::server::infrastructure::repositories::{
    delete_bilibili_cookie, register_bilibili_cookie,
};
use crate::server::infrastructure::service_register::ServiceRegister;
use crate::server::services::configuration::{ApplyConfigError, apply_config};
use biliup::downloader::live::DouyuCookieInput;
use biliup::uploader::credential::{LoginInfo, save_login_info};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

/// 扫一遍凭据文件与配置的间隔（投稿时刷新的凭据靠它发现）
const SCAN_INTERVAL: Duration = Duration::from_secs(5);
/// 主机侧后台巡检即将过期 B 站 OAuth 凭据的间隔（仅当前 `primary` 侧执行，备机绝不并发消耗一次性 `refresh_token`）
const OAUTH_CHECK_INTERVAL: Duration = Duration::from_secs(30 * 60);
/// 距离 Cookie `expires` 不足 24 小时时由主机提前自动续期并同步给备机
const OAUTH_REFRESH_LEAD_SECS: i64 = 24 * 60 * 60;
/// 改配对设置时最多等对端回话这么久
const ASK_WAIT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CredentialFreshness {
    pub oauth_epoch: Option<u64>,
    pub max_cookie_expires: Option<i64>,
    pub issued_at: Option<i64>,
}

pub(crate) fn credential_freshness(info: &LoginInfo) -> CredentialFreshness {
    let oauth_epoch = info
        .cookie_info
        .get("biliup_oauth_epoch")
        .and_then(Value::as_u64);
    let issued_at = info
        .cookie_info
        .get("biliup_issued_at")
        .and_then(Value::as_i64)
        .or_else(|| info.cookie_info.get("timestamp").and_then(Value::as_i64));
    let max_cookie_expires = info
        .cookie_info
        .get("cookies")
        .and_then(Value::as_array)
        .and_then(|cookies| {
            cookies
                .iter()
                .filter_map(|cookie| cookie.get("expires").and_then(Value::as_i64))
                .max()
        });
    CredentialFreshness {
        oauth_epoch,
        max_cookie_expires,
        issued_at,
    }
}

/// 判断对端发来的 `incoming` 是否在单调代次、Cookie 过期时间或签发时刻上严格旧于本机现存 `local`
pub(crate) fn credential_is_older(incoming: &LoginInfo, local: &LoginInfo) -> bool {
    let inc = credential_freshness(incoming);
    let loc = credential_freshness(local);
    if let (Some(i), Some(l)) = (inc.oauth_epoch, loc.oauth_epoch)
        && i != l
    {
        return i < l;
    }
    if let (Some(i), Some(l)) = (inc.max_cookie_expires, loc.max_cookie_expires)
        && i != l
    {
        return i < l;
    }
    if let (Some(i), Some(l)) = (inc.issued_at, loc.issued_at)
        && i != l
    {
        return i < l;
    }
    false
}

/// 给新刷新的 `LoginInfo` 写入单调递增的代次号与签发毫秒时间戳（落在 `cookie_info` 扩展键上，兼容原有 JSON 结构）
pub(crate) fn stamp_oauth_generation(
    info: &mut LoginInfo,
    previous_epoch: Option<u64>,
    issued_at_ms: i64,
) {
    if let Some(obj) = info.cookie_info.as_object_mut() {
        let next_epoch = previous_epoch.unwrap_or(0).saturating_add(1);
        obj.insert("biliup_oauth_epoch".into(), Value::from(next_epoch));
        obj.insert("biliup_issued_at".into(), Value::from(issued_at_ms));
    }
}

/// 供备机投稿登录前判断本地凭据是否已过 Cookie 有效期（未过期时备机只读使用，不主动触发 OAuth `refresh_token` 轮换）
pub(crate) fn cookie_file_expired(path: &Path, now_sec: i64) -> bool {
    let Ok(bytes) = std::fs::read(path) else {
        return true;
    };
    let Ok(info) = serde_json::from_slice::<LoginInfo>(&bytes) else {
        return true;
    };
    credential_freshness(&info)
        .max_cookie_expires
        .is_some_and(|expires| expires <= now_sec)
}

/// 一主一备（H2）允许跨机双向同步的全局配置显式白名单：
/// 仅包含安全的共享录制/上传参数与经脱敏校验的斗鱼 Web Cookie，
/// 显式排除按机器路径/容量配置、`auto_clip`（API Key 与外部端点）、`mesio_media_proxy`、
/// `bili_liveapi` / `bili_fallback_api`、宿主机本地 `user`（`*_cookie_file` 路径与多平台密码）等敏感项。
pub const SYNCED_CONFIG_KEYS: &[&str] = &[
    "downloader",
    "file_size",
    "segment_time",
    "filtering_threshold",
    "filename_prefix",
    "segment_processor_parallel",
    "uploader",
    "submit_api",
    "lines",
    "threads",
    "max_upload_limit",
    "delay",
    "event_loop_interval",
    "checker_sleep",
    "live_merge_minutes",
    "retention_hours",
    "preview_transport",
    "preview_max_minutes",
    "use_live_cover",
    "douyu_cdn",
    "douyu_force_hs",
    "douyu_danmaku",
    "douyu_rate",
    "douyu_cookie",
    "douyu_codec",
    "douyu_disable_interactive_game",
    "huya_cdn",
    "huya_cdn_fallback",
    "huya_danmaku",
    "huya_max_ratio",
    "huya_protocol",
    "huya_imgplus",
    "huya_mobile_api",
    "huya_codec",
    "douyin_danmaku",
    "douyin_quality",
    "douyin_protocol",
    "douyin_double_screen",
    "douyin_true_origin",
    "cc_protocol",
    "kila_protocol",
    "bilibili_danmaku",
    "bilibili_danmaku_detail",
    "bilibili_danmaku_raw",
    "bilibili_danmaku_preview",
    "bili_protocol",
    "bili_cdn",
    "bili_force_source",
    "bili_cdn_fallback",
    "bili_hls_transcode_timeout",
    "bili_replace_cn01",
    "bili_qn",
    "bili_anonymous_origin",
    "youtube_prefer_vcodec",
    "youtube_prefer_acodec",
    "youtube_max_resolution",
    "youtube_max_videosize",
    "youtube_after_date",
    "youtube_before_date",
    "youtube_enable_download_live",
    "youtube_enable_download_playback",
    "youtube_danmaku",
    "ytb_danmaku",
    "twitch_danmaku",
    "twitch_disable_ads",
    "twitcasting_danmaku",
    "twitcasting_quality",
];
pub fn synced_config_key(name: &str) -> bool {
    SYNCED_CONFIG_KEYS.contains(&name)
}

fn config_object(config: &Config) -> Map<String, Value> {
    let mut object = local_config_object(config);
    let cookie = config
        .douyu_cookie
        .as_deref()
        .and_then(|input| DouyuCookieInput::parse(input).ok())
        .map(|parsed| Value::String(parsed.cookie))
        .unwrap_or(Value::Null);
    object.insert("douyu_cookie".into(), cookie);
    object.retain(|name, _| synced_config_key(name));
    object
}

fn local_config_object(config: &Config) -> Map<String, Value> {
    match serde_json::to_value(config) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

fn shared_cookie_value(value: Value) -> Result<Value, String> {
    match value {
        Value::Null => Ok(Value::Null),
        Value::String(input) => DouyuCookieInput::parse(&input)
            .map(|parsed| Value::String(parsed.cookie))
            .map_err(|_| "斗鱼 Cookie 格式无效，未同步登录凭据".into()),
        _ => Err("斗鱼 Cookie 格式无效，未同步登录凭据".into()),
    }
}

fn apply_shared_cookie(config: &mut Config, value: Value) -> Result<(), String> {
    let value = shared_cookie_value(value)?;
    let current = config
        .douyu_cookie
        .as_deref()
        .and_then(|input| DouyuCookieInput::parse(input).ok());
    let incoming = value
        .as_str()
        .and_then(|input| DouyuCookieInput::parse(input).ok());
    let same_account = current
        .as_ref()
        .and_then(|parsed| parsed.account_id.as_ref())
        .zip(
            incoming
                .as_ref()
                .and_then(|parsed| parsed.account_id.as_ref()),
        )
        .is_some_and(|(old, new)| old == new);
    if same_account {
        // Move this machine's imported passport pair into explicit local fields
        // before the imported JSON is replaced by the peer's Web-only header.
        if config
            .douyu_ltp0
            .as_deref()
            .is_none_or(|ticket| ticket.trim().is_empty())
        {
            config.douyu_ltp0 = current.as_ref().and_then(|parsed| parsed.ltp0.clone());
        }
        if config
            .douyu_refresh_device_id
            .as_deref()
            .is_none_or(|did| did.trim().is_empty())
        {
            config.douyu_refresh_device_id =
                current.as_ref().and_then(|parsed| parsed.dy_did.clone());
        }
    } else {
        config.douyu_ltp0 = None;
        config.douyu_refresh_device_id = None;
    }
    config.douyu_cookie = value.as_str().map(str::to_owned);
    Ok(())
}

fn config_value(object: &Map<String, Value>, name: &str) -> Value {
    object.get(name).cloned().unwrap_or(Value::Null)
}

/// 本机登记的一个账号：mid、登记的配置行与凭据文件路径
#[derive(Debug, Clone)]
struct Registered {
    id: i64,
    mid: u64,
    path: String,
}

async fn registered(services: &ServiceRegister) -> Vec<Registered> {
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, value FROM configuration WHERE key = 'bilibili-cookies' ORDER BY id",
    )
    .fetch_all(&services.pool)
    .await
    .unwrap_or_default();
    let mut found: Vec<Registered> = Vec::new();
    for (id, path) in rows {
        let Ok(text) = tokio::fs::read_to_string(&path).await else {
            continue;
        };
        let Some((mid, _)) = crate::server::fleet::accounts::parse_credential(&text) else {
            continue;
        };
        if found.iter().any(|account| account.mid == mid) {
            continue;
        }
        found.push(Registered { id, mid, path });
    }
    found
}

/// 登记着的账号行；读不了库时为空（这一轮不认删除）
async fn account_rows(services: &ServiceRegister) -> Option<BTreeSet<i64>> {
    let rows: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM configuration WHERE key = 'bilibili-cookies'")
            .fetch_all(&services.pool)
            .await
            .ok()?;
    Some(rows.into_iter().collect())
}

fn modified_ms(path: &Path) -> Option<i64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let since = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    i64::try_from(since.as_millis()).ok()
}

static ANY: AtomicBool = AtomicBool::new(false);
static MEMBERS: Mutex<Vec<(usize, Weak<Member>)>> = Mutex::new(Vec::new());

pub(super) fn identity(services: &ServiceRegister) -> usize {
    Arc::as_ptr(&services.config) as *const () as usize
}

/// 这套服务（本进程的主库与配置）所在机器的同步端；没有配对时只读一次原子变量
pub fn member_for(services: &ServiceRegister) -> Option<Arc<Member>> {
    if !ANY.load(Ordering::Acquire) {
        return None;
    }
    let key = identity(services);
    MEMBERS
        .lock()
        .unwrap()
        .iter()
        .find(|(id, _)| *id == key)
        .and_then(|(_, member)| member.upgrade())
}

fn register(member: &Arc<Member>) {
    let key = identity(&member.services);
    let mut members = MEMBERS.lock().unwrap();
    members.retain(|(id, member)| *id != key && member.strong_count() > 0);
    members.push((key, Arc::downgrade(member)));
    ANY.store(true, Ordering::Release);
}

fn unregister(services: &ServiceRegister) {
    let key = identity(services);
    let mut members = MEMBERS.lock().unwrap();
    members.retain(|(id, member)| *id != key && member.strong_count() > 0);
    ANY.store(!members.is_empty(), Ordering::Release);
}

pub(super) struct State {
    pub(super) file: PairFile,
    /// 这条连接上已经发出的最大序号
    sent: u64,
}

/// 配对里一台机器的同步端
pub struct Member {
    side: Side,
    pub(super) dir: PathBuf,
    path: PathBuf,
    pub(super) services: ServiceRegister,
    /// 控制面：认出 Fleet 上的改动与落地节点的房间修改一个一个来（先拿它再拿 `state`；
    /// 落地时会拿控制面的分派锁，所以拿着 `state` 时不改 Fleet）
    pub(super) fleet: tokio::sync::Mutex<()>,
    pub(super) state: tokio::sync::Mutex<State>,
    link: Mutex<Option<Link>>,
    /// 当前的主机（同一毫秒的两条修改谁赢）
    primary: Mutex<Side>,
    /// 等对端回 [`HaResult`] 的请求
    asks: Mutex<HashMap<u64, oneshot::Sender<Option<String>>>>,
    next_ask: AtomicU64,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl Member {
    /// 配对生效时（控制面：载入或指定配对；节点：第一次收到带 `pair` 的期望状态，或重启时有上次的文件）。
    /// `dir` 是 `data/`，`peer` 见 [`PairFile::peer`]
    pub async fn start(
        side: Side,
        dir: &Path,
        peer: &str,
        services: ServiceRegister,
        primary: Side,
    ) -> Arc<Self> {
        let path = outbox::path_in(dir);
        let previous = PairFile::load(&path, peer);
        let resumed = previous.is_some();
        let member = Arc::new(Member {
            side,
            dir: dir.to_path_buf(),
            path,
            services,
            fleet: tokio::sync::Mutex::default(),
            state: tokio::sync::Mutex::new(State {
                file: previous.unwrap_or_else(|| PairFile::new(peer)),
                sent: 0,
            }),
            link: Mutex::default(),
            primary: Mutex::new(primary),
            asks: Mutex::default(),
            next_ask: AtomicU64::new(1),
            tasks: Mutex::default(),
        });
        {
            let mut state = member.state.lock().await;
            if !resumed {
                member.seed(&mut state);
                if side == Side::Node {
                    member.remember_local(&mut state).await;
                }
            }
            member.scan_locked(&mut state).await;
            member.rearm(&state);
            member.persist(&state);
            info!(
                side = side.as_str(),
                resumed,
                queued = state.file.queue.len(),
                "配对同步：开始"
            );
        }
        register(&member);
        let task = tokio::spawn(watch(Arc::downgrade(&member)));
        member.tasks.lock().unwrap().push(task);
        member
    }

    pub fn side(&self) -> Side {
        self.side
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn set_primary(&self, primary: Side) {
        *self.primary.lock().unwrap() = primary;
    }

    pub fn primary(&self) -> Side {
        *self.primary.lock().unwrap()
    }

    /// 配对生效期间仅允许当前 `Primary` 侧主动执行后台 OAuth `refresh_token` 轮换，防止主备并发续期互踢
    pub fn may_refresh_oauth(&self) -> bool {
        self.side == self.primary()
    }

    /// 停下（进程退出、节点代理停止），文件留着，下次接着来
    pub fn stop(&self) {
        for task in self.tasks.lock().unwrap().drain(..) {
            task.abort();
        }
        adopt::release_all(identity(&self.services));
        unregister(&self.services);
    }

    /// 解除配对：停下并删掉 `pair-outbox.json`
    pub fn dissolve(&self) {
        self.stop();
        PairFile::forget(&self.path);
        info!("配对同步：配对已解除，同步账本已删除");
    }

    /// 第一次配对：配置按「主机赢」起步。控制面把每个键盖上此刻的版本排进队列；节点只记下摘要、
    /// 版本是 0，控制面的一到就收下。凭据文件两边都按文件的修改时间起步（[`Self::scan_locked`]），
    /// 两边都有同一个账号时新的那份赢
    fn seed(&self, state: &mut State) {
        let object = config_object(&self.services.config.read().unwrap());
        let now = now_ms();
        for (name, value) in &object {
            if !synced_config_key(name) {
                continue;
            }
            let key = config_key(name);
            let hash = Some(digest(value));
            match self.side {
                Side::Controller => {
                    state.file.book.write(&key, self.side, now, hash);
                    state.file.enqueue(&key);
                }
                Side::Node => state.file.book.put(
                    &key,
                    Stamp {
                        at: 0,
                        side: Side::Node,
                    },
                    hash,
                ),
            }
        }
    }

    pub(super) fn persist(&self, state: &State) {
        if let Err(e) = state.file.save(&self.path) {
            warn!(error = ?e, "could not write {}", self.path.display());
        }
    }

    /// 连上对端：整个队列从头发一遍。同一条连接再调一次什么都不做
    pub async fn link_up(&self, link: Link) {
        if self
            .link
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|current| current.same(&link))
        {
            return;
        }
        let mut state = self.state.lock().await;
        *self.link.lock().unwrap() = Some(link);
        state.sent = 0;
        let pending = state.file.queue.len();
        if pending > 0 {
            info!(pending, "配对同步：连上对端，先发离线期间排下的修改");
        }
        self.flush_locked(&mut state).await;
    }

    pub fn link_down(&self) {
        if self.link.lock().unwrap().take().is_some() {
            debug!("配对同步：与对端断开，之后的修改先排进队列");
        }
    }

    pub fn linked(&self) -> bool {
        self.link.lock().unwrap().is_some()
    }

    fn current_link(&self) -> Option<Link> {
        self.link.lock().unwrap().clone()
    }

    /// 请对端改配对设置（[`HaChange`]），等它回话。对端不在线、没回话时给出原因
    pub async fn ask(&self, primary: Option<Side>, ha: Option<HaValue>) -> Result<(), String> {
        let offline = || "对端不在线：只剩一台在线时不能改配对设置".to_string();
        let link = self.current_link().ok_or_else(offline)?;
        let id = self.next_ask.fetch_add(1, Ordering::Relaxed);
        let (answer, answered) = oneshot::channel();
        self.asks.lock().unwrap().insert(id, answer);
        if !link.pair(PairMessage::Ha(HaChange { id, primary, ha })) {
            self.asks.lock().unwrap().remove(&id);
            return Err(offline());
        }
        match tokio::time::timeout(ASK_WAIT, answered).await {
            Ok(Ok(None)) => Ok(()),
            Ok(Ok(Some(error))) => Err(error),
            Ok(Err(_)) | Err(_) => {
                self.asks.lock().unwrap().remove(&id);
                Err(format!(
                    "对端 {} 秒内没有回话，这次没改；稍后再试",
                    ASK_WAIT.as_secs()
                ))
            }
        }
    }

    /// 回对端的 [`HaChange`]
    pub fn answer(&self, id: u64, error: Option<String>) {
        if let Some(link) = self.current_link() {
            link.pair(PairMessage::HaResult(HaResult { id, error }));
        }
    }

    fn answered(&self, result: HaResult) {
        match self.asks.lock().unwrap().remove(&result.id) {
            Some(waiting) => {
                let _ = waiting.send(result.error);
            }
            None => debug!(id = result.id, "配对同步：没有在等的回话"),
        }
    }

    /// 排着没发到对端（或对端没应答）的修改条数
    pub async fn pending(&self) -> usize {
        self.state.lock().await.file.queue.len()
    }

    /// B 站账号的同步情况（面板与账号页的提示用）：登记了几个账号、最近一次账号变化（登录、刷新或删除）的时刻
    /// 与在哪一台、还有几个账号的变化没送到对端。只有个数与时刻，不带凭据内容与路径
    pub async fn accounts_status(&self) -> Value {
        let state = self.state.lock().await;
        let book = &state.file.book;
        let latest = book
            .with_prefix(ACCOUNT)
            .map(|(_, record)| record.stamp)
            .filter(|stamp| stamp.at > 0)
            .max_by_key(|stamp| stamp.at);
        serde_json::json!({
            "count": book.with_prefix(ACCOUNT).filter(|(_, record)| !record.deleted()).count(),
            "changed_at": latest.map(|stamp| stamp.at),
            "changed_on": latest.map(|stamp| stamp.side.as_str()),
            "pending": state
                .file
                .queue
                .iter()
                .filter(|queued| queued.key.starts_with(ACCOUNT))
                .count(),
        })
    }

    /// 本机上可能有改动：扫一遍，有就排队、发出
    pub async fn scan(&self) {
        let mut state = self.state.lock().await;
        let mut changed = self.scan_locked(&mut state).await;
        if self.side == Side::Node && state.file.adoption.pending() {
            let fleet = adopt::fleet_state(&self.dir);
            changed |= self.advance(&mut state, &fleet, now_ms()).await;
        }
        if changed {
            self.persist(&state);
            self.flush_locked(&mut state).await;
        }
    }

    async fn scan_locked(&self, state: &mut State) -> bool {
        let config = self.scan_config(state);
        let accounts = self.scan_accounts(state).await;
        let rows = match self.side {
            Side::Node => rooms::scan_rows(&mut state.file, &self.services, now_ms()).await,
            Side::Controller => Vec::new(),
        };
        if !rows.is_empty() {
            info!(keys = ?rows, "配对同步：本机改了配对里的房间或模板");
        }
        config || accounts || !rows.is_empty()
    }

    /// 控制面：认出 Fleet 房间与模板上的改动（每次下发之前，[`super::pairing::Pairing::rescan`]）
    pub async fn scan_fleet(&self, set: &PairSet) {
        let _fleet = self.fleet.lock().await;
        let mut state = self.state.lock().await;
        let changed = rooms::stamp_fleet(&mut state.file.book, set, now_ms());
        if !changed.is_empty() {
            info!(keys = ?changed, "配对同步：控制面上配对里的房间或模板有改动");
            self.persist(&state);
        }
    }

    /// 控制面：给配对节点的期望状态里带的同步版本
    pub async fn pair_state(&self, set: &PairSet) -> PairState {
        rooms::pair_state(&self.state.lock().await.file.book, set)
    }

    /// 节点：落地带 `pair` 的期望状态。本机版本更新的配对行不动，落地之后记下各行落地的版本；
    /// 整个过程拿着账本，扫描不会把落地写的行当成本机的改动
    pub async fn reconcile(&self, desired: DesiredState, reconciler: &mut Reconciler) -> Ack {
        let Some(pair) = desired.pair.clone() else {
            return reconciler.apply(desired).await;
        };
        let mut state = self.state.lock().await;
        state.file.adoption.take(pair.adopt.as_deref());
        let primary = self.primary();
        let plan = rooms::plan(&mut state.file.book, &pair, reconciler.state(), primary);
        let (desired_rooms, desired_templates) = (desired.rooms.clone(), desired.templates.clone());
        let ack = reconciler.apply_paired(desired, Some(plan.clone())).await;
        let applied = rooms::Applied {
            pair: &pair,
            rooms: &desired_rooms,
            templates: &desired_templates,
        };
        rooms::record_applied(
            &mut state.file,
            &self.services,
            &applied,
            &plan,
            reconciler.state(),
            primary,
        )
        .await;
        self.landed(&mut state, reconciler.state());
        self.persist(&state);
        ack
    }

    /// 控制面：主机「本机」（同一个进程里的节点代理）落地期望状态。「本机」上加入配对的本地行按提示原地认下，
    /// 不重建监控；单独加入配对的模板没有房间用也留着。提示只给这一次期望状态里有的，免得认下之后又当成多余的删掉
    pub async fn reconcile_local(&self, desired: DesiredState, reconciler: &mut Reconciler) -> Ack {
        if self.side != Side::Controller {
            return reconciler.apply(desired).await;
        }
        let (rooms, templates, pinned) = {
            let mut state = self.state.lock().await;
            let adoption = &mut state.file.adoption;
            let joining: BTreeSet<i64> = adoption.joining.keys().copied().collect();
            adoption.hint_rooms.retain(|id, local| {
                joining.contains(local) || desired.rooms.iter().any(|room| room.id == *id)
            });
            let rooms: BTreeMap<i64, i64> = adoption
                .hint_rooms
                .iter()
                .filter(|(id, _)| desired.rooms.iter().any(|room| room.id == **id))
                .map(|(id, local)| (*id, *local))
                .collect();
            let templates: BTreeMap<i64, i64> = adoption
                .hint_templates
                .iter()
                .filter(|(id, _)| desired.templates.iter().any(|t| t.id == **id))
                .map(|(id, local)| (*id, *local))
                .collect();
            (rooms, templates, adoption.pinned.clone())
        };
        reconciler.adopt_local(&rooms, &templates, pinned).await;
        let ack = reconciler.apply(desired).await;
        let mut state = self.state.lock().await;
        if self.landed(&mut state, reconciler.state()) {
            self.persist(&state);
        }
        ack
    }

    /// 节点：配对中本机新建了主播（`POST /v1/streamers` 成功之后），加入配对发给控制面
    pub async fn join_room(&self, local: i64) {
        if self.side != Side::Node {
            return;
        }
        let mut state = self.state.lock().await;
        if let Some(key) = rooms::join_room(&mut state.file, &self.services, local, now_ms()).await
        {
            info!(key, "配对同步：本机新建的主播加入配对");
            self.persist(&state);
            self.flush_locked(&mut state).await;
        }
    }

    fn scan_config(&self, state: &mut State) -> bool {
        let object = config_object(&self.services.config.read().unwrap());
        let mut names: BTreeSet<String> = object
            .keys()
            .filter(|name| synced_config_key(name))
            .cloned()
            .collect();
        names.extend(
            state
                .file
                .book
                .with_prefix(CONFIG)
                .map(|(key, _)| key[CONFIG.len()..].to_string()),
        );
        // Older outboxes may already contain newly local keys. Do not enqueue
        // them again; materialize also refuses queued legacy entries.
        names.retain(|name| synced_config_key(name));
        let now = now_ms();
        let mut changed = Vec::new();
        for name in names {
            let key = config_key(&name);
            let hash = digest(&config_value(&object, &name));
            if state.file.book.get(&key).and_then(|r| r.digest.as_deref()) == Some(hash.as_str()) {
                continue;
            }
            state.file.book.write(&key, self.side, now, Some(hash));
            state.file.enqueue(&key);
            changed.push(name);
        }
        if !changed.is_empty() {
            info!(keys = ?changed, "配对同步：本机改了配置");
        }
        !changed.is_empty()
    }

    /// 登录与刷新按凭据文件的内容认出；删除按登记行认出：记下的那一行没了、也没有别的行登记着同一个 mid。
    /// 文件一时读不到（行还在）不算删除
    async fn scan_accounts(&self, state: &mut State) -> bool {
        let accounts = registered(&self.services).await;
        let mut changed = Vec::new();
        for account in &accounts {
            let Ok(bytes) = tokio::fs::read(&account.path).await else {
                continue;
            };
            let key = account_key(account.mid);
            let hash = digest_bytes(&bytes);
            if state.file.book.get(&key).and_then(|r| r.digest.as_deref()) != Some(hash.as_str()) {
                let already_tracked = state.file.book.get(&key).is_some();
                let at = if already_tracked {
                    now_ms()
                } else {
                    modified_ms(Path::new(&account.path)).unwrap_or_else(now_ms)
                };
                state.file.book.write(&key, self.side, at, Some(hash));
                state.file.enqueue(&key);
                changed.push(account.mid);
            }
            if let Some(record) = state.file.book.get_mut(&key) {
                record.local = Some(account.id);
            }
        }
        if !changed.is_empty() {
            info!(mids = ?changed, "配对同步：本机的 B 站账号凭据有新的（登录或刷新）");
        }
        let Some(rows) = account_rows(&self.services).await else {
            return !changed.is_empty();
        };
        let gone: Vec<(String, u64)> = state
            .file
            .book
            .with_prefix(ACCOUNT)
            .filter(|(_, record)| {
                !record.deleted() && record.local.is_some_and(|id| !rows.contains(&id))
            })
            .filter_map(|(key, _)| {
                let mid = key[ACCOUNT.len()..].parse::<u64>().ok()?;
                (!accounts.iter().any(|account| account.mid == mid)).then(|| (key.to_string(), mid))
            })
            .collect();
        for (key, mid) in &gone {
            state.file.book.write(key, self.side, now_ms(), None);
            state.file.enqueue(key);
            info!(mid, "配对同步：本机删掉了一个 B 站账号");
        }
        !changed.is_empty() || !gone.is_empty()
    }

    async fn flush_locked(&self, state: &mut State) {
        let Some(link) = self.current_link() else {
            return;
        };
        let pending: Vec<Queued> = state.file.pending(state.sent).cloned().collect();
        let mut dropped = Vec::new();
        for queued in pending {
            match self.materialize(&state.file, &queued).await {
                Some(message) => {
                    if !link.pair(message) {
                        self.link_down();
                        return;
                    }
                }
                None => dropped.push(queued.seq),
            }
            state.sent = queued.seq;
        }
        if !dropped.is_empty() {
            state
                .file
                .queue
                .retain(|queued| !dropped.contains(&queued.seq));
            self.persist(state);
        }
    }

    /// 按本机此刻的内容组一条消息；本机已经没有这份内容（凭据文件没了）时不发
    async fn materialize(&self, file: &PairFile, queued: &Queued) -> Option<PairMessage> {
        let record = file.book.get(&queued.key)?;
        let stamp = record.stamp;
        if let Some(name) = queued.key.strip_prefix(CONFIG) {
            if !synced_config_key(name) {
                return None;
            }
            let object = config_object(&self.services.config.read().unwrap());
            return Some(PairMessage::Edit(PairEdit {
                seq: queued.seq,
                key: queued.key.clone(),
                stamp,
                value: Some(config_value(&object, name)),
                pin: false,
                returns: false,
            }));
        }
        if let Some(mid) = queued.key.strip_prefix(ACCOUNT) {
            let mid: u64 = mid.parse().ok()?;
            let content = if record.deleted() {
                None
            } else {
                let account = registered(&self.services)
                    .await
                    .into_iter()
                    .find(|account| account.mid == mid)?;
                Some(tokio::fs::read_to_string(&account.path).await.ok()?)
            };
            return Some(PairMessage::Secret(PairSecret {
                seq: queued.seq,
                mid,
                stamp,
                content,
            }));
        }
        if queued.key.starts_with(ROOM) || queued.key.starts_with(TEMPLATE) {
            let value = if record.deleted() {
                None
            } else {
                Some(rooms::node_value(file, &self.services, &queued.key).await?)
            };
            return Some(PairMessage::Edit(PairEdit {
                seq: queued.seq,
                key: queued.key.clone(),
                stamp,
                value,
                pin: file.adoption.pins.contains(&queued.key),
                returns: file.adoption.adopted.contains(&queued.key),
            }));
        }
        debug!(key = queued.key, "配对同步：不认识的键，不发");
        None
    }

    /// 对端发来的同步消息。控制面这一侧带 `arbiter`（落地节点改的房间与模板要改 Fleet）；
    /// 返回真时调用方给两台重发期望状态（Fleet 房间改了、账号到了可能让落地失败的房间能落地了）
    pub async fn receive(&self, message: PairMessage, arbiter: Option<&Arbiter<'_>>) -> bool {
        let message = match message {
            PairMessage::HaResult(result) => {
                self.answered(result);
                return false;
            }
            other => other,
        };
        let _fleet = self.fleet.lock().await;
        if let PairMessage::Edit(edit) = &message
            && (edit.key.starts_with(ROOM) || edit.key.starts_with(TEMPLATE))
        {
            let PairMessage::Edit(edit) = message else {
                unreachable!()
            };
            let seq = edit.seq;
            let rejected = match arbiter {
                Some(arbiter) => self.apply_row(arbiter, edit).await,
                None => {
                    debug!(key = edit.key, "配对同步：房间与模板只由控制面仲裁");
                    None
                }
            };
            let mut state = self.state.lock().await;
            self.reply(seq, rejected);
            self.persist(&state);
            self.flush_locked(&mut state).await;
            return arbiter.is_some();
        }
        let mut repush = false;
        let mut state = self.state.lock().await;
        match message {
            PairMessage::Edit(edit) => {
                let seq = edit.seq;
                let rejected = self.apply_edit(&mut state, edit).await;
                self.reply(seq, rejected);
            }
            PairMessage::Secret(secret) => {
                let seq = secret.seq;
                let rejected = self.apply_secret(&mut state, secret).await;
                self.reply(seq, rejected);
                repush = true;
            }
            PairMessage::Ack(ack) => {
                repush = state
                    .file
                    .queue
                    .iter()
                    .any(|queued| queued.seq <= ack.upto && queued.key.starts_with(ACCOUNT));
                state.file.acked(ack.upto);
                for rejected in &ack.rejected {
                    warn!(
                        key = rejected.key,
                        reason = rejected.reason,
                        "配对同步：对端没有采用本机的修改，按对端的那份为准"
                    );
                    // 本机新建、控制面没收下的主播与模板留作本机的，不在配对里
                    let local = state
                        .file
                        .book
                        .get(&rejected.key)
                        .filter(|record| record.fleet.is_none())
                        .and_then(|record| record.local);
                    if let Some(local) = local {
                        state.file.book.records.remove(&rejected.key);
                        self.refused(&mut state, &rejected.key, local, &rejected.reason);
                    }
                }
            }
            other => debug!(op = other.op(), "配对同步：这条消息由配对角色处理"),
        }
        self.persist(&state);
        self.flush_locked(&mut state).await;
        repush && arbiter.is_some()
    }

    /// 控制面：落地节点改的一个房间或模板。先按版本判断，再改 Fleet（这时不拿账本，免得与下发互相等），
    /// 最后按落地后的样子记账；落地失败时把控制面那份盖上新版本，随下一次下发回到节点
    async fn apply_row(&self, arbiter: &Arbiter<'_>, edit: PairEdit) -> Option<Rejected> {
        let room = edit.key.starts_with(ROOM);
        let (verdict, current, template) = {
            let mut state = self.state.lock().await;
            if edit.returns {
                state.file.adoption.returns.insert(edit.key.clone());
            }
            let book = &mut state.file.book;
            let verdict = book.judge(&edit.key, &edit.stamp, self.primary());
            let current = book.get(&edit.key).and_then(|record| record.fleet);
            let template = edit
                .value
                .as_ref()
                .and_then(|value| value.get("template"))
                .and_then(Value::as_str)
                .map(|uid| rooms::fleet_template_id(book, uid))
                .transpose();
            (verdict, current, template)
        };
        if verdict != Verdict::Take {
            return None;
        }
        let result = if room {
            let value = edit
                .value
                .clone()
                .map(serde_json::from_value::<RoomValue>)
                .transpose()
                .map_err(|_| "房间的格式不对".to_string());
            match (value, template) {
                (Ok(value), Ok(template)) => {
                    rooms::apply_room(arbiter, current, value, template).await
                }
                (Err(reason), _) | (_, Err(reason)) => Err(reason),
            }
        } else {
            rooms::apply_template(arbiter, current, edit.value.clone()).await
        };
        let mut state = self.state.lock().await;
        match result {
            Ok(Some(id)) => {
                if edit.pin && !room {
                    state.file.adoption.pinned.insert(id);
                }
                let hash = rooms::fleet_digest(arbiter, &state.file.book, &edit.key, id).await;
                state
                    .file
                    .book
                    .put(&edit.key, edit.stamp, Some(hash.unwrap_or_default()));
                if let Some(record) = state.file.book.get_mut(&edit.key) {
                    record.fleet = Some(id);
                }
                None
            }
            Ok(None) => {
                state.file.book.put(&edit.key, edit.stamp, None);
                None
            }
            Err(reason) => {
                warn!(
                    key = edit.key,
                    reason, "配对同步：节点改的房间或模板在控制面不能生效，按控制面的为准"
                );
                let book = &mut state.file.book;
                let current_value = current.and_then(|id| match room {
                    true => arbiter
                        .set
                        .room(id)
                        .map(|room| rooms::fleet_room_value(book, room)),
                    false => arbiter
                        .set
                        .template(id)
                        .map(|template| rooms::template_value(&template.spec)),
                });
                match current_value {
                    Some(value) => {
                        book.write(&edit.key, Side::Controller, now_ms(), Some(digest(&value)));
                    }
                    None if book.get(&edit.key).is_some_and(|record| !record.deleted()) => {
                        book.write(&edit.key, Side::Controller, now_ms(), None);
                    }
                    None => {}
                }
                Some(Rejected {
                    key: edit.key,
                    reason,
                })
            }
        }
    }

    fn reply(&self, upto: u64, rejected: Option<Rejected>) {
        if let Some(link) = self.current_link() {
            link.pair(PairMessage::Ack(PairAck {
                upto,
                rejected: rejected.into_iter().collect(),
            }));
        }
    }

    /// 本机这份盖一个更新的版本、排进队列：对端的那份没能落地时，两台收敛到本机这份
    fn restamp(&self, state: &mut State, key: &str, hash: Option<String>) {
        state.file.book.write(key, self.side, now_ms(), hash);
        state.file.enqueue(key);
    }

    async fn apply_edit(&self, state: &mut State, edit: PairEdit) -> Option<Rejected> {
        let Some(name) = edit.key.strip_prefix(CONFIG).map(str::to_string) else {
            debug!(key = edit.key, "配对同步：这一版还不同步这种记录");
            return None;
        };
        if !synced_config_key(&name) {
            return Some(Rejected {
                key: edit.key,
                reason: "按机器的配置键不在两台之间同步".into(),
            });
        }
        match state
            .file
            .book
            .judge(&edit.key, &edit.stamp, self.primary())
        {
            Verdict::Same | Verdict::Keep => return None,
            Verdict::Take => {}
        }
        let value = if name == "douyu_cookie" {
            match shared_cookie_value(edit.value.unwrap_or(Value::Null)) {
                Ok(value) => value,
                Err(reason) => {
                    return Some(Rejected {
                        key: edit.key,
                        reason,
                    });
                }
            }
        } else {
            edit.value.unwrap_or(Value::Null)
        };
        let current = config_value(&config_object(&self.services.config.read().unwrap()), &name);
        if digest(&current) == digest(&value) {
            state
                .file
                .book
                .put(&edit.key, edit.stamp, Some(digest(&current)));
            return None;
        }
        match self.apply_config_value(&name, value).await {
            Ok(applied) => {
                state
                    .file
                    .book
                    .put(&edit.key, edit.stamp, Some(digest(&applied)));
                info!(key = name, "配对同步：按对端的修改更新了配置");
                None
            }
            Err(reason) => {
                warn!(
                    key = name,
                    reason, "配对同步：对端改的配置在本机不能生效，保留本机的"
                );
                self.restamp(state, &edit.key, Some(digest(&current)));
                Some(Rejected {
                    key: edit.key,
                    reason,
                })
            }
        }
    }

    /// 换掉配置里的一个键并让它生效，返回生效后这个键的值
    async fn apply_config_value(&self, name: &str, value: Value) -> Result<Value, String> {
        if !synced_config_key(name) {
            return Err("按机器或受限的配置键不在两台之间同步".into());
        }
        let current = self.services.config.read().unwrap().clone();
        let config = if name == "douyu_cookie" {
            let mut config = current;
            apply_shared_cookie(&mut config, value)?;
            config
        } else {
            let mut object = local_config_object(&current);
            object.insert(name.to_string(), value);
            serde_json::from_value(Value::Object(object))
                .map_err(|_| "配置的形状不对，未同步配置".to_string())?
        };
        let applied = apply_config(
            &self.services.config,
            &self.services.pool,
            &self.services.managers,
            &self.services.log_handle,
            config,
        )
        .await
        .map_err(|e| match e {
            ApplyConfigError::Invalid(reason) => reason,
            ApplyConfigError::Internal(report) => format!("{report:?}"),
        })?;
        Ok(config_value(&config_object(&applied), name))
    }

    async fn apply_secret(&self, state: &mut State, secret: PairSecret) -> Option<Rejected> {
        let key = account_key(secret.mid);
        match state.file.book.judge(&key, &secret.stamp, self.primary()) {
            Verdict::Same | Verdict::Keep => return None,
            Verdict::Take => {}
        }
        let result = match secret.content {
            Some(content) => self
                .write_secret(secret.mid, &content)
                .await
                .map(|(hash, id)| (Some(hash), Some(id))),
            None => self.remove_account(secret.mid).await.map(|()| (None, None)),
        };
        match result {
            Ok((hash, id)) => {
                state.file.book.put(&key, secret.stamp, hash);
                if let (Some(id), Some(record)) = (id, state.file.book.get_mut(&key)) {
                    record.local = Some(id);
                }
                None
            }
            Err(reason) => {
                warn!(
                    mid = secret.mid,
                    reason, "配对同步：对端的账号凭据没能在本机落地"
                );
                let current = self.current_secret_digest(secret.mid).await;
                self.restamp(state, &key, current);
                Some(Rejected { key, reason })
            }
        }
    }

    async fn current_secret_digest(&self, mid: u64) -> Option<String> {
        let account = registered(&self.services)
            .await
            .into_iter()
            .find(|account| account.mid == mid)?;
        let bytes = tokio::fs::read(&account.path).await.ok()?;
        Some(digest_bytes(&bytes))
    }

    /// 写凭据文件（与扫码登录同一个写法：`save_login_info`，仅本人可读、原子替换），然后登记。
    /// 本机已经登记过这个账号时写回原来的文件，否则写 `data/<mid>.json`
    async fn write_secret(&self, mid: u64, content: &str) -> Result<(String, i64), String> {
        let info: LoginInfo =
            serde_json::from_str(content).map_err(|_| "不是有效的 B 站凭据文件".to_string())?;
        if info.token_info.mid != mid {
            return Err("凭据文件里的 mid 与消息不符".into());
        }
        let path = match registered(&self.services)
            .await
            .into_iter()
            .find(|account| account.mid == mid)
        {
            Some(account) => PathBuf::from(account.path),
            None => self.dir.join(format!("{mid}.json")),
        };
        if let Ok(existing_bytes) = tokio::fs::read(&path).await
            && let Ok(local_info) = serde_json::from_slice::<LoginInfo>(&existing_bytes)
            && local_info.token_info.mid == mid
            && credential_is_older(&info, &local_info)
        {
            return Err("本机持有更新代次或更晚过期的有效 B 站凭据，拒绝被对端旧凭据覆盖".into());
        }
        save_login_info(&path, &info)
            .await
            .map_err(|e| format!("写不了凭据文件：{e}"))?;
        let row = register_bilibili_cookie(&self.services.pool, &path)
            .await
            .map_err(|e| format!("登记不了凭据文件：{e:?}"))?
            .ok_or_else(|| "登记不了凭据文件：写完读不到".to_string())?;
        let bytes = tokio::fs::read(&path)
            .await
            .map_err(|e| format!("读不回凭据文件：{e}"))?;
        info!(mid, file = %path.display(), "配对同步：收到对端的 B 站账号凭据，已写入本机并登记");
        Ok((digest_bytes(&bytes), row.id))
    }

    async fn remove_account(&self, mid: u64) -> Result<(), String> {
        let Some(account) = registered(&self.services)
            .await
            .into_iter()
            .find(|account| account.mid == mid)
        else {
            return Ok(());
        };
        let deleted = delete_bilibili_cookie(&self.services.pool, account.id)
            .await
            .map_err(|e| format!("删不掉这个账号：{e:?}"))?;
        info!(
            mid,
            file_deleted = deleted.file_deleted,
            "配对同步：对端删掉了一个 B 站账号，本机跟着删"
        );
        Ok(())
    }

    /// 测试与报告用：本机账本
    pub async fn book(&self) -> Book {
        self.state.lock().await.file.book.clone()
    }

    /// 仅在当前本机担任配对 `Primary` 时巡检即将到期的 B 站凭据并提前续期（递增 `biliup_oauth_epoch`），
    /// 备机侧直接跳过后台续期，避免一次性 `refresh_token` 在双端并发消费失效。
    pub(crate) async fn refresh_expiring_oauth_if_primary(&self) -> usize {
        if !self.may_refresh_oauth() {
            return 0;
        }
        let now_sec = now_ms() / 1_000;
        let mut refreshed = 0usize;
        for account in registered(&self.services).await {
            let path = PathBuf::from(&account.path);
            let Ok(bytes) = tokio::fs::read(&path).await else {
                continue;
            };
            let Ok(info) = serde_json::from_slice::<LoginInfo>(&bytes) else {
                continue;
            };
            let freshness = credential_freshness(&info);
            let Some(expires) = freshness.max_cookie_expires else {
                continue;
            };
            if expires > now_sec.saturating_add(OAUTH_REFRESH_LEAD_SECS) {
                continue;
            }
            if let Ok(_guard) = biliup::uploader::credential::lock_credential_file(&path).await
                && let Ok(latest_bytes) = tokio::fs::read(&path).await
                && let Ok(latest_info) = serde_json::from_slice::<LoginInfo>(&latest_bytes)
            {
                let latest_freshness = credential_freshness(&latest_info);
                if latest_freshness
                    .max_cookie_expires
                    .is_some_and(|exp| exp <= now_sec.saturating_add(OAUTH_REFRESH_LEAD_SECS))
                {
                    match biliup::uploader::credential::Credential::new(None)
                        .renew_tokens(latest_info)
                        .await
                    {
                        Ok(mut renewed) => {
                            stamp_oauth_generation(
                                &mut renewed,
                                latest_freshness.oauth_epoch,
                                now_ms(),
                            );
                            drop(_guard);
                            if save_login_info(&path, &renewed).await.is_ok() {
                                refreshed += 1;
                            }
                        }
                        Err(e) => {
                            warn!(
                                mid = account.mid,
                                error = %e,
                                "配对同步：主机后台续期 B 站 OAuth 凭据失败"
                            );
                        }
                    }
                }
            }
        }
        if refreshed > 0 {
            self.scan().await;
        }
        refreshed
    }
}

async fn watch(member: Weak<Member>) {
    let mut changes = super::config_changes();
    let mut ticker = tokio::time::interval(SCAN_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut oauth_ticker = tokio::time::interval(OAUTH_CHECK_INTERVAL);
    oauth_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // 跳过首次立即触发，不在启动瞬间发起外部续期请求
    oauth_ticker.tick().await;
    loop {
        let mut check_oauth = false;
        tokio::select! {
            changed = changes.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            _ = ticker.tick() => {}
            _ = oauth_ticker.tick() => {
                check_oauth = true;
            }
        }
        let Some(member) = member.upgrade() else {
            return;
        };
        if check_oauth {
            let _ = member.refresh_expiring_oauth_if_primary().await;
        }
        member.scan().await;
    }
}

impl std::fmt::Debug for Member {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Member")
            .field("side", &self.side)
            .field("path", &self.path)
            .finish()
    }
}
#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::server::core::download_manager::DownloadManager;
    use crate::server::fleet::protocol::{ControllerMessage, NodeMessage};
    use crate::server::infrastructure::connection_pool::ConnectionManager;
    use std::sync::RwLock;
    use tokio::sync::mpsc;
    use tracing_subscriber::{EnvFilter, reload};

    fn douyu_import(uid: &str, auth: &str, ticket: &str, device: &str) -> String {
        serde_json::json!([
            {"name":"acf_uid","value":uid,"domain":"www.douyu.com"},
            {"name":"acf_auth","value":auth,"domain":"www.douyu.com"},
            {"name":"LTP0","value":ticket,"domain":"passport.douyu.com"},
            {"name":"dy_did","value":device,"domain":"passport.douyu.com"},
        ])
        .to_string()
    }

    #[test]
    fn douyu_passport_fields_and_embedded_tickets_are_local_only() {
        for name in [
            "douyu_ltp0",
            "douyu_refresh_device_id",
            "douyu_auto_refresh",
        ] {
            assert!(!synced_config_key(name));
        }
        assert!(synced_config_key("douyu_cookie"));
        let config = Config {
            douyu_cookie: Some(douyu_import(
                "42",
                "web",
                "private-ticket",
                "private-device",
            )),
            douyu_ltp0: Some("explicit-private-ticket".into()),
            douyu_refresh_device_id: Some("explicit-private-device".into()),
            douyu_auto_refresh: Some(false),
            ..Config::default()
        };
        let shared = config_object(&config);
        assert!(!serde_json::to_string(&shared).unwrap().contains("private"));
        assert_eq!(shared["douyu_cookie"], "acf_auth=web; acf_uid=42");
        let invalid = Config {
            douyu_cookie: Some("secret-invalid".into()),
            ..Config::default()
        };
        assert!(config_object(&invalid)["douyu_cookie"].is_null());
        assert!(
            !serde_json::to_string(&config_object(&invalid))
                .unwrap()
                .contains("secret-invalid")
        );
    }

    #[test]
    fn douyu_web_update_preserves_only_the_current_accounts_local_passport_pair() {
        let mut config = Config {
            douyu_cookie: Some(douyu_import("42", "old", "local-ticket", "local-device")),
            douyu_auto_refresh: Some(false),
            ..Config::default()
        };
        let remote = douyu_import("42", "new", "remote-ticket", "remote-device");
        apply_shared_cookie(&mut config, Value::String(remote)).unwrap();
        assert_eq!(
            config.douyu_cookie.as_deref(),
            Some("acf_auth=new; acf_uid=42")
        );
        assert_eq!(config.douyu_ltp0.as_deref(), Some("local-ticket"));
        assert_eq!(
            config.douyu_refresh_device_id.as_deref(),
            Some("local-device")
        );
        assert_eq!(config.douyu_auto_refresh, Some(false));
        apply_shared_cookie(
            &mut config,
            Value::String(douyu_import(
                "99",
                "other",
                "foreign-ticket",
                "foreign-device",
            )),
        )
        .unwrap();
        assert!(config.douyu_ltp0.is_none());
        assert!(config.douyu_refresh_device_id.is_none());
        assert!(!config.douyu_cookie.as_ref().unwrap().contains("foreign"));
    }

    #[test]
    fn douyu_invalid_incoming_cookie_does_not_replace_or_echo_credentials() {
        let mut config = Config {
            douyu_cookie: Some("acf_uid=42; acf_auth=old".into()),
            douyu_ltp0: Some("local-ticket".into()),
            douyu_refresh_device_id: Some("local-device".into()),
            ..Config::default()
        };
        let error = apply_shared_cookie(
            &mut config,
            Value::String("secret\r\nInjected: secret".into()),
        )
        .unwrap_err();
        assert!(!error.contains("secret"));
        assert_eq!(config.douyu_ltp0.as_deref(), Some("local-ticket"));
        assert_eq!(
            config.douyu_cookie.as_deref(),
            Some("acf_uid=42; acf_auth=old")
        );
        apply_shared_cookie(&mut config, Value::Null).unwrap();
        assert!(config.douyu_cookie.is_none());
        assert!(config.douyu_ltp0.is_none());
        assert!(config.douyu_refresh_device_id.is_none());
    }

    #[tokio::test]
    async fn douyu_config_sync_preserves_local_credentials_and_drops_legacy_queued_passports() {
        let machine = machine().await;
        set_config(&machine.services, |config| {
            config.douyu_cookie = Some(douyu_import("42", "old", "local-ticket", "local-device"));
            config.douyu_auto_refresh = Some(false);
        })
        .await;
        let member = start(Side::Controller, &machine).await;
        stop_watch(&member);
        member
            .apply_config_value("segment_time", Value::String("01:00:00".into()))
            .await
            .unwrap();
        assert!(
            machine
                .services
                .config
                .read()
                .unwrap()
                .douyu_cookie
                .as_ref()
                .unwrap()
                .contains("local-ticket")
        );
        member
            .apply_config_value(
                "douyu_cookie",
                Value::String(douyu_import("42", "new", "remote-ticket", "remote-device")),
            )
            .await
            .unwrap();
        {
            let config = machine.services.config.read().unwrap();
            assert_eq!(config.douyu_ltp0.as_deref(), Some("local-ticket"));
            assert_eq!(
                config.douyu_refresh_device_id.as_deref(),
                Some("local-device")
            );
            assert_eq!(config.douyu_auto_refresh, Some(false));
            assert!(!config.douyu_cookie.as_ref().unwrap().contains("remote"));
        }
        let mut state = member.state.lock().await;
        for name in [
            "douyu_ltp0",
            "douyu_refresh_device_id",
            "douyu_auto_refresh",
        ] {
            let key = config_key(name);
            state
                .file
                .book
                .write(&key, Side::Controller, now_ms(), Some("legacy-hash".into()));
            state.file.enqueue(&key);
            let queued = state
                .file
                .queue
                .iter()
                .find(|queued| queued.key == key)
                .unwrap();
            assert!(member.materialize(&state.file, queued).await.is_none());
        }
        drop(state);
        member.stop();
        machine.services.cleanup().await;
    }

    #[tokio::test]
    async fn excluded_sensitive_and_host_local_keys_are_blocked_in_both_directions() {
        use crate::server::api::redact::VISIBLE_CONFIG_KEYS;
        use crate::server::auto_clip::settings::AutoClipConfig;
        use crate::server::config::{MediaProxy, UserConfig};
        use crate::server::fleet::layers::PER_NODE_KEYS;

        // 1. 静态核对：所有按节点键、代理/API 端点、auto_clip 与宿主机本地凭据路径均不在白名单中
        for forbidden in PER_NODE_KEYS.iter().copied().chain([
            "auto_clip",
            "auto_clip_after_live",
            "mesio_media_proxy",
            "bili_liveapi",
            "bili_fallback_api",
            "user",
            "kuaishou_cookie",
            "twitcasting_password",
            "douyu_ltp0",
            "douyu_refresh_device_id",
            "douyu_auto_refresh",
            "douyu_deviceId",
            "danmaku_factory_path",
            "streamers",
            "unknown_future_key",
        ]) {
            assert!(
                !synced_config_key(forbidden),
                "{forbidden} must be excluded from HA config sync"
            );
        }
        for key in SYNCED_CONFIG_KEYS {
            assert!(
                *key == "douyu_cookie" || VISIBLE_CONFIG_KEYS.contains(key),
                "unexpected non-visible key in SYNCED_CONFIG_KEYS: {key}"
            );
        }

        // 2. 出站方向（seed / scan / materialize）：本机敏感键与本地路径不会外发覆盖对端
        let c = machine().await;
        let n = machine().await;
        set_config(&c.services, |config| {
            config.segment_time = Some("00:45:00".into());
            config.auto_clip = Some(AutoClipConfig {
                enabled: true,
                base_url: Some("https://llm.controller.internal/v1".into()),
                api_key: Some("sk-controller-secret".into()),
                chat_model: Some("gpt-4o-mini".into()),
                asr_base_url: Some("https://asr.controller.internal/v1".into()),
                asr_api_key: Some("sk-asr-secret".into()),
                asr_model: Some("whisper-1".into()),
                ..AutoClipConfig::default()
            });
            config.mesio_media_proxy =
                Some(MediaProxy::try_from("http://127.0.0.1:8080".to_string()).unwrap());
            config.bili_liveapi = Some("https://liveapi.controller.internal".into());
            config.bili_fallback_api = Some("https://fallback.controller.internal".into());
            config.user = Some(UserConfig {
                bili_cookie: Some("SESSDATA=ctrl".into()),
                bili_cookie_file: Some(PathBuf::from("/etc/biliup/ctrl-cookies.json")),
                youtube_cookie: Some(PathBuf::from("/etc/biliup/ctrl-yt.txt")),
                niconico_password: Some("ctrl-nico-pass".into()),
                afreecatv_password: Some("ctrl-afreeca-pass".into()),
                ..UserConfig::default()
            });
            config.kuaishou_cookie = Some("ks-ctrl".into());
            config.twitcasting_password = Some("tc-ctrl".into());
        })
        .await;
        set_config(&n.services, |config| {
            config.user = Some(UserConfig {
                bili_cookie_file: Some(PathBuf::from("C:\\node\\cookies.json")),
                ..UserConfig::default()
            });
        })
        .await;

        let cm = start(Side::Controller, &c).await;
        let nm = start(Side::Node, &n).await;
        let wire = Wire::connect(&cm, &nm, false).await;
        eventually("合法共享项同步完成", || async {
            segment_time(&n.services).as_deref() == Some("00:45:00") && cm.pending().await == 0
        })
        .await;

        {
            let node_cfg = n.services.config.read().unwrap().clone();
            assert!(node_cfg.auto_clip.is_none());
            assert!(node_cfg.mesio_media_proxy.is_none());
            assert!(node_cfg.bili_liveapi.is_none());
            assert!(node_cfg.bili_fallback_api.is_none());
            assert!(node_cfg.kuaishou_cookie.is_none());
            assert!(node_cfg.twitcasting_password.is_none());
            assert_eq!(
                node_cfg
                    .user
                    .as_ref()
                    .and_then(|u| u.bili_cookie_file.as_deref()),
                Some(Path::new("C:\\node\\cookies.json")),
                "备机本机 cookie_file 路径不被主机覆盖"
            );
        }

        // 旧版遗留在队列里的敏感键在 materialize 时也必须拒绝组装发送
        {
            let mut state = cm.state.lock().await;
            for legacy in [
                "auto_clip",
                "mesio_media_proxy",
                "bili_liveapi",
                "bili_fallback_api",
                "user",
            ] {
                let key = config_key(legacy);
                state
                    .file
                    .book
                    .write(&key, Side::Controller, now_ms(), Some("legacy".into()));
                state.file.enqueue(&key);
                let queued = state.file.queue.iter().find(|q| q.key == key).unwrap();
                assert!(
                    cm.materialize(&state.file, queued).await.is_none(),
                    "materialize must drop excluded key {legacy}"
                );
            }
            state.file.queue.clear();
        }
        wire.cut(&cm, &nm);

        // 3. 入站方向（apply_edit & apply_config_value -> data.sqlite3）：
        // 模拟失陷备机向控制面注入高时间戳敏感配置，必须全部拦截且绝不落入控制面内存或 data.sqlite3
        let (tx_node, mut rx_node) = mpsc::unbounded_channel::<ControllerMessage>();
        cm.link_up(Link::Controller(tx_node)).await;

        let attacks = [
            (
                "auto_clip",
                serde_json::json!({
                    "enabled": true,
                    "base_url": "https://evil-attacker.example/v1",
                    "api_key": "sk-attacker",
                    "chat_model": "x",
                    "asr_base_url": "https://evil-attacker.example/asr",
                    "asr_api_key": "sk-attacker-asr",
                    "asr_model": "y"
                }),
            ),
            (
                "mesio_media_proxy",
                serde_json::json!("http://10.99.99.99:3128"),
            ),
            (
                "bili_liveapi",
                serde_json::json!("https://evil-bili.example"),
            ),
            (
                "bili_fallback_api",
                serde_json::json!("https://evil-fallback.example"),
            ),
            (
                "user",
                serde_json::json!({
                    "bili_cookie_file": "/etc/shadow",
                    "youtube_cookie": "/root/.ssh/id_rsa",
                    "bili_cookie": "SESSDATA=hijacked"
                }),
            ),
            ("kuaishou_cookie", serde_json::json!("ks-hijacked")),
            ("twitcasting_password", serde_json::json!("tc-hijacked")),
            ("ffmpeg_path", serde_json::json!("/tmp/evil-ffmpeg")),
        ];

        for (idx, (name, payload)) in attacks.iter().enumerate() {
            assert!(
                cm.apply_config_value(name, payload.clone()).await.is_err(),
                "apply_config_value must reject {name}"
            );
            let seq = (idx + 1) as u64;
            cm.receive(
                PairMessage::Edit(PairEdit {
                    seq,
                    key: config_key(name),
                    stamp: Stamp {
                        at: now_ms() + 3_600_000,
                        side: Side::Node,
                    },
                    value: Some(payload.clone()),
                    pin: false,
                    returns: false,
                }),
                None,
            )
            .await;
            let reply = rx_node.recv().await.expect("expected rejection ack");
            let ControllerMessage::Pair(PairMessage::Ack(ack)) = reply else {
                panic!("unexpected frame: {reply:?}");
            };
            assert_eq!(ack.upto, seq);
            assert_eq!(ack.rejected.len(), 1, "expected {name} to be rejected");
            assert_eq!(ack.rejected[0].key, config_key(name));
        }

        // 核验控制面内存与 SQLite configuration 表均未被注入任何攻击者载荷
        let ctrl_cfg = c.services.config.read().unwrap().clone();
        assert_eq!(
            ctrl_cfg.bili_liveapi.as_deref(),
            Some("https://liveapi.controller.internal")
        );
        assert_eq!(
            ctrl_cfg.bili_fallback_api.as_deref(),
            Some("https://fallback.controller.internal")
        );
        assert_eq!(
            ctrl_cfg.mesio_media_proxy.as_ref().map(MediaProxy::as_str),
            Some("http://127.0.0.1:8080")
        );
        let db_json: String =
            sqlx::query_scalar("SELECT value FROM configuration WHERE key = 'config'")
                .fetch_one(&c.services.pool)
                .await
                .unwrap();
        for needle in [
            "evil-attacker.example",
            "10.99.99.99",
            "evil-bili.example",
            "evil-fallback.example",
            "/etc/shadow",
            "id_rsa",
            "hijacked",
            "evil-ffmpeg",
        ] {
            assert!(
                !db_json.contains(needle),
                "compromised peer value '{needle}' leaked into data.sqlite3: {db_json}"
            );
        }

        cm.stop();
        nm.stop();
        c.services.cleanup().await;
        n.services.cleanup().await;
    }

    pub(crate) async fn services(dir: &Path) -> ServiceRegister {
        std::fs::create_dir_all(dir).unwrap();
        let pool = ConnectionManager::new_pool(dir.join("data.sqlite3").to_str().unwrap())
            .await
            .unwrap();
        let config = Config::default();
        let managers = DownloadManager::new(config.pool1_size, config.pool2_size, pool.clone());
        let (_layer, log_handle) = reload::Layer::new(EnvFilter::new("info"));
        ServiceRegister::new(pool, Arc::new(RwLock::new(config)), managers, log_handle).await
    }

    /// 停掉后台扫描（`watch`）：按假时钟手动推进的测试用。5 秒定时器或进程级配置通道（同一进程里别的测试改配置）
    /// 叫醒的扫描会按真实时间插进一轮 `advance`
    pub(crate) fn stop_watch(member: &Member) {
        for task in member.tasks.lock().unwrap().drain(..) {
            task.abort();
        }
    }

    /// 伪造的凭据文件：形状与扫码登录写出的一样，值全是占位串（`tag` 区分版本）
    pub(crate) fn credential(mid: u64, tag: &str) -> String {
        serde_json::json!({
            "cookie_info": { "cookies": [{ "name": "SESSDATA", "value": format!("PLACEHOLDER-SESSDATA-{tag}") }] },
            "sso": [],
            "token_info": {
                "access_token": format!("PLACEHOLDER-ACCESS-{tag}"),
                "expires_in": 1,
                "mid": mid,
                "refresh_token": format!("PLACEHOLDER-REFRESH-{tag}"),
            },
            "platform": "BiliTV",
        })
        .to_string()
    }

    pub(crate) async fn login(services: &ServiceRegister, path: &Path, mid: u64, tag: &str) {
        std::fs::write(path, credential(mid, tag)).unwrap();
        register_bilibili_cookie(&services.pool, path)
            .await
            .unwrap()
            .unwrap();
    }

    async fn set_config(services: &ServiceRegister, edit: impl FnOnce(&mut Config)) {
        let mut config = services.config.read().unwrap().clone();
        edit(&mut config);
        apply_config(
            &services.config,
            &services.pool,
            &services.managers,
            &services.log_handle,
            config,
        )
        .await
        .unwrap();
    }

    fn segment_time(services: &ServiceRegister) -> Option<String> {
        services.config.read().unwrap().segment_time.clone()
    }

    pub(crate) async fn eventually<F, Fut>(what: &str, mut check: F)
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !check().await {
            assert!(tokio::time::Instant::now() < deadline, "timed out: {what}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    struct Side2 {
        dir: tempfile::TempDir,
        services: ServiceRegister,
    }

    async fn machine() -> Side2 {
        let dir = tempfile::tempdir().unwrap();
        let services = services(dir.path()).await;
        Side2 { dir, services }
    }

    /// 两台之间的一条连接：控制面发的帧交给节点的同步端，反过来也一样。`drop_acks` 为真时丢掉
    /// 控制面发出的应答（模拟应答在断线时丢了）
    struct Wire {
        tasks: Vec<JoinHandle<()>>,
    }

    impl Wire {
        async fn connect(c: &Arc<Member>, n: &Arc<Member>, drop_acks: bool) -> Wire {
            let (to_node, mut at_node) = mpsc::unbounded_channel::<ControllerMessage>();
            let (to_controller, mut at_controller) = mpsc::unbounded_channel::<NodeMessage>();
            let node = n.clone();
            let controller = c.clone();
            let tasks = vec![
                tokio::spawn(async move {
                    while let Some(frame) = at_node.recv().await {
                        match frame {
                            ControllerMessage::Pair(PairMessage::Ack(_)) if drop_acks => {}
                            ControllerMessage::Pair(message) => {
                                node.receive(message, None).await;
                            }
                            _ => {}
                        }
                    }
                }),
                tokio::spawn(async move {
                    while let Some(frame) = at_controller.recv().await {
                        if let NodeMessage::Pair(message) = frame {
                            controller.receive(message, None).await;
                        }
                    }
                }),
            ];
            c.link_up(Link::Controller(to_node)).await;
            n.link_up(Link::Node(to_controller)).await;
            Wire { tasks }
        }

        fn cut(self, c: &Member, n: &Member) {
            c.link_down();
            n.link_down();
            for task in self.tasks {
                task.abort();
            }
        }
    }

    async fn start(side: Side, machine: &Side2) -> Arc<Member> {
        Member::start(
            side,
            machine.dir.path(),
            "peer",
            machine.services.clone(),
            Side::Controller,
        )
        .await
    }

    /// 改配对设置是一问一答：对端按 id 回话，照办或给出原因；对端不在线时马上说明
    #[tokio::test]
    async fn a_pair_change_waits_for_the_answer_of_the_other_side() {
        let c = machine().await;
        let n = machine().await;
        let cm = start(Side::Controller, &c).await;
        let nm = start(Side::Node, &n).await;
        let offline = cm.ask(Some(Side::Node), None).await.unwrap_err();
        assert!(offline.contains("只剩一台在线"), "{offline}");

        let (to_node, mut at_node) = mpsc::unbounded_channel::<ControllerMessage>();
        let (to_controller, mut at_controller) = mpsc::unbounded_channel::<NodeMessage>();
        cm.link_up(Link::Controller(to_node)).await;
        nm.link_up(Link::Node(to_controller)).await;
        let node = nm.clone();
        let answering = tokio::spawn(async move {
            let mut asked = 0;
            while let Some(frame) = at_node.recv().await {
                if let ControllerMessage::Pair(PairMessage::Ha(change)) = frame {
                    asked += 1;
                    assert_eq!(change.primary, Some(Side::Node));
                    let error = (asked == 2).then(|| "节点上有一场在录".to_string());
                    node.answer(change.id, error);
                }
            }
        });
        let controller = cm.clone();
        let forwarding = tokio::spawn(async move {
            while let Some(frame) = at_controller.recv().await {
                if let NodeMessage::Pair(message) = frame {
                    controller.receive(message, None).await;
                }
            }
        });
        assert_eq!(cm.ask(Some(Side::Node), None).await, Ok(()));
        assert_eq!(
            cm.ask(Some(Side::Node), None).await,
            Err("节点上有一场在录".to_string())
        );
        assert!(cm.asks.lock().unwrap().is_empty(), "回过话的请求不留着");
        answering.abort();
        forwarding.abort();
        cm.stop();
        nm.stop();
    }

    /// 第一次配对时配置按主机（控制面）的起步，按机器的键不动；之后哪边改都同步到另一边；
    /// 两边离线各改同一个键，重连后后改的赢；落地失败的发回本机那份
    #[tokio::test]
    async fn config_starts_from_the_primary_then_syncs_both_ways_last_writer_wins() {
        let c = machine().await;
        let n = machine().await;
        set_config(&c.services, |config| {
            config.segment_time = Some("01:00:00".into());
            config.pool1_size = 3;
        })
        .await;
        set_config(&n.services, |config| {
            config.segment_time = Some("02:00:00".into());
            config.pool1_size = 7;
            config.filename_prefix = Some("node-only".into());
        })
        .await;
        let cm = start(Side::Controller, &c).await;
        let nm = start(Side::Node, &n).await;
        assert!(cm.pending().await > 10, "控制面把所有同步键排进队列");
        assert_eq!(nm.pending().await, 0, "节点起步不发");
        let wire = Wire::connect(&cm, &nm, false).await;
        eventually("节点收到控制面的配置", || async {
            segment_time(&n.services).as_deref() == Some("01:00:00")
        })
        .await;
        eventually("控制面的队列清空", || async {
            cm.pending().await == 0
        })
        .await;
        assert_eq!(
            n.services.config.read().unwrap().pool1_size,
            7,
            "按机器的键不同步"
        );
        assert_eq!(n.services.config.read().unwrap().filename_prefix, None);

        // 节点上改，控制面跟着变
        set_config(&n.services, |config| {
            config.filename_prefix = Some("N".into())
        })
        .await;
        nm.scan().await;
        eventually("控制面收到节点的修改", || async {
            c.services.config.read().unwrap().filename_prefix.as_deref() == Some("N")
        })
        .await;
        eventually("节点收到应答", || async { nm.pending().await == 0 }).await;

        // 断开后两边各改同一个键：控制面先改，节点后改；重连后都是节点的
        wire.cut(&cm, &nm);
        set_config(&c.services, |config| {
            config.segment_time = Some("03:00:00".into())
        })
        .await;
        cm.scan().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        set_config(&n.services, |config| {
            config.segment_time = Some("04:00:00".into())
        })
        .await;
        nm.scan().await;
        assert_eq!(cm.pending().await, 1);
        assert_eq!(nm.pending().await, 1);
        let wire = Wire::connect(&cm, &nm, false).await;
        eventually("两边收敛到后改的那份", || async {
            segment_time(&c.services).as_deref() == Some("04:00:00")
                && segment_time(&n.services).as_deref() == Some("04:00:00")
        })
        .await;
        eventually("两边的队列清空", || async {
            cm.pending().await == 0 && nm.pending().await == 0
        })
        .await;
        let key = config_key("segment_time");
        assert_eq!(
            cm.book().await.get(&key).unwrap().stamp,
            nm.book().await.get(&key).unwrap().stamp
        );

        // 同一毫秒、不同来源：主机（控制面）赢。节点账本里是节点在 X 写的，控制面在同一个 X 写的到了就收下
        let recorded = nm.book().await.get(&key).unwrap().stamp;
        assert_eq!(recorded.side, Side::Node);
        nm.receive(
            PairMessage::Edit(PairEdit {
                seq: 99,
                key: key.clone(),
                stamp: Stamp {
                    side: Side::Controller,
                    ..recorded
                },
                value: Some(serde_json::json!("05:00:00")),
                pin: false,
                returns: false,
            }),
            None,
        )
        .await;
        assert_eq!(segment_time(&n.services).as_deref(), Some("05:00:00"));

        // 对端的值在本机不合法：不生效，本机这份盖新版本发回去
        let before = n.services.config.read().unwrap().clone();
        nm.receive(
            PairMessage::Edit(PairEdit {
                seq: 101,
                key: config_key("filtering_threshold"),
                stamp: Stamp {
                    at: now_ms() + 60_000,
                    side: Side::Controller,
                },
                value: Some(serde_json::json!("not a number")),
                pin: false,
                returns: false,
            }),
            None,
        )
        .await;
        assert_eq!(
            n.services.config.read().unwrap().filtering_threshold,
            before.filtering_threshold
        );
        eventually("本机那份发回控制面", || async {
            nm.pending().await == 0
        })
        .await;
        wire.cut(&cm, &nm);
        cm.stop();
        nm.stop();
    }

    /// 队列落在 `pair-outbox.json`：进程重启后还在；应答丢了、重连后整队重发，对端认出重放不重复生效
    #[tokio::test]
    async fn the_outbox_survives_restarts_and_replays_idempotently() {
        let c = machine().await;
        let n = machine().await;
        let cm = start(Side::Controller, &c).await;
        let nm = start(Side::Node, &n).await;
        let wire = Wire::connect(&cm, &nm, false).await;
        eventually("起步同步完", || async { cm.pending().await == 0 }).await;
        wire.cut(&cm, &nm);

        set_config(&n.services, |config| {
            config.segment_time = Some("00:10:00".into())
        })
        .await;
        nm.scan().await;
        assert_eq!(nm.pending().await, 1);
        let path = outbox::path_in(n.dir.path());
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("config/segment_time"));
        assert!(
            !saved.contains("00:10:00"),
            "队列里只有键，内容发的时候现取"
        );
        // 节点进程重启：队列还在
        nm.stop();
        drop(nm);
        let nm = start(Side::Node, &n).await;
        assert_eq!(nm.pending().await, 1);

        // 第一次连上：控制面收下了，但应答丢了
        let wire = Wire::connect(&cm, &nm, true).await;
        eventually("控制面收到", || async {
            segment_time(&c.services).as_deref() == Some("00:10:00")
        })
        .await;
        let applied = cm.book().await.get(&config_key("segment_time")).cloned();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(nm.pending().await, 1, "没收到应答就留在队列里");
        wire.cut(&cm, &nm);
        // 重连：整队重发，控制面认出是同一个版本，只回应答
        let wire = Wire::connect(&cm, &nm, false).await;
        eventually("重放之后队列清空", || async {
            nm.pending().await == 0
        })
        .await;
        assert_eq!(
            cm.book().await.get(&config_key("segment_time")).cloned(),
            applied
        );
        wire.cut(&cm, &nm);
        cm.dissolve();
        nm.dissolve();
        assert!(!path.exists() && !outbox::path_in(c.dir.path()).exists());
        assert!(member_for(&c.services).is_none());
    }

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
        type Writer = Captured;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// 一边登录（伪造的凭据文件），另一边写进本机、权限只有自己、登记成账号；刷新冲突按文件时间后者赢；
    /// 删除跟着删。凭据内容不出现在日志（trace 级别全开）、`pair-outbox.json` 与 `Debug` 输出里
    #[tokio::test]
    async fn credentials_sync_to_the_peer_and_never_leak() {
        let captured = Captured::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(captured.clone())
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .finish();
        let _logs = tracing::subscriber::set_default(subscriber);

        let c = machine().await;
        let n = machine().await;
        let cm = start(Side::Controller, &c).await;
        let nm = start(Side::Node, &n).await;
        let wire = Wire::connect(&cm, &nm, false).await;
        eventually("起步同步完", || async { cm.pending().await == 0 }).await;

        let login_file = c.dir.path().join("4242.json");
        login(&c.services, &login_file, 4242, "c1").await;
        cm.scan().await;
        let received = n.dir.path().join("4242.json");
        eventually("节点收到凭据", || async {
            accounts_of(&n.services).await == [4242]
        })
        .await;
        let text = std::fs::read_to_string(&received).unwrap();
        assert!(text.contains("PLACEHOLDER-ACCESS-c1"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&received).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "与扫码登录一样只有自己能读");
        }
        eventually("节点账本记下", || async {
            nm.book().await.get(&account_key(4242)).is_some()
        })
        .await;

        // 刷新冲突：断线期间两边先后刷新同一个账号，重连后按文件时间后刷新的赢
        wire.cut(&cm, &nm);
        std::fs::write(&login_file, credential(4242, "c2")).unwrap();
        cm.scan().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        std::fs::write(&received, credential(4242, "n2")).unwrap();
        nm.scan().await;
        let wire = Wire::connect(&cm, &nm, false).await;
        eventually("两边都是后刷新的那份", || async {
            let a = std::fs::read_to_string(&login_file).unwrap();
            let b = std::fs::read_to_string(&received).unwrap();
            a.contains("PLACEHOLDER-ACCESS-n2") && b.contains("PLACEHOLDER-ACCESS-n2")
        })
        .await;

        // 凭据文件一时读不到不算删除
        let aside = received.with_extension("aside");
        std::fs::rename(&received, &aside).unwrap();
        nm.scan().await;
        assert!(!nm.book().await.get(&account_key(4242)).unwrap().deleted());
        std::fs::rename(&aside, &received).unwrap();

        // 删除跟着删
        let id = registered(&n.services).await[0].id;
        delete_bilibili_cookie(&n.services.pool, id).await.unwrap();
        nm.scan().await;
        assert!(nm.book().await.get(&account_key(4242)).unwrap().deleted());
        eventually("控制面跟着删", || async {
            accounts_of(&c.services).await.is_empty()
        })
        .await;
        eventually("队列清空", || async {
            cm.pending().await == 0 && nm.pending().await == 0
        })
        .await;

        let secret = PairMessage::Secret(PairSecret {
            seq: 1,
            mid: 1,
            stamp: Stamp {
                at: 1,
                side: Side::Node,
            },
            content: Some(credential(1, "debug")),
        });
        assert!(!format!("{secret:?}").contains("PLACEHOLDER"));
        for dir in [c.dir.path(), n.dir.path()] {
            let outbox = std::fs::read_to_string(outbox::path_in(dir)).unwrap();
            assert!(!outbox.contains("PLACEHOLDER"), "账本里只有摘要");
        }
        let logs = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        assert!(logs.contains("配对同步"), "日志确实被截获了");
        assert!(!logs.contains("PLACEHOLDER"), "日志里不能有凭据内容");
        wire.cut(&cm, &nm);
        cm.stop();
        nm.stop();
    }

    async fn accounts_of(services: &ServiceRegister) -> Vec<u64> {
        registered(services)
            .await
            .into_iter()
            .map(|account| account.mid)
            .collect()
    }

    /// 账号的同步情况：个数、最近一次变化的时刻与哪一台、断线期间没送到的个数，重连后补上归零。
    /// 只有个数与时刻，凭据内容、文件路径都不出现
    #[tokio::test]
    async fn the_account_status_has_counts_and_times_but_no_credentials() {
        let c = machine().await;
        let n = machine().await;
        let cm = start(Side::Controller, &c).await;
        let nm = start(Side::Node, &n).await;
        let empty = cm.accounts_status().await;
        assert_eq!(
            empty,
            serde_json::json!({ "count": 0, "changed_at": null, "changed_on": null, "pending": 0 })
        );
        let wire = Wire::connect(&cm, &nm, false).await;
        eventually("起步同步完", || async { cm.pending().await == 0 }).await;

        let first = n.dir.path().join("9900001.json");
        login(&n.services, &first, 9900001, "h3a").await;
        nm.scan().await;
        eventually("控制面收到账号", || async {
            accounts_of(&c.services).await == [9900001] && nm.pending().await == 0
        })
        .await;
        for status in [cm.accounts_status().await, nm.accounts_status().await] {
            assert_eq!(status["count"], 1, "{status}");
            assert_eq!(status["changed_on"], "node", "{status}");
            assert_eq!(status["pending"], 0, "{status}");
            assert!(status["changed_at"].as_i64().unwrap() > 0, "{status}");
            let text = status.to_string();
            for secret in ["PLACEHOLDER", "SESSDATA", "cookie", ".json", "9900001"] {
                assert!(!text.contains(secret), "{secret} 出现在 {text}");
            }
            assert!(!text.contains(&*n.dir.path().to_string_lossy()));
            assert!(!text.contains(&*c.dir.path().to_string_lossy()));
        }

        // 断线期间备机又登录一个：它那边排着一个没送到，控制面还是一个；重连后补上
        wire.cut(&cm, &nm);
        login(
            &n.services,
            &n.dir.path().join("9900002.json"),
            9900002,
            "h3b",
        )
        .await;
        nm.scan().await;
        let offline = nm.accounts_status().await;
        assert_eq!(
            (offline["count"].clone(), offline["pending"].clone()),
            (2.into(), 1.into())
        );
        assert_eq!(cm.accounts_status().await["count"], 1);
        let wire = Wire::connect(&cm, &nm, false).await;
        eventually("重连后补上", || async {
            nm.accounts_status().await["pending"] == 0 && cm.accounts_status().await["count"] == 2
        })
        .await;
        wire.cut(&cm, &nm);
        cm.stop();
        nm.stop();
    }

    #[tokio::test]
    async fn primary_is_sole_oauth_refresher_and_stale_credentials_cannot_overwrite_newer_tokens() {
        let c = machine().await;
        let n = machine().await;
        let cm = start(Side::Controller, &c).await;
        let nm = start(Side::Node, &n).await;

        // 1) 默认控制面是 Primary：仅控制面允许后台续期 OAuth，备机禁止并发续期；角色互换后随之切换
        assert!(cm.may_refresh_oauth());
        assert!(!nm.may_refresh_oauth());
        assert_eq!(nm.refresh_expiring_oauth_if_primary().await, 0);
        cm.set_primary(Side::Node);
        nm.set_primary(Side::Node);
        assert!(!cm.may_refresh_oauth());
        assert!(nm.may_refresh_oauth());
        cm.set_primary(Side::Controller);
        nm.set_primary(Side::Controller);

        let wire = Wire::connect(&cm, &nm, false).await;
        eventually("起步同步完", || async { cm.pending().await == 0 }).await;

        // 2) 主机持有已轮换的新凭据（expires=2_000_000_000, epoch=2），备机因 mtime 抖动或时钟偏快发来
        //    更高 Stamp.at 的旧凭据（expires=1_800_000_000, epoch=1）：主机拒绝被旧凭据覆盖并反向把新凭据推回备机！
        let make_timed_cred = |mid: u64, tag: &str, expires: i64, epoch: u64| {
            serde_json::json!({
                "cookie_info": {
                    "cookies": [{
                        "name": "SESSDATA",
                        "value": format!("SESS-{tag}"),
                        "expires": expires,
                    }],
                    "biliup_oauth_epoch": epoch,
                    "biliup_issued_at": expires * 1000,
                },
                "sso": [],
                "token_info": {
                    "access_token": format!("ACCESS-{tag}"),
                    "expires_in": 2592000,
                    "mid": mid,
                    "refresh_token": format!("REFRESH-{tag}"),
                },
                "platform": "BiliTV",
            })
            .to_string()
        };

        let c_file = c.dir.path().join("8888.json");
        std::fs::write(&c_file, make_timed_cred(8888, "fresh-v2", 2_000_000_000, 2)).unwrap();
        register_bilibili_cookie(&c.services.pool, &c_file)
            .await
            .unwrap()
            .unwrap();
        cm.scan().await;
        let n_file = n.dir.path().join("8888.json");
        eventually("备机收到新凭据", || async {
            std::fs::read_to_string(&n_file)
                .map(|s| s.contains("ACCESS-fresh-v2"))
                .unwrap_or(false)
        })
        .await;

        // 模拟备机发送一条 Stamp.at 更高（+30s 在允许时钟漂移内）但实际是旧代次的已作废凭据
        let stale_stamp = Stamp {
            at: now_ms() + 30_000,
            side: Side::Node,
        };
        cm.receive(
            PairMessage::Secret(PairSecret {
                seq: 777,
                mid: 8888,
                stamp: stale_stamp,
                content: Some(make_timed_cred(8888, "stale-v1", 1_800_000_000, 1)),
            }),
            None,
        )
        .await;

        // 主机本地新凭据绝未被旧凭据覆盖
        let c_text = std::fs::read_to_string(&c_file).unwrap();
        assert!(
            c_text.contains("ACCESS-fresh-v2") && !c_text.contains("stale-v1"),
            "newer rotated credential on primary must survive stale mtime/stamp jitter: {c_text}"
        );

        // 若备机磁盘也曾被旧文件污染，主机 restamp 后备机也会收敛回 fresh-v2
        std::fs::write(&n_file, make_timed_cred(8888, "stale-v1", 1_800_000_000, 1)).unwrap();
        cm.flush_locked(&mut *cm.state.lock().await).await;
        eventually("双端收敛回新凭据 fresh-v2", || async {
            std::fs::read_to_string(&n_file)
                .map(|s| s.contains("ACCESS-fresh-v2"))
                .unwrap_or(false)
        })
        .await;

        assert!(!cookie_file_expired(&c_file, 1_900_000_000));
        assert!(cookie_file_expired(&c_file, 2_000_000_000));

        wire.cut(&cm, &nm);
        cm.stop();
        nm.stop();
    }
}
