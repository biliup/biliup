//! 控制面的房间、投稿模板与节点账号接口（路由在 `api/fleet.rs`）。
//! 列表归 `streamer.view`，增删改与分派归 `node.manage`（见 `permissions.rs`）。

use crate::server::api::access::Caller;
use crate::server::errors::{ApiError, report_to_response};
use crate::server::fleet::controller::{
    Controller, CreateRoom, DispatchError, RemovalState, UpdateRoom,
};
use crate::server::fleet::model::TemplateSpec;
use crate::server::fleet::now_ms;
use crate::server::infrastructure::policy::Field;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

fn error_response(error: DispatchError) -> Response {
    let (status, message) = match error {
        DispatchError::NotFound(message) => (StatusCode::NOT_FOUND, message.to_string()),
        DispatchError::Invalid(message) => (StatusCode::BAD_REQUEST, message),
        DispatchError::Conflict(message) => (StatusCode::CONFLICT, message),
        DispatchError::Internal(report) => return report_to_response(report),
    };
    (status, Json(ApiError::new(message))).into_response()
}

fn respond<T: serde::Serialize>(result: Result<T, DispatchError>) -> Response {
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => error_response(error),
    }
}

pub async fn list_rooms(State(controller): State<Arc<Controller>>, caller: Caller) -> Response {
    use crate::server::fleet::intake::Offer;
    use std::collections::{BTreeMap, HashSet};
    // Claim transfers a row between these two lists; take a consistent snapshot.
    let guard = controller.dispatch.lock().await;
    let entries = sqlx::query_as::<_, (i64, String, bool)>(
        "SELECT source,payload,approved FROM fleet_room_intake ORDER BY id",
    )
    .fetch_all(controller.pool())
    .await;
    let Ok(entries) = entries else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let rooms = match controller
        .rooms(caller.can_access(Field::StreamerHooks))
        .await
    {
        Ok(r) => r,
        Err(e) => return error_response(e),
    };
    drop(guard);
    let inventory = match controller.source_inventory().await {
        Ok(v) => v,
        Err(e) => return report_to_response(e),
    };
    let mut observed: BTreeMap<_, _> = inventory
        .into_iter()
        .map(|(source, online, m)| ((source, m.local_id, m.url.clone()), (online, m)))
        .collect();
    let owner = |source| {
        if source == 0 {
            controller.local_node_id()
        } else {
            Some(source)
        }
    };
    let owned: HashSet<_> = rooms
        .iter()
        .filter(|r| r.status != crate::server::fleet::controller::RoomStatus::Failed)
        .flat_map(|r| {
            [r.room.node_id, r.room.releasing_node_id]
                .into_iter()
                .flatten()
                .map(move |n| (n, r.room.spec.url.as_str()))
        })
        .collect();
    let mut intake = Vec::new();
    for (source, payload, approved) in entries {
        let Ok(o) = serde_json::from_str::<Offer>(&payload) else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        let actual = observed.remove(&(source, o.local_id, o.spec.url.clone()));
        intake.push(json!({
            "source": source, "local_id": o.local_id, "url": o.spec.url, "remark": o.spec.remark,
            "source_only": !approved && o.blocked.is_none(), "blocked": o.blocked,
            "stop_requested": o.stop_requested, "status": actual.as_ref().map(|(_, m)| &m.status),
            "online": actual.map(|(online, _)| online),
        }));
    }
    for ((source, local_id, _), (online, monitor)) in observed {
        if owner(source).is_some_and(|n| owned.contains(&(n, monitor.url.as_str()))) {
            continue;
        }
        intake.push(json!({
            "source": source, "local_id": local_id, "url": monitor.url, "remark": monitor.remark,
            "status": monitor.status, "online": online, "source_only": false, "stop_requested": false,
        }));
    }
    Json(json!({"now":now_ms(),"controller_name":crate::server::fleet::node::host_name(),"rooms":rooms,"intake":intake})).into_response()
}

#[derive(Deserialize)]
pub struct SourceIdentity {
    pub url: String,
}

