//! 节点端的对账：把控制面下发的期望状态落进本机 `livestreamers` / `uploadstreamers`。
//!
//! 只动自己按控制面建的那些行（映射记在 `data/fleet-state.json`），本机自己加的主播与模板一概不碰。
//! 控制面连不上时照常按本机数据库录；重启后按 `fleet-state.json` 认回托管行、恢复暂停状态。
//! 离开时删掉 `fleet-state.json`，托管行就地变成本地行，录制不中断；被移除（吊销）时同样变成本地行，
//! 但先记进 [`super::revoked`] 的清单并暂停，等管理员确认后再恢复。
//! 期望状态里的配置交给 [`super::node_config`]，在房间之前落地。

use super::accounts;
use super::guard::{Managed, ManagedHandle, PairLocal};
use super::ha::handback::Handback;
use super::model::{DesiredRoom, RoomSpec, TemplateSpec};
use super::node_config::{self, ManagedConfig};
use super::now_ms;
use super::protocol::{Ack, DesiredState, FailedRoom, HeldRoom};
use super::revoked::Revoked;
use crate::server::errors::{AppError, AppResult};
use crate::server::infrastructure::models::live_streamer::{InsertLiveStreamer, LiveStreamer};
use crate::server::infrastructure::models::upload_streamer::{
    InsertUploadStreamer, UploadStreamer,
};
use crate::server::infrastructure::service_register::ServiceRegister;
use crate::server::services::streamers::{
    AddStreamerError, add_streamer, delete_streamer, set_monitor_pause, update_streamer,
};
use error_stack::ResultExt;
use ormlite::Model;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use tracing::{info, warn};

pub const STATE_FILE_NAME: &str = "fleet-state.json";
const STATE_FILE_VERSION: u32 = 1;

/// `data/fleet-state.json`：托管行的映射与最近一次落地的期望状态
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FleetState {
    pub version: u32,
    /// 控制面 EndpointId；与 `node.json` 对不上时整份作废
    pub controller: String,
    /// 最近一次落地的期望状态版本号
    #[serde(default)]
    pub state_version: Option<u64>,
    /// 控制面房间 id → 本地主播
    #[serde(default)]
    pub rooms: BTreeMap<i64, ManagedRoom>,
    /// 控制面模板 id → 本地模板
    #[serde(default)]
    pub templates: BTreeMap<i64, ManagedTemplate>,
    /// 正在新增、还没记下本地 id 的房间（控制面房间 id → 地址）。进程在这一步中途退出时，下次按地址认领
    #[serde(default)]
    pub adding: BTreeMap<i64, String>,
    /// 控制面在管本机配置时才有（F3 控制面）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<ManagedConfig>,
    /// 与控制面双向同步时才有（一主一备的备机，H2）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair: Option<PairRows>,
}

/// 配对里的镜像房间与模板（控制面 id）：本机可以改，改动由配对同步发给控制面；
/// 连不上控制面时也照样能改，所以记在文件里
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PairRows {
    #[serde(default)]
    pub rooms: BTreeSet<i64>,
    #[serde(default)]
    pub templates: BTreeSet<i64>,
}

/// 配对同步对这一次落地的要求（[`Reconciler::apply_paired`]）
#[derive(Debug, Clone, Default)]
pub struct PairPlan {
    pub rows: PairRows,
    /// 本机有比期望状态更新的修改（还没被控制面收下）：这一次不改、不删
    pub keep_rooms: BTreeSet<i64>,
    pub keep_templates: BTreeSet<i64>,
    /// 按本机已有的行认下（本机新建、控制面刚按它建好的房间与模板）：控制面 id → 本机行 id
    pub adopt_rooms: BTreeMap<i64, i64>,
    pub adopt_templates: BTreeMap<i64, i64>,
    /// 这一次期望里的版本严格新于本机账本（不是等戳的重复下发）：只有这些版本的暂停位才有权威
    pub fresh_rooms: BTreeSet<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManagedRoom {
    pub local_id: i64,
    pub epoch: i64,
    pub url: String,
    #[serde(default)]
    pub paused: bool,
    /// 最近一次落地的设置（含本地模板 id），用来判断要不要重建监控
    #[serde(default)]
    pub applied: Value,
    /// 最近一次落地失败的原因；失败的房间不算持有
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManagedTemplate {
    pub local_id: i64,
    #[serde(default)]
    pub applied: Value,
}

impl FleetState {
    fn new(controller: &str) -> Self {
        FleetState {
            version: STATE_FILE_VERSION,
            controller: controller.to_string(),
            ..FleetState::default()
        }
    }

    pub fn held(&self) -> Vec<HeldRoom> {
        self.rooms
            .iter()
            .filter(|(_, room)| room.error.is_none())
            .map(|(id, room)| HeldRoom {
                id: *id,
                epoch: room.epoch,
            })
            .collect()
    }
}

pub fn state_path(node_file: &Path) -> PathBuf {
    node_file.with_file_name(STATE_FILE_NAME)
}

/// 读 `fleet-state.json`（看这台机器上哪些行归 Fleet 管）；没有或读不了时为空
pub fn read_state(path: &Path) -> Option<FleetState> {
    load(path)
}

fn load(path: &Path) -> Option<FleetState> {
    let text = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str::<FleetState>(&text) {
        Ok(state) if state.version == STATE_FILE_VERSION => Some(state),
        Ok(state) => {
            warn!(
                version = state.version,
                "{} has an unsupported version, ignoring it",
                path.display()
            );
            None
        }
        Err(e) => {
            warn!(error = %e, "{} is not valid, ignoring it", path.display());
            None
        }
    }
}

fn save(path: &Path, state: &FleetState) -> AppResult<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).change_context(AppError::Unknown)?;
    }
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_vec_pretty(state).change_context(AppError::Unknown)?;
    {
        use std::io::Write;
        let mut file = std::fs::File::create(&tmp)
            .change_context(AppError::Unknown)
            .attach_with(|| format!("could not write {}", tmp.display()))?;
        file.write_all(&body).change_context(AppError::Unknown)?;
        file.sync_all().change_context(AppError::Unknown)?;
    }
    std::fs::rename(&tmp, path)
        .change_context(AppError::Unknown)
        .attach_with(|| format!("could not write {}", path.display()))
}

/// 删掉 `fleet-state.json`：托管行从此是本地行
pub fn forget(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => info!(
            "{} removed, rooms that were managed by the fleet controller are local rooms now",
            path.display()
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => warn!(error = %e, "could not remove {}", path.display()),
    }
}

fn local_streamer(spec: &RoomSpec, template: Option<i64>, id: Option<i64>) -> Option<Value> {
    let mut value = serde_json::to_value(spec).ok()?;
    let object = value.as_object_mut()?;
    object.insert("upload_streamers_id".into(), json!(template));
    if let Some(id) = id {
        object.insert("id".into(), json!(id));
    }
    Some(value)
}

fn local_template(spec: &TemplateSpec, cookie: Option<&str>, id: Option<i64>) -> Option<Value> {
    let mut value = serde_json::to_value(spec).ok()?;
    let object = value.as_object_mut()?;
    object.remove("account_mid");
    object.insert("user_cookie".into(), json!(cookie));
    object.insert("id".into(), json!(id));
    Some(value)
}

pub(crate) async fn local_row(services: &ServiceRegister, id: i64) -> Option<LiveStreamer> {
    LiveStreamer::select()
        .where_("id = ?")
        .bind(id)
        .fetch_optional(&services.pool)
        .await
        .ok()
        .flatten()
}

pub(crate) async fn local_template_row(
    services: &ServiceRegister,
    id: i64,
) -> Option<UploadStreamer> {
    UploadStreamer::select()
        .where_("id = ?")
        .bind(id)
        .fetch_optional(&services.pool)
        .await
        .ok()
        .flatten()
}

