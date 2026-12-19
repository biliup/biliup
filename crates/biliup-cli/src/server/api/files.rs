//! File location uses existing recording names or render IDs, never arbitrary
//! paths supplied by the browser. GUI actions are limited to direct local peers.
use crate::server::config::Config;
use crate::server::infrastructure::connection_pool::ConnectionPool;
use crate::server::router::{StaticPathError, resolve_media_path};
use crate::server::workbench::renders::RenderJobs;
use axum::Json;
use axum::extract::{ConnectInfo, Extension, Query, State};
use axum::http::{HeaderMap, StatusCode, header, uri::Authority};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, RwLock};
use std::time::Duration;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileRequest {
    pub kind: String,
    pub file_name: Option<String>,
    pub id: Option<i64>,
}

#[derive(Serialize)]
struct FileLocation {
    path: String,
    can_open: bool,
}

fn error(status: StatusCode, message: &'static str) -> Response {
    (status, message).into_response()
}

async fn resolve_file(
    pool: &ConnectionPool,
    render_root: &Path,
    cwd: &Path,
    file: &FileRequest,
) -> Result<PathBuf, Response> {
    match file.kind.as_str() {
        "recording" if file.id.is_none() => {
            let name = file
                .file_name
                .as_deref()
                .ok_or_else(|| error(StatusCode::BAD_REQUEST, "缺少录制文件名"))?;
            resolve_media_path(cwd, name).map_err(|e| match e {
                StaticPathError::Invalid => error(StatusCode::BAD_REQUEST, "录制文件名或位置无效"),
                StaticPathError::NotFound => error(StatusCode::NOT_FOUND, "录制文件不存在"),
            })
        }
        "render" if file.file_name.is_none() && file.id.is_some_and(|id| id > 0) => {
            let record: Option<(String, Option<String>)> =
                sqlx::query_as("SELECT state,output_path FROM render_jobs WHERE id=?")
                    .bind(file.id)
                    .fetch_optional(pool)
                    .await
                    .map_err(|e| {
                        tracing::warn!(%e,"读取压制文件位置失败");
                        error(StatusCode::INTERNAL_SERVER_ERROR, "读取压制任务失败")
                    })?;
            let (state, path) =
                record.ok_or_else(|| error(StatusCode::NOT_FOUND, "压制任务不存在"))?;
            if state != "ready" {
                return Err(error(StatusCode::CONFLICT, "压制任务尚未完成"));
            }
            let path = path.ok_or_else(|| error(StatusCode::NOT_FOUND, "压制产物不存在"))?;
            let cwd = tokio::fs::canonicalize(cwd)
                .await
                .map_err(|_| error(StatusCode::NOT_FOUND, "工作目录不存在"))?;
            let root = tokio::fs::canonicalize(cwd.join(render_root))
                .await
                .map_err(|_| error(StatusCode::NOT_FOUND, "压制产物目录不存在"))?;
            let path = tokio::fs::canonicalize(cwd.join(path))
                .await
                .map_err(|_| error(StatusCode::NOT_FOUND, "压制产物不存在"))?;
            if !root.starts_with(&cwd)
                || !path.starts_with(&root)
                || !tokio::fs::metadata(&path).await.is_ok_and(|m| m.is_file())
            {
                return Err(error(StatusCode::BAD_REQUEST, "压制产物位置无效"));
            }
            Ok(path)
        }
        _ => Err(error(StatusCode::BAD_REQUEST, "文件类型或标识无效")),
    }
}

fn loopback(ip: IpAddr) -> bool {
    ip.is_loopback()
        || matches!(ip, IpAddr::V6(v6) if v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()))
}