/// Target a monitor by source AND local row, never by URL alone. No hook/config approval is required to stop.
pub async fn stop_source(
    State(c): State<Arc<Controller>>,
    Path((source, local)): Path<(i64, i64)>,
    Json(req): Json<SourceIdentity>,
) -> Response {
    use crate::server::fleet::{intake::Offer, model::RoomSpec, protocol::SOURCE_STOP_SINCE};
    let guard = c.dispatch.lock().await;
    match c.rooms_managed().await {
        Ok(true) => {}
        Ok(false) => {
            return error_response(DispatchError::Conflict(
                "当前为单机模式，请使用直播管理".into(),
            ));
        }
        Err(e) => return report_to_response(e),
    }
    if source != 0
        && c.node_link(source)
            .is_some_and(|(v, _)| v < SOURCE_STOP_SINCE)
    {
        let name = match crate::server::fleet::store::node(c.pool(), source).await {
            Ok(Some(n)) => n.name,
            Ok(None) => return StatusCode::NOT_FOUND.into_response(),
            Err(e) => return report_to_response(e),
        };
        return error_response(DispatchError::Conflict(format!(
            "请在「{name}」暂停，升级后可在这里操作"
        )));
    }
    let owner = if source == 0 {
        c.local_node_id()
    } else {
        Some(source)
    };
    let held=sqlx::query_scalar::<_,i64>("SELECT id FROM fleet_rooms WHERE url=? AND node_id=? AND epoch=1 AND origin_local_id=? AND deleted_at IS NULL").bind(&req.url).bind(owner).bind(local).fetch_optional(c.pool()).await;
    match held {
        Ok(Some(id)) => {
            drop(guard);
            return respond(c.pause_room(id, true).await);
        }
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        _ => {}
    }
    let result=sqlx::query("UPDATE fleet_room_intake SET payload=json_set(payload,'$.stop_requested',json('true')) WHERE source=? AND local_id=? AND url=?").bind(source).bind(local).bind(&req.url).execute(c.pool()).await;
    let Ok(result) = result else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    if result.rows_affected() == 0 {
        if let Some(owner) = owner {
            match c.rooms(false).await {
                Ok(rooms)
                    if rooms.iter().any(|r| {
                        r.room.spec.url == req.url
                            && r.status != crate::server::fleet::controller::RoomStatus::Failed
                            && [r.room.node_id, r.room.releasing_node_id].contains(&Some(owner))
                    }) =>
                {
                    return error_response(DispatchError::Conflict(
                        "房间已接管，请刷新后通过房间行暂停".into(),
                    ));
                }
                Err(e) => return error_response(e),
                _ => {}
            }
        }
        let observed = match c.source_inventory().await {
            Ok(v) => v,
            Err(e) => return report_to_response(e),
        };
        let Some((_, _, m)) = observed
            .into_iter()
            .find(|(s, _, m)| *s == source && m.local_id == local && m.url == req.url)
        else {
            return error_response(DispatchError::Conflict("节点上的房间已变化，请刷新".into()));
        };
        let offer = Offer {
            local_id: local,
            spec: RoomSpec {
                remark: m.remark,
                url: m.url,
                ..Default::default()
            },
            blocked: Some("等待上报录制设置".into()),
            paused: false,
            template: None,
            stop_requested: true,
        };
        let result=sqlx::query("INSERT INTO fleet_room_intake(source,local_id,url,payload,approved) VALUES(?,?,?,?,0) ON CONFLICT(source,local_id) DO NOTHING").bind(source).bind(local).bind(&req.url).bind(json!(offer).to_string()).execute(c.pool()).await;
        if !result.is_ok_and(|r| r.rows_affected() == 1) {
            return error_response(DispatchError::Conflict("房间已变化，请刷新".into()));
        }
    }
    drop(guard);
    if source == 0 {
        if let Some(node) = c.local()
            && let Err(e) = crate::server::services::streamers::set_monitor_pause(
                &node.services().managers,
                local,
                Some(&req.url),
                Some(true),
            )
            .await
        {
            return report_to_response(e);
        }
    } else {
        c.push(source).await;
    }
    (StatusCode::ACCEPTED, Json(json!({"requested":true}))).into_response()
}

