//! Transfer a standalone registration, never its media. Persist the definition first; create a
//! schedulable room only after the originating monitor has acknowledged its idle release.
use super::{
    accounts, assignments,
    controller::Controller,
    ha,
    model::{RoomSpec, TemplateSpec},
    now_ms,
    reconcile::FleetState,
};
use crate::server::{
    errors::{AppError, AppResult},
    infrastructure::{context::WorkerStatus, service_register::ServiceRegister},
};
use error_stack::ResultExt;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Monitor {
    pub local_id: i64,
    pub remark: String,
    pub url: String,
    pub status: String,
}
impl Monitor {
    pub fn from_heartbeat(room: &serde_json::Value) -> Option<Self> {
        let s = room.get("live_streamer")?;
        Some(Self {
            local_id: s.get("id")?.as_i64()?,
            url: s.get("url")?.as_str()?.into(),
            remark: s.get("remark")?.as_str()?.into(),
            status: room.get("downloader_status")?.as_str()?.into(),
        })
    }
}
pub async fn local_monitors(services: &ServiceRegister) -> Vec<Monitor> {
    services
        .managers
        .get_rooms()
        .await
        .iter()
        .map(|w| Monitor {
            local_id: w.live_streamer.id,
            url: w.live_streamer.url.clone(),
            remark: w.live_streamer.remark.clone(),
            status: format!("{:?}", *w.downloader_status.read().unwrap()),
        })
        .collect()
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Offer {
    pub local_id: i64,
    pub spec: RoomSpec,
    pub paused: bool,
    pub template: Option<TemplateSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<String>,
    // Written only by the controller. Incoming offers cannot set or clear this command.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stop_requested: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Ticket {
    pub id: i64,
    pub local_id: i64,
    pub url: String,
    pub approved: bool,
    pub blocked: bool,
    #[serde(default)]
    pub claim: bool,
    #[serde(default)]
    pub observe_pause: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Message {
    Offer(Box<Offer>),
    Released(i64),
    Claim(i64),
    ObservedPause(i64),
}

/// Ordinary public rooms can move automatically. A worker identity is not a cluster admin:
/// never install its private addresses, commands, file paths or publish settings on other hosts without the ticket issuer’s permission.
fn portable(o: &Offer) -> bool {
    let s = &o.spec;
    let Ok(u) = url::Url::parse(&s.url) else {
        return false;
    };
    let public_room = matches!(u.scheme(), "https" | "http")
        && u.port().is_none()
        && u.username().is_empty()
        && u.password().is_none()
        && u.query().is_none()
        && u.fragment().is_none()
        && matches!(
            u.host_str(),
            Some(
                "live.bilibili.com"
                    | "www.douyu.com"
                    | "www.huya.com"
                    | "live.douyin.com"
                    | "www.twitch.tv"
            )
        )
        && u.path()
            .trim_matches('/')
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_');
    let no_custom_steps = [&s.preprocessor, &s.segment_processor, &s.downloaded_processor, &s.postprocessor]
        .into_iter().flatten().flatten().all(|step| matches!(step, crate::server::infrastructure::models::hook_step::HookStep::Remove(name) if name == "rm"));
    public_room
        && no_custom_steps
        && !s.remark.contains(['/', '\\', ':'])
        && !s.remark.contains("..")
        && o.template.is_none()
        && s.filename_prefix.is_none()
        && s.override_cfg.is_none()
        && s.opt_args.is_none()
        && s.format
            .as_deref()
            .is_none_or(|f| matches!(f, "ts" | "flv" | "mp4" | "mkv"))
}

/// No worker is restarted during discovery; in particular, a live stream or reconnect window stays put.
pub async fn report(
    services: &ServiceRegister,
    state: &FleetState,
    tickets: &[Ticket],
) -> AppResult<Vec<Message>> {
    let mut result = Vec::new();
    let workers = services.managers.get_rooms().await;
    let managed: HashSet<_> = state.rooms.values().map(|r| r.local_id).collect();
    for t in tickets.iter().filter(|t| t.approved) {
        if managed.contains(&t.local_id) {
            continue;
        }
        let existing: Option<String> =
            sqlx::query_scalar("SELECT url FROM livestreamers WHERE id=?")
                .bind(t.local_id)
                .fetch_optional(&services.pool)
                .await
                .change_context(AppError::Unknown)?;
        if t.observe_pause
            && workers.iter().any(|w| {
                w.live_streamer.id == t.local_id
                    && w.live_streamer.url == t.url
                    && matches!(*w.downloader_status.read().unwrap(), WorkerStatus::Pause)
            })
        {
            result.push(Message::ObservedPause(t.id));
        }
        if t.claim && existing.as_deref() == Some(&t.url) {
            result.push(Message::Claim(t.id));
            continue;
        }
        if existing.as_deref() != Some(&t.url)
            || (workers
                .iter()
                .any(|w| w.live_streamer.id == t.local_id && w.live_streamer.url == t.url)
                && services
                    .managers
                    .release_if_idle(t.local_id, Some(&t.url))
                    .await)
        {
            result.push(Message::Released(t.id));
        }
    }
    for w in &workers {
        let row = &w.live_streamer;
        if managed.contains(&row.id)
            || tickets.iter().any(|t| t.local_id == row.id && !t.blocked)
            || state.adding.values().any(|url| url == &row.url)
        {
            continue;
        }
        let mut blocked = None;
        let (spec, template_id) = super::reconcile::room_spec_of(row).unwrap_or_else(|| {
            blocked = Some("录制配置无法导入".into());
            (
                RoomSpec {
                    url: row.url.clone(),
                    remark: row.remark.clone(),
                    ..Default::default()
                },
                None,
            )
        });
        let template = if let Some(id) = template_id {
            let template =
                ha::rooms::node_template(services, &accounts::scan(&services.pool).await, id).await;
            if template.is_none() {
                blocked = Some("缺少投稿模板".into())
            } else if template.as_ref().and_then(|t| t.account_mid).is_none()
                && w.upload_streamer
                    .as_ref()
                    .and_then(|t| t.user_cookie.as_ref())
                    .is_some_and(|p| !p.is_empty())
            {
                blocked = Some("投稿账号凭据无法识别".into());
            }
            template
        } else {
            None
        };
        let paused = matches!(*w.downloader_status.read().unwrap(), WorkerStatus::Pause);
        result.push(Message::Offer(Box::new(Offer {
            blocked,
            stop_requested: false,
            local_id: row.id,
            spec,
            paused,
            template,
        })));
    }
    Ok(result)
}

impl Controller {
    pub(crate) async fn rooms_managed(&self) -> AppResult<bool> {
        sqlx::query_scalar(super::MODE_SQL)
            .fetch_one(self.pool())
            .await
            .change_context(AppError::Unknown)
    }
    pub async fn intake_tickets(&self, source: i64) -> AppResult<Vec<Ticket>> {
        let owner = self.intake_owner(source).await?;
        let mut tickets = Vec::new();
        let rows = sqlx::query_as::<_, (i64, String, bool, bool)>(
            "SELECT id, payload, EXISTS(SELECT 1 FROM fleet_rooms r WHERE r.url=i.url), approved
             FROM fleet_room_intake i WHERE source=? ORDER BY id",
        )
        .bind(source)
        .fetch_all(self.pool())
        .await
        .change_context(AppError::Unknown)?;
        for (id, payload, taken, approved) in rows {
            let offer: Offer = serde_json::from_str(&payload).change_context(AppError::Unknown)?;
            let claim = !taken
                && owner
                    .as_ref()
                    .is_some_and(|n| n.allow_hooks || !offer.spec.has_hooks());
            tickets.push(Ticket {
                id,
                local_id: offer.local_id,
                url: offer.spec.url,
                approved,
                claim,
                observe_pause: !offer.paused,
                blocked: offer.blocked.is_some(),
            });
        }
        Ok(tickets)
    }
    /// One enrollment grant covers existing transferable settings and future offers from this key.
    pub(crate) async fn trust_source_settings(&self, source: i64) -> AppResult<bool> {
        let guard = self.dispatch.lock().await;
        let mut tx = self
            .pool()
            .begin()
            .await
            .change_context(AppError::Unknown)?;
        let node = sqlx::query("UPDATE fleet_nodes SET trust_room_settings=1 WHERE id=? AND revoked_at IS NULL AND local_member=0")
            .bind(source).execute(&mut *tx).await.change_context(AppError::Unknown)?;
        if node.rows_affected() == 0 {
            return Ok(false);
        }
        sqlx::query("UPDATE fleet_room_intake SET approved=1 WHERE source=? AND NOT approved AND json_extract(payload,'$.blocked') IS NULL")
            .bind(source).execute(&mut *tx).await.change_context(AppError::Unknown)?;
        tx.commit().await.change_context(AppError::Unknown)?;
        drop(guard);
        self.push(source).await;
        Ok(true)
    }
    pub async fn source_stops(&self, source: i64) -> AppResult<Vec<(i64, String)>> {
        sqlx::query_as("SELECT local_id,url FROM fleet_room_intake WHERE source=? AND json_extract(payload,'$.stop_requested')").bind(source).fetch_all(self.pool()).await.change_context(AppError::Unknown)
    }
    async fn intake_owner(&self, source: i64) -> AppResult<Option<super::store::NodeRow>> {
        let id = if source == 0 {
            self.local_node_id()
        } else {
            Some(source)
        };
        match id {
            Some(id) => Ok(super::store::node(self.pool(), id)
                .await?
                .filter(|n| n.revoked_at.is_none())),
            None => Ok(None),
        }
    }
    pub async fn intake_message(&self, source: i64, msg: Message) -> AppResult<bool> {
        let _guard = self.dispatch.lock().await;
        let owner = self.intake_owner(source).await?;
        if source != 0 && owner.is_none() {
            return Ok(false);
        }
        match msg {
            Message::ObservedPause(id) => {
                let result=sqlx::query("UPDATE fleet_room_intake SET payload=json_set(payload,'$.paused',json('true')) WHERE id=? AND source=? AND json_extract(payload,'$.paused')=0").bind(id).bind(source).execute(self.pool()).await.change_context(AppError::Unknown)?;
                Ok(result.rows_affected() > 0)
            }
            Message::Offer(mut o) => {
                o.stop_requested = false;
                if let Err(err) = super::controller::check_room_spec(&o.spec) {
                    o.blocked = Some(err.message());
                }
                if o.local_id <= 0 {
                    return Ok(false);
                }
                let trusted = source == 0 || owner.as_ref().is_some_and(|n| n.trust_room_settings);
                if let Some(owner) = owner
                    && sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM fleet_rooms WHERE node_id=? AND epoch=1 AND origin_local_id=? AND url=?)").bind(owner.id).bind(o.local_id).bind(&o.spec.url).fetch_one(self.pool()).await.change_context(AppError::Unknown)? { return Ok(false); }
                let payload = serde_json::to_string(&o).change_context(AppError::Unknown)?;
                let res = sqlx::query("INSERT INTO fleet_room_intake(source,local_id,url,payload,approved) VALUES(?,?,?,?,?)
                    ON CONFLICT(source,local_id) DO UPDATE SET payload=json_patch(excluded.payload, CASE WHEN json_extract(fleet_room_intake.payload,'$.stop_requested') THEN '{\"stop_requested\":true}' ELSE '{}' END), approved=excluded.approved
                    WHERE fleet_room_intake.url=excluded.url AND json_extract(fleet_room_intake.payload,'$.blocked') IS NOT NULL AND fleet_room_intake.payload!=excluded.payload")
                    .bind(source).bind(o.local_id).bind(&o.spec.url).bind(payload).bind(o.blocked.is_none() && (trusted || portable(&o)))
                    .execute(self.pool()).await.change_context(AppError::Unknown)?;
                Ok(res.rows_affected() > 0)
            }
            Message::Released(id) | Message::Claim(id) => {
                let claiming = matches!(msg, Message::Claim(_));
                let node = owner.filter(|_| claiming);
                let mut tx = self
                    .pool()
                    .begin()
                    .await
                    .change_context(AppError::Unknown)?;
                let payload:Option<String>=sqlx::query_scalar("DELETE FROM fleet_room_intake WHERE id=? AND source=? AND approved RETURNING payload").bind(id).bind(source).fetch_optional(&mut *tx).await.change_context(AppError::Unknown)?;
                let Some(payload) = payload else {
                    return Ok(false);
                };
                let mut o: Offer =
                    serde_json::from_str(&payload).change_context(AppError::Unknown)?;
                o.paused |= o.stop_requested;
                if claiming
                    && (!node
                        .as_ref()
                        .is_some_and(|n| n.allow_hooks || !o.spec.has_hooks())
                        || sqlx::query_scalar::<_, bool>(
                            "SELECT EXISTS(SELECT 1 FROM fleet_rooms WHERE url=?)",
                        )
                        .bind(&o.spec.url)
                        .fetch_one(&mut *tx)
                        .await
                        .change_context(AppError::Unknown)?)
                {
                    return Ok(false);
                }
                assignments::import_recording(&mut tx, &o, node.map(|n| n.id), now_ms()).await?;
                tx.commit().await.change_context(AppError::Unknown)?;
                Ok(true)
            }
        }
    }
    pub(super) async fn intake_local(&self) -> AppResult<()> {
        let Some(local) = self.local() else {
            return Ok(());
        };
        if !self.rooms_managed().await? {
            return Ok(());
        }
        // A controller that was already recording before the first remote joined is a recorder,
        // not a control-only host. Enrol it to keep that same open stream through the switch.
        if local.node_id().is_none()
            && local.services().managers.get_rooms().await.iter().any(|w| {
                matches!(
                    *w.downloader_status.read().unwrap(),
                    WorkerStatus::Working(_)
                )
            })
        {
            local.enable(self, false).await?;
        }
        let state = local.fleet_state();
        for (id, url) in self.source_stops(0).await? {
            if state.rooms.values().any(|r| r.local_id == id) {
                continue;
            }
            crate::server::services::streamers::set_monitor_pause(
                &local.services().managers,
                id,
                Some(&url),
                Some(true),
            )
            .await?;
        }
        let tickets = self.intake_tickets(0).await?;
        if local
            .node_id()
            .is_some_and(|id| self.ha().is_some_and(|p| p.involves(&[id])))
        {
            return Ok(());
        }
        for msg in report(local.services(), &state, &tickets).await? {
            let local_id = match &msg {
                Message::Released(id) | Message::Claim(id) => {
                    tickets.iter().find(|t| t.id == *id).map(|t| t.local_id)
                }
                _ => None,
            };
            if self.intake_message(0, msg).await?
                && let Some(id) = local_id
            {
                local.forget_revoked(id);
                if let Some(node) = local.node_id() {
                    self.push(node).await;
                }
            }
        }
        Ok(())
    }
}
