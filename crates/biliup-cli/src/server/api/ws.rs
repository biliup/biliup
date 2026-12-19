use axum::extract::ws::{Message, Utf8Bytes, WebSocket};
use axum::extract::{Query, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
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
        let _ = send_ws_bounded(
            &mut ws,
            Message::Text(format!("不允许访问请求的文件: {}", file_param).into()),
            LOG_SEND_TIMEOUT,
        )
        .await;
        let _ = tokio::time::timeout(LOG_CLOSE_TIMEOUT, ws.send(Message::Close(None))).await;
        return;
    }

    let log_file = PathBuf::from(&file_param);
    stream_log_file_with_config(ws, log_file, LogStreamConfig::default()).await;
    debug!("WebSocket日志会话结束: {}", file_param);
}

const LOG_POLL_INTERVAL: Duration = Duration::from_millis(500);
const LOG_PING_INTERVAL: Duration = Duration::from_secs(15);
const LOG_PONG_TIMEOUT: Duration = Duration::from_secs(45);
const LOG_SEND_TIMEOUT: Duration = Duration::from_secs(10);
const LOG_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const INITIAL_TAIL_WINDOW_BYTES: u64 = 256 * 1024;
const MAX_INCREMENTAL_CHUNK_BYTES: usize = 64 * 1024;
const INITIAL_TAIL_LINES: usize = 50;

#[derive(Debug, Clone, Copy)]
struct LogStreamConfig {
    poll_interval: Duration,
    ping_interval: Duration,
    pong_timeout: Duration,
    send_timeout: Duration,
    initial_tail_bytes: u64,
    max_chunk_bytes: usize,
    tail_lines: usize,
}

impl Default for LogStreamConfig {
    fn default() -> Self {
        Self {
            poll_interval: LOG_POLL_INTERVAL,
            ping_interval: LOG_PING_INTERVAL,
            pong_timeout: LOG_PONG_TIMEOUT,
            send_timeout: LOG_SEND_TIMEOUT,
            initial_tail_bytes: INITIAL_TAIL_WINDOW_BYTES,
            max_chunk_bytes: MAX_INCREMENTAL_CHUNK_BYTES,
            tail_lines: INITIAL_TAIL_LINES,
        }
    }
}

