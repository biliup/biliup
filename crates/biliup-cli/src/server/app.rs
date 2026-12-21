use axum::http;

use crate::server;
use crate::server::api::spa::static_handler;
use crate::server::api::ws::ws_logs;
use crate::server::api::{access, auth, web_users};
use crate::server::errors::{AppError, AppResult};
use crate::server::fleet::Fleet;
use crate::server::infrastructure::service_register::ServiceRegister;
use crate::server::infrastructure::users::Backend;
use axum::Extension;
use axum::Json;
use axum::extract::Request;
use axum::http::{HeaderValue, StatusCode};
use axum::middleware::{Next, from_fn};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum_login::AuthManagerLayerBuilder;
use error_stack::ResultExt;
use futures::future::BoxFuture;
use time::Duration;
use tokio::net::TcpListener;
use tokio::signal;
use tokio::task::AbortHandle;
use tower_http::cors::CorsLayer;
use tower_sessions::{ExpiredDeletion, Expiry, SessionManagerLayer};
use tower_sessions_sqlx_store::SqliteStore;
use tracing::{error, info};

/// 应用程序控制器，负责启动和管理Web服务器
pub struct ApplicationController;

impl ApplicationController {
    /// 启动Web服务器
    pub async fn serve(
        listener: TcpListener,
        enable_login_guard: bool,
        secure_session_cookie: bool,
        service_register: ServiceRegister,
        fleet: Fleet,
        shutdown: Option<BoxFuture<'static, ()>>,
    ) -> AppResult<()> {
        Self::serve_with_desktop_session(
            listener,
            enable_login_guard,
            secure_session_cookie,
            service_register,
            fleet,
            shutdown,
            None,
        )
        .await
    }

    /// 启动Web服务器（可选启用桌面端每进程本地会话令牌鉴权与 CSP）
    pub async fn serve_with_desktop_session(
        listener: TcpListener,
        enable_login_guard: bool,
        secure_session_cookie: bool,
        service_register: ServiceRegister,
        fleet: Fleet,
        shutdown: Option<BoxFuture<'static, ()>>,
        desktop_session: Option<server::api::desktop_session::DesktopSession>,
    ) -> AppResult<()> {
        // 会话层配置
        // 使用 tower-sessions 建立会话层，将会话作为请求扩展提供
        let session_store = SqliteStore::new(service_register.pool.clone());
        session_store
            .migrate()
            .await
            .change_context(AppError::Unknown)?;

        service_register.douyu_keeper.start();

        // 启动定期清理过期会话的任务
        let deletion_task = tokio::task::spawn(
            session_store
                .clone()
                .continuously_delete_expired(tokio::time::Duration::from_secs(60)),
        );

        // 生成用于签名会话cookie的加密密钥
        // let key = Key::generate();

        // 配置会话管理层
        let session_layer = SessionManagerLayer::new(session_store)
            // The server itself only speaks plain HTTP, and browsers refuse to
            // store `Secure` cookies delivered over insecure remote origins, so
            // a forced `Secure` attribute on non-loopback binds silently broke
            // every direct-HTTP login. Default to a non-`Secure` cookie and let
            // deployments behind an HTTPS reverse proxy opt in explicitly via
            // `--secure-session-cookie`.
            .with_secure(secure_session_cookie)
            .with_name("biliup.sid")
            .with_expiry(Expiry::OnInactivity(Duration::days(7)));
        // .with_signed(key);

        // 认证服务配置
        // 将会话层与后端结合，建立认证服务，将认证会话作为请求扩展提供
        let backend = Backend::new(service_register.pool.clone());
        if enable_login_guard {
            backend
                .announce_setup_token_if_uninitialized()
                .await
                .change_context(AppError::Unknown)?;
        }
        let auth_layer = AuthManagerLayerBuilder::new(backend, session_layer).build();

        // 构建应用程序路由
        // 是否启用登录保护
        let mut protected_routes =
            server::router::router(service_register.clone()).route("/v1/ws/logs", get(ws_logs));
        if let Some(fleet_routes) = fleet.router() {
            protected_routes = protected_routes.merge(fleet_routes);
        }
        protected_routes = fleet.guard(protected_routes);
        let allow_dev_cors = dev_cors_enabled();
        let mut app =
            with_optional_auth_and_dev_cors(protected_routes, enable_login_guard, allow_dev_cors);
        if let Some(session) = desktop_session.clone() {
            app = server::api::desktop_session::protect(app, session);
        }
        if enable_login_guard {
            let key = server::api::replay_share::ShareKey::load(&service_register.pool)
                .await
                .change_context(AppError::Unknown)?;
            app = app
                .merge(server::api::replay_share::public(
                    service_register.pool.clone(),
                    secure_session_cookie,
                ))
                .layer(Extension(key));
        }
        app = app.layer(Extension(fleet.capability())).layer(auth_layer); // 添加认证层
        if allow_dev_cors {
            app = app.layer(development_cors());
        }
        app = app.fallback(static_handler); // 静态文件处理回退
        if !enable_login_guard {
            app = app.layer(from_fn(move |request, next| {
                enforce_loopback_request_with(request, next, allow_dev_cors)
            }));
        }
        if desktop_session.is_some() {
            app = app.layer(from_fn(server::api::desktop_session::attach_desktop_csp));
        }

        // 启动HTTP服务器
        let addr = listener.local_addr().change_context(AppError::Unknown)?;
        info!("routes initialized, listening on {}", addr);

        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown_signal(
            deletion_task.abort_handle(),
            service_register,
            fleet,
            shutdown,
        ))
        .await
        .change_context(AppError::Unknown)
        .attach("error while starting API server")?;

