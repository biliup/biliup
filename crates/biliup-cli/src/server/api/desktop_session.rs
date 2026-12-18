//! Per-launch local session bootstrap and Content-Security-Policy for the
//! embedded Tauri desktop server.
//!
//! The desktop shell runs `biliup-cli` in-process without password login so
//! desktop users keep a zero-login UX, while still isolating `/v1/*` (including
//! `HookStep::Run` commands, WebSocket log streams, and saved platform cookies)
//! from arbitrary browser tabs and other local processes on the host:
//!
//! 1. On launch, the desktop shell generates a 256-bit CSPRNG hex token in
//!    memory and passes it to [`crate::entry::serve_with_desktop_token`].
//! 2. Once the loopback listener is ready, the WebView navigates to
//!    `GET /__desktop_session?token=<token>`.
//! 3. The server verifies `<token>` in constant time, issues an `HttpOnly;
//!    SameSite=Strict; Path=/` cookie (`biliup_desktop_sid`) holding a
//!    domain-separated 256-bit session identifier, and replies `303 See Other`
//!    -> `/` with `Referrer-Policy: no-referrer` so the bootstrap token never
//!    persists in `window.location`, session history, or `Referer` headers.
//! 4. Every protected API and WebSocket route requires that `HttpOnly` cookie
//!    and returns `401 Unauthorized` without it.

use std::fmt::Write as _;
use std::sync::Arc;

use axum::extract::{Query, Request};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{Next, from_fn};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Router};
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::server::errors::AppError;

pub const DESKTOP_SESSION_PATH: &str = "/__desktop_session";
pub const DESKTOP_COOKIE_NAME: &str = "biliup_desktop_sid";

/// Content-Security-Policy shared by `tauri.conf.json` and HTTP responses in
/// desktop mode. Blocks remote script/style injection, `<object>`, `<base>`
/// hijacking, and `eval()`, while keeping Next.js static export hydration,
/// JASSUB WASM (`'wasm-unsafe-eval'`), inline styles, `blob:`/`data:` workers
/// & media, loopback API/WebSocket, Tauri IPC, and `http:`/`https:` cover
/// avatars & direct CDN live streams working.
pub const DESKTOP_CSP: &str = "default-src 'self' http://127.0.0.1:* http://tauri.localhost tauri://localhost; script-src 'self' 'unsafe-inline' 'wasm-unsafe-eval' http://127.0.0.1:* http://tauri.localhost tauri://localhost; style-src 'self' 'unsafe-inline' http://127.0.0.1:* http://tauri.localhost tauri://localhost; img-src 'self' data: blob: http://127.0.0.1:* https: http:; media-src 'self' data: blob: http://127.0.0.1:* https: http:; font-src 'self' data: blob: http://127.0.0.1:*; worker-src 'self' blob: data: http://127.0.0.1:*; connect-src 'self' data: blob: http://127.0.0.1:* ws://127.0.0.1:* ipc: http://ipc.localhost https://ipc.localhost https: http:; frame-src 'self' data: blob: http://127.0.0.1:*; object-src 'none'; base-uri 'self'";

const COOKIE_DOMAIN_TAG: &[u8] = b"biliup-desktop-cookie-v1:";

/// Generates a 256-bit (64 lowercase hex chars) cryptographically random token.
pub fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .expect("OS CSPRNG must be available to generate desktop session token");
    hex_encode(&bytes)
}

#[derive(Clone)]
pub struct DesktopSession {
    bootstrap_key: hmac::Key,
    token_tag: hmac::Tag,
    cookie_value: Arc<str>,
    cookie_key: hmac::Key,
    cookie_tag: hmac::Tag,
    secure_cookie: bool,
}

impl DesktopSession {
    pub fn new(token: &str, secure_cookie: bool) -> Result<Self, AppError> {
        if token.trim().is_empty() {
            return Err(AppError::Custom(
                "desktop session token must not be empty".into(),
            ));
        }
        let rng = SystemRandom::new();
        let mut keys = [0u8; 64];
        rng.fill(&mut keys)
            .expect("OS CSPRNG must be available for desktop session HMAC keys");
        let bootstrap_key = hmac::Key::new(hmac::HMAC_SHA256, &keys[..32]);
        let cookie_key = hmac::Key::new(hmac::HMAC_SHA256, &keys[32..]);

        let token_tag = hmac::sign(&bootstrap_key, token.as_bytes());
        let derived_cookie = hex_encode(&tagged_sha256(COOKIE_DOMAIN_TAG, token.as_bytes()));
        let cookie_tag = hmac::sign(&cookie_key, derived_cookie.as_bytes());
        Ok(Self {
            bootstrap_key,
            token_tag,
            cookie_value: Arc::from(derived_cookie),
            cookie_key,
            cookie_tag,
            secure_cookie,
        })
    }