async fn stream_log_file_with_config(mut ws: WebSocket, log_file: PathBuf, cfg: LogStreamConfig) {
    // 发送初始内容（有界尾部窗口内最后 n 行）并获取已实际消费的字节游标
    let mut offset = match send_last_lines(
        &mut ws,
        &log_file,
        cfg.tail_lines,
        cfg.initial_tail_bytes,
        cfg.send_timeout,
    )
    .await
    {
        Ok(cursor) => cursor,
        Err(e) => {
            match e.kind() {
                ErrorKind::TimedOut | ErrorKind::ConnectionAborted => return,
                ErrorKind::NotFound => {
                    let _ = send_ws_bounded(
                        &mut ws,
                        Message::Text(format!("日志文件 {} 不存在", log_file.display()).into()),
                        cfg.send_timeout,
                    )
                    .await;
                }
                _ => {
                    let _ = send_ws_bounded(
                        &mut ws,
                        Message::Text(format!("读取日志文件错误: {}", e).into()),
                        cfg.send_timeout,
                    )
                    .await;
                    error!("读取日志文件错误: {}", e);
                }
            }
            let _ = tokio::time::timeout(LOG_CLOSE_TIMEOUT, ws.send(Message::Close(None))).await;
            return;
        }
    };

    // 轮询间隔与心跳保活间隔
    let mut tick = interval(cfg.poll_interval);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut ping = tokio::time::interval_at(
        tokio::time::Instant::now() + cfg.ping_interval,
        cfg.ping_interval,
    );
    ping.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut last_heard = tokio::time::Instant::now();
    let mut graceful_close = true;

    // 主循环：同时处理客户端消息、定时 Ping/Pong 探活与文件增量读取
    loop {
        tokio::select! {
            maybe_msg = ws.recv() => {
                match maybe_msg {
                    Some(Ok(Message::Close(_))) => {
                        break;
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        last_heard = tokio::time::Instant::now();
                        if send_ws_bounded(&mut ws, Message::Pong(payload), cfg.send_timeout)
                            .await
                            .is_err()
                        {
                            graceful_close = false;
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) | Some(Ok(_)) => {
                        last_heard = tokio::time::Instant::now();
                    }
                    Some(Err(e)) => {
                        error!("WebSocket连接错误: {}", e);
                        graceful_close = false;
                        break;
                    }
                    None => {
                        info!("WebSocket连接已关闭");
                        graceful_close = false;
                        break;
                    }
                }
            }

            _ = ping.tick() => {
                if last_heard.elapsed() >= cfg.pong_timeout {
                    debug!(
                        timeout_secs = cfg.pong_timeout.as_secs_f64(),
                        "日志 WebSocket 未收到 Pong 心跳响应，断开连接以释放槽位"
                    );
                    graceful_close = false;
                    break;
                }
                if send_ws_bounded(&mut ws, Message::Ping(Default::default()), cfg.send_timeout)
                    .await
                    .is_err()
                {
                    graceful_close = false;
                    break;
                }
            }

            _ = tick.tick() => {
                if last_heard.elapsed() >= cfg.pong_timeout {
                    debug!(
                        timeout_secs = cfg.pong_timeout.as_secs_f64(),
                        "日志 WebSocket 心跳超时，断开连接以释放槽位"
                    );
                    graceful_close = false;
                    break;
                }

                // 文件是否存在
                let meta = match fs::metadata(&log_file).await {
                    Ok(m) => m,
                    Err(e) if e.kind() == ErrorKind::NotFound => {
                        let _ = send_ws_bounded(
                            &mut ws,
                            Message::Text(
                                format!("日志文件 {} 不再存在", log_file.display()).into(),
                            ),
                            cfg.send_timeout,
                        )
                        .await;
                        break;
                    }
                    Err(e) => {
                        let _ = send_ws_bounded(
                            &mut ws,
                            Message::Text(format!("监控日志文件错误: {}", e).into()),
                            cfg.send_timeout,
                        )
                        .await;
                        error!("websocket_logs错误: {}", e);
                        break;
                    }
                };

                let current_size = meta.len();

                // 文件被截断：重置游标并重读尾部
                if current_size < offset {
                    if send_ws_bounded(
                        &mut ws,
                        Message::Text(Utf8Bytes::from("日志文件被截断，重新加载...".to_string())),
                        cfg.send_timeout,
                    )
                    .await
                    .is_err()
                    {
                        graceful_close = false;
                        break;
                    }
                    match send_last_lines(
                        &mut ws,
                        &log_file,
                        cfg.tail_lines,
                        cfg.initial_tail_bytes,
                        cfg.send_timeout,
                    )
                    .await
                    {
                        Ok(new_offset) => offset = new_offset,
                        Err(e) => {
                            if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::ConnectionAborted)
                            {
                                graceful_close = false;
                            } else {
                                let _ = send_ws_bounded(
                                    &mut ws,
                                    Message::Text(format!("读取日志文件错误: {}", e).into()),
                                    cfg.send_timeout,
                                )
                                .await;
                                error!("读取日志文件错误: {}", e);
                            }
                            break;
                        }
                    }
                    continue;
                }

                // 文件新增内容：按实际消费到的完整行字节数推进 offset，绝不回退到旧快照 current_size
                if current_size > offset {
                    match send_new_lines_from_offset(
                        &mut ws,
                        &log_file,
                        offset,
                        cfg.max_chunk_bytes,
                        cfg.send_timeout,
                    )
                    .await
                    {
                        Ok(new_offset) => offset = new_offset,
                        Err(e) => {
                            if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::ConnectionAborted)
                            {
                                graceful_close = false;
                            } else {
                                let _ = send_ws_bounded(
                                    &mut ws,
                                    Message::Text(format!("监控日志文件错误: {}", e).into()),
                                    cfg.send_timeout,
                                )
                                .await;
                                error!("websocket_logs错误: {}", e);
                            }
                            break;
                        }
                    }
                }
            }
        }
    }

    if graceful_close {
        let _ = tokio::time::timeout(LOG_CLOSE_TIMEOUT, ws.send(Message::Close(None))).await;
    }
}