        // 等待会话清理任务完成
        match deletion_task.await {
            Ok(Ok(())) => { /* 正常完成 */ }
            Ok(Err(e)) => {
                // 真正业务错误
                return Err(e).change_context(AppError::Unknown);
            }
            Err(join_err) if join_err.is_cancelled() => {
                info!("Deletion task cancelled on shutdown");
            }
            Err(join_err) if join_err.is_panic() => {
                error!("Deletion task panicked: {join_err}");
                return Err(AppError::Unknown.into());
            }
            Err(join_err) => {
                error!("Join error: {join_err}");
                return Err(AppError::Unknown.into());
            }
        }

        Ok(())
    }
}

/// 是否启用本地开发前端（`:3000`）跨域白名单：仅在 Debug 构建或显式设置 `BILIUP_DEV_CORS` 时开启。
pub(crate) fn dev_cors_enabled() -> bool {
    dev_cors_enabled_with(
        cfg!(debug_assertions),
        std::env::var_os("BILIUP_DEV_CORS").as_deref(),
    )
}

fn dev_cors_enabled_with(debug_assertions: bool, env_var: Option<&std::ffi::OsStr>) -> bool {
    debug_assertions || env_var.is_some()
}

/// 开发前端与后端不同源时仍需保存并发送会话 Cookie。
/// 带凭据的 CORS 不能使用通配 origin、methods 或 headers。
/// 生产构建默认关闭，除非显式设置 `BILIUP_DEV_CORS`。
fn development_cors() -> CorsLayer {
    development_cors_with(dev_cors_enabled())
}

fn development_cors_with(enabled: bool) -> CorsLayer {
    if !enabled {
        return CorsLayer::new();
    }
    CorsLayer::new()
        .allow_headers([http::header::CONTENT_TYPE])
        .expose_headers([
            http::HeaderName::from_static("x-dvr-start-ms"),
            http::HeaderName::from_static("x-dvr-segment-id"),
            http::HeaderName::from_static("x-biliup-full"),
            http::HeaderName::from_static("x-biliup-filmstrip-layout"),
            http::HeaderName::from_static("x-editor-frame"),
        ])
        .allow_origin(["http://localhost:3000".parse::<HeaderValue>().unwrap()])
        .allow_credentials(true)
        .allow_methods([
            http::Method::GET,
            http::Method::POST,
            http::Method::PUT,
            http::Method::PATCH,
            http::Method::DELETE,
            http::Method::HEAD,
            http::Method::OPTIONS,
        ])
}

