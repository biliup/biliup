use crate::server::infrastructure::users::{
    AuthOutcome, AuthSession, Backend, CreateUserError, Credentials, RegisterCredentials,
};
use axum::{
    Extension, Json, Router,
    extract::ConnectInfo,
    http::{HeaderMap, StatusCode, Uri, header, uri::Authority},
    response::IntoResponse,
    routing::{get, post},
};
use std::net::{IpAddr, SocketAddr};

const PROXY_HEADERS: &[&str] = &[
    "x-forwarded-for",
    "x-real-ip",
    "forwarded",
    "x-forwarded-host",
    "x-forwarded-proto",
    "cf-connecting-ip",
    "true-client-ip",
];

fn is_loopback_ip(ip: IpAddr) -> bool {
    ip.to_canonical().is_loopback()
}

pub(crate) fn is_loopback_host(raw_host: &str) -> bool {
    let raw_host = raw_host.trim();
    if raw_host.is_empty()
        || raw_host.contains('@')
        || raw_host.bytes().any(|byte| byte.is_ascii_whitespace())
    {
        return false;
    }
    if let Ok(ip) = raw_host.parse::<IpAddr>() {
        return is_loopback_ip(ip);
    }
    let Ok(authority) = raw_host.parse::<Authority>() else {
        return false;
    };
    let host = authority.host();
    if host.starts_with('[') || host.ends_with(']') {
        host.strip_prefix('[')
            .and_then(|value| value.strip_suffix(']'))
            .and_then(|value| value.parse::<IpAddr>().ok())
            .is_some_and(is_loopback_ip)
    } else {
        host.eq_ignore_ascii_case("localhost") || host.parse::<IpAddr>().is_ok_and(is_loopback_ip)
    }
}

fn is_loopback_url_header(raw_url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw_url.trim()) else {
        return false;
    };
    if parsed.scheme() == "tauri" {
        return parsed
            .host_str()
            .is_some_and(|host| host.eq_ignore_ascii_case("localhost"));
    }
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    if parsed
        .host_str()
        .is_some_and(|host| host.eq_ignore_ascii_case("tauri.localhost"))
    {
        return true;
    }
    let authority = &parsed[url::Position::BeforeHost..url::Position::AfterPort];
    is_loopback_host(authority)
}

pub(crate) fn request_requires_setup_token(
    backend: &Backend,
    peer: Option<SocketAddr>,
    uri: &Uri,
    headers: &HeaderMap,
) -> bool {
    if backend.setup_token_explicitly_configured() {
        return true;
    }
    if peer.is_some_and(|addr| !is_loopback_ip(addr.ip())) {
        return true;
    }
    if PROXY_HEADERS.iter().any(|name| headers.contains_key(*name)) {
        return true;
    }

    let mut host_headers = headers.get_all(header::HOST).iter();
    if let Some(first_host) = host_headers.next() {
        if host_headers.next().is_some() {
            return true;
        }
        let Ok(host_str) = first_host.to_str() else {
            return true;
        };
        if !is_loopback_host(host_str) {
            return true;
        }
    }

    if let Some(authority) = uri.authority()
        && !is_loopback_host(authority.as_str())
    {
        return true;
    }

    for header_name in [header::ORIGIN, header::REFERER] {
        for value in headers.get_all(header_name) {
            let Ok(raw) = value.to_str() else {
                return true;
            };
            if !is_loopback_url_header(raw) {
                return true;
            }
        }
    }

    false
}

pub fn router() -> Router<()> {
    Router::new()
        .route("/v1/users/login", post(post::login))
        .route("/v1/users/register", post(post::signup))
        .route("/v1/users/biliup", get(get::get_user))
        .route("/v1/logout", post(post::logout))
}

mod post {
    use super::*;
    use tracing::log::info;