async fn send_ws_bounded(
    ws: &mut WebSocket,
    msg: Message,
    send_timeout: Duration,
) -> std::io::Result<()> {
    match tokio::time::timeout(send_timeout, ws.send(msg)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(std::io::Error::new(
            ErrorKind::ConnectionAborted,
            format!("发送WebSocket消息失败: {}", e),
        )),
        Err(_) => Err(std::io::Error::new(
            ErrorKind::TimedOut,
            "发送WebSocket消息超时",
        )),
    }
}

fn decode_utf8_line(bytes: &[u8]) -> Utf8Bytes {
    let trimmed = bytes.strip_suffix(b"\r").unwrap_or(bytes);
    match std::str::from_utf8(trimmed) {
        Ok(valid) => Utf8Bytes::from(valid.to_owned()),
        Err(_) => Utf8Bytes::from(String::from_utf8_lossy(trimmed).into_owned()),
    }
}

/// 返回 `buf` 末尾不截断多字节 UTF-8 字符序列的最大前缀长度。
fn utf8_complete_prefix_len(buf: &[u8]) -> usize {
    if buf.is_empty() {
        return 0;
    }
    match std::str::from_utf8(buf) {
        Ok(_) => buf.len(),
        Err(err) if err.error_len().is_none() => err.valid_up_to().max(1),
        Err(_) => {
            let tail_start = buf.len().saturating_sub(4);
            for k in tail_start..buf.len() {
                if let Err(err) = std::str::from_utf8(&buf[k..])
                    && err.error_len().is_none()
                    && err.valid_up_to() == 0
                {
                    return if k > 0 { k } else { buf.len() };
                }
            }
            buf.len()
        }
    }
}

/// 在有界尾部窗口（如末尾 `256 KiB`）内读取最后 `n` 条完整行，并返回精确已消费字节偏移。
async fn read_last_lines_bounded(
    path: &std::path::Path,
    n: usize,
    tail_window_bytes: u64,
) -> std::io::Result<(Vec<Utf8Bytes>, u64)> {
    let mut file = fs::File::open(path).await?;
    let file_len = file.metadata().await?.len();
    if file_len == 0 || n == 0 || tail_window_bytes == 0 {
        return Ok((Vec::new(), file_len));
    }

    let start_offset = file_len.saturating_sub(tail_window_bytes);
    file.seek(std::io::SeekFrom::Start(start_offset)).await?;

    let mut raw = Vec::with_capacity((file_len - start_offset) as usize);
    (&mut file)
        .take(tail_window_bytes)
        .read_to_end(&mut raw)
        .await?;
    if raw.is_empty() {
        return Ok((Vec::new(), start_offset));
    }

    // 从非零偏移 Seek 进入大文件尾部时，跳过首个 `\n` 之前的残行（同时天然对齐 UTF-8 边界）
    let aligned_start = if start_offset > 0 {
        if let Some(first_nl) = raw.iter().position(|&b| b == b'\n') {
            first_nl + 1
        } else {
            raw.iter()
                .take(4)
                .position(|&b| (b & 0b1100_0000) != 0b1000_0000)
                .unwrap_or(0)
        }
    } else {
        0
    };

    let slice = &raw[aligned_start..];
    if let Some(rel_last_nl) = slice.iter().rposition(|&b| b == b'\n') {
        let complete = &slice[..rel_last_nl];
        let mut lines: Vec<Utf8Bytes> = complete
            .rsplit(|&b| b == b'\n')
            .take(n)
            .map(decode_utf8_line)
            .collect();
        lines.reverse();
        let consumed_offset = start_offset + (aligned_start + rel_last_nl + 1) as u64;
        return Ok((lines, consumed_offset));
    }

    // 整块窗口内无任何换行符：若已读满窗口上限，按 UTF-8 字符边界安全切出，避免单条超长行卡住游标
    if raw.len() as u64 >= tail_window_bytes && !slice.is_empty() {
        let safe_len = utf8_complete_prefix_len(slice);
        let line = decode_utf8_line(&slice[..safe_len]);
        return Ok((vec![line], start_offset + (aligned_start + safe_len) as u64));
    }

    Ok((Vec::new(), start_offset + aligned_start as u64))
}