pub(crate) fn is_loopback_ip(ip: std::net::IpAddr) -> bool {
    ip.to_canonical().is_loopback()
}

pub(crate) fn parse_valid_host_authority(raw: &str) -> Option<http::uri::Authority> {
    if raw.is_empty() || raw != raw.trim() || raw.contains('@') || raw.ends_with(':') {
        return None;
    }
    let authority = raw.parse::<http::uri::Authority>().ok()?;
    if authority.port().is_some() && authority.port_u16().is_none() {
        return None;
    }
    Some(authority)
}

/// 解析严格的 `Origin` 头（无空白、无尾斜杠、无凭据/查询/锚点/非根路径）。
pub(crate) fn parse_strict_origin(raw: &str) -> Option<url::Url> {
    if raw.is_empty() || raw != raw.trim() || raw.ends_with('/') {
        return None;
    }
    let origin = url::Url::parse(raw).ok()?;
    if !origin.username().is_empty()
        || origin.password().is_some()
        || !matches!(origin.path(), "" | "/")
        || origin.query().is_some()
        || origin.fragment().is_some()
    {
        return None;
    }
    Some(origin)
}

/// 校验已解析的 `Origin` URL 与 `Host` authority 是否同主机同端口。
pub(crate) fn origin_matches_authority(origin: &url::Url, authority: &http::uri::Authority) -> bool {
    origin
        .host_str()
        .is_some_and(|oh| oh.eq_ignore_ascii_case(authority.host()))
        && match authority.port_u16() {
            Some(port) => origin.port_or_known_default() == Some(port),
            None => authority.port().is_none() && origin.port().is_none(),
        }
}

/// 校验 `Host` 头或 URI authority 是否为本机环回主机（`127.0.0.1`、`localhost`、`::1`、`[::1]`）。
pub(crate) fn is_loopback_host(raw: &str) -> bool {
    if raw.eq_ignore_ascii_case("::1") {
        return true;
    }
    let Some(authority) = parse_valid_host_authority(raw) else {
        return false;
    };
    let host = authority.host();
    if host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" {
        return true;
    }
    host.strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .and_then(|inner| inner.parse::<std::net::Ipv6Addr>().ok())
        .is_some_and(|ip| ip.is_loopback())
}

/// 校验是否为 Tauri 桌面端 WebView 内置源（`tauri://localhost`、`http(s)://tauri.localhost`）。
pub(crate) fn is_tauri_webview_origin(origin: &url::Url) -> bool {
    if origin.port().is_some() {
        return false;
    }
    match (origin.scheme(), origin.host_str()) {
        ("tauri", Some(host)) => host.eq_ignore_ascii_case("localhost"),
        ("http" | "https", Some(host)) => host.eq_ignore_ascii_case("tauri.localhost"),
        _ => false,
    }
}

/// 免密模式下校验 `Origin` 头：仅允许本机环回源或 Tauri WebView 源，且 `:3000` 受开发态 CORS 开关门控。
pub(crate) fn is_loopback_or_tauri_origin(raw: &str, allow_dev_cors: bool) -> bool {
    let Some(origin) = parse_strict_origin(raw) else {
        return false;
    };
    if is_tauri_webview_origin(&origin) {
        return true;
    }
    if !matches!(origin.scheme(), "http" | "https") {
        return false;
    }
    let is_loopback = match origin.host() {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(v4)) => v4 == std::net::Ipv4Addr::LOCALHOST,
        Some(url::Host::Ipv6(v6)) => v6.is_loopback(),
        None => false,
    };
    if !is_loopback {
        return false;
    }
    if origin.port() == Some(3000) && !allow_dev_cors {
        return false;
    }
    true
}

fn loopback_host_allowed(request: &Request) -> bool {
    if let Some(authority) = request.uri().authority()
        && !is_loopback_host(authority.as_str())
    {
        return false;
    }
    let mut hosts = request.headers().get_all(http::header::HOST).iter();
    if let Some(first_host) = hosts.next() {
        if hosts.next().is_some() {
            return false;
        }
        let Ok(host_str) = first_host.to_str() else {
            return false;
        };
        if !is_loopback_host(host_str) {
            return false;
        }
    }
    true
}