    /// Verifies a bootstrap query token in constant time via HMAC-SHA256 tag
    /// comparison without leaking length or prefix timing information.
    pub fn verify_token(&self, candidate: &str) -> bool {
        if candidate.is_empty() {
            return false;
        }
        hmac::verify(
            &self.bootstrap_key,
            candidate.as_bytes(),
            self.token_tag.as_ref(),
        )
        .is_ok()
    }

    /// Verifies a `biliup_desktop_sid` cookie value in constant time.
    pub fn verify_cookie_value(&self, candidate: &str) -> bool {
        if candidate.is_empty() {
            return false;
        }
        hmac::verify(
            &self.cookie_key,
            candidate.as_bytes(),
            self.cookie_tag.as_ref(),
        )
        .is_ok()
    }

    pub fn verify_cookie_headers(&self, headers: &HeaderMap) -> bool {
        let mut matched = false;
        for header_value in headers.get_all(header::COOKIE) {
            let Ok(raw) = header_value.to_str() else {
                continue;
            };
            for pair in raw.split(';') {
                let Some((name, value)) = pair.trim().split_once('=') else {
                    continue;
                };
                if name.trim() == DESKTOP_COOKIE_NAME && self.verify_cookie_value(value.trim()) {
                    matched = true;
                }
            }
        }
        matched
    }

    fn set_cookie_header_value(&self) -> HeaderValue {
        let secure = if self.secure_cookie { "; Secure" } else { "" };
        let raw = format!(
            "{DESKTOP_COOKIE_NAME}={}; HttpOnly; SameSite=Strict; Path=/{secure}",
            self.cookie_value
        );
        HeaderValue::from_str(&raw).expect("derived hex cookie value is valid ASCII header")
    }
}

/// Wraps all protected routes in `app` with [`require_desktop_session`] and
/// mounts the unauthenticated `GET /__desktop_session` bootstrap exchange route.
pub fn protect(app: Router<()>, session: DesktopSession) -> Router<()> {
    app.route_layer(from_fn(require_desktop_session))
        .merge(bootstrap_router())
        .layer(Extension(session))
}

fn bootstrap_router() -> Router<()> {
    Router::new().route(DESKTOP_SESSION_PATH, get(bootstrap))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BootstrapQuery {
    token: Option<String>,
}

async fn bootstrap(
    Extension(session): Extension<DesktopSession>,
    query: Result<Query<BootstrapQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let Ok(Query(BootstrapQuery { token: Some(token) })) = query else {
        return unauthorized_no_store();
    };
    if !session.verify_token(&token) {
        return unauthorized_no_store();
    }
    (
        StatusCode::SEE_OTHER,
        [
            (header::LOCATION, HeaderValue::from_static("/")),
            (header::SET_COOKIE, session.set_cookie_header_value()),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            (
                header::REFERRER_POLICY,
                HeaderValue::from_static("no-referrer"),
            ),
        ],
    )
        .into_response()
}

pub async fn require_desktop_session(
    Extension(session): Extension<DesktopSession>,
    request: Request,
    next: Next,
) -> Response {
    if !session.verify_cookie_headers(request.headers()) {
        return unauthorized_no_store();
    }
    next.run(request).await
}

/// Attaches [`DESKTOP_CSP`] to HTTP responses in desktop mode unless an
/// endpoint already supplied a dedicated (typically stricter sandboxed) CSP.
pub async fn attach_desktop_csp(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    if response.status() != StatusCode::SWITCHING_PROTOCOLS
        && !response
            .headers()
            .contains_key(header::CONTENT_SECURITY_POLICY)
    {
        response.headers_mut().insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(DESKTOP_CSP),
        );
    }
    response
}

fn unauthorized_no_store() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
    )
        .into_response()
}