async fn send_last_lines(
    ws: &mut WebSocket,
    path: &std::path::Path,
    n: usize,
    tail_window_bytes: u64,
    send_timeout: Duration,
) -> std::io::Result<u64> {
    let (lines, consumed_offset) = read_last_lines_bounded(path, n, tail_window_bytes).await?;
    for line in lines {
        send_ws_bounded(ws, Message::Text(line), send_timeout).await?;
    }
    Ok(consumed_offset)
}

/// 从 `offset` 起最多读取 `max_chunk_bytes`，仅消费至最后一个完整 `\n`（或超长行 UTF-8 边界），
/// 返回推进后的精确字节游标。
async fn read_incremental_lines_bounded(
    path: &std::path::Path,
    offset: u64,
    max_chunk_bytes: usize,
) -> std::io::Result<(Vec<Utf8Bytes>, u64)> {
    let max_chunk_bytes = max_chunk_bytes.max(4);
    let mut file = fs::File::open(path).await?;
    let file_len = file.metadata().await?.len();
    if file_len < offset {
        // 文件已被截断，保持原游标交由外层截断分支统一重载
        return Ok((Vec::new(), offset));
    }
    file.seek(std::io::SeekFrom::Start(offset)).await?;

    let mut buf =
        Vec::with_capacity((file_len.saturating_sub(offset) as usize).min(max_chunk_bytes));
    (&mut file)
        .take(max_chunk_bytes as u64)
        .read_to_end(&mut buf)
        .await?;
    if buf.is_empty() {
        return Ok((Vec::new(), offset));
    }

    if let Some(last_nl) = buf.iter().rposition(|&b| b == b'\n') {
        let lines = buf[..last_nl]
            .split(|&b| b == b'\n')
            .map(decode_utf8_line)
            .collect();
        return Ok((lines, offset + (last_nl + 1) as u64));
    }

    // 单行超过 max_chunk_bytes 仍未遇到换行时，在完整 UTF-8 字符边界处切出，防止游标停滞或半字符乱码
    if buf.len() >= max_chunk_bytes {
        let safe_len = utf8_complete_prefix_len(&buf);
        let line = decode_utf8_line(&buf[..safe_len]);
        return Ok((vec![line], offset + safe_len as u64));
    }

    // 未满缓冲且尚无换行符：写端正处于半行追加中，保留 offset 等待下一轮完整行
    Ok((Vec::new(), offset))
}