/// 本地主播行按房间设置的形状读出来（[`local_streamer`] 的反方向），带它用的本地模板 id
pub(crate) fn room_spec_of(row: &LiveStreamer) -> Option<(RoomSpec, Option<i64>)> {
    let spec: RoomSpec = serde_json::from_value(serde_json::to_value(row).ok()?).ok()?;
    Some((spec.normalized(), row.upload_streamers_id))
}

/// 本地模板行按控制面模板的形状（开关是 0 / 1）读出来，带它的 `user_cookie`（[`local_template`] 的反方向）
pub(crate) fn template_value_of(row: &UploadStreamer) -> Option<Value> {
    let mut value = serde_json::to_value(row).ok()?;
    let object = value.as_object_mut()?;
    for key in ["up_selection_reply", "up_close_reply", "up_close_danmu"] {
        if let Some(flag) = object.get(key).and_then(Value::as_bool) {
            object.insert(key.into(), json!(u8::from(flag)));
        }
    }
    Some(value)
}

/// 本地主播行是否已经就是按这份设置写出来的样子
pub(crate) async fn row_matches(
    services: &ServiceRegister,
    local_id: i64,
    spec: &RoomSpec,
    template: Option<i64>,
) -> bool {
    let (Some(row), Some(wanted)) = (
        local_row(services, local_id).await,
        local_streamer(spec, template, Some(local_id)),
    ) else {
        return false;
    };
    let Ok(wanted) = serde_json::from_value::<LiveStreamer>(wanted) else {
        return false;
    };
    serde_json::to_value(&row).ok() == serde_json::to_value(&wanted).ok()
}

async fn template_row_matches(
    services: &ServiceRegister,
    local_id: i64,
    spec: &TemplateSpec,
    cookie: Option<&str>,
) -> bool {
    let (Some(row), Some(wanted)) = (
        local_template_row(services, local_id).await,
        local_template(spec, cookie, Some(local_id)),
    ) else {
        return false;
    };
    let Ok(wanted) = serde_json::from_value::<InsertUploadStreamer>(wanted) else {
        return false;
    };
    let current = template_value_of(&row);
    let Some(Value::Object(mut wanted)) = serde_json::to_value(&wanted).ok() else {
        return false;
    };
    wanted.insert("id".into(), json!(local_id));
    current == Some(Value::Object(wanted))
}

async fn local_id_by_url(services: &ServiceRegister, url: &str) -> Option<i64> {
    sqlx::query_scalar("SELECT id FROM livestreamers WHERE url = ?")
        .bind(url)
        .fetch_optional(&services.pool)
        .await
        .ok()
        .flatten()
}

async fn row_exists(services: &ServiceRegister, table: &str, id: i64) -> bool {
    let sql = format!("SELECT 1 FROM {table} WHERE id = ?");
    sqlx::query_scalar::<_, i64>(&sql)
        .bind(id)
        .fetch_optional(&services.pool)
        .await
        .ok()
        .flatten()
        .is_some()
}

/// 让本地主播的暂停状态与控制面的期望一致。
pub(super) async fn apply_paused(services: &ServiceRegister, local_id: i64, paused: bool) {
    if let Err(error) = set_monitor_pause(&services.managers, local_id, None, Some(paused)).await {
        warn!(local_id, ?error, "同步录制暂停状态失败");
    }
}

/// 节点代理持有的对账器
pub struct Reconciler {
    path: PathBuf,
    services: ServiceRegister,
    allow_hooks: bool,
    label: String,
    /// 控制面进程内嵌的「本机」节点
    local: bool,
    managed: ManagedHandle,
    state: FleetState,
    /// 主机「本机」这一次落地要原地认下的行（加入配对，H2）：像配对里的行一样先比一比，已经一样就不重建监控
    adopted: PairRows,
    /// 主机「本机」上单独加入配对的模板：没有房间用也留着
    pinned: BTreeSet<i64>,
}

impl Reconciler {
    /// 节点代理启动时：读 `fleet-state.json`，认回还在本机库里的托管行并恢复暂停状态。
    /// 文件属于别的控制面（重新 join 过）时作废，那些行留作本地行。
    pub async fn resume(
        path: PathBuf,
        controller: &str,
        label: String,
        allow_hooks: bool,
        local: bool,
        services: ServiceRegister,
        managed: ManagedHandle,
    ) -> Self {
        let state = match load(&path) {
            Some(state) if state.controller == controller => state,
            Some(_) => {
                warn!("{} belongs to another controller", path.display());
                forget(&path);
                FleetState::new(controller)
            }
            None => FleetState::new(controller),
        };
        let mut reconciler = Reconciler {
            path,
            services,
            allow_hooks,
            label,
            local,
            managed,
            state,
            adopted: PairRows::default(),
            pinned: BTreeSet::new(),
        };
        reconciler.recover().await;
        reconciler
    }

    async fn recover(&mut self) {
        let mut changed = false;
        let rooms: Vec<(i64, ManagedRoom)> = self
            .state
            .rooms
            .iter()
            .map(|(id, room)| (*id, room.clone()))
            .collect();
        for (id, room) in rooms {
            if !row_exists(&self.services, "livestreamers", room.local_id).await {
                warn!(room = id, local = room.local_id, "managed streamer is gone");
                self.state.rooms.remove(&id);
                changed = true;
                continue;
            }
            if room.paused {
                apply_paused(&self.services, room.local_id, true).await;
            }
        }
        let templates: Vec<(i64, i64)> = self
            .state
            .templates
            .iter()
            .map(|(id, template)| (*id, template.local_id))
            .collect();
        for (id, local_id) in templates {
            if !row_exists(&self.services, "uploadstreamers", local_id).await {
                self.state.templates.remove(&id);
                changed = true;
            }
        }
        if let Some(config) = self.state.config.as_mut() {
            let before = config.clone();
            node_config::resume(&self.services, config).await;
            changed |= *config != before;
        }
        if changed {
            self.persist();
        }
        self.publish();
    }

    pub fn held(&self) -> Vec<HeldRoom> {
        self.state.held()
    }

    pub fn state_version(&self) -> Option<u64> {
        self.state.state_version
    }

    pub fn state(&self) -> &FleetState {
        &self.state
    }

    fn persist(&self) {
        if let Err(e) = save(&self.path, &self.state) {
            warn!(error = ?e, "could not write {}", self.path.display());
        }
    }

    /// 配对里的行不算托管：本机可以改（改动由配对同步发给控制面）
    fn publish(&self) {
        let rows = self.state.pair.as_ref();
        let paired_room = |id: &i64| rows.is_some_and(|rows| rows.rooms.contains(id));
        let paired_template = |id: &i64| rows.is_some_and(|rows| rows.templates.contains(id));
        let managed = Managed {
            controller: self.label.clone(),
            local: self.local,
            streamers: self
                .state
                .rooms
                .iter()
                .filter(|(id, _)| !paired_room(id))
                .map(|(_, room)| (room.local_id, room.url.clone()))
                .collect(),
            templates: self
                .state
                .templates
                .iter()
                .filter(|(id, _)| !paired_template(id))
                .map(|(_, template)| template.local_id)
                .collect(),
            config: self
                .state
                .config
                .as_ref()
                .map(|config| config.applied.clone()),
            pair: rows.map(|_| PairLocal {
                streamers: self
                    .state
                    .rooms
                    .iter()
                    .filter(|(id, _)| paired_room(id))
                    .map(|(_, room)| room.local_id)
                    .collect(),
                templates: self
                    .state
                    .templates
                    .iter()
                    .filter(|(id, _)| paired_template(id))
                    .map(|(_, template)| template.local_id)
                    .collect(),
            }),
        };
        *self.managed.write().unwrap() = Some(managed);
    }

    /// 离开（或密钥不被承认）：托管行转成本地行，接着录
    pub fn release(&mut self) {
        forget(&self.path);
        self.state = FleetState::new(&self.state.controller);
        *self.managed.write().unwrap() = None;
    }