fn loopback_origin_allowed(headers: &http::HeaderMap, allow_dev_cors: bool) -> bool {
    let mut origins = headers.get_all(http::header::ORIGIN).iter();
    if let Some(first_origin) = origins.next() {
        if origins.next().is_some() {
            return false;
        }
        let Ok(origin_str) = first_origin.to_str() else {
            return false;
        };
        if !is_loopback_or_tauri_origin(origin_str, allow_dev_cors) {
            return false;
        }
    }
    true
}

async fn enforce_loopback_request_with(
    request: Request,
    next: Next,
    allow_dev_cors: bool,
) -> Response {
    if !loopback_host_allowed(&request) {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({ "message": "免密模式仅允许本机环回 Host 访问" })),
        )
            .into_response();
    }
    if !loopback_origin_allowed(request.headers(), allow_dev_cors) {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({ "message": "免密模式拒绝不受信任的跨源请求" })),
        )
            .into_response();
    }
    next.run(request).await
}

/// 业务路由统一挂访问控制层：`--auth` 开启时校验登录与权限点（默认拒绝），
/// 关闭时视为超管并强制校验环回 `Host`/`Origin`。登录相关接口与 `/v1/me*` 在这层之外。
#[cfg_attr(not(test), allow(dead_code))]
fn with_optional_auth(app: axum::Router<()>, enable_login_guard: bool) -> axum::Router<()> {
    with_optional_auth_and_dev_cors(app, enable_login_guard, dev_cors_enabled())
}

fn with_optional_auth_and_dev_cors(
    app: axum::Router<()>,
    enable_login_guard: bool,
    allow_dev_cors: bool,
) -> axum::Router<()> {
    if enable_login_guard {
        app.merge(web_users::admin_router())
            .route_layer(from_fn(access::require_permission))
            .merge(web_users::me_router())
            .merge(auth::router())
    } else {
        app.route_layer(from_fn(access::unrestricted))
            .merge(web_users::unrestricted_me_router())
            .layer(from_fn(move |request, next| {
                enforce_loopback_request_with(request, next, allow_dev_cors)
            }))
    }
}

/// 优雅关闭信号处理
async fn shutdown_signal(
    deletion_task_abort_handle: AbortHandle,
    service_register: ServiceRegister,
    fleet: Fleet,
    shutdown: Option<BoxFuture<'static, ()>>,
) {
    match shutdown {
        Some(shutdown) => shutdown.await,
        None => os_shutdown_signal().await,
    }
    deletion_task_abort_handle.abort();
    fleet.shutdown().await;
    service_register.cleanup().await;
}