async fn send_new_lines_from_offset(
    ws: &mut WebSocket,
    path: &std::path::Path,
    offset: u64,
    max_chunk_bytes: usize,
    send_timeout: Duration,
) -> std::io::Result<u64> {
    let (lines, new_offset) = read_incremental_lines_bounded(path, offset, max_chunk_bytes).await?;
    for line in lines {
        send_ws_bounded(ws, Message::Text(line), send_timeout).await?;
    }
    Ok(new_offset)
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

#[cfg(test)]
mod log_stream_tests {
    use super::{
        INITIAL_TAIL_WINDOW_BYTES, LogStreamConfig, MAX_INCREMENTAL_CHUNK_BYTES,
        MAX_LOG_CONNECTIONS, acquire_log_permit, read_incremental_lines_bounded,
        read_last_lines_bounded, stream_log_file_with_config,
    };
    use axum::Router;
    use axum::extract::WebSocketUpgrade;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::get;
    use futures::StreamExt;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::Semaphore;
    use tokio_tungstenite::tungstenite::protocol::Message as ClientMsg;

    async fn spawn_test_ws_server(
        log_file: PathBuf,
        cfg: LogStreamConfig,
        limiter: Arc<Semaphore>,
    ) -> std::net::SocketAddr {
        let app = Router::new().route(
            "/ws/logs",
            get(move |ws: WebSocketUpgrade| {
                let log_file = log_file.clone();
                let limiter = limiter.clone();
                async move {
                    let Some(permit) = acquire_log_permit(limiter) else {
                        return (StatusCode::TOO_MANY_REQUESTS, "日志连接数已达上限")
                            .into_response();
                    };
                    ws.on_upgrade(move |socket| async move {
                        let _permit = permit;
                        stream_log_file_with_config(socket, log_file, cfg).await;
                    })
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    }

    #[tokio::test]
    async fn exact_offset_tracking_prevents_duplicates_and_split_lines_under_concurrent_appends() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("download.log");
        std::fs::write(&log_path, "boot-1\nboot-2\n").unwrap();

        // Direct unit check for the stale-snapshot bug:
        // Suppose metadata() observed size at "boot-1\nboot-2\n" (14), then writer appended
        // "append-a\nappend-b\n" before read_incremental_lines_bounded ran.
        // The returned cursor MUST advance to 32 (actual bytes read), NOT stay at stale snapshot.
        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&log_path)
                .unwrap();
            f.write_all(b"append-a\nappend-b\n").unwrap();
        }
        let (lines, cursor) =
            read_incremental_lines_bounded(&log_path, 14, MAX_INCREMENTAL_CHUNK_BYTES)
                .await
                .unwrap();
        assert_eq!(
            lines.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
            vec!["append-a", "append-b"]
        );
        assert_eq!(cursor, std::fs::metadata(&log_path).unwrap().len());

        // Partial trailing line (including split multi-byte UTF-8) must hold cursor until '\n'
        let chinese_full = "2026-12-19 INFO 正在上传分片 #1\n";
        let split_mid_char = "2026-12-19 INFO ".len() + 4; // inside 2nd UTF-8 char '在'
        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&log_path)
                .unwrap();
            f.write_all(&chinese_full.as_bytes()[..split_mid_char])
                .unwrap();
        }
        let (partial_lines, held_cursor) =
            read_incremental_lines_bounded(&log_path, cursor, MAX_INCREMENTAL_CHUNK_BYTES)
                .await
                .unwrap();
        assert!(
            partial_lines.is_empty(),
            "half-written line must not be split"
        );
        assert_eq!(held_cursor, cursor);

        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&log_path)
                .unwrap();
            f.write_all(&chinese_full.as_bytes()[split_mid_char..])
                .unwrap();
        }
        let (completed_lines, next_cursor) =
            read_incremental_lines_bounded(&log_path, held_cursor, MAX_INCREMENTAL_CHUNK_BYTES)
                .await
                .unwrap();
        assert_eq!(
            completed_lines
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>(),
            vec!["2026-12-19 INFO 正在上传分片 #1"]
        );
        assert_eq!(next_cursor, std::fs::metadata(&log_path).unwrap().len());

        // End-to-end WebSocket streaming test with concurrent appends + truncation
        let ws_log = dir.path().join("ws_live.log");
        std::fs::write(&ws_log, "init-0\n").unwrap();
        let limiter = Arc::new(Semaphore::new(MAX_LOG_CONNECTIONS));
        let addr = spawn_test_ws_server(
            ws_log.clone(),
            LogStreamConfig {
                poll_interval: Duration::from_millis(20),
                ping_interval: Duration::from_secs(5),
                pong_timeout: Duration::from_secs(15),
                send_timeout: Duration::from_secs(2),
                initial_tail_bytes: INITIAL_TAIL_WINDOW_BYTES,
                max_chunk_bytes: MAX_INCREMENTAL_CHUNK_BYTES,
                tail_lines: 50,
            },
            limiter,
        )
        .await;

        let (mut client, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws/logs"))
            .await
            .unwrap();

        let first = tokio::time::timeout(Duration::from_secs(2), client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(first.into_text().unwrap().as_str(), "init-0");

        // Concurrent writer appending half-lines and burst lines across poll ticks
        let writer_path = ws_log.clone();
        let writer = tokio::spawn(async move {
            for i in 1..=25 {
                let mut f = std::fs::OpenOptions::new()
                    .append(true)
                    .open(&writer_path)
                    .unwrap();
                let prefix = format!("line-{i}: 直播录制状态=");
                f.write_all(prefix.as_bytes()).unwrap();
                f.flush().unwrap();
                tokio::time::sleep(Duration::from_millis(5)).await;
                f.write_all(format!("正常-{i}\n").as_bytes()).unwrap();
                f.flush().unwrap();
            }
        });

        let mut received = Vec::new();
        while received.len() < 25 {
            let msg = tokio::time::timeout(Duration::from_secs(3), client.next())
                .await
                .expect("timed out receiving appended lines")
                .unwrap()
                .unwrap();
            if let ClientMsg::Text(text) = msg {
                received.push(text.to_string());
            }
        }
        writer.await.unwrap();

        let expected: Vec<String> = (1..=25)
            .map(|i| format!("line-{i}: 直播录制状态=正常-{i}"))
            .collect();
        assert_eq!(
            received, expected,
            "must receive exact lines with zero duplicates or splits"
        );

        // Truncate log file (< offset) and verify clean reload
        std::fs::write(&ws_log, "after-truncate-1\n").unwrap();
        let mut post_truncate = Vec::new();
        while post_truncate.len() < 2 {
            let msg = tokio::time::timeout(Duration::from_secs(2), client.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            if let ClientMsg::Text(text) = msg {
                post_truncate.push(text.to_string());
            }
        }
        assert_eq!(post_truncate[0], "日志文件被截断，重新加载...");
        assert_eq!(post_truncate[1], "after-truncate-1");
        let _ = client.close(None).await;
    }

    #[tokio::test]
    async fn large_log_tail_window_and_incremental_chunk_cap_preserve_utf8_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("huge.log");

        // Build a ~1.2 MiB log file (> 256 KiB tail window) with multi-byte UTF-8 lines
        let mut content = String::with_capacity(1_300_000);
        let mut total_lines = 0usize;
        while content.len() < 1_200_000 {
            total_lines += 1;
            content.push_str(&format!(
                "[{total_lines:06}] 边录边传与日志流测试行 UTF-8 边界核验 payload-abcdef0123456789\n"
            ));
        }
        std::fs::write(&log_path, content.as_bytes()).unwrap();

        let (tail_lines, cursor) =
            read_last_lines_bounded(&log_path, 50, INITIAL_TAIL_WINDOW_BYTES)
                .await
                .unwrap();
        assert_eq!(tail_lines.len(), 50);
        assert_eq!(cursor, content.len() as u64);
        for (idx, line) in tail_lines.iter().enumerate() {
            let expected_num = total_lines - 50 + idx + 1;
            assert!(
                line.as_str().starts_with(&format!("[{expected_num:06}] ")),
                "unexpected tail line: {}",
                line.as_str()
            );
            assert!(!line.as_str().contains('\u{FFFD}'));
        }

        // Test incremental cap (e.g. 64B tiny chunk cap in unit test + 64 KiB cap on >150 KiB burst)
        // including an overlong UTF-8 line without '\n' straddling the chunk boundary!
        let overlong_path = dir.path().join("overlong.log");
        let repeated_utf8 = "测试中文UTF8边界".repeat(20); // 22 bytes * 20 = 440 bytes, no '\n'
        std::fs::write(&overlong_path, format!("{repeated_utf8}\n")).unwrap();

        let mut offset = 0u64;
        let mut reconstructed = String::new();
        let mut calls = 0usize;
        while offset < (repeated_utf8.len() + 1) as u64 {
            calls += 1;
            let (chunk_lines, new_offset) =
                read_incremental_lines_bounded(&overlong_path, offset, 64)
                    .await
                    .unwrap();
            assert!(new_offset > offset);
            assert!(new_offset - offset <= 64);
            for l in chunk_lines {
                assert!(
                    !l.as_str().contains('\u{FFFD}'),
                    "multi-byte UTF-8 must never be split into replacement chars"
                );
                reconstructed.push_str(l.as_str());
            }
            offset = new_offset;
        }
        assert!(calls >= 7);
        assert_eq!(reconstructed, repeated_utf8);
    }

    #[tokio::test]
    async fn stalled_half_open_connections_are_evicted_and_release_max_log_connection_slots() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("ds_update.log");
        std::fs::write(&log_path, "ready\n").unwrap();

        let limiter = Arc::new(Semaphore::new(MAX_LOG_CONNECTIONS));
        let addr = spawn_test_ws_server(
            log_path.clone(),
            LogStreamConfig {
                poll_interval: Duration::from_millis(30),
                ping_interval: Duration::from_millis(40),
                pong_timeout: Duration::from_millis(120),
                send_timeout: Duration::from_millis(80),
                initial_tail_bytes: INITIAL_TAIL_WINDOW_BYTES,
                max_chunk_bytes: MAX_INCREMENTAL_CHUNK_BYTES,
                tail_lines: 50,
            },
            limiter.clone(),
        )
        .await;

        // Open MAX_LOG_CONNECTIONS (8) raw TCP WebSocket handshakes that NEVER read frames or answer Ping
        let mut stalled_sockets = Vec::new();
        for i in 0..MAX_LOG_CONNECTIONS {
            let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
            let req = format!(
                "GET /ws/logs HTTP/1.1\r\n\
                 Host: {addr}\r\n\
                 Upgrade: websocket\r\n\
                 Connection: Upgrade\r\n\
                 Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                 Sec-WebSocket-Version: 13\r\n\r\n"
            );
            tcp.write_all(req.as_bytes()).await.unwrap();
            let mut resp = [0u8; 256];
            let n = tcp.read(&mut resp).await.unwrap();
            let head = String::from_utf8_lossy(&resp[..n]);
            assert!(
                head.starts_with("HTTP/1.1 101"),
                "slot {i} handshake failed: {head}"
            );
            stalled_sockets.push(tcp);
        }

        // Wait briefly for all 8 server tasks to enter stream_log_file_with_config
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(limiter.available_permits(), 0, "all 8 slots occupied");

        // 9th connection must be rejected with 429 while the 8 connections are active
        {
            let mut extra = tokio::net::TcpStream::connect(addr).await.unwrap();
            let req = format!(
                "GET /ws/logs HTTP/1.1\r\n\
                 Host: {addr}\r\n\
                 Upgrade: websocket\r\n\
                 Connection: Upgrade\r\n\
                 Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                 Sec-WebSocket-Version: 13\r\n\r\n"
            );
            extra.write_all(req.as_bytes()).await.unwrap();
            let mut resp = [0u8; 256];
            let n = extra.read(&mut resp).await.unwrap();
            let head = String::from_utf8_lossy(&resp[..n]);
            assert!(head.starts_with("HTTP/1.1 429"), "expected 429, got {head}");
        }

        // Even while the 8 client TCP sockets remain open and silent, Ping/Pong liveness check
        // must evict all 8 stalled connections and release every MAX_LOG_CONNECTIONS permit!
        tokio::time::timeout(Duration::from_secs(2), async {
            while limiter.available_permits() < MAX_LOG_CONNECTIONS {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("stalled connections must be evicted and release all 8 permits");

        assert_eq!(limiter.available_permits(), MAX_LOG_CONNECTIONS);

        // Healthy client can now connect and receive logs immediately
        let (mut healthy, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws/logs"))
            .await
            .unwrap();
        let line = tokio::time::timeout(Duration::from_secs(2), healthy.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(line.into_text().unwrap().as_str(), "ready");
        let _ = healthy.close(None).await;
        drop(stalled_sockets);
    }
}