    /// 被控制面移除：托管行转成本地行，先记进被移除清单并暂停（重启后仍暂停，等管理员恢复）。
    /// 返回暂停了几个主播。
    pub async fn release_revoked(&mut self, revoked: &Revoked) -> usize {
        let mut streamers: BTreeMap<i64, String> = BTreeMap::new();
        for room in self.state.rooms.values() {
            if row_exists(&self.services, "livestreamers", room.local_id).await {
                streamers.insert(room.local_id, room.url.clone());
            }
        }
        // 新增到一半的：行可能已经写进库里
        for url in self.state.adding.values() {
            if let Some(local_id) = local_id_by_url(&self.services, url).await {
                streamers.insert(local_id, url.clone());
            }
        }
        let paused = streamers.len();
        revoked
            .record(&self.label, self.local, streamers, now_ms())
            .await;
        self.release();
        paused
    }

    /// 落地一份期望状态，返回给控制面的 `Ack`
    pub async fn apply(&mut self, desired: DesiredState) -> Ack {
        self.apply_paired(desired, None).await
    }

    /// 主机「本机」上加入配对的本地行（H2）：按控制面的提示（控制面 id → 本机行 id）原地认下，只管紧接着的
    /// 这一次落地。认下的行不算配对里的行（「本机」上的 Fleet 房间照旧只能在控制面改）
    pub async fn adopt_local(
        &mut self,
        rooms: &BTreeMap<i64, i64>,
        templates: &BTreeMap<i64, i64>,
        pinned: BTreeSet<i64>,
    ) {
        if !rooms.is_empty() || !templates.is_empty() {
            let plan = PairPlan {
                adopt_rooms: rooms.clone(),
                adopt_templates: templates.clone(),
                ..PairPlan::default()
            };
            self.adopt(&plan).await;
        }
        self.adopted.rooms = rooms.keys().copied().collect();
        self.adopted.templates = templates.keys().copied().collect();
        self.pinned = pinned;
    }

    /// 解除配对后交还给本机的行（H2，落地期望状态之前）：还在交还的像配对里的行一样先比一比再落地
    /// （本来就是本机的那一行，不重建监控），没有房间用的模板也留着；交完的转成本地行，库里的行与监控不动
    pub fn hand_back(&mut self, handback: Option<&Handback>) {
        let Some(handback) = handback else {
            return;
        };
        self.adopted.rooms.extend(&handback.hold);
        self.adopted.templates.extend(&handback.hold_templates);
        self.pinned.extend(&handback.hold_templates);
        let mut changed = false;
        for id in &handback.rooms {
            if let Some(room) = self.state.rooms.remove(id) {
                info!(room = id, local = room.local_id, url = %room.url, "fleet room handed back as a local streamer");
                changed = true;
            }
        }
        for id in &handback.templates {
            if let Some(template) = self.state.templates.remove(id) {
                info!(
                    template = id,
                    local = template.local_id,
                    "fleet template handed back as a local template"
                );
                changed = true;
            }
        }
        if let Some(rows) = self.state.pair.as_mut() {
            rows.rooms.retain(|id| !handback.rooms.contains(id));
            rows.templates.retain(|id| !handback.templates.contains(id));
        }
        if changed {
            self.persist();
            self.publish();
        }
    }

    /// 与控制面双向同步时的落地：`plan` 里本机更新的行不动，本机新建的行按 id 认下；
    /// 配对里的行要改时先比一比本机的行，已经一样（本机刚改过、控制面收下了）就不重建监控。
    /// `plan` 为空表示没有配对
    pub async fn apply_paired(&mut self, mut desired: DesiredState, plan: Option<PairPlan>) -> Ack {
        if let Some(plan) = &plan {
            self.adopt(plan).await;
        }
        let pair = plan.as_ref();
        let keep_room = |id: &i64| pair.is_some_and(|plan| plan.keep_rooms.contains(id));
        let keep_template = |id: &i64| pair.is_some_and(|plan| plan.keep_templates.contains(id));
        let paired_room = |id: &i64| pair.is_some_and(|plan| plan.rows.rooms.contains(id));
        let paired_template = |id: &i64| pair.is_some_and(|plan| plan.rows.templates.contains(id));
        let config = node_config::apply(
            &self.services,
            &mut self.state.config,
            desired.config.take(),
        )
        .await;
        let local_accounts = accounts::scan(&self.services.pool).await;
        let mut errors: BTreeMap<i64, String> = BTreeMap::new();

        // 模板：按 mid 在本机凭据里找 user_cookie
        let mut template_errors: HashMap<i64, String> = HashMap::new();
        let mut resolved: HashMap<i64, (TemplateSpec, Option<String>)> = HashMap::new();
        for template in desired.templates {
            match template.spec.account_mid {
                Some(mid) => match local_accounts.iter().find(|account| account.mid == mid) {
                    Some(account) => {
                        resolved.insert(template.id, (template.spec, Some(account.path.clone())));
                    }
                    None => {
                        template_errors.insert(
                            template.id,
                            format!(
                                "本机没有登记 B 站账号 {mid}，投稿模板「{}」用不了",
                                template.spec.template_name
                            ),
                        );
                    }
                },
                None => {
                    resolved.insert(template.id, (template.spec, None));
                }
            }
        }

        let mut wanted: Vec<DesiredRoom> = Vec::new();
        for room in desired.rooms {
            if keep_room(&room.id) {
                continue;
            }
            if room.spec.has_hooks() && !self.allow_hooks {
                let error = if self.local {
                    "启用「本机」节点时没有勾选「允许钩子」，不接收带 run 命令（能执行任意命令）或 ffmpeg 参数（能写任意文件）的房间"
                } else {
                    "这台节点加入时没有带 --allow-hooks，不接收带 run 命令（能执行任意命令）或 ffmpeg 参数（能写任意文件）的房间"
                };
                errors.insert(room.id, error.into());
                continue;
            }
            if let Some(template) = room.template_id {
                if let Some(error) = template_errors.get(&template) {
                    errors.insert(room.id, error.clone());
                    continue;
                }
                if !resolved.contains_key(&template) {
                    errors.insert(room.id, format!("期望状态里缺少投稿模板 {template}"));
                    continue;
                }
            }
            wanted.push(room);
        }

        // For a first claim the original process is already doing the work. Bind its saved
        // IDs to the Fleet assignment, instead of issuing a stop and a second download.
        let origin_rows: HashMap<_, _> = desired.origin_rows.into_iter().collect();
        for room in &wanted {
            let Some(&local_id) = origin_rows.get(&room.id) else {
                continue;
            };
            if self.state.rooms.contains_key(&room.id)
                || self.state.rooms.values().any(|r| r.local_id == local_id)
            {
                continue;
            }
            let Some(row) = local_row(&self.services, local_id).await else {
                continue;
            };
            if row.url != room.spec.url {
                continue;
            }
            let Some((original, local_template)) = room_spec_of(&row) else {
                continue;
            };
            if let (Some(t), Some(local)) = (room.template_id, local_template)
                && !self.state.templates.contains_key(&t)
                && !self.state.templates.values().any(|m| m.local_id == local)
                && let Some((spec, cookie)) = resolved.get(&t)
                && template_row_matches(&self.services, local, spec, cookie.as_deref()).await
            {
                self.state.templates.insert(
                    t,
                    ManagedTemplate {
                        local_id: local,
                        applied: json!({"spec":spec,"user_cookie":cookie}),
                    },
                );
            }
            self.state.rooms.insert(
                room.id,
                ManagedRoom {
                    local_id,
                    epoch: room.epoch,
                    url: row.url,
                    paused: room.paused,
                    applied: json!({"spec":original,"template":local_template}),
                    error: None,
                },
            );
            self.state.adding.remove(&room.id);
            self.persist();
        }

        // 用得到的模板先落地（新建或更新），落不了的连带房间一起算失败。
        // 配对里的模板都留着：用它的房间可能正因为本机改过而这一次不动
        let mut needed: BTreeSet<i64> = wanted.iter().filter_map(|room| room.template_id).collect();
        needed.extend(resolved.keys().copied().filter(|id| paired_template(id)));
        needed.extend(
            resolved
                .keys()
                .copied()
                .filter(|id| self.pinned.contains(id)),
        );
        for template in &needed {
            if keep_template(template) && self.state.templates.contains_key(template) {
                continue;
            }
            let (spec, cookie) = &resolved[template];
            let compare = paired_template(template) || self.adopted.templates.contains(template);
            if let Err(error) = self
                .upsert_template(*template, spec, cookie.as_deref(), compare)
                .await
            {
                template_errors.insert(*template, error);
            }
        }
        wanted.retain(
            |room| match room.template_id.and_then(|t| template_errors.get(&t)) {
                Some(error) => {
                    errors.insert(room.id, error.clone());
                    false
                }
                None => true,
            },
        );

        // 先停掉不该再录的，再加新的、改变了的
        let keep: BTreeSet<i64> = wanted.iter().map(|room| room.id).collect();
        let stale: Vec<i64> = self
            .state
            .rooms
            .keys()
            .filter(|id| !keep.contains(id) && !keep_room(id))
            .copied()
            .collect();
        for id in stale {
            if desired.idle_releases.contains(&id) {
                let local = self.state.rooms[&id].local_id;
                if !self.services.managers.release_if_idle(local, None).await {
                    continue;
                }
                self.state.rooms.remove(&id);
                self.persist();
                continue;
            }
            self.remove_room(id).await;
        }
        for room in wanted {
            let compare = paired_room(&room.id) || self.adopted.rooms.contains(&room.id);
            // 没有配对账本（plan 为空）时期望状态自带权威，暂停照常落地；有账本时只有严格新于
            // 本机记录的版本（fresh_rooms）才动暂停：等戳的重复下发是本机已上报的旧事的回音，
            // 本机刚改的暂停还没被扫描排进队列时，它们不能把暂停位翻回去。
            let fresh = plan
                .as_ref()
                .is_none_or(|plan| plan.fresh_rooms.contains(&room.id));
            let adopt = plan
                .as_ref()
                .and_then(|plan| plan.adopt_rooms.get(&room.id).copied());
            if let Err(error) = self.upsert_room(&room, compare, fresh, adopt).await {
                errors.insert(room.id, error);
            }
        }

        // If the monitor declined a steal, keep its existing template too. A new local template
        // id on the next snapshot would rebuild that monitor and interrupt the recording.
        for id in &desired.idle_releases {
            if let Some(local_template) = self
                .state
                .rooms
                .get(id)
                .and_then(|r| r.applied["template"].as_i64())
            {
                needed.extend(
                    self.state
                        .templates
                        .iter()
                        .filter_map(|(t, m)| (m.local_id == local_template).then_some(*t)),
                );
            }
        }
        // 不再被引用的托管模板：没有任何本地主播在用就删掉；有本地主播在用就留下当本地模板
        let stale: Vec<(i64, i64)> = self
            .state
            .templates
            .iter()
            .filter(|(id, _)| !needed.contains(id))
            .map(|(id, template)| (*id, template.local_id))
            .collect();
        for (id, local_id) in stale {
            self.drop_template(id, local_id).await;
        }

        self.state.pair = plan.map(|plan| plan.rows);
        self.adopted = PairRows::default();
        self.pinned.clear();
        self.state.state_version = Some(desired.version);
        self.persist();
        self.publish();
        let failed = errors
            .into_iter()
            .map(|(id, error)| FailedRoom { id, error })
            .collect::<Vec<_>>();
        if !failed.is_empty() {
            warn!(?failed, "some fleet rooms could not be applied");
        }
        Ack {
            version: desired.version,
            held: self.held(),
            failed,
            config,
        }
    }