async fn os_shutdown_signal() {
    // 监听Ctrl+C信号
    let ctrl_c = async {
        signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    // Unix系统下监听SIGTERM信号
    #[cfg(unix)]
    let terminate = async {
        signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("failed to install signal handler")
            .recv()
            .await;
    };

    // 非Unix系统下使用pending future
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    // 等待任一信号触发
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

#[cfg(test)]
mod tests {
    use super::{
        dev_cors_enabled_with, development_cors_with, with_optional_auth,
        with_optional_auth_and_dev_cors,
    };
    use crate::server::api::auth;
    use crate::server::infrastructure::connection_pool::ConnectionManager;
    use crate::server::infrastructure::users::Backend;
    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use axum::routing::{get, post};
    use axum_login::AuthManagerLayerBuilder;
    use tower::ServiceExt;
    use tower_sessions::SessionManagerLayer;
    use tower_sessions_sqlx_store::SqliteStore;

    #[tokio::test]
    async fn development_cors_allows_credentialed_login_preflight() {
        let app = Router::new()
            .route("/v1/users/login", post(|| async { StatusCode::OK }))
            .layer(development_cors_with(true));
        let response = app
            .oneshot(
                Request::builder()
                    .method("OPTIONS")
                    .uri("/v1/users/login")
                    .header(header::ORIGIN, "http://localhost:3000")
                    .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
                    .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "content-type")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let headers = response.headers();
        assert_eq!(
            headers[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "http://localhost:3000"
        );
        assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_CREDENTIALS], "true");
        assert_eq!(
            headers[header::ACCESS_CONTROL_ALLOW_HEADERS],
            "content-type"
        );
        assert!(
            headers[header::ACCESS_CONTROL_ALLOW_METHODS]
                .to_str()
                .unwrap()
                .split(',')
                .any(|method| method == "POST")
        );
    }

    #[tokio::test]
    async fn development_cors_allows_session_cookie_only_for_development_origin() {
        let app = Router::new()
            .route(
                "/v1/users/login",
                post(|| async {
                    [(
                        header::SET_COOKIE,
                        "biliup.sid=test; HttpOnly; SameSite=Lax",
                    )]
                }),
            )
            .layer(development_cors_with(true));
        for origin in ["http://localhost:3000", "https://other.example"] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/v1/users/login")
                        .header(header::ORIGIN, origin)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.headers()[header::SET_COOKIE],
                "biliup.sid=test; HttpOnly; SameSite=Lax"
            );
            if origin == "http://localhost:3000" {
                assert_eq!(
                    response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
                    origin
                );
                assert_eq!(
                    response.headers()[header::ACCESS_CONTROL_ALLOW_CREDENTIALS],
                    "true"
                );
            } else {
                assert!(
                    !response
                        .headers()
                        .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                );
            }
        }
    }

    async fn request_log_route(enable_login_guard: bool) -> StatusCode {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .unwrap();
        let session_store = SqliteStore::new(pool.clone());
        session_store.migrate().await.unwrap();
        let auth_layer = AuthManagerLayerBuilder::new(
            Backend::new(pool),
            SessionManagerLayer::new(session_store).with_secure(false),
        )
        .build();
        let protected = Router::new().route("/v1/ws/logs", get(|| async { StatusCode::OK }));
        let app = with_optional_auth(protected, enable_login_guard).layer(auth_layer);

        app.oneshot(
            Request::builder()
                .uri("/v1/ws/logs")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
    }

    #[tokio::test]
    async fn log_websocket_route_is_protected_when_auth_is_enabled() {
        assert_eq!(request_log_route(true).await, StatusCode::UNAUTHORIZED);
        assert_eq!(request_log_route(false).await, StatusCode::OK);
    }

    /// Issues a real login-session `Set-Cookie` through the register endpoint
    /// and returns the raw header value.
    async fn session_set_cookie_header(secure_session_cookie: bool) -> String {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .unwrap();
        let session_store = SqliteStore::new(pool.clone());
        session_store.migrate().await.unwrap();
        let auth_layer = AuthManagerLayerBuilder::new(
            Backend::new(pool),
            SessionManagerLayer::new(session_store).with_secure(secure_session_cookie),
        )
        .build();
        let app = auth::router().layer(auth_layer);

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/users/register")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"username":"biliup","password":"test-password"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        response
            .headers()
            .get(header::SET_COOKIE)
            .expect("login must establish a session cookie")
            .to_str()
            .unwrap()
            .to_string()
    }

    #[tokio::test]
    async fn development_cors_is_gated_behind_debug_or_env_var() {
        assert!(!dev_cors_enabled_with(false, None));
        assert!(dev_cors_enabled_with(
            false,
            Some(std::ffi::OsStr::new("1"))
        ));
        assert!(dev_cors_enabled_with(true, None));

        let app = Router::new()
            .route("/v1/users/login", post(|| async { StatusCode::OK }))
            .layer(development_cors_with(false));

        let preflight = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("OPTIONS")
                    .uri("/v1/users/login")
                    .header(header::ORIGIN, "http://localhost:3000")
                    .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
                    .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "content-type")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(
            !preflight
                .headers()
                .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        );
        assert!(
            !preflight
                .headers()
                .contains_key(header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
        );

        let post_resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/users/login")
                    .header(header::ORIGIN, "http://localhost:3000")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(post_resp.status(), StatusCode::OK);
        assert!(
            !post_resp
                .headers()
                .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        );
        assert!(
            !post_resp
                .headers()
                .contains_key(header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
        );
    }

    #[tokio::test]
    async fn unauthenticated_mode_rejects_dns_rebound_hosts_and_allows_loopback() {
        let protected = Router::new()
            .route("/v1/streamers", post(|| async { StatusCode::OK }))
            .route("/v1/configuration", get(|| async { StatusCode::OK }));
        let app = with_optional_auth_and_dev_cors(protected, false, false);

        for bad_host in [
            "rebind.attacker.com:19159",
            "rebind.attacker.com",
            "localhost.attacker.com:19159",
            "127.0.0.1.attacker.com:19159",
            "127.0.0.2:19159",
            "[::ffff:127.0.0.1]:19159",
            "evil@localhost:19159",
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri("/v1/configuration")
                        .header(header::HOST, bad_host)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "host={bad_host}");
        }

        // Non-loopback URI authority (e.g. HTTP/2 :authority) must also be rejected.
        let uri_rebind = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("http://rebind.attacker.com:19159/v1/me")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(uri_rebind.status(), StatusCode::FORBIDDEN);

        for good_host in [
            "127.0.0.1:19159",
            "127.0.0.1",
            "localhost:19159",
            "LOCALHOST",
            "[::1]:19159",
            "[::1]",
            "::1",
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/v1/streamers")
                        .header(header::HOST, good_host)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "host={good_host}");
        }
    }

    #[tokio::test]
    async fn unauthenticated_mode_validates_origin_and_gates_port_3000_on_dev_cors() {
        let make_app = |allow_dev_cors: bool| {
            let protected = Router::new().route("/v1/streamers", post(|| async { StatusCode::OK }));
            with_optional_auth_and_dev_cors(protected, false, allow_dev_cors)
        };
        let prod_app = make_app(false);
        let dev_app = make_app(true);

        for bad_origin in [
            "https://evil.com",
            "http://rebind.attacker.com:19159",
            "null",
            "http://evil.tauri.localhost",
            "tauri://evil.com",
            "http://127.0.0.1:19159/extra-path",
        ] {
            let resp = prod_app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/v1/streamers")
                        .header(header::HOST, "127.0.0.1:19159")
                        .header(header::ORIGIN, bad_origin)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "origin={bad_origin}");
        }

        for good_origin in [
            "http://127.0.0.1:19159",
            "https://127.0.0.1",
            "http://localhost:19159",
            "https://localhost",
            "http://[::1]:19159",
            "tauri://localhost",
            "http://tauri.localhost",
            "https://tauri.localhost",
        ] {
            let resp = prod_app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/v1/streamers")
                        .header(header::HOST, "127.0.0.1:19159")
                        .header(header::ORIGIN, good_origin)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "origin={good_origin}");
        }

        for dev_origin in [
            "http://localhost:3000",
            "http://127.0.0.1:3000",
            "http://[::1]:3000",
        ] {
            let prod_resp = prod_app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/v1/streamers")
                        .header(header::HOST, "127.0.0.1:19159")
                        .header(header::ORIGIN, dev_origin)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                prod_resp.status(),
                StatusCode::FORBIDDEN,
                "release must reject {dev_origin}"
            );

            let dev_resp = dev_app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/v1/streamers")
                        .header(header::HOST, "127.0.0.1:19159")
                        .header(header::ORIGIN, dev_origin)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                dev_resp.status(),
                StatusCode::OK,
                "dev cors must allow {dev_origin}"
            );
        }
    }

    /// Direct HTTP access (the default deployment) must not mark the session
    /// cookie `Secure`, otherwise browsers on remote non-HTTPS origins drop it
    /// and every login silently bounces back to the login page.
    #[tokio::test]
    async fn session_cookie_secure_attribute_follows_configuration() {
        assert!(
            !session_set_cookie_header(false).await.contains("Secure"),
            "default session cookie must work over plain HTTP"
        );
        assert!(
            session_set_cookie_header(true).await.contains("Secure"),
            "--secure-session-cookie must mark the cookie Secure"
        );
    }
}