fn tagged_sha256(tag: &[u8], payload: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(tag);
    hasher.update(payload);
    hasher.finalize().into()
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::api::{access, web_users};
    use axum::body::Body;
    use axum::http::Request;
    use axum::routing::post;
    use tower::ServiceExt;

    fn test_desktop_app(session: DesktopSession) -> Router {
        let protected = Router::new()
            .route("/v1/status", get(|| async { StatusCode::OK }))
            .route("/v1/configuration", get(|| async { StatusCode::OK }))
            .route("/v1/streamers", post(|| async { StatusCode::OK }))
            .route("/v1/ws/logs", get(|| async { StatusCode::OK }))
            .route("/v1/ws/live-rates", get(|| async { StatusCode::OK }))
            .route(
                "/v1/sandboxed",
                get(|| async {
                    (
                        [(
                            header::CONTENT_SECURITY_POLICY,
                            "sandbox; default-src 'none'",
                        )],
                        "isolated",
                    )
                }),
            )
            .route_layer(from_fn(access::unrestricted))
            .merge(web_users::unrestricted_me_router());

        protect(protected, session)
            .merge(Router::new().route("/v1/shared/1/items", get(|| async { StatusCode::OK })))
            .fallback(get(|| async { "<html>ok</html>" }))
            .layer(from_fn(attach_desktop_csp))
    }

    #[test]
    fn generated_tokens_are_256_bit_hex_and_unique() {
        let first = generate_token();
        let second = generate_token();
        assert_eq!(first.len(), 64);
        assert_eq!(second.len(), 64);
        assert_ne!(first, second);
        assert!(
            first
                .chars()
                .all(|ch| ch.is_ascii_digit() || ('a'..='f').contains(&ch))
        );
    }

    #[test]
    fn empty_token_is_rejected() {
        assert!(DesktopSession::new("", false).is_err());
        assert!(DesktopSession::new("   ", false).is_err());
    }

    #[tokio::test]
    async fn protected_api_and_ws_require_desktop_cookie_while_public_routes_stay_open() {
        let token = generate_token();
        let session = DesktopSession::new(&token, false).unwrap();
        let app = test_desktop_app(session);

        for (method, uri) in [
            ("GET", "/v1/status"),
            ("GET", "/v1/configuration"),
            ("POST", "/v1/streamers"),
            ("GET", "/v1/me"),
            ("GET", "/v1/ws/logs"),
            ("GET", "/v1/ws/live-rates"),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {uri} without desktop cookie must return 401"
            );
        }

        // Raw bootstrap token must NOT be accepted directly as the session cookie.
        let raw_cookie_attempt = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/status")
                    .header(header::COOKIE, format!("{DESKTOP_COOKIE_NAME}={token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(raw_cookie_attempt.status(), StatusCode::UNAUTHORIZED);

        // Public shared route and static fallback remain reachable without the desktop cookie.
        let shared = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/shared/1/items")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(shared.status(), StatusCode::OK);

        let root = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(root.status(), StatusCode::OK);
        assert_eq!(root.headers()[header::CONTENT_SECURITY_POLICY], DESKTOP_CSP);
    }

    #[tokio::test]
    async fn invalid_bootstrap_tokens_are_rejected_without_setting_cookie() {
        let token = generate_token();
        let session = DesktopSession::new(&token, false).unwrap();
        let app = test_desktop_app(session);

        for uri in [
            "/__desktop_session",
            "/__desktop_session?token=",
            "/__desktop_session?token=invalid",
            "/__desktop_session?token=a&extra=1",
        ] {
            let response = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{uri}");
            assert!(
                !response.headers().contains_key(header::SET_COOKIE),
                "{uri}"
            );
        }
    }

    #[tokio::test]
    async fn valid_bootstrap_token_sets_httponly_strict_cookie_redirects_303_and_authorizes_api() {
        let token = generate_token();
        let session = DesktopSession::new(&token, false).unwrap();
        let app = test_desktop_app(session);

        let bootstrap = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("{DESKTOP_SESSION_PATH}?token={token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bootstrap.status(), StatusCode::SEE_OTHER);
        assert_eq!(bootstrap.headers()[header::LOCATION], "/");
        assert_eq!(bootstrap.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(bootstrap.headers()[header::REFERRER_POLICY], "no-referrer");

        let set_cookie = bootstrap.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_owned();
        assert!(set_cookie.starts_with(&format!("{DESKTOP_COOKIE_NAME}=")));
        assert!(set_cookie.contains("HttpOnly"));
        assert!(set_cookie.contains("SameSite=Strict"));
        assert!(set_cookie.contains("Path=/"));
        assert!(
            !set_cookie.contains(&token),
            "cookie must be derived, not raw token"
        );

        let cookie_pair = set_cookie.split(';').next().unwrap();

        for (method, uri) in [
            ("GET", "/v1/status"),
            ("GET", "/v1/configuration"),
            ("POST", "/v1/streamers"),
            ("GET", "/v1/me"),
            ("GET", "/v1/ws/logs"),
            ("GET", "/v1/ws/live-rates"),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .header(
                            header::COOKIE,
                            format!("biliup.sid=stale; {cookie_pair}; theme=dark"),
                        )
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "{method} {uri} with valid desktop cookie must succeed"
            );
        }

        // Existing endpoint-specific sandboxed CSP must not be overwritten.
        let sandboxed = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/sandboxed")
                    .header(header::COOKIE, cookie_pair)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sandboxed.status(), StatusCode::OK);
        assert_eq!(
            sandboxed.headers()[header::CONTENT_SECURITY_POLICY],
            "sandbox; default-src 'none'"
        );

        // Re-opening / re-bootstrapping in the same desktop launch stays idempotent.
        let reopen = app
            .oneshot(
                Request::builder()
                    .uri(format!("{DESKTOP_SESSION_PATH}?token={token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(reopen.status(), StatusCode::SEE_OTHER);
        assert_eq!(reopen.headers()[header::SET_COOKIE], set_cookie);
    }
}