    /// 配对同步认下本机已有的行：同一行之前记在别的控制面 id 下（房间删了又按本机的修改重建）就换过来；
    /// 本机已经没有的配对行忘掉，下面按期望状态重建
    async fn adopt(&mut self, plan: &PairPlan) {
        for (&id, &local_id) in &plan.adopt_templates {
            if self.state.templates.get(&id).map(|t| t.local_id) == Some(local_id)
                || !row_exists(&self.services, "uploadstreamers", local_id).await
            {
                continue;
            }
            self.state
                .templates
                .retain(|_, template| template.local_id != local_id);
            self.state.templates.insert(
                id,
                ManagedTemplate {
                    local_id,
                    applied: Value::Null,
                },
            );
            info!(template = id, local = local_id, "paired template adopted");
        }
        for (&id, &local_id) in &plan.adopt_rooms {
            if self.state.rooms.get(&id).map(|r| r.local_id) == Some(local_id) {
                continue;
            }
            let Some(row) = local_row(&self.services, local_id).await else {
                continue;
            };
            self.state.rooms.retain(|_, room| room.local_id != local_id);
            self.state.adding.remove(&id);
            self.state.rooms.insert(
                id,
                ManagedRoom {
                    local_id,
                    epoch: 0,
                    url: row.url,
                    paused: false,
                    applied: Value::Null,
                    error: None,
                },
            );
            info!(room = id, local = local_id, "paired room adopted");
        }
        // 本机删掉的配对行、控制面之后又改了（后改的赢）：按期望状态重建。
        // 只有严格更新的版本才算「后改」：等戳的重复下发不能把本机刚删的行重建回来，
        // 那次删除优先，交给扫描登记进账本
        let paired: Vec<(i64, i64)> = self
            .state
            .rooms
            .iter()
            .filter(|(id, _)| {
                plan.rows.rooms.contains(id)
                    && !plan.keep_rooms.contains(id)
                    && plan.fresh_rooms.contains(id)
            })
            .map(|(id, room)| (*id, room.local_id))
            .collect();
        for (id, local_id) in paired {
            if local_row(&self.services, local_id).await.is_none() {
                self.state.rooms.remove(&id);
                info!(room = id, local = local_id, "paired room is recreated");
            }
        }
        self.persist();
    }

    async fn upsert_template(
        &mut self,
        id: i64,
        spec: &TemplateSpec,
        cookie: Option<&str>,
        pair: bool,
    ) -> Result<(), String> {
        let applied = json!({ "spec": spec, "user_cookie": cookie });
        let existing = self.state.templates.get(&id).cloned();
        if let Some(existing) = &existing {
            if existing.applied == applied {
                return Ok(());
            }
            if pair && template_row_matches(&self.services, existing.local_id, spec, cookie).await {
                self.state.templates.insert(
                    id,
                    ManagedTemplate {
                        local_id: existing.local_id,
                        applied,
                    },
                );
                self.persist();
                return Ok(());
            }
            if row_exists(&self.services, "uploadstreamers", existing.local_id).await {
                let row: InsertUploadStreamer =
                    local_template(spec, cookie, Some(existing.local_id))
                        .and_then(|value| serde_json::from_value(value).ok())
                        .ok_or("投稿模板的格式不对")?;
                row.update_all_fields(&self.services.pool)
                    .await
                    .map_err(|e| format!("保存投稿模板失败：{e}"))?;
                self.state.templates.insert(
                    id,
                    ManagedTemplate {
                        local_id: existing.local_id,
                        applied,
                    },
                );
                self.persist();
                return Ok(());
            }
        }
        let row: InsertUploadStreamer = local_template(spec, cookie, None)
            .and_then(|value| serde_json::from_value(value).ok())
            .ok_or("投稿模板的格式不对")?;
        let inserted = ormlite::Insert::insert(row, &self.services.pool)
            .await
            .map_err(|e| format!("保存投稿模板失败：{e}"))?;
        info!(template = id, local = inserted.id, "fleet template added");
        self.state.templates.insert(
            id,
            ManagedTemplate {
                local_id: inserted.id,
                applied,
            },
        );
        self.persist();
        Ok(())
    }

