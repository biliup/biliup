use axum::extract::ws::{Message, Utf8Bytes, WebSocket};
use axum::extract::{Query, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use std::collections::VecDeque;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::fs;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, BufReader};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::{MissedTickBehavior, interval};
use tracing::{debug, error, info};

static ALLOWED_FILES: &[&str] = &["ds_update.log", "download.log", "upload.log"];
const MAX_LOG_CONNECTIONS: usize = 8;
static LOG_CONNECTIONS: OnceLock<Arc<Semaphore>> = OnceLock::new();

#[derive(Debug, Deserialize, Clone)]
pub struct LogsQuery {
    file: Option<String>,
}

pub async fn ws_logs(
    caller: crate::server::api::access::Caller,
    ws: WebSocketUpgrade,
    Query(query): Query<LogsQuery>,
    headers: HeaderMap,
) -> Response {
    if !websocket_origin_allowed(&headers, caller.subject.auth_enabled) {
        return (StatusCode::FORBIDDEN, "WebSocket Origin 不受信任").into_response();
    }
    let limiter = LOG_CONNECTIONS
        .get_or_init(|| Arc::new(Semaphore::new(MAX_LOG_CONNECTIONS)))
        .clone();
    let Some(permit) = acquire_log_permit(limiter) else {
        return (StatusCode::TOO_MANY_REQUESTS, "日志连接数已达上限").into_response();
    };

    ws.on_upgrade(move |socket| async move {
        let _permit = permit;
        tokio::select! {
            _ = websocket_logs(socket, query) => {}
            _ = caller.revoked() => debug!("会话失效，关闭日志推送"),
        }
    })
}

fn acquire_log_permit(limiter: Arc<Semaphore>) -> Option<OwnedSemaphorePermit> {
    limiter.try_acquire_owned().ok()
}

/// WebSocket 握手的 Origin 校验：与 Host 同源，或是启用开发态 CORS 时的本地开发前端。
/// 免密模式（`auth_enabled == false`）下同时强制要求环回 `Host` 与环回/Tauri `Origin`，防止 DNS Rebinding。
/// 日志与码率两个 WS 共用。
pub(crate) fn websocket_origin_allowed(headers: &HeaderMap, auth_enabled: bool) -> bool {
    websocket_origin_allowed_with(
        headers,
        auth_enabled,
        crate::server::app::dev_cors_enabled(),
    )
}

fn websocket_origin_allowed_with(
    headers: &HeaderMap,
    auth_enabled: bool,
    allow_dev_cors: bool,
) -> bool {
    let mut hosts = headers.get_all(header::HOST).iter();
    let Some(host) = hosts.next().and_then(|value| value.to_str().ok()) else {
        return false;
    };
    if hosts.next().is_some() {
        return false;
    }
    if !auth_enabled && !crate::server::app::is_loopback_host(host) {
        return false;
    }

    let mut origins = headers.get_all(header::ORIGIN).iter();
    let Some(origin_raw) = origins.next().and_then(|value| value.to_str().ok()) else {
        return false;
    };
    if origins.next().is_some()
        || origin_raw.is_empty()
        || origin_raw != origin_raw.trim()
        || origin_raw.ends_with('/')
    {
        return false;
    }
    let Ok(origin) = url::Url::parse(origin_raw) else {
        return false;
    };
    if origin.username() != ""
        || origin.password().is_some()
        || !matches!(origin.path(), "" | "/")
        || origin.query().is_some()
        || origin.fragment().is_some()
    {
        return false;
    }
    if !auth_enabled && crate::server::app::is_tauri_webview_origin(&origin) {
        return true;
    }
    if !matches!(origin.scheme(), "http" | "https") {
        return false;
    }
    if !auth_enabled && !crate::server::app::is_loopback_or_tauri_origin(origin_raw, allow_dev_cors)
    {
        return false;
    }
    let origin_authority = &origin[url::Position::BeforeHost..url::Position::AfterPort];
    let host_matches = host.eq_ignore_ascii_case(origin_authority)
        || crate::server::app::parse_valid_host_authority(host).is_some_and(|authority| {
            origin
                .host_str()
                .is_some_and(|oh| oh.eq_ignore_ascii_case(authority.host()))
                && match authority.port_u16() {
                    Some(port) => origin.port_or_known_default() == Some(port),
                    None => authority.port().is_none() && origin.port().is_none(),
                }
        });
    let trusted_dev_origin = allow_dev_cors
        && matches!(
            origin.as_str().trim_end_matches('/'),
            "http://localhost:3000" | "http://127.0.0.1:3000" | "http://[::1]:3000"
        );
    host_matches || trusted_dev_origin
}

