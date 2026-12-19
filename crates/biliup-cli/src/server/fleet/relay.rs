//! 控制面内嵌的 iroh relay：纯 HTTP，与 axum 共用同一个 tokio runtime。
//!
//! relay 不做开放中转，只放行控制面自己、节点表里未吊销的公钥，以及在 Bearer 头里
//! 出示有效未过期 join token id 的连接（正在 join 的节点）。

use super::now_ms;
use super::store;
use super::ticket::is_token_id;
use crate::server::errors::{AppError, AppResult};
use crate::server::infrastructure::connection_pool::ConnectionPool;
use error_stack::ResultExt;
use iroh::EndpointId;
use iroh_relay::server::{
    Access, AccessControl, ClientRequest, ConnectionId, RelayConfig, RelayService, Server,
    ServerConfig,
};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

/// 拒绝原因发回给客户端，节点据此给出中文提示；保持 ASCII、不带内部细节。
pub const DENY_TOKEN_INVALID: &str = "biliup-fleet: token-invalid";
pub const DENY_REVOKED: &str = "biliup-fleet: revoked";
pub const DENY_UNKNOWN: &str = "biliup-fleet: unknown-endpoint";
pub const DENY_INTERNAL: &str = "biliup-fleet: internal-error";

const EVICT_SWEEP_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq, Eq)]
enum AdmittedSession {
    Controller,
    Node(EndpointId),
    Token {
        endpoint: EndpointId,
        token_id: String,
    },
}

#[derive(Debug)]
pub struct FleetAccess {
    controller: EndpointId,
    pool: ConnectionPool,
    sessions: Arc<Mutex<HashMap<ConnectionId, AdmittedSession>>>,
}

impl FleetAccess {
    pub fn new(controller: EndpointId, pool: ConnectionPool) -> Self {
        FleetAccess {
            controller,
            pool,
            sessions: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    async fn decide(
        &self,
        endpoint: EndpointId,
        token: Option<String>,
    ) -> Result<AdmittedSession, &'static str> {
        if endpoint == self.controller {
            return Ok(AdmittedSession::Controller);
        }
        let node = store::node_by_endpoint(&self.pool, &endpoint.to_string())
            .await
            .map_err(|_| DENY_INTERNAL)?;
        match node {
            Some(node) if node.revoked_at.is_none() => return Ok(AdmittedSession::Node(endpoint)),
            Some(_) => return Err(DENY_REVOKED),
            None => {}
        }
        let Some(token) = token else {
            return Err(DENY_UNKNOWN);
        };
        if !is_token_id(&token) {
            return Err(DENY_TOKEN_INVALID);
        }
        match store::token_is_open(&self.pool, &token, now_ms()).await {
            Ok(true) => Ok(AdmittedSession::Token {
                endpoint,
                token_id: token,
            }),
            Ok(false) => Err(DENY_TOKEN_INVALID),
            Err(_) => Err(DENY_INTERNAL),
        }
    }
}

impl AccessControl for FleetAccess {
    async fn on_connect(&self, request: &ClientRequest) -> Access {
        let endpoint = request.endpoint_id();
        match self.decide(endpoint, request.auth_token()).await {
            Ok(admitted) => {
                if !matches!(admitted, AdmittedSession::Controller) {
                    self.sessions
                        .lock()
                        .unwrap()
                        .insert(request.connection_id(), admitted);
                }
                debug!(endpoint = %endpoint.fmt_short(), "relay admitted");
                Access::Allow
            }
            Err(reason) => {
                warn!(endpoint = %endpoint.fmt_short(), reason, "relay rejected a connection");
                Access::Deny {
                    reason: Some(reason.to_string()),
                }
            }
        }
    }