    async fn drop_template(&mut self, id: i64, local_id: i64) {
        let users: i64 =
            sqlx::query_scalar("SELECT count(*) FROM livestreamers WHERE upload_streamers_id = ?")
                .bind(local_id)
                .fetch_one(&self.services.pool)
                .await
                .unwrap_or(1);
        // 删模板会级联删掉引用它的主播，有人用就只解除托管
        if users == 0 {
            if let Err(e) = sqlx::query("DELETE FROM uploadstreamers WHERE id = ?")
                .bind(local_id)
                .execute(&self.services.pool)
                .await
            {
                warn!(error = %e, template = id, "could not delete managed template");
            }
        } else {
            info!(
                template = id,
                local = local_id,
                "managed template is used by local streamers, keeping it as a local template"
            );
        }
        self.state.templates.remove(&id);
        self.persist();
    }

    async fn remove_room(&mut self, id: i64) {
        let Some(room) = self.state.rooms.get(&id).cloned() else {
            return;
        };
        if let Err(e) =
            delete_streamer(&self.services.pool, &self.services.managers, room.local_id).await
        {
            warn!(error = ?e, room = id, "managed streamer was already gone");
        }
        info!(room = id, local = room.local_id, url = %room.url, "fleet room released");
        self.state.rooms.remove(&id);
        self.persist();
    }