    /// Handler for the "POST /v1/users/register" endpoint.
    pub async fn signup(
        mut auth_session: AuthSession,
        peer: Option<Extension<ConnectInfo<SocketAddr>>>,
        uri: Uri,
        headers: HeaderMap,
        Json(creds): Json<RegisterCredentials>,
    ) -> impl IntoResponse {
        // Disallow signing up when currently logged in.
        if auth_session.user.is_some() {
            return StatusCode::BAD_REQUEST.into_response();
        }

        let require_setup_token = request_requires_setup_token(
            &auth_session.backend,
            peer.map(|p| p.0.0),
            &uri,
            &headers,
        );

        let user = match auth_session
            .backend
            .register_admin(creds, require_setup_token)
            .await
        {
            Ok(user) => user,
            Err(CreateUserError::Invalid(reason)) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "message": reason })),
                )
                    .into_response();
            }
            Err(CreateUserError::InvalidSetupToken) => {
                return (
                    StatusCode::FORBIDDEN,
                    Json(serde_json::json!({
                        "message": "需要有效的一次性安装令牌（Setup Token），请查看服务端启动日志"
                    })),
                )
                    .into_response();
            }
            Err(CreateUserError::AlreadyExists) => {
                return (
                    StatusCode::CONFLICT,
                    Json(serde_json::json!({ "message": "管理员已初始化，不能重复注册" })),
                )
                    .into_response();
            }
            Err(CreateUserError::Database(error)) => {
                tracing::error!(error = ?error, "failed to initialize Web administrator");
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
            Err(CreateUserError::HashingTask(error)) => {
                tracing::error!(error = ?error, "Web administrator password hashing task failed");
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        };

        // Log the newly-created user in.
        if auth_session.login(&user).await.is_err() {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }

        StatusCode::OK.into_response()
    }

    pub async fn login(
        mut auth_session: AuthSession,
        peer: Option<axum::Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
        Json(creds): Json<Credentials>,
    ) -> impl IntoResponse {
        let client_ip =
            peer.map(|axum::Extension(axum::extract::ConnectInfo(addr))| addr.ip().to_canonical());
        let Some(_permit) = auth_session.backend.try_acquire_login_slot() else {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                [(axum::http::header::RETRY_AFTER, "1".to_string())],
                Json(serde_json::json!({ "message": "登录请求繁忙，请稍后再试" })),
            )
                .into_response();
        };

        info!("Web login attempt");
        let user = match auth_session
            .backend
            .authenticate_from_ip(creds, client_ip)
            .await
        {
            Ok(AuthOutcome::Authenticated(user)) => user,
            Ok(AuthOutcome::InvalidCredentials) => {
                info!("Invalid credentials");
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(serde_json::json!({ "message": "用户名或密码错误" })),
                )
                    .into_response();
            }
            Ok(AuthOutcome::RateLimited { retry_after }) => {
                let secs = retry_after.as_secs().max(1).to_string();
                return (
                    StatusCode::TOO_MANY_REQUESTS,
                    [(axum::http::header::RETRY_AFTER, secs)],
                    Json(serde_json::json!({ "message": "登录尝试过于频繁，请稍后再试" })),
                )
                    .into_response();
            }
            Err(error) => {
                tracing::error!(error = %error, "Web login failed");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({ "message": "登录服务暂时不可用，请稍后重试" })),
                )
                    .into_response();
            }
        };

        if auth_session.login(&user).await.is_err() {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "message": "登录服务暂时不可用，请稍后重试" })),
            )
                .into_response();
        }

        info!("Successfully logged in as {}", user.username);
        StatusCode::OK.into_response()
    }

    pub async fn logout(mut auth_session: AuthSession) -> impl IntoResponse {
        match auth_session.logout().await {
            Ok(_) => StatusCode::NO_CONTENT.into_response(),
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::router;
    use crate::server::infrastructure::connection_pool::ConnectionManager;
    use crate::server::infrastructure::users::Backend;
    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::extract::ConnectInfo;
    use axum::http::{Request, StatusCode, header};
    use axum_login::AuthManagerLayerBuilder;
    use serde_json::{Value, json};
    use std::net::SocketAddr;
    use tower::ServiceExt;
    use tower_sessions::SessionManagerLayer;
    use tower_sessions_sqlx_store::SqliteStore;

    async fn test_app(configured_token: Option<&str>) -> (tempfile::TempDir, Backend, Router) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .unwrap();
        let session_store = SqliteStore::new(pool.clone());
        session_store.migrate().await.unwrap();
        let backend = Backend::with_setup_token_env(pool, configured_token);
        let auth_layer = AuthManagerLayerBuilder::new(
            backend.clone(),
            SessionManagerLayer::new(session_store).with_secure(false),
        )
        .build();
        let app = router().layer(auth_layer);
        (dir, backend, app)
    }

    async fn send_json(
        app: &Router,
        method: &str,
        uri: &str,
        peer: Option<&str>,
        extra_headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> (StatusCode, Option<String>, Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        for (name, value) in extra_headers {
            builder = builder.header(*name, *value);
        }
        let mut request = match body {
            Some(payload) => builder
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
            None => builder.body(Body::empty()).unwrap(),
        };
        if let Some(peer) = peer {
            let addr: SocketAddr = peer.parse().unwrap();
            request.extensions_mut().insert(ConnectInfo(addr));
        }
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let set_cookie = response
            .headers()
            .get(header::SET_COOKIE)
            .map(|value| value.to_str().unwrap().to_string());
        let bytes = to_bytes(response.into_body(), 16 * 1024).await.unwrap();
        let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, set_cookie, json)
    }

    #[tokio::test]
    async fn invalid_login_is_an_explicit_error_not_a_followed_redirect() {
        let (_dir, _backend, app) = test_app(None).await;

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/users/login")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"username":"biliup","password":"wrong"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(response.headers().get(header::LOCATION).is_none());
    }

    #[tokio::test]
    async fn remote_and_docker_bridge_registration_require_setup_token_and_consume_it() {
        let (_dir, backend, app) = test_app(None).await;
        let setup_token = backend.current_setup_token().unwrap();

        // Docker bridge peer (172.17.0.1) even with `Host: localhost:19159` must require setup token.
        let (status, _, body) = send_json(
            &app,
            "GET",
            "/v1/users/biliup",
            Some("172.17.0.1:41234"),
            &[("host", "localhost:19159")],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["setup_token_required"], json!(true));

        // Missing token -> 403
        let (status, cookie, _) = send_json(
            &app,
            "POST",
            "/v1/users/register",
            Some("172.17.0.1:41234"),
            &[("host", "localhost:19159")],
            Some(json!({ "username": "biliup", "password": "strong-password" })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(cookie.is_none());

        // Wrong token from remote WAN peer -> 403
        let (status, cookie, _) = send_json(
            &app,
            "POST",
            "/v1/users/register",
            Some("203.0.113.25:51234"),
            &[("host", "203.0.113.25:19159")],
            Some(json!({
                "username": "biliup",
                "password": "strong-password",
                "setup_token": "invalid-token"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(cookie.is_none());

        // Valid token succeeds, logs in, and consumes the setup token.
        let (status, cookie, _) = send_json(
            &app,
            "POST",
            "/v1/users/register",
            Some("203.0.113.25:51234"),
            &[("host", "203.0.113.25:19159")],
            Some(json!({
                "username": "biliup",
                "password": "strong-password",
                "setup_token": setup_token
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(cookie.is_some());
        assert!(backend.current_setup_token().is_none());

        let (status, _, _) = send_json(
            &app,
            "GET",
            "/v1/users/biliup",
            Some("203.0.113.25:51234"),
            &[],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // Second registration attempt returns 409 Conflict; even if DB users were cleared,
        // the consumed setup token cannot be replayed (403 Forbidden).
        let (status, _, _) = send_json(
            &app,
            "POST",
            "/v1/users/register",
            Some("203.0.113.25:51234"),
            &[],
            Some(json!({
                "username": "attacker",
                "password": "strong-password",
                "setup_token": setup_token
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        sqlx::query("DELETE FROM web_users")
            .execute(backend.pool())
            .await
            .unwrap();
        let (status, _, _) = send_json(
            &app,
            "POST",
            "/v1/users/register",
            Some("203.0.113.25:51234"),
            &[],
            Some(json!({
                "username": "attacker",
                "password": "strong-password",
                "setup_token": setup_token
            })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn proxied_and_non_loopback_host_requests_require_setup_token_even_from_loopback_peer() {
        let (_dir, backend, app) = test_app(None).await;
        let setup_token = backend.current_setup_token().unwrap();

        let cases: &[&[(&str, &str)]] = &[
            &[
                ("host", "127.0.0.1:19159"),
                ("x-forwarded-for", "198.51.100.8"),
            ],
            &[("host", "127.0.0.1:19159"), ("x-real-ip", "198.51.100.8")],
            &[
                ("host", "127.0.0.1:19159"),
                ("forwarded", "for=198.51.100.8;proto=https"),
            ],
            &[("host", "biliup.example.com")],
            &[("host", "rebind.attacker.example:19159")],
            &[("host", "0.0.0.0:19159")],
            &[
                ("host", "127.0.0.1:19159"),
                ("origin", "https://evil.example"),
            ],
        ];

        for headers in cases {
            let (status, _, body) = send_json(
                &app,
                "GET",
                "/v1/users/biliup",
                Some("127.0.0.1:50000"),
                headers,
                None,
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "headers={headers:?}");
            assert_eq!(
                body["setup_token_required"],
                json!(true),
                "headers={headers:?}"
            );

            let (status, _, _) = send_json(
                &app,
                "POST",
                "/v1/users/register",
                Some("127.0.0.1:50000"),
                headers,
                Some(json!({ "username": "biliup", "password": "strong-password" })),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "headers={headers:?}");
        }

        // Providing the valid setup token behind reverse proxy succeeds.
        let (status, cookie, _) = send_json(
            &app,
            "POST",
            "/v1/users/register",
            Some("127.0.0.1:50000"),
            &[
                ("host", "biliup.example.com"),
                ("x-forwarded-for", "198.51.100.8"),
            ],
            Some(json!({
                "username": "biliup",
                "password": "strong-password",
                "setup_token": setup_token
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(cookie.is_some());
    }

    #[tokio::test]
    async fn explicit_env_token_is_required_even_on_pure_loopback() {
        let (_dir, _backend, app) = test_app(Some("custom-env-setup-token")).await;

        let (status, _, body) = send_json(
            &app,
            "GET",
            "/v1/users/biliup",
            Some("127.0.0.1:50000"),
            &[("host", "127.0.0.1:19159")],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["setup_token_required"], json!(true));

        let (status, _, _) = send_json(
            &app,
            "POST",
            "/v1/users/register",
            Some("127.0.0.1:50000"),
            &[("host", "127.0.0.1:19159")],
            Some(json!({ "username": "biliup", "password": "strong-password" })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, cookie, _) = send_json(
            &app,
            "POST",
            "/v1/users/register",
            Some("127.0.0.1:50000"),
            &[("host", "127.0.0.1:19159")],
            Some(json!({
                "username": "biliup",
                "password": "strong-password",
                "setup_token": "custom-env-setup-token"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(cookie.is_some());
    }

    #[tokio::test]
    async fn pure_loopback_registration_succeeds_without_setup_token_when_env_unset() {
        for (peer, headers) in [
            (
                Some("127.0.0.1:50000"),
                vec![
                    ("host", "127.0.0.1:19159"),
                    ("origin", "http://127.0.0.1:19159"),
                ],
            ),
            (
                Some("[::1]:50000"),
                vec![("host", "[::1]:19159"), ("origin", "http://[::1]:19159")],
            ),
            (
                Some("[::ffff:127.0.0.1]:50000"),
                vec![
                    ("host", "localhost:19159"),
                    ("origin", "http://localhost:19159"),
                ],
            ),
            (None, vec![]),
        ] {
            let (_dir, backend, app) = test_app(None).await;
            let (status, _, body) =
                send_json(&app, "GET", "/v1/users/biliup", peer, &headers, None).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "peer={peer:?}");
            assert_eq!(body["setup_token_required"], json!(false), "peer={peer:?}");

            let (status, cookie, _) = send_json(
                &app,
                "POST",
                "/v1/users/register",
                peer,
                &headers,
                Some(json!({ "username": "biliup", "password": "strong-password" })),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "peer={peer:?}");
            assert!(cookie.is_some(), "peer={peer:?}");
            assert!(backend.current_setup_token().is_none(), "peer={peer:?}");
        }
    }

    async fn make_auth_app() -> (tempfile::TempDir, Backend, axum::Router) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .unwrap();
        let session_store = SqliteStore::new(pool.clone());
        session_store.migrate().await.unwrap();
        let backend = Backend::with_setup_token_env(pool, None);
        let auth_layer = AuthManagerLayerBuilder::new(
            backend.clone(),
            SessionManagerLayer::new(session_store).with_secure(false),
        )
        .build();
        let app = router()
            .merge(crate::server::api::web_users::me_router())
            .layer(auth_layer);
        (dir, backend, app)
    }

    #[tokio::test]
    async fn login_rate_limits_attacker_ip_without_blocking_legitimate_admin_ip() {
        use axum::extract::ConnectInfo;
        use std::net::SocketAddr;

        let (_dir, _backend, app) = make_auth_app().await;
        let register = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/users/register")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"username":"biliup","password":"admin-password"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(register.status(), StatusCode::OK);

        let attacker: SocketAddr = "203.0.113.21:40000".parse().unwrap();
        let admin: SocketAddr = "198.51.100.8:50000".parse().unwrap();

        for _ in 0..5 {
            let mut req = Request::builder()
                .method("POST")
                .uri("/v1/users/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"username":"biliup","password":"wrong"}"#))
                .unwrap();
            req.extensions_mut().insert(ConnectInfo(attacker));
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }

        let mut sixth = Request::builder()
            .method("POST")
            .uri("/v1/users/login")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"username":"biliup","password":"admin-password"}"#,
            ))
            .unwrap();
        sixth.extensions_mut().insert(ConnectInfo(attacker));
        let limited = app.clone().oneshot(sixth).await.unwrap();
        assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(limited.headers().contains_key(header::RETRY_AFTER));

        let mut admin_req = Request::builder()
            .method("POST")
            .uri("/v1/users/login")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"username":"biliup","password":"admin-password"}"#,
            ))
            .unwrap();
        admin_req.extensions_mut().insert(ConnectInfo(admin));
        let ok = app.clone().oneshot(admin_req).await.unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn login_concurrency_semaphore_sheds_excess_requests() {
        let (_dir, backend, app) = make_auth_app().await;
        let mut held = Vec::new();
        while let Some(permit) = backend.try_acquire_login_slot() {
            held.push(permit);
        }

        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/users/login")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"username":"biliup","password":"wrong"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        drop(held);
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn get_logout_is_removed_and_post_logout_destroys_session() {
        let (_dir, _backend, app) = make_auth_app().await;
        let register = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/users/register")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"username":"biliup","password":"admin-password"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(register.status(), StatusCode::OK);
        let cookie = register
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();

        // 顶层 GET 导航或 <img> 请求不能销毁会话
        let get_logout = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/logout")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_logout.status(), StatusCode::METHOD_NOT_ALLOWED);

        let still_logged_in = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/me")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(still_logged_in.status(), StatusCode::OK);

        let post_logout = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/logout")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(post_logout.status(), StatusCode::NO_CONTENT);

        let after_post_logout = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/me")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(after_post_logout.status(), StatusCode::UNAUTHORIZED);
    }
}

mod get {
    use super::*;

    use tracing::error;

    pub async fn get_user(
        auth_session: AuthSession,
        peer: Option<Extension<ConnectInfo<SocketAddr>>>,
        uri: Uri,
        headers: HeaderMap,
    ) -> impl IntoResponse {
        match auth_session.backend.exists().await {
            Ok(true) => StatusCode::OK.into_response(),
            Ok(false) => {
                let setup_token_required = request_requires_setup_token(
                    &auth_session.backend,
                    peer.map(|p| p.0.0),
                    &uri,
                    &headers,
                );
                (
                    StatusCode::NOT_FOUND,
                    Json(serde_json::json!({
                        "setup_token_required": setup_token_required,
                    })),
                )
                    .into_response()
            }
            Err(e) => {
                error!(error = ?e, "Error checking existing Web users");
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            }
        }
    }
}