async fn websocket_logs(mut ws: WebSocket, query: LogsQuery) {
    // 参数获取与校验
    let file_param = query.file.unwrap_or_else(|| "ds_update.log".to_string());
    if !ALLOWED_FILES.contains(&file_param.as_str()) {
        let _ = ws
            .send(Message::Text(
                format!("不允许访问请求的文件: {}", file_param).into(),
            ))
            .await;
        let _ = ws.send(Message::Close(None)).await;
        return;
    }

    let log_file = PathBuf::from(&file_param);

    // 发送初始内容（最后50行）并获取当前大小
    let mut file_size = match send_last_lines(&mut ws, &log_file, 50).await {
        Ok(size) => size,
        Err(e) => {
            match e.kind() {
                ErrorKind::NotFound => {
                    let _ = ws
                        .send(Message::Text(
                            format!("日志文件 {} 不存在", log_file.display()).into(),
                        ))
                        .await;
                }
                _ => {
                    let _ = ws
                        .send(Message::Text(format!("读取日志文件错误: {}", e).into()))
                        .await;
                    error!("读取日志文件错误: {}", e);
                }
            }
            let _ = ws.send(Message::Close(None)).await;
            return;
        }
    };

    // 心跳/轮询间隔
    let mut tick = interval(Duration::from_millis(500));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    // 主循环：同时处理客户端消息和文件更新
    loop {
        tokio::select! {
            maybe_msg = ws.recv() => {
                match maybe_msg {
                    Some(Ok(Message::Close(_))) => {
                        let _ = ws.send(Message::Close(None)).await;
                        break;
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        // 回应 PONG
                        let _ = ws.send(Message::Pong(payload)).await;
                    }
                    Some(Ok(_)) => {
                        // 其他消息不处理（Text/Binary等）
                    }
                    Some(Err(e)) => {
                        error!("WebSocket连接错误: {}", e);
                        break;
                    }
                    None => {
                        info!("WebSocket连接已关闭");
                        break;
                    }
                }
            }

            _ = tick.tick() => {
                // 文件是否存在
                let meta = match fs::metadata(&log_file).await {
                    Ok(m) => m,
                    Err(e) if e.kind() == ErrorKind::NotFound => {
                        let _ = ws.send(Message::Text(format!(
                            "日志文件 {} 不再存在",
                            log_file.display()
                        ).into())).await;
                        break;
                    }
                    Err(e) => {
                        let _ = ws.send(Message::Text(format!("监控日志文件错误: {}", e).into())).await;
                        error!("websocket_logs错误: {}", e);
                        break;
                    }
                };

                let current_size = meta.len();

                // 文件被截断
                if current_size < file_size {
                    let _ = ws.send(Message::Text(Utf8Bytes::from("日志文件被截断，重新加载...".to_string()))).await;
                    match send_last_lines(&mut ws, &log_file, 50).await {
                        Ok(size) => file_size = size,
                        Err(e) => {
                            let _ = ws.send(Message::Text(format!("读取日志文件错误: {}", e).into())).await;
                            error!("读取日志文件错误: {}", e);
                            break;
                        }
                    }
                    continue;
                }

                // 文件新增内容
                if current_size > file_size {
                    if let Err(e) = send_new_lines_from_offset(&mut ws, &log_file, file_size).await {
                        let _ = ws.send(Message::Text(format!("监控日志文件错误: {}", e).into())).await;
                        error!("websocket_logs错误: {}", e);
                        break;
                    }
                    file_size = current_size;
                }
            }
        }
    }

    let _ = ws.send(Message::Close(None)).await;
    debug!("WebSocket日志会话结束: {}", file_param);
}

// 发送最后 n 行，并返回当前文件大小
async fn send_last_lines(
    ws: &mut WebSocket,
    path: &std::path::Path,
    n: usize,
) -> std::io::Result<u64> {
    let meta = fs::metadata(path).await?;
    let file_size = meta.len();

    let file = fs::File::open(path).await?;
    let reader = BufReader::new(file);
    let mut lines = reader.lines();

    let mut buf: VecDeque<String> = VecDeque::with_capacity(n);
    while let Some(line) = lines.next_line().await? {
        if buf.len() == n {
            buf.pop_front();
        }
        buf.push_back(line);
    }
    for line in buf {
        ws.send(Message::Text(Utf8Bytes::from(line)))
            .await
            .map_err(|e| {
                std::io::Error::new(
                    ErrorKind::ConnectionAborted,
                    format!("发送WebSocket消息失败: {}", e),
                )
            })?;
    }
    Ok(file_size)
}