    async fn upsert_room(
        &mut self,
        room: &DesiredRoom,
        pair: bool,
        fresh: bool,
        adopt: Option<i64>,
    ) -> Result<(), String> {
        let template = match room.template_id {
            Some(template) => Some(
                self.state
                    .templates
                    .get(&template)
                    .map(|t| t.local_id)
                    .ok_or_else(|| format!("投稿模板 {template} 没有落地"))?,
            ),
            None => None,
        };
        let applied = json!({ "spec": room.spec, "template": template });

        if !self.state.rooms.contains_key(&room.id)
            && let Some(local_id) = local_id_by_url(&self.services, &room.spec.url).await
        {
            if self.state.adding.get(&room.id) != Some(&room.spec.url) {
                return Err(format!(
                    "本机已有同一地址的本地主播（id {local_id}），先在本机删掉它再分派"
                ));
            }
            // 上次新增到一半退出了：认领那一行，下面按期望状态重建
            self.state.rooms.insert(
                room.id,
                ManagedRoom {
                    local_id,
                    epoch: room.epoch,
                    url: room.spec.url.clone(),
                    paused: false,
                    applied: Value::Null,
                    error: None,
                },
            );
            self.state.adding.remove(&room.id);
            self.persist();
        }

        match self.state.rooms.get(&room.id).cloned() {
            Some(mut managed) => {
                if pair
                    && managed.applied != applied
                    && managed.error.is_none()
                    && row_matches(&self.services, managed.local_id, &room.spec, template).await
                {
                    managed.applied = applied.clone();
                    managed.url = room.spec.url.clone();
                }
                if managed.applied != applied || managed.error.is_some() {
                    let streamer: LiveStreamer =
                        local_streamer(&room.spec, template, Some(managed.local_id))
                            .and_then(|value| serde_json::from_value(value).ok())
                            .ok_or("房间设置的格式不对")?;
                    let result = update_streamer(&self.services, streamer).await;
                    managed.error = result
                        .as_ref()
                        .err()
                        .map(|e| format!("重建监控失败：{e:?}"));
                    managed.applied = applied;
                    managed.url = room.spec.url.clone();
                    managed.paused = false;
                    info!(
                        room = room.id,
                        local = managed.local_id,
                        "fleet room updated"
                    );
                }
                managed.epoch = room.epoch;
                // 等戳的重复下发没有权威：本机刚改的暂停还没被扫描排进队列时，它们不能把
                // 暂停位翻回去；没有账本可参照（直收期望状态）与严格更新的版本照常落地。
                if managed.error.is_none() && fresh {
                    apply_paused(&self.services, managed.local_id, room.paused).await;
                    managed.paused = room.paused;
                }
                let error = managed.error.clone();
                self.state.rooms.insert(room.id, managed);
                self.persist();
                error.map_or(Ok(()), Err)
            }
            None => {
                // 配对账本里这一行还挂着本机行号（本机新建后加入配对），但行已经没了：
                // 是本机刚删掉它、扫描还没认领。等戳场景删除优先，等扫描把删除登记进账本，
                // 别按期望把行重建回来；控制面之后真改了（fresh）才轮到重建
                if !fresh
                    && let Some(local) = adopt
                    && local_row(&self.services, local).await.is_none()
                {
                    return Ok(());
                }
                let row: InsertLiveStreamer = local_streamer(&room.spec, template, None)
                    .and_then(|value| serde_json::from_value(value).ok())
                    .ok_or("房间设置的格式不对")?;
                self.state.adding.insert(room.id, room.spec.url.clone());
                self.persist();
                let result = add_streamer(&self.services, row).await;
                self.state.adding.remove(&room.id);
                let outcome = match result {
                    Ok(streamer) => {
                        info!(room = room.id, local = streamer.id, url = %streamer.url, "fleet room added");
                        self.state.rooms.insert(
                            room.id,
                            ManagedRoom {
                                local_id: streamer.id,
                                epoch: room.epoch,
                                url: streamer.url.clone(),
                                paused: false,
                                applied,
                                error: None,
                            },
                        );
                        if room.paused {
                            apply_paused(&self.services, streamer.id, true).await;
                            if let Some(managed) = self.state.rooms.get_mut(&room.id) {
                                managed.paused = true;
                            }
                        }
                        Ok(())
                    }
                    Err(error) => {
                        // 新增失败时行可能已经写进库里（不支持的地址就是这样）：删掉，不留半截本地行
                        if let Some(local_id) =
                            local_id_by_url(&self.services, &room.spec.url).await
                        {
                            let _ = delete_streamer(
                                &self.services.pool,
                                &self.services.managers,
                                local_id,
                            )
                            .await;
                        }
                        Err(match error {
                            AddStreamerError::UnsupportedUrl => {
                                "没有插件支持这个直播间地址".to_string()
                            }
                            AddStreamerError::Internal(e) => format!("新增主播失败：{e:?}"),
                        })
                    }
                };
                self.persist();
                outcome
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::config::Config;
    use crate::server::core::download_manager::DownloadManager;
    use crate::server::fleet::model::DesiredTemplate;
    use crate::server::infrastructure::connection_pool::ConnectionManager;
    use crate::server::infrastructure::context::WorkerStatus;
    use crate::server::infrastructure::models::upload_streamer::UploadStreamer;
    use async_trait::async_trait;
    use biliup::downloader::live::{LivePlugin, LiveRequest, LiveResult, LiveStatus};
    use std::sync::{Arc, RwLock};
    use tracing_subscriber::EnvFilter;
    use tracing_subscriber::reload;

    /// 只认 `https://stuck.example/` 的平台；检测一直不返回，不会向任何真实平台发请求
    struct StuckPlatform;

    #[async_trait]
    impl LivePlugin for StuckPlatform {
        fn name(&self) -> &'static str {
            "stuck"
        }

        fn matches(&self, url: &str) -> bool {
            url.starts_with("https://stuck.example/")
        }

        async fn check_stream(&self, _request: LiveRequest) -> LiveResult<LiveStatus> {
            std::future::pending().await
        }
    }

    struct Fixture {
        dir: tempfile::TempDir,
        services: ServiceRegister,
        managed: ManagedHandle,
    }

    impl Fixture {
        async fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("data.sqlite3");
            let pool = ConnectionManager::new_pool(db.to_str().unwrap())
                .await
                .unwrap();
            let config = Config::default();
            let managers = DownloadManager::new(config.pool1_size, config.pool2_size, pool.clone());
            managers.add_plugin(Arc::new(StuckPlatform)).await;
            let (_layer, log_handle) = reload::Layer::new(EnvFilter::new("info"));
            let services =
                ServiceRegister::new(pool, Arc::new(RwLock::new(config)), managers, log_handle)
                    .await;
            Fixture {
                dir,
                services,
                managed: ManagedHandle::default(),
            }
        }

        fn path(&self) -> PathBuf {
            self.dir.path().join(STATE_FILE_NAME)
        }

        async fn reconciler(&self, allow_hooks: bool) -> Reconciler {
            self.reconciler_as(allow_hooks, false).await
        }

        async fn reconciler_as(&self, allow_hooks: bool, local: bool) -> Reconciler {
            Reconciler::resume(
                self.path(),
                "controller",
                "10.0.0.2".into(),
                allow_hooks,
                local,
                self.services.clone(),
                self.managed.clone(),
            )
            .await
        }

        async fn credential(&self, name: &str, mid: u64) -> String {
            let path = self.dir.path().join(name);
            std::fs::write(&path, json!({ "token_info": { "mid": mid } }).to_string()).unwrap();
            let path = path.to_string_lossy().into_owned();
            sqlx::query("INSERT INTO configuration (key, value) VALUES ('bilibili-cookies', ?)")
                .bind(&path)
                .execute(&self.services.pool)
                .await
                .unwrap();
            path
        }

        async fn streamers(&self) -> Vec<LiveStreamer> {
            LiveStreamer::select()
                .fetch_all(&self.services.pool)
                .await
                .unwrap()
        }

        async fn templates(&self) -> Vec<UploadStreamer> {
            UploadStreamer::select()
                .fetch_all(&self.services.pool)
                .await
                .unwrap()
        }

        async fn status(&self, local_id: i64) -> Option<WorkerStatus> {
            let worker = self.services.managers.get_room_by_id(local_id).await?;
            let status = worker.downloader_status.read().unwrap().clone();
            Some(status)
        }
    }

    fn room(id: i64, url: &str, template: Option<i64>) -> DesiredRoom {
        serde_json::from_value(json!({
            "id": id,
            "epoch": 1,
            "template_id": template,
            "url": url,
            "remark": format!("房间{id}"),
        }))
        .unwrap()
    }

    fn template(id: i64, mid: Option<u64>) -> DesiredTemplate {
        serde_json::from_value(json!({
            "id": id,
            "template_name": format!("模板{id}"),
            "account_mid": mid,
            "tags": ["t"],
        }))
        .unwrap()
    }

    fn desired(
        version: u64,
        rooms: Vec<DesiredRoom>,
        templates: Vec<DesiredTemplate>,
    ) -> DesiredState {
        DesiredState {
            version,
            rooms,
            templates,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn overlapping_pause_snapshots_leave_the_room_paused() {
        let f = Fixture::new().await;
        let row = add_streamer(
            &f.services,
            serde_json::from_value(json!({"url": "https://stuck.example/1", "remark": "room"}))
                .unwrap(),
        )
        .await
        .unwrap();
        tokio::join!(
            apply_paused(&f.services, row.id, true),
            apply_paused(&f.services, row.id, true)
        );
        assert!(matches!(f.status(row.id).await, Some(WorkerStatus::Pause)));
    }

    #[tokio::test]
    async fn managed_rows_follow_the_desired_state_and_local_rows_are_left_alone() {
        let f = Fixture::new().await;
        let cookie = f.credential("cookies-42.json", 42).await;
        let local = add_streamer(
            &f.services,
            serde_json::from_value(
                json!({ "url": "https://stuck.example/local", "remark": "本地" }),
            )
            .unwrap(),
        )
        .await
        .unwrap();
        let mut reconciler = f.reconciler(false).await;
        assert!(
            f.managed
                .read()
                .unwrap()
                .as_ref()
                .unwrap()
                .streamers
                .is_empty()
        );

        let ack = reconciler
            .apply(desired(
                10,
                vec![
                    room(1, "https://stuck.example/1", Some(7)),
                    room(2, "https://stuck.example/2", None),
                ],
                vec![template(7, Some(42))],
            ))
            .await;
        assert_eq!(ack.version, 10);
        assert_eq!(
            ack.held,
            [HeldRoom { id: 1, epoch: 1 }, HeldRoom { id: 2, epoch: 1 }]
        );
        assert!(ack.failed.is_empty());
        let templates = f.templates().await;
        assert_eq!(templates.len(), 1);
        assert_eq!(templates[0].user_cookie.as_deref(), Some(cookie.as_str()));
        let streamers = f.streamers().await;
        assert_eq!(streamers.len(), 3);
        let first = streamers.iter().find(|s| s.url.ends_with("/1")).unwrap();
        assert_eq!(first.upload_streamers_id, Some(templates[0].id));
        assert!(f.services.managers.get_room_by_id(first.id).await.is_some());
        {
            let managed = f.managed.read().unwrap().clone().unwrap();
            assert_eq!(managed.controller, "10.0.0.2");
            assert_eq!(managed.streamers.len(), 2);
            assert!(!managed.streamers.contains_key(&local.id));
            assert!(managed.templates.contains(&templates[0].id));
        }

        // 改备注、暂停房间 1，拿掉房间 2：只动托管行
        let mut changed = room(1, "https://stuck.example/1", Some(7));
        changed.spec.remark = "改过".into();
        changed.paused = true;
        changed.epoch = 2;
        let ack = reconciler
            .apply(desired(11, vec![changed], vec![template(7, Some(42))]))
            .await;
        assert_eq!(ack.held, [HeldRoom { id: 1, epoch: 2 }]);
        let streamers = f.streamers().await;
        assert_eq!(streamers.len(), 2);
        assert!(streamers.iter().any(|s| s.id == local.id));
        let first = streamers.iter().find(|s| s.url.ends_with("/1")).unwrap();
        assert_eq!(first.remark, "改过");
        assert!(matches!(
            f.status(first.id).await,
            Some(WorkerStatus::Pause)
        ));

        // 全部拿掉：托管主播与模板删掉，本地主播还在
        let ack = reconciler.apply(desired(12, vec![], vec![])).await;
        assert!(ack.held.is_empty());
        let streamers = f.streamers().await;
        assert_eq!(streamers.len(), 1);
        assert_eq!(streamers[0].id, local.id);
        assert!(f.templates().await.is_empty());
        assert!(f.services.managers.get_room_by_id(local.id).await.is_some());
    }

    #[tokio::test]
    async fn rooms_that_cannot_run_here_are_reported_not_applied() {
        let f = Fixture::new().await;
        add_streamer(
            &f.services,
            serde_json::from_value(
                json!({ "url": "https://stuck.example/taken", "remark": "本地" }),
            )
            .unwrap(),
        )
        .await
        .unwrap();
        let mut reconciler = f.reconciler(false).await;
        let mut hooked = room(3, "https://stuck.example/3", None);
        hooked.spec.postprocessor = serde_json::from_value(json!([{ "run": "echo" }])).unwrap();
        let ack = reconciler
            .apply(desired(
                1,
                vec![
                    room(1, "https://stuck.example/1", Some(7)),
                    room(2, "rtmp://unsupported.example/2", None),
                    hooked,
                    room(4, "https://stuck.example/taken", None),
                    room(5, "https://stuck.example/5", Some(8)),
                ],
                vec![template(7, Some(42))],
            ))
            .await;
        assert!(ack.held.is_empty());
        let reasons: BTreeMap<i64, String> =
            ack.failed.into_iter().map(|f| (f.id, f.error)).collect();
        assert!(reasons[&1].contains("42"), "{reasons:?}");
        assert!(reasons[&2].contains("插件"), "{reasons:?}");
        assert!(reasons[&3].contains("--allow-hooks"), "{reasons:?}");
        assert!(reasons[&4].contains("本地主播"), "{reasons:?}");
        assert!(reasons[&5].contains("模板"), "{reasons:?}");
        // 不支持的地址不留半截行；本地那一行原样在
        let streamers = f.streamers().await;
        assert_eq!(streamers.len(), 1);
        assert_eq!(streamers[0].remark, "本地");
        assert!(f.templates().await.is_empty());
    }

    #[tokio::test]
    async fn the_local_node_names_its_allow_hooks_switch_when_refusing_hooked_rooms() {
        let f = Fixture::new().await;
        let mut reconciler = f.reconciler_as(false, true).await;
        let mut hooked = room(1, "https://stuck.example/1", None);
        hooked.spec.postprocessor = serde_json::from_value(json!([{ "run": "echo" }])).unwrap();
        let ack = reconciler.apply(desired(1, vec![hooked], vec![])).await;
        assert_eq!(ack.failed.len(), 1);
        let reason = &ack.failed[0].error;
        assert!(
            reason.contains("启用「本机」节点时没有勾选「允许钩子」"),
            "{reason}"
        );
        assert!(!reason.contains("--allow-hooks"), "{reason}");
        assert!(f.streamers().await.is_empty());
    }

    #[tokio::test]
    async fn rooms_with_ffmpeg_args_need_allow_hooks() {
        // ffmpeg 参数能让节点上的 ffmpeg 往任意路径写文件，与 run 命令一样要节点自己同意
        let f = Fixture::new().await;
        let mut hooked = room(1, "https://stuck.example/1", None);
        hooked.spec.opt_args = Some(json!(["-f", "ffmetadata", "/tmp/elsewhere"]));
        let mut reconciler = f.reconciler(false).await;
        let ack = reconciler
            .apply(desired(1, vec![hooked.clone()], vec![]))
            .await;
        assert_eq!(ack.failed.len(), 1);
        let reason = &ack.failed[0].error;
        assert!(reason.contains("--allow-hooks"), "{reason}");
        assert!(reason.contains("ffmpeg 参数"), "{reason}");
        assert!(f.streamers().await.is_empty());
        drop(reconciler);

        let mut reconciler = f.reconciler(true).await;
        let ack = reconciler.apply(desired(2, vec![hooked], vec![])).await;
        assert!(ack.failed.is_empty(), "{:?}", ack.failed);
        assert_eq!(
            f.streamers().await[0].opt_args,
            Some(json!(["-f", "ffmetadata", "/tmp/elsewhere"]))
        );
    }

    #[tokio::test]
    async fn rooms_already_here_with_ffmpeg_args_are_released_without_allow_hooks() {
        // 以前 ffmpeg 参数不算钩子，不允许钩子的节点也收下过这类房间（这里先用允许钩子的节点收下）；
        // 现在同一份期望状态会被拒收：节点删掉托管的主播、停止录制，并上报原因
        let f = Fixture::new().await;
        let mut hooked = room(1, "https://stuck.example/1", None);
        hooked.spec.opt_args = Some(json!(["-ss", "00:00:16"]));
        let mut reconciler = f.reconciler(true).await;
        let ack = reconciler
            .apply(desired(1, vec![hooked.clone()], vec![]))
            .await;
        assert!(ack.failed.is_empty(), "{:?}", ack.failed);
        assert_eq!(f.streamers().await.len(), 1);
        drop(reconciler);

        let mut reconciler = f.reconciler(false).await;
        let ack = reconciler.apply(desired(1, vec![hooked], vec![])).await;
        assert!(ack.held.is_empty());
        assert_eq!(ack.failed.len(), 1);
        let reason = &ack.failed[0].error;
        assert!(reason.contains("ffmpeg 参数"), "{reason}");
        assert!(f.streamers().await.is_empty());
    }

    #[tokio::test]
    async fn a_restart_resumes_from_the_state_file_and_release_turns_rows_local() {
        let f = Fixture::new().await;
        let mut reconciler = f.reconciler(true).await;
        let mut paused = room(1, "https://stuck.example/1", None);
        paused.paused = true;
        reconciler.apply(desired(5, vec![paused], vec![])).await;
        let local_id = reconciler.state().rooms[&1].local_id;
        drop(reconciler);

        // 按库重新载入时就保持暂停，不必等控制面再次下发。
        f.services.managers.del_room(local_id).await;
        let streamer = f.streamers().await.remove(0);
        f.services
            .managers
            .add_room(f.services.worker(streamer, None))
            .await
            .unwrap();
        assert!(matches!(
            f.status(local_id).await,
            Some(WorkerStatus::Pause)
        ));
        let mut reconciler = f.reconciler(true).await;
        assert_eq!(reconciler.state_version(), Some(5));
        assert_eq!(reconciler.held(), [HeldRoom { id: 1, epoch: 1 }]);
        assert!(matches!(
            f.status(local_id).await,
            Some(WorkerStatus::Pause)
        ));

        // 别的控制面的缓存作废
        let other = Reconciler::resume(
            f.path(),
            "another",
            "x".into(),
            true,
            false,
            f.services.clone(),
            ManagedHandle::default(),
        )
        .await;
        assert!(other.held().is_empty());
        assert!(!f.path().exists());
        reconciler.persist();

        reconciler.release();
        assert!(!f.path().exists());
        assert!(f.managed.read().unwrap().is_none());
        // 行还在、还在监控里
        assert_eq!(f.streamers().await.len(), 1);
        assert!(f.services.managers.get_room_by_id(local_id).await.is_some());
    }

    #[tokio::test]
    async fn a_revoked_node_turns_rows_local_and_paused_across_restarts() {
        use crate::server::fleet::revoked::{REVOKED_FILE_NAME, Revoked};
        let f = Fixture::new().await;
        let local = add_streamer(
            &f.services,
            serde_json::from_value(
                json!({ "url": "https://stuck.example/local", "remark": "本地" }),
            )
            .unwrap(),
        )
        .await
        .unwrap();
        let mut reconciler = f.reconciler(true).await;
        let rooms = vec![
            room(1, "https://stuck.example/1", None),
            room(2, "https://stuck.example/2", None),
        ];
        reconciler.apply(desired(3, rooms, vec![])).await;
        let ids: Vec<i64> = reconciler
            .state()
            .rooms
            .values()
            .map(|room| room.local_id)
            .collect();
        let path = f.dir.path().join(REVOKED_FILE_NAME);
        let revoked = Revoked::load(path.clone(), f.services.clone());
        assert!(!path.exists());

        assert_eq!(reconciler.release_revoked(&revoked).await, 2);
        assert!(!f.path().exists());
        assert!(f.managed.read().unwrap().is_none());
        assert_eq!(f.streamers().await.len(), 3);
        for id in &ids {
            assert!(matches!(f.status(*id).await, Some(WorkerStatus::Pause)));
        }
        assert!(!matches!(
            f.status(local.id).await,
            Some(WorkerStatus::Pause)
        ));
        assert_eq!(revoked.ids(), ids);
        let view = revoked.view().unwrap();
        assert_eq!(view["controller"], "10.0.0.2");
        assert_eq!(view["streamers"], json!(ids));
        assert!(path.exists());
        // 再发现一次（重启后重连又被拒）：没有托管行了，清单不变
        assert_eq!(reconciler.release_revoked(&revoked).await, 0);
        assert_eq!(revoked.ids(), ids);

        // 按库重新载入已保持暂停，撤销清单仍可继续管理和恢复这些房间。
        for streamer in f.streamers().await {
            f.services.managers.del_room(streamer.id).await;
            f.services
                .managers
                .add_room(f.services.worker(streamer, None))
                .await
                .unwrap();
        }
        assert!(matches!(f.status(ids[0]).await, Some(WorkerStatus::Pause)));
        let revoked = Revoked::load(path.clone(), f.services.clone());
        revoked.apply().await;
        for id in &ids {
            assert!(matches!(f.status(*id).await, Some(WorkerStatus::Pause)));
        }
        assert!(!matches!(
            f.status(local.id).await,
            Some(WorkerStatus::Pause)
        ));

        // 本机删掉的主播启动时从清单里拿掉；全部恢复后删文件
        delete_streamer(&f.services.pool, &f.services.managers, ids[0])
            .await
            .unwrap();
        let revoked = Revoked::load(path.clone(), f.services.clone());
        revoked.apply().await;
        assert_eq!(revoked.ids(), ids[1..]);
        assert_eq!(revoked.resume_all().await, ids[1..]);
        assert!(!matches!(f.status(ids[1]).await, Some(WorkerStatus::Pause)));
        assert!(revoked.view().is_none());
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn leaving_keeps_rows_recording_and_writes_no_revoked_list() {
        use crate::server::fleet::revoked::REVOKED_FILE_NAME;
        let f = Fixture::new().await;
        let mut reconciler = f.reconciler(true).await;
        reconciler
            .apply(desired(
                1,
                vec![room(1, "https://stuck.example/1", None)],
                vec![],
            ))
            .await;
        let local_id = reconciler.state().rooms[&1].local_id;
        reconciler.release();
        assert!(!matches!(
            f.status(local_id).await,
            Some(WorkerStatus::Pause)
        ));
        assert!(!f.dir.path().join(REVOKED_FILE_NAME).exists());
    }

    #[tokio::test]
    async fn a_half_finished_add_is_adopted_by_url() {
        let f = Fixture::new().await;
        let orphan = add_streamer(
            &f.services,
            serde_json::from_value(json!({ "url": "https://stuck.example/1", "remark": "旧" }))
                .unwrap(),
        )
        .await
        .unwrap();
        let mut state = FleetState::new("controller");
        state.adding.insert(1, "https://stuck.example/1".into());
        save(&f.path(), &state).unwrap();
        let mut reconciler = f.reconciler(false).await;
        let ack = reconciler
            .apply(desired(
                2,
                vec![room(1, "https://stuck.example/1", None)],
                vec![],
            ))
            .await;
        assert_eq!(ack.held, [HeldRoom { id: 1, epoch: 1 }]);
        assert_eq!(reconciler.state().rooms[&1].local_id, orphan.id);
        assert!(reconciler.state().adding.is_empty());
        assert_eq!(f.streamers().await[0].remark, "房间1");
    }

    #[tokio::test]
    async fn a_managed_template_used_by_a_local_streamer_is_kept_as_local() {
        let f = Fixture::new().await;
        let mut reconciler = f.reconciler(false).await;
        reconciler
            .apply(desired(
                1,
                vec![room(1, "https://stuck.example/1", Some(7))],
                vec![template(7, None)],
            ))
            .await;
        let template_id = f.templates().await[0].id;
        add_streamer(
            &f.services,
            serde_json::from_value(json!({
                "url": "https://stuck.example/local",
                "remark": "本地",
                "upload_streamers_id": template_id,
            }))
            .unwrap(),
        )
        .await
        .unwrap();
        reconciler.apply(desired(2, vec![], vec![])).await;
        assert_eq!(f.templates().await.len(), 1);
        let streamers = f.streamers().await;
        assert_eq!(streamers.len(), 1);
        assert_eq!(streamers[0].remark, "本地");
        assert!(reconciler.state().templates.is_empty());
    }

    /// 解除配对后交还给本机的行：交还中按原来那一行落地（本机改过、与期望状态一样时不重建监控），没有房间用的
    /// 模板也留着；交完的转成本地行，之后的期望状态不再带它们也不删、监控不动
    #[tokio::test]
    async fn rows_handed_back_stay_in_place_and_turn_local() {
        use super::super::ha::handback::Handback;
        let f = Fixture::new().await;
        let mut reconciler = f.reconciler(false).await;
        let url = "https://stuck.example/back";
        reconciler
            .apply(desired(
                1,
                vec![room(1, url, Some(7))],
                vec![template(7, None)],
            ))
            .await;
        let local = reconciler.state().rooms[&1].local_id;
        let mut row = f.streamers().await.remove(0);
        row.remark = "备机改的".into();
        update_streamer(&f.services, row).await.unwrap();
        let worker = f.services.managers.get_room_by_id(local).await.unwrap();

        let edited: DesiredRoom = serde_json::from_value(json!({
            "id": 1, "epoch": 1, "template_id": 7, "url": url, "remark": "备机改的",
        }))
        .unwrap();
        let hold = Handback {
            hold: vec![1],
            hold_templates: vec![8],
            ..Handback::default()
        };
        reconciler.hand_back(Some(&hold));
        reconciler
            .apply(desired(
                2,
                vec![edited.clone()],
                vec![template(7, None), template(8, None)],
            ))
            .await;
        let same = f.services.managers.get_room_by_id(local).await.unwrap();
        assert!(
            Arc::ptr_eq(&worker, &same),
            "交还中按原来那一行认下，不重建监控"
        );
        assert_eq!(f.templates().await.len(), 2, "没有房间用的交还模板也留着");

        let released = Handback {
            rooms: vec![1],
            templates: vec![7, 8],
            ..Handback::default()
        };
        reconciler.hand_back(Some(&released));
        assert!(reconciler.state().rooms.is_empty() && reconciler.state().templates.is_empty());
        reconciler.apply(desired(3, vec![], vec![])).await;
        let streamers = f.streamers().await;
        assert_eq!(streamers.len(), 1);
        assert_eq!(
            (streamers[0].id, streamers[0].remark.as_str()),
            (local, "备机改的")
        );
        assert_eq!(f.templates().await.len(), 2);
        let same = f.services.managers.get_room_by_id(local).await.unwrap();
        assert!(Arc::ptr_eq(&worker, &same), "转成本地行，监控不动");
        let managed = f.managed.read().unwrap().clone().unwrap();
        assert!(managed.streamers.is_empty() && managed.templates.is_empty());
        reconciler.hand_back(None);
    }

    #[tokio::test]
    async fn config_is_applied_with_the_rooms_and_survives_a_restart_and_release() {
        let f = Fixture::new().await;
        f.services.config.write().unwrap().kuaishou_cookie = Some("ks-secret".into());
        let mut reconciler = f.reconciler(false).await;
        assert_eq!(f.managed.read().unwrap().as_ref().unwrap().config, None);

        let mut state = desired(3, vec![room(1, "https://stuck.example/1", None)], vec![]);
        state.config = Some(crate::server::fleet::protocol::DesiredConfig {
            global_version: 2,
            values: json!({"segment_time": "01:00:00", "pool2_size": 1})
                .as_object()
                .unwrap()
                .clone(),
        });
        let ack = reconciler.apply(state).await;
        assert_eq!(
            ack.config,
            Some(crate::server::fleet::protocol::ConfigAck::applied())
        );
        assert_eq!(ack.held, [HeldRoom { id: 1, epoch: 1 }]);
        assert_eq!(f.services.managers.upload_pool_size(), 1);
        let effective = crate::server::fleet::layers::project(&f.services.config.read().unwrap());
        assert_eq!(
            f.managed.read().unwrap().as_ref().unwrap().config.as_ref(),
            Some(&effective)
        );
        let text = std::fs::read_to_string(f.path()).unwrap();
        assert!(text.contains("\"global_version\": 2"), "{text}");
        assert!(!text.contains("ks-secret"), "{text}");
        drop(reconciler);

        // 控制面连不上时重启：照记录继续，界面仍按托管显示
        *f.managed.write().unwrap() = None;
        let mut reconciler = f.reconciler(false).await;
        assert_eq!(
            f.managed.read().unwrap().as_ref().unwrap().config.as_ref(),
            Some(&effective)
        );
        assert_eq!(
            f.services.config.read().unwrap().segment_time.as_deref(),
            Some("01:00:00")
        );

        // 离开后生效的配置就是本机配置
        reconciler.release();
        assert!(f.managed.read().unwrap().is_none());
        let config = f.services.config.read().unwrap().clone();
        assert_eq!(config.segment_time.as_deref(), Some("01:00:00"));
        assert_eq!(config.kuaishou_cookie.as_deref(), Some("ks-secret"));
    }

    #[tokio::test]
    async fn a_controller_without_config_leaves_the_local_config_editable() {
        let f = Fixture::new().await;
        let mut reconciler = f.reconciler(false).await;
        let ack = reconciler.apply(desired(1, vec![], vec![])).await;
        assert_eq!(ack.config, None);
        assert_eq!(reconciler.state().config, None);
        assert_eq!(f.managed.read().unwrap().as_ref().unwrap().config, None);
    }
}