type NodeSource = (
    crate::server::infrastructure::service_register::ServiceRegister,
    crate::server::fleet::guard::ManagedHandle,
);
pub fn pending_router(
    services: crate::server::infrastructure::service_register::ServiceRegister,
    managed: crate::server::fleet::guard::ManagedHandle,
) -> axum::Router<()> {
    axum::Router::new()
        .route("/v1/node/pending", axum::routing::get(node_pending))
        .route(
            "/v1/node/pending/{id}/stop",
            axum::routing::post(stop_node_pending),
        )
        .with_state((services, managed))
}
fn is_managed(managed: &crate::server::fleet::guard::ManagedHandle, id: i64) -> bool {
    managed.read().unwrap().as_ref().is_some_and(|m| {
        m.streamers.contains_key(&id) || m.pair.as_ref().is_some_and(|p| p.streamers.contains(&id))
    })
}
async fn node_pending(State((s, m)): State<NodeSource>) -> Response {
    let mut rows = crate::server::fleet::intake::local_monitors(&s).await;
    rows.retain(|r| !is_managed(&m, r.local_id));
    Json(rows).into_response()
}
async fn stop_node_pending(
    State((s, m)): State<NodeSource>,
    Path(id): Path<i64>,
    Json(req): Json<SourceIdentity>,
) -> Response {
    if is_managed(&m, id) {
        return error_response(DispatchError::Conflict("房间已接管，请在控制面暂停".into()));
    }
    match crate::server::services::streamers::set_monitor_pause(
        &s.managers,
        id,
        Some(&req.url),
        Some(true),
    )
    .await
    {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => report_to_response(e),
    }
}

/// Upgrade an older membership once, rather than approving each imported room individually.
pub async fn trust_node_settings(
    State(controller): State<Arc<Controller>>,
    caller: Caller,
    Path(id): Path<i64>,
) -> Response {
    if !caller.can_access(Field::StreamerHooks) {
        return StatusCode::FORBIDDEN.into_response();
    }
    match controller.trust_source_settings(id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => report_to_response(e),
    }
}

pub async fn create_room(
    State(controller): State<Arc<Controller>>,
    caller: Caller,
    Json(mut request): Json<CreateRoom>,
) -> Response {
    if !caller.can_access(Field::StreamerHooks) {
        crate::server::fleet::controller::strip_hooks(&mut request.spec);
    }
    match controller.create_room(request).await {
        Ok(room) => (StatusCode::CREATED, Json(room)).into_response(),
        Err(error) => error_response(error),
    }
}

pub async fn update_room(
    State(controller): State<Arc<Controller>>,
    caller: Caller,
    Path(id): Path<i64>,
    Json(request): Json<UpdateRoom>,
) -> Response {
    let keep_hooks = !caller.can_access(Field::StreamerHooks);
    respond(controller.update_room(id, request, keep_hooks).await)
}

/// `DELETE /v1/fleet/nodes/{id}?reassign=auto`：在线节点在后台等它释放房间，当场回 202；
/// 离线节点当场移除，回 200。两种都带上这次移除的进度（见 `Removal`）。
pub async fn remove_node(controller: &Arc<Controller>, id: i64, reassign: bool) -> Response {
    match controller.remove_node(id, reassign).await {
        Ok(Some(removal)) if removal.state == RemovalState::Removing => {
            (StatusCode::ACCEPTED, Json(removal)).into_response()
        }
        Ok(Some(removal)) => Json(removal).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, "节点不存在或已被移除").into_response(),
        Err(error) => error_response(error),
    }
}

#[derive(Deserialize, Default)]
pub struct DeleteQuery {
    #[serde(default)]
    force: bool,
}