// 从偏移量开始读取新增内容，并逐行发送
async fn send_new_lines_from_offset(
    ws: &mut WebSocket,
    path: &std::path::Path,
    offset: u64,
) -> std::io::Result<()> {
    let mut file = fs::File::open(path).await?;
    file.seek(std::io::SeekFrom::Start(offset)).await?;

    // 直接读到字符串（UTF-8），若遇到非UTF-8可换成读bytes+lossy
    let mut s = String::new();
    if let Err(e) = file.read_to_string(&mut s).await {
        // 如果遇到非UTF-8数据，降级为 lossy
        let mut bytes = Vec::new();
        file.seek(std::io::SeekFrom::Start(offset)).await?;
        file.read_to_end(&mut bytes).await?;
        s = String::from_utf8_lossy(&bytes).into_owned();
        if e.kind() != ErrorKind::InvalidData {
            // 非编码错误也要汇报
            error!("读取日志文件新内容失败: {}", e);
        }
    }

    for line in s.lines() {
        ws.send(Message::Text(Utf8Bytes::from(line.to_string())))
            .await
            .map_err(|e| {
                std::io::Error::new(
                    ErrorKind::ConnectionAborted,
                    format!("发送WebSocket消息失败: {}", e),
                )
            })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{MAX_LOG_CONNECTIONS, acquire_log_permit, websocket_origin_allowed_with};
    use axum::http::{HeaderMap, HeaderValue, header};
    use std::sync::Arc;
    use tokio::sync::Semaphore;

    fn headers(host: &str, origin: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_str(host).unwrap());
        if let Some(origin) = origin {
            headers.insert(header::ORIGIN, HeaderValue::from_str(origin).unwrap());
        }
        headers
    }

    #[test]
    fn websocket_origin_must_match_host_or_trusted_dev_frontend() {
        assert!(websocket_origin_allowed_with(
            &headers("example.test", Some("https://example.test")),
            true,
            false,
        ));
        assert!(websocket_origin_allowed_with(
            &headers("127.0.0.1:19159", Some("http://localhost:3000")),
            true,
            true,
        ));
        assert!(!websocket_origin_allowed_with(
            &headers("127.0.0.1:19159", Some("http://localhost:3000")),
            true,
            false,
        ));
        assert!(!websocket_origin_allowed_with(
            &headers("127.0.0.1:19159", Some("https://attacker.example")),
            true,
            true,
        ));
        assert!(!websocket_origin_allowed_with(
            &headers("example.test", Some("https://example.test/not-an-origin")),
            true,
            true,
        ));
        assert!(!websocket_origin_allowed_with(
            &headers("example.test", Some("https://user@example.test")),
            true,
            true,
        ));
        assert!(!websocket_origin_allowed_with(
            &headers("127.0.0.1:19159", None),
            true,
            true,
        ));
    }

    #[test]
    fn websocket_unauthenticated_mode_rejects_dns_rebinding_and_gates_dev_origin() {
        // DNS-rebound Origin matching DNS-rebound Host must be rejected when auth == false.
        assert!(!websocket_origin_allowed_with(
            &headers("evil.com:19159", Some("http://evil.com:19159")),
            false,
            true,
        ));
        assert!(!websocket_origin_allowed_with(
            &headers(
                "rebind.attacker.example",
                Some("http://rebind.attacker.example")
            ),
            false,
            false,
        ));

        // Loopback same-origin and Tauri WebView origins are allowed when auth == false.
        for (host, origin) in [
            ("127.0.0.1:19159", "http://127.0.0.1:19159"),
            ("localhost:19159", "http://localhost:19159"),
            ("[::1]:19159", "http://[::1]:19159"),
            ("127.0.0.1:19159", "tauri://localhost"),
            ("127.0.0.1:19159", "http://tauri.localhost"),
            ("127.0.0.1:19159", "https://tauri.localhost"),
        ] {
            assert!(
                websocket_origin_allowed_with(&headers(host, Some(origin)), false, false),
                "host={host} origin={origin}"
            );
        }

        // Port 3000 dev origins are only allowed when dev CORS is enabled.
        for dev_origin in [
            "http://localhost:3000",
            "http://127.0.0.1:3000",
            "http://[::1]:3000",
        ] {
            assert!(!websocket_origin_allowed_with(
                &headers("127.0.0.1:19159", Some(dev_origin)),
                false,
                false,
            ));
            assert!(websocket_origin_allowed_with(
                &headers("127.0.0.1:19159", Some(dev_origin)),
                false,
                true,
            ));
        }
    }

    #[test]
    fn websocket_log_connections_are_bounded() {
        let limiter = Arc::new(Semaphore::new(MAX_LOG_CONNECTIONS));
        let permits: Vec<_> = (0..MAX_LOG_CONNECTIONS)
            .map(|_| acquire_log_permit(limiter.clone()).unwrap())
            .collect();
        assert!(acquire_log_permit(limiter.clone()).is_none());
        drop(permits);
        assert!(acquire_log_permit(limiter).is_some());
    }
}