    fn on_disconnect(&self, _endpoint_id: EndpointId, connection_id: ConnectionId) {
        self.sessions.lock().unwrap().remove(&connection_id);
    }
}

async fn evict_revoked_sessions(
    pool: &ConnectionPool,
    sessions: &Mutex<HashMap<ConnectionId, AdmittedSession>>,
    service: Option<&RelayService>,
) -> usize {
    let snapshot: Vec<(ConnectionId, AdmittedSession)> = sessions
        .lock()
        .unwrap()
        .iter()
        .map(|(id, session)| (*id, session.clone()))
        .collect();
    if snapshot.is_empty() {
        return 0;
    }
    let now = now_ms();
    let mut evicted = 0usize;
    for (conn_id, session) in snapshot {
        match session {
            AdmittedSession::Controller => {}
            AdmittedSession::Node(endpoint) => {
                let keep = match store::node_by_endpoint(pool, &endpoint.to_string()).await {
                    Ok(Some(row)) => row.revoked_at.is_none(),
                    Ok(None) => false,
                    // 瞬时库忙时不误踢正常连接，留待下一轮复核
                    Err(_) => true,
                };
                if !keep {
                    sessions.lock().unwrap().remove(&conn_id);
                    if let Some(svc) = service
                        && svc.clients().disconnect(endpoint, Some(conn_id))
                    {
                        info!(endpoint = %endpoint.fmt_short(), %conn_id, "evicted revoked node from embedded relay");
                        evicted += 1;
                    }
                }
            }
            AdmittedSession::Token { endpoint, token_id } => {
                match store::node_by_endpoint(pool, &endpoint.to_string()).await {
                    Ok(Some(row)) if row.revoked_at.is_none() => {
                        let mut guard = sessions.lock().unwrap();
                        if let Some(entry) = guard.get_mut(&conn_id) {
                            *entry = AdmittedSession::Node(endpoint);
                        }
                        continue;
                    }
                    Ok(Some(_)) => {
                        sessions.lock().unwrap().remove(&conn_id);
                        if let Some(svc) = service
                            && svc.clients().disconnect(endpoint, Some(conn_id))
                        {
                            info!(endpoint = %endpoint.fmt_short(), %conn_id, "evicted revoked endpoint from embedded relay");
                            evicted += 1;
                        }
                        continue;
                    }
                    Ok(None) => {}
                    Err(_) => continue,
                }
                let open = match store::token_is_open(pool, &token_id, now).await {
                    Ok(open) => open,
                    Err(_) => true,
                };
                if !open {
                    sessions.lock().unwrap().remove(&conn_id);
                    if let Some(svc) = service
                        && svc.clients().disconnect(endpoint, Some(conn_id))
                    {
                        info!(
                            endpoint = %endpoint.fmt_short(),
                            %conn_id,
                            token = %token_id,
                            "evicted stale join-token session from embedded relay"
                        );
                        evicted += 1;
                    }
                }
            }
        }
    }
    evicted
}

pub struct EmbeddedRelay {
    server: Option<Server>,
    addr: SocketAddr,
    pool: ConnectionPool,
    sessions: Arc<Mutex<HashMap<ConnectionId, AdmittedSession>>>,
    reaper: Option<JoinHandle<()>>,
}

impl Drop for EmbeddedRelay {
    fn drop(&mut self) {
        if let Some(reaper) = self.reaper.take() {
            reaper.abort();
        }
    }
}

impl EmbeddedRelay {
    pub async fn spawn(listen: SocketAddr, access: FleetAccess) -> AppResult<Self> {
        let pool = access.pool.clone();
        let sessions = access.sessions.clone();
        let mut relay = RelayConfig::new(listen);
        relay.access = Arc::new(access);
        let mut config = ServerConfig::default();
        config.relay = Some(relay);
        let server = Server::spawn(config)
            .await
            .change_context(AppError::Custom(format!(
                "could not start the embedded relay on {listen}"
            )))?;
        let addr = server.http_addr().unwrap_or(listen);
        let service = server.relay_service().cloned();
        let reaper_pool = pool.clone();
        let reaper_sessions = sessions.clone();
        let reaper = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(EVICT_SWEEP_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                if reaper_sessions.lock().unwrap().is_empty() {
                    continue;
                }
                let _ =
                    evict_revoked_sessions(&reaper_pool, &reaper_sessions, service.as_ref()).await;
            }
        });
        info!(%addr, "fleet relay listening (plain HTTP)");
        Ok(EmbeddedRelay {
            server: Some(server),
            addr,
            pool,
            sessions,
            reaper: Some(reaper),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    fn relay_service(&self) -> Option<&RelayService> {
        self.server.as_ref().and_then(Server::relay_service)
    }

    /// 主动踢出某个公钥已建立的所有中继连接（节点被吊销、主动退出或 join 被拒时立刻调用）。
    pub fn disconnect_endpoint(&self, endpoint: EndpointId) -> bool {
        self.sessions
            .lock()
            .unwrap()
            .retain(|_, session| match session {
                AdmittedSession::Controller => true,
                AdmittedSession::Node(ep) | AdmittedSession::Token { endpoint: ep, .. } => {
                    *ep != endpoint
                }
            });
        self.relay_service()
            .is_some_and(|svc| svc.clients().disconnect(endpoint, None))
    }

    /// 一次性票据被核销或作废后，踢出仍凭该 `token_id` 驻留在中继上的其他未入网连接。
    pub fn disconnect_token(&self, token_id: &str, except: Option<EndpointId>) -> usize {
        let targets: Vec<(ConnectionId, EndpointId)> = {
            let mut guard = self.sessions.lock().unwrap();
            let mut matched = Vec::new();
            guard.retain(|conn_id, session| match session {
                AdmittedSession::Token {
                    endpoint,
                    token_id: tid,
                } if tid == token_id => {
                    if Some(*endpoint) == except {
                        *session = AdmittedSession::Node(*endpoint);
                        true
                    } else {
                        matched.push((*conn_id, *endpoint));
                        false
                    }
                }
                _ => true,
            });
            matched
        };
        let Some(svc) = self.relay_service() else {
            return 0;
        };
        targets
            .into_iter()
            .filter(|(conn_id, endpoint)| svc.clients().disconnect(*endpoint, Some(*conn_id)))
            .count()
    }

    /// 立即复核当前存量中继连接并驱逐已吊销节点或已失效票据。
    pub async fn evict_revoked(&self) -> usize {
        evict_revoked_sessions(&self.pool, &self.sessions, self.relay_service()).await
    }

    /// 延迟短暂宽限期后复核并驱逐已吊销/失效的中继连接，确保先发出的 QUIC `CONNECTION_CLOSE`
    /// 数据报来得及经中继送达对端，再切断底层中继长连接。
    pub fn schedule_evict_revoked(&self, grace: Duration) {
        let Some(service) = self.relay_service().cloned() else {
            return;
        };
        let pool = self.pool.clone();
        let sessions = self.sessions.clone();
        tokio::spawn(async move {
            tokio::time::sleep(grace).await;
            let _ = evict_revoked_sessions(&pool, &sessions, Some(&service)).await;
        });
    }

    pub async fn shutdown(mut self) {
        if let Some(reaper) = self.reaper.take() {
            reaper.abort();
        }
        if let Some(server) = self.server.take()
            && let Err(e) = server.shutdown().await
        {
            warn!(error = %e, "embedded relay did not shut down cleanly");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::fleet::FLEET_MIGRATOR;
    use crate::server::infrastructure::connection_pool::ConnectionManager;
    use iroh::SecretKey;

    #[tokio::test]
    async fn admits_only_the_controller_nodes_and_open_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fleet.sqlite3");
        let pool = ConnectionManager::new_pool_with(path.to_str().unwrap(), &FLEET_MIGRATOR)
            .await
            .unwrap();
        let controller = SecretKey::generate().public();
        let access = FleetAccess::new(controller, pool.clone());

        assert_eq!(
            access.decide(controller, None).await,
            Ok(AdmittedSession::Controller)
        );

        let stranger = SecretKey::generate().public();
        assert_eq!(access.decide(stranger, None).await, Err(DENY_UNKNOWN));
        assert_eq!(
            access.decide(stranger, Some("zzzzzz".into())).await,
            Err(DENY_TOKEN_INVALID)
        );
        assert_eq!(
            access.decide(stranger, Some("not a token".into())).await,
            Err(DENY_TOKEN_INVALID)
        );

        let now = now_ms();
        let (token, secret) = store::create_token(&pool, None, now, now + 60_000)
            .await
            .unwrap();
        assert_eq!(
            access.decide(stranger, Some(token.id.clone())).await,
            Ok(AdmittedSession::Token {
                endpoint: stranger,
                token_id: token.id.clone()
            })
        );

        let store::Redeem::Joined(node) = store::redeem_token(
            &pool,
            &token.id,
            &secret,
            &stranger.to_string(),
            "n",
            false,
            now,
        )
        .await
        .unwrap() else {
            panic!()
        };
        // 令牌用掉之后，靠节点表放行
        assert_eq!(
            access.decide(stranger, None).await,
            Ok(AdmittedSession::Node(stranger))
        );
        let other = SecretKey::generate().public();
        assert_eq!(
            access.decide(other, Some(token.id.clone())).await,
            Err(DENY_TOKEN_INVALID)
        );

        store::revoke_node(&pool, node.id, now).await.unwrap();
        assert_eq!(access.decide(stranger, None).await, Err(DENY_REVOKED));
    }

    #[tokio::test]
    async fn revoking_node_or_deleting_token_evicts_established_relay_sessions() {
        use futures::StreamExt as _;
        use iroh::RelayUrl;
        use iroh_relay::client::ClientBuilder;
        use iroh_relay::tls::{CaTlsConfig, default_provider};
        use std::net::Ipv4Addr;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fleet.sqlite3");
        let pool = ConnectionManager::new_pool_with(path.to_str().unwrap(), &FLEET_MIGRATOR)
            .await
            .unwrap();
        let controller_key = SecretKey::generate();
        let relay = EmbeddedRelay::spawn(
            SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0),
            FleetAccess::new(controller_key.public(), pool.clone()),
        )
        .await
        .unwrap();
        let relay_url: RelayUrl = format!("http://{}/", relay.addr()).parse().unwrap();
        let tls_cfg = CaTlsConfig::default()
            .client_config(default_provider())
            .unwrap();
        let resolver = iroh::dns::DnsResolver::new();

        // 1) 凭一次性票据已建立的中继连接，在票据被删除后被主动踢下线
        let now = now_ms();
        let (token, _secret) = store::create_token(&pool, None, now, now + 60_000)
            .await
            .unwrap();
        let pending_key = SecretKey::generate();
        let mut pending_client =
            ClientBuilder::new(relay_url.clone(), pending_key, resolver.clone())
                .tls_client_config(tls_cfg.clone())
                .auth_token(token.id.clone())
                .connect()
                .await
                .unwrap();
        assert_eq!(relay.sessions.lock().unwrap().len(), 1);

        store::delete_token(&pool, &token.id).await.unwrap();
        assert_eq!(relay.evict_revoked().await, 1);
        let closed = tokio::time::timeout(Duration::from_secs(3), pending_client.next())
            .await
            .expect("revoked token client should close promptly");
        assert!(
            closed.is_none() || matches!(closed, Some(Err(_))),
            "expected stream termination after token deletion, got {closed:?}"
        );

        // 2) 已注册节点建立的中继连接，在节点被 revoke 后被主动踢下线
        let (token2, secret2) = store::create_token(&pool, None, now, now + 60_000)
            .await
            .unwrap();
        let node_key = SecretKey::generate();
        let node_pub = node_key.public();
        let store::Redeem::Joined(node_row) = store::redeem_token(
            &pool,
            &token2.id,
            &secret2,
            &node_pub.to_string(),
            "worker-1",
            false,
            now,
        )
        .await
        .unwrap() else {
            panic!("expected Joined");
        };
        let mut node_client = ClientBuilder::new(relay_url, node_key, resolver)
            .tls_client_config(tls_cfg)
            .connect()
            .await
            .unwrap();
        assert_eq!(relay.sessions.lock().unwrap().len(), 1);

        store::revoke_node(&pool, node_row.id, now + 10)
            .await
            .unwrap();
        assert!(relay.disconnect_endpoint(node_pub));
        let closed = tokio::time::timeout(Duration::from_secs(3), node_client.next())
            .await
            .expect("revoked node relay client should close promptly");
        assert!(
            closed.is_none() || matches!(closed, Some(Err(_))),
            "expected stream termination after node revocation, got {closed:?}"
        );

        relay.shutdown().await;
        pool.close().await;
    }
}
