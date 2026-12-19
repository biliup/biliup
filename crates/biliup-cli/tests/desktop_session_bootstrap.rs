//! End-to-end TCP test for `entry::serve_with_desktop_token`, exercising the
//! per-launch desktop session bootstrap handshake, `HttpOnly; SameSite=Strict`
//! cookie enforcement on `/v1/*`, and desktop `Content-Security-Policy` header.

use std::time::Duration;

use biliup_cli::entry::{
    ServeOptions, generate_desktop_session_token, init_tracing_with, serve_with_desktop_token,
};
use biliup_cli::server::api::desktop_session::{
    DESKTOP_COOKIE_NAME, DESKTOP_CSP, DESKTOP_SESSION_PATH,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn raw_http_request_with_host(
    port: u16,
    host: &str,
    path: &str,
    cookie: Option<&str>,
) -> Option<String> {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .ok()?;
    let cookie_header = cookie
        .map(|value| format!("Cookie: {value}\r\n"))
        .unwrap_or_default();
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n{cookie_header}Connection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.ok()?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.ok()?;
    Some(String::from_utf8_lossy(&response).into_owned())
}

async fn raw_http_request(port: u16, path: &str, cookie: Option<&str>) -> Option<String> {
    raw_http_request_with_host(port, &format!("127.0.0.1:{port}"), path, cookie).await
}

#[tokio::test(flavor = "multi_thread")]
async fn desktop_session_token_protects_api_and_bootstraps_cookie_over_tcp() {
    let work_dir = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let logging = init_tracing_with("info", false);
    let token = generate_desktop_session_token();

    let server = tokio::spawn(serve_with_desktop_token(
        ServeOptions {
            bind: "127.0.0.1".into(),
            port,
            auth: false,
            secure_session_cookie: false,
            config: None,
            user_cookie: "cookies.json".into(),
            work_dir: Some(work_dir.path().to_path_buf()),
            log_handle: logging.handle(),
            listener: Some(listener),
            shutdown: Some(Box::pin(async move {
                let _ = stopped.await;
            })),
            ffmpeg: None,
            render_tools_dir: None,
            fleet: Default::default(),
        },
        Some(token.clone()),
    ));

    let mut root_response = None;
    for _ in 0..100 {
        root_response = raw_http_request(port, "/", None).await;
        if root_response
            .as_deref()
            .is_some_and(|raw| raw.starts_with("HTTP/1.1 200"))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let root_response = root_response.expect("server never answered on pre-bound port");
    assert!(root_response.starts_with("HTTP/1.1 200"), "{root_response}");
    assert!(
        root_response.to_ascii_lowercase().contains(&format!(
            "content-security-policy: {}",
            DESKTOP_CSP.to_ascii_lowercase()
        )),
        "root response missing desktop CSP header:\n{root_response}"
    );

    // Unauthenticated API & WebSocket endpoints must return 401 without the desktop cookie.
    for path in ["/v1/status", "/v1/configuration", "/v1/me", "/v1/ws/logs"] {
        let unauth = raw_http_request(port, path, None).await.unwrap();
        assert!(
            unauth.starts_with("HTTP/1.1 401"),
            "{path} without desktop cookie must return 401:\n{unauth}"
        );
    }

    // Invalid bootstrap token must be rejected with 401 and no Set-Cookie.
    let bad_bootstrap =
        raw_http_request(port, &format!("{DESKTOP_SESSION_PATH}?token=wrong"), None)
            .await
            .unwrap();
    assert!(bad_bootstrap.starts_with("HTTP/1.1 401"), "{bad_bootstrap}");
    assert!(!bad_bootstrap.to_ascii_lowercase().contains("set-cookie:"));

    // Valid bootstrap token sets HttpOnly; SameSite=Strict cookie and redirects 303 -> /.
    let ok_bootstrap =
        raw_http_request(port, &format!("{DESKTOP_SESSION_PATH}?token={token}"), None)
            .await
            .unwrap();
    assert!(ok_bootstrap.starts_with("HTTP/1.1 303"), "{ok_bootstrap}");
    let headers_block = ok_bootstrap.split("\r\n\r\n").next().unwrap();
    let mut location = None;
    let mut set_cookie = None;
    for line in headers_block.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("location") {
                location = Some(value.trim());
            } else if name.eq_ignore_ascii_case("set-cookie") {
                set_cookie = Some(value.trim());
            }
        }
    }
    assert_eq!(location, Some("/"));
    let set_cookie = set_cookie.expect("bootstrap must issue Set-Cookie");
    assert!(set_cookie.starts_with(&format!("{DESKTOP_COOKIE_NAME}=")));
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Strict"));
    assert!(set_cookie.contains("Path=/"));
    let cookie_pair = set_cookie.split(';').next().unwrap();

    // Subsequent /v1/* calls with the cookie succeed and preserve zero-login super-admin UX.
    for path in ["/v1/status", "/v1/configuration", "/v1/me"] {
        let authed = raw_http_request(port, path, Some(cookie_pair))
            .await
            .unwrap();
        assert!(
            authed.starts_with("HTTP/1.1 200"),
            "{path} with desktop cookie must return 200:\n{authed}"
        );
    }

    // DNS-rebound non-loopback Host headers remain blocked (403) on both bootstrap and /v1/*.
    for (path, cookie) in [
        (format!("{DESKTOP_SESSION_PATH}?token={token}"), None),
        ("/v1/status".to_string(), Some(cookie_pair)),
    ] {
        let rebound = raw_http_request_with_host(port, "rebind.attacker.com:19159", &path, cookie)
            .await
            .unwrap();
        assert!(
            rebound.starts_with("HTTP/1.1 403"),
            "{path} with DNS-rebound Host must return 403:\n{rebound}"
        );
    }

    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .expect("server did not stop after host shutdown")
        .unwrap()
        .unwrap();
}