fn same_origin(origin_raw: &str, host_authority: &Authority) -> bool {
    if origin_raw.is_empty() || origin_raw != origin_raw.trim() || origin_raw.ends_with('/') {
        return false;
    }
    let Ok(origin) = url::Url::parse(origin_raw) else {
        return false;
    };
    if !matches!(origin.scheme(), "http" | "https")
        || origin.username() != ""
        || origin.password().is_some()
        || origin.path() != "/"
        || origin.query().is_some()
        || origin.fragment().is_some()
    {
        return false;
    }
    let Some(origin_host) = origin.host_str() else {
        return false;
    };
    if !origin_host.eq_ignore_ascii_case(host_authority.host()) {
        return false;
    }
    match host_authority.port_u16() {
        Some(host_port) => origin.port_or_known_default() == Some(host_port),
        None => host_authority.port().is_none() && origin.port().is_none(),
    }
}

fn direct_local(peer: Option<SocketAddr>, headers: &HeaderMap) -> bool {
    if !peer.is_some_and(|peer| loopback(peer.ip())) {
        return false;
    }
    // A loopback reverse proxy still represents a remote browser. Do not trust
    // forwarded addresses or permit it to open a file manager on the server.
    if [
        "forwarded",
        "x-forwarded-for",
        "x-forwarded-host",
        "x-real-ip",
    ]
    .iter()
    .any(|name| headers.contains_key(*name))
    {
        return false;
    }
    let mut hosts = headers.get_all(header::HOST).iter();
    let Some(host) = hosts.next().and_then(|v| v.to_str().ok()) else {
        return false;
    };
    if hosts.next().is_some() || host.contains('@') || host.ends_with(':') {
        return false;
    }
    let Ok(authority) = host.parse::<Authority>() else {
        return false;
    };
    if authority.port().is_some() && authority.port_u16().is_none() {
        return false;
    }
    let host = authority
        .host()
        .trim_start_matches('[')
        .trim_end_matches(']');
    if !(host.eq_ignore_ascii_case("localhost") || host.parse::<IpAddr>().is_ok_and(loopback)) {
        return false;
    }
    let mut origins = headers.get_all(header::ORIGIN).iter();
    if let Some(origin) = origins.next() {
        if origins.next().is_some() {
            return false;
        }
        let Ok(origin) = origin.to_str() else {
            return false;
        };
        if !same_origin(origin, &authority) {
            return false;
        }
    }
    true
}

#[cfg(target_os = "linux")]
fn command_available(name: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|dir| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(dir.join(name))
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
    })
}

fn desktop_available() -> bool {
    #[cfg(target_os = "linux")]
    {
        let display = ["DISPLAY", "WAYLAND_DISPLAY"]
            .iter()
            .any(|key| std::env::var_os(key).is_some_and(|v| !v.is_empty()));
        return display
            && (command_available("xdg-open")
                || (std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some_and(|v| !v.is_empty())
                    && command_available("gdbus")));
    }
    #[cfg(target_os = "macos")]
    {
        return std::env::var_os("SSH_CONNECTION").is_none();
    }
    #[cfg(target_os = "windows")]
    {
        // Services run in session 0 and cannot display a file manager in the
        // signed-in user's desktop, even when their client connects locally.
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcessId() -> u32;
            fn ProcessIdToSessionId(process_id: u32, session_id: *mut u32) -> i32;
        }
        let mut session_id = 0;
        (unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session_id) != 0 }
            && session_id > 0)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        false
    }
}

#[cfg(any(target_os = "windows", test))]
fn explorer_status_ok(code: Option<i32>) -> bool {
    matches!(code, Some(0 | 1))
}

#[cfg(any(target_os = "windows", test))]
fn windows_explorer_select_arg(path: &Path) -> Result<std::ffi::OsString, String> {
    let raw = path.to_str().ok_or_else(|| "文件地址无效".to_owned())?;
    if raw.is_empty() || raw.chars().any(|c| matches!(c, '"' | '\0' | '\r' | '\n')) {
        return Err("文件地址无效".to_owned());
    }
    let normalized = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(drive) = raw.strip_prefix(r"\\?\") {
        drive.to_owned()
    } else {
        raw.to_owned()
    };
    Ok(std::ffi::OsString::from(format!(
        "/select,\"{normalized}\""
    )))
}