pub async fn delete_room(
    State(controller): State<Arc<Controller>>,
    Path(id): Path<i64>,
    Query(query): Query<DeleteQuery>,
) -> Response {
    match controller.delete_room(id, query.force).await {
        Ok(None) => StatusCode::NO_CONTENT.into_response(),
        // 还在等节点释放
        Ok(Some(room)) => (StatusCode::ACCEPTED, Json(room)).into_response(),
        Err(error) => error_response(error),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assign {
    /// `null` 为取消分派
    node_id: Option<i64>,
    #[serde(default)]
    auto_node: bool,
    /// 不等上一台确认释放
    #[serde(default)]
    force: bool,
}

pub async fn assign_room(
    State(controller): State<Arc<Controller>>,
    Path(id): Path<i64>,
    Json(request): Json<Assign>,
) -> Response {
    if request.auto_node {
        if request.node_id.is_some() || request.force {
            return error_response(DispatchError::Invalid(
                "自动分派不指定节点或强制迁移".into(),
            ));
        }
        return respond(controller.enable_auto(id).await);
    }
    respond(controller.assign(id, request.node_id, request.force).await)
}

pub async fn force_release(
    State(controller): State<Arc<Controller>>,
    Path(id): Path<i64>,
) -> Response {
    match controller.force_release(id).await {
        Ok(Some(room)) => Json(room).into_response(),
        Ok(None) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => error_response(error),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pause {
    paused: bool,
}

pub async fn pause_room(
    State(controller): State<Arc<Controller>>,
    Path(id): Path<i64>,
    Json(request): Json<Pause>,
) -> Response {
    respond(controller.pause_room(id, request.paused).await)
}

pub async fn list_templates(State(controller): State<Arc<Controller>>, caller: Caller) -> Response {
    match controller.templates().await {
        Ok(mut templates) => {
            if !caller.can_access(Field::TemplateCoverPath) {
                for template in &mut templates {
                    template.spec.cover_path = None;
                }
            }
            Json(templates).into_response()
        }
        Err(error) => error_response(error),
    }
}

pub async fn create_template(
    State(controller): State<Arc<Controller>>,
    caller: Caller,
    Json(mut spec): Json<TemplateSpec>,
) -> Response {
    let can_cover = caller.can_access(Field::TemplateCoverPath);
    if !can_cover {
        spec.cover_path = None;
    }
    match controller.create_template(spec).await {
        Ok(mut template) => {
            if !can_cover {
                template.spec.cover_path = None;
            }
            (StatusCode::CREATED, Json(template)).into_response()
        }
        Err(error) => error_response(error),
    }
}

pub async fn update_template(
    State(controller): State<Arc<Controller>>,
    caller: Caller,
    Path(id): Path<i64>,
    Json(mut spec): Json<TemplateSpec>,
) -> Response {
    let can_cover = caller.can_access(Field::TemplateCoverPath);
    if !can_cover {
        match controller.templates().await {
            Ok(templates) => {
                spec.cover_path = templates
                    .into_iter()
                    .find(|template| template.id == id)
                    .and_then(|template| template.spec.cover_path);
            }
            Err(error) => return error_response(error),
        }
    }
    match controller.update_template(id, spec).await {
        Ok(mut template) => {
            if !can_cover {
                template.spec.cover_path = None;
            }
            Json(template).into_response()
        }
        Err(error) => error_response(error),
    }
}

pub async fn delete_template(
    State(controller): State<Arc<Controller>>,
    Path(id): Path<i64>,
) -> Response {
    match controller.delete_template(id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => error_response(error),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Labels {
    labels: Vec<String>,
}

/// `PUT /v1/fleet/nodes/{id}/labels`：整份替换，回规范化后的标签
pub async fn set_node_labels(
    State(controller): State<Arc<Controller>>,
    Path(id): Path<i64>,
    Json(request): Json<Labels>,
) -> Response {
    match controller.set_node_labels(id, &request.labels).await {
        Ok(labels) => Json(json!({ "labels": labels })).into_response(),
        Err(error) => error_response(error),
    }
}

pub async fn list_accounts(State(controller): State<Arc<Controller>>) -> Response {
    respond(controller.accounts().await)
}
