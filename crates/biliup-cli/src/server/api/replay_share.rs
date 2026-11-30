//! Read-only guest links. A single server key signs all links; issuing one writes no share state.
use super::access::Caller;
use crate::server::{infrastructure::connection_pool::ConnectionPool, workbench::store};
use axum::{
    Extension, Json, Router,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use ring::hmac;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tower::ServiceExt;
use tower_http::services::ServeFile;

const TTL: i64 = 7 * 24 * 60 * 60;
type Failure = (StatusCode, &'static str);
const GONE: Failure = (StatusCode::NOT_FOUND, "分享链接无效或已过期");
fn db(e: sqlx::Error) -> Failure {
    tracing::warn!(%e, "读取录像分享失败");
    (StatusCode::INTERNAL_SERVER_ERROR, "无法读取录像")
}

#[derive(Clone)]
pub struct ShareKey(hmac::Key);
impl ShareKey {
    pub async fn load(pool: &ConnectionPool) -> sqlx::Result<Self> {
        // One internal key in the existing configuration store, not part of the user config JSON.
        sqlx::query("INSERT INTO configuration(key,value) SELECT 'replay-signing-key-v1',? WHERE NOT EXISTS (SELECT 1 FROM configuration WHERE key='replay-signing-key-v1')")
            .bind(B64.encode(rand::random::<[u8; 32]>())).execute(pool).await?;
        let secret: String =
            sqlx::query_scalar("SELECT value FROM configuration WHERE key='replay-signing-key-v1'")
                .fetch_one(pool)
                .await?;
        let bytes = B64
            .decode(secret)
            .ok()
            .filter(|k| k.len() == 32)
            .ok_or_else(|| sqlx::Error::Protocol("invalid replay signing key".into()))?;
        Ok(Self(hmac::Key::new(hmac::HMAC_SHA256, &bytes)))
    }
}

// Sign the digest and the last included id, not every segment id. New recordings cannot
// expand an old grant, and the link/cookie stays short even for a very long broadcast.
#[derive(Serialize, Deserialize)]
struct Scope {
    session: i64,
    expires: i64,
    last: i64,
    fingerprint: String,
}
impl Scope {
    fn sign(&self, key: &ShareKey) -> String {
        let payload = B64.encode(serde_json::to_vec(self).expect("serializable scope"));
        let mac = hmac::sign(&key.0, payload.as_bytes());
        format!("{payload}.{}", B64.encode(mac.as_ref()))
    }
    fn verify(key: &ShareKey, id: i64, token: &str) -> Result<Self, Failure> {
        let (payload, mac) = token.split_once('.').ok_or(GONE)?;
        hmac::verify(
            &key.0,
            payload.as_bytes(),
            &B64.decode(mac).map_err(|_| GONE)?,
        )
        .map_err(|_| GONE)?;
        let scope: Self =
            serde_json::from_slice(&B64.decode(payload).map_err(|_| GONE)?).map_err(|_| GONE)?;
        if scope.session != id || scope.expires <= chrono::Utc::now().timestamp() {
            return Err(GONE);
        }
        Ok(scope)
    }
}
#[derive(sqlx::FromRow)]
struct SharedSegment {
    id: i64,
    session_id: i64,
    source_started: i64,
    start_ms: i64,
    path: String,
    container: String,
    state: String,
}

async fn items(pool: &ConnectionPool, id: i64, last: i64) -> Result<Vec<SharedSegment>, Failure> {
    // One indexed read for either a source or a merged timeline, also used for media range requests.
    let mut rows = sqlx::query_as::<_, SharedSegment>(
        "SELECT s.id,s.session_id,source.started_at source_started,s.start_ms,s.path,s.container,s.state
         FROM stream_sessions root
         LEFT JOIN session_group_members m ON m.group_session_id=root.id
         JOIN stream_sessions source ON source.id=coalesce(m.source_session_id,root.id)
         JOIN segments s ON s.session_id=source.id
         WHERE root.id=? AND source.started_at IS NOT NULL AND s.id<=? AND s.state!='recording'
         ORDER BY coalesce(m.offset_ms,0)+s.start_ms,s.id",
    ).bind(id).bind(last).fetch_all(pool).await.map_err(db)?;
    rows.retain(|s| {
        !crate::server::common::processing::masking::is_unmasked(std::path::Path::new(&s.path))
    });
    Ok(rows)
}
fn fingerprint(rows: &[SharedSegment]) -> String {
    let mut digest = Sha256::new();
    for s in rows {
        digest.update(s.session_id.to_be_bytes());
        digest.update(s.source_started.to_be_bytes());
        digest.update(s.id.to_be_bytes());
        digest.update(s.start_ms.to_be_bytes());
        digest.update((s.path.len() as u64).to_be_bytes());
        digest.update(s.path.as_bytes());
    }
    B64.encode(digest.finalize())
}
async fn authorized(
    pool: &ConnectionPool,
    key: &ShareKey,
    id: i64,
    headers: &HeaderMap,
) -> Result<Vec<SharedSegment>, Failure> {
    let cookie = headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| {
            s.split(';')
                .find_map(|c| c.trim().strip_prefix("replay_grant="))
        })
        .ok_or(GONE)?;
    let scope = Scope::verify(key, id, cookie)?;
    let rows = items(pool, id, scope.last).await?;
    if rows.is_empty() || fingerprint(&rows) != scope.fingerprint {
        return Err(GONE);
    }
    Ok(rows)
}

pub async fn create(
    State(pool): State<ConnectionPool>,
    Path(id): Path<i64>,
    caller: Caller,
    key: Option<Extension<ShareKey>>,
) -> Result<Response, Failure> {
    if !caller.subject.auth_enabled {
        return Err((StatusCode::FORBIDDEN, "请先启用登录保护再创建访客分享"));
    }
    let Extension(key) = key.ok_or(GONE)?;
    let rows = items(&pool, id, i64::MAX).await?;
    let last = rows
        .iter()
        .map(|s| s.id)
        .max()
        .ok_or((StatusCode::CONFLICT, "暂无已结束的分段可分享"))?;
    let secret = Scope {
        session: id,
        expires: chrono::Utc::now().timestamp() + TTL,
        last,
        fingerprint: fingerprint(&rows),
    }
    .sign(&key);
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({"secret":secret})),
    )
        .into_response())
}
#[derive(Deserialize)]
struct Grant {
    secret: String,
}
async fn open(
    Path(id): Path<i64>,
    Extension(key): Extension<ShareKey>,
    Extension(secure): Extension<SecureCookie>,
    Json(grant): Json<Grant>,
) -> Result<Response, Failure> {
    let scope = Scope::verify(&key, id, &grant.secret)?;
    let secure = if secure.0 { "; Secure" } else { "" };
    let age = scope.expires - chrono::Utc::now().timestamp();
    let cookie = format!(
        "replay_grant={}; Path=/v1/shared/{id}/; HttpOnly; SameSite=Strict; Max-Age={age}{secure}",
        grant.secret
    );
    Ok((
        StatusCode::NO_CONTENT,
        [
            (header::SET_COOKIE, cookie),
            (header::CACHE_CONTROL, "no-store".into()),
        ],
    )
        .into_response())
}
async fn list(
    State(pool): State<ConnectionPool>,
    Path(id): Path<i64>,
    Extension(key): Extension<ShareKey>,
    headers: HeaderMap,
) -> Result<Response, Failure> {
    let rows = authorized(&pool, &key, id, &headers).await?;
    let title: String = sqlx::query_scalar("SELECT title FROM stream_sessions WHERE id=?")
        .bind(id)
        .fetch_optional(&pool)
        .await
        .map_err(db)?
        .ok_or(GONE)?;
    let sources = rows
        .iter()
        .map(|s| s.session_id)
        .collect::<std::collections::BTreeSet<_>>();
    let receipts = store::playback_receipts(&pool, &Vec::from_iter(sources))
        .await
        .map_err(db)?;
    let mut list = Vec::with_capacity(rows.len());
    for (ordinal, row) in rows.into_iter().enumerate() {
        let state = if matches!(row.state.as_str(), "finished" | "pending_delete")
            && !tokio::fs::metadata(&row.path)
                .await
                .is_ok_and(|m| m.is_file() && m.len() > 0)
        {
            "missing"
        } else {
            row.state.as_str()
        };
        let receipt = receipts.get(&row.id);
        list.push(serde_json::json!({
            "id": row.id, "ordinal": ordinal, "container": row.container, "state": state,
            "archive": receipt.map(|r| &r.0), "part": receipt.and_then(|r| r.1),
        }));
    }
    Ok((
        [(header::CACHE_CONTROL, "private, no-store")],
        Json(serde_json::json!({"title":title,"items":list})),
    )
        .into_response())
}
async fn media(
    State(pool): State<ConnectionPool>,
    Path((id, seg)): Path<(i64, i64)>,
    Extension(key): Extension<ShareKey>,
    req: Request,
) -> Result<Response, Failure> {
    let row = authorized(&pool, &key, id, req.headers())
        .await?
        .into_iter()
        .find(|s| s.id == seg && matches!(s.state.as_str(), "finished" | "pending_delete"))
        .ok_or(GONE)?;
    let path = std::path::Path::new(&row.path);
    let container = row.container;
    let mut res = ServeFile::new(path).oneshot(req).await.into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, "private, no-store".parse().unwrap());
    let mime = match container.as_str() {
        "flv" => "video/x-flv",
        "ts" => "video/mp2t",
        "mp4" => "video/mp4",
        "mkv" => "video/x-matroska",
        _ => return Err(GONE),
    };
    res.headers_mut()
        .insert(header::CONTENT_TYPE, mime.parse().unwrap());
    res.headers_mut()
        .insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
    res.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        "sandbox; default-src 'none'".parse().unwrap(),
    );
    Ok(res)
}

#[derive(Clone, Copy)]
struct SecureCookie(bool);
pub fn public(pool: ConnectionPool, secure: bool) -> Router {
    Router::new()
        .route("/v1/shared/{id}/open", post(open))
        .route("/v1/shared/{id}/items", get(list))
        .route("/v1/shared/{id}/media/{seg}", get(media))
        .layer(Extension(SecureCookie(secure)))
        .with_state(pool)
}