async fn run_checked(
    command: &mut tokio::process::Command,
    ok: fn(std::process::ExitStatus) -> bool,
) -> Result<(), String> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let status = tokio::time::timeout(Duration::from_secs(3), command.status())
        .await
        .map_err(|_| "文件管理器未响应".to_owned())?
        .map_err(|_| "无法启动文件管理器".to_owned())?;
    if !ok(status) {
        return Err("文件管理器未能打开该文件".to_owned());
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn run(command: &mut tokio::process::Command) -> Result<(), String> {
    run_checked(command, |status| status.success()).await
}

async fn open_native(path: &Path) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        if command_available("gdbus") && std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some() {
            let uri = url::Url::from_file_path(path).map_err(|_| "文件地址无效".to_owned())?;
            let items =
                serde_json::to_string(&[uri.as_str()]).map_err(|_| "文件地址无效".to_owned())?;
            let result = run(tokio::process::Command::new("gdbus").args([
                "call",
                "--session",
                "--dest",
                "org.freedesktop.FileManager1",
                "--object-path",
                "/org/freedesktop/FileManager1",
                "--method",
                "org.freedesktop.FileManager1.ShowItems",
                &items,
                "",
            ]))
            .await;
            if result.is_ok() {
                return result;
            }
        }
        return run(tokio::process::Command::new("xdg-open")
            .arg(path.parent().ok_or_else(|| "文件目录无效".to_owned())?))
        .await;
    }
    #[cfg(target_os = "macos")]
    {
        return run(tokio::process::Command::new("open").arg("-R").arg(path)).await;
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let arg = windows_explorer_select_arg(path)?;
        let mut std_cmd = std::process::Command::new("explorer.exe");
        std_cmd.raw_arg(arg);
        let mut cmd = tokio::process::Command::from(std_cmd);
        return run_checked(&mut cmd, |status| explorer_status_ok(status.code())).await;
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = path;
        Err("当前系统没有可用的文件管理器".to_owned())
    }
}

pub async fn location(
    State(pool): State<ConnectionPool>,
    State(jobs): State<Arc<RenderJobs>>,
    State(config): State<Arc<RwLock<Config>>>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    Query(file): Query<FileRequest>,
) -> Response {
    let cwd = if file.kind == "recording" {
        config.read().unwrap().recording_root().to_owned()
    } else {
        PathBuf::from(".")
    };
    match resolve_file(&pool, jobs.root(), &cwd, &file).await {
        Ok(path) => Json(FileLocation {
            path: path.to_string_lossy().into_owned(),
            can_open: direct_local(peer.map(|p| p.0.0), &headers) && desktop_available(),
        })
        .into_response(),
        Err(response) => response,
    }
}

pub async fn reveal(
    State(pool): State<ConnectionPool>,
    State(jobs): State<Arc<RenderJobs>>,
    State(config): State<Arc<RwLock<Config>>>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    Json(file): Json<FileRequest>,
) -> Response {
    if !direct_local(peer.map(|p| p.0.0), &headers) {
        return error(StatusCode::FORBIDDEN, "远程访问请复制服务器文件路径");
    }
    if !desktop_available() {
        return error(StatusCode::CONFLICT, "服务没有可用桌面，请复制文件路径");
    }
    let cwd = if file.kind == "recording" {
        config.read().unwrap().recording_root().to_owned()
    } else {
        PathBuf::from(".")
    };
    let path = match resolve_file(&pool, jobs.root(), &cwd, &file).await {
        Ok(path) => path,
        Err(response) => return response,
    };
    match open_native(&path).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(message) => {
            (StatusCode::CONFLICT, format!("{message}，请复制文件路径")).into_response()
        }
    }
}

#[cfg(test)]
mod tests;
