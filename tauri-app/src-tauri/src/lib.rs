//! Desktop shell: runs the biliup Web server inside this process and shows
//! its Web UI in a WebView.

mod data_dir;
mod mobile;

use std::fmt::Write as _;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use std::{fs, io};

use biliup_cli::entry::{self, Logging, ServeOptions};
use biliup_cli::server::api::desktop_session::DESKTOP_SESSION_PATH;
use tauri::async_runtime::{self, JoinHandle};
use tauri::{AppHandle, Manager, RunEvent, Url, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::oneshot;

const DEFAULT_PORT: u16 = 19159;
const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
#[cfg(desktop)]
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);
/// Synchronous fallback bound inside `RunEvent::Exit` when the event loop is
/// torn down directly without going through `CloseRequested` / `ExitRequested`
/// (kept well below Windows's 5 s `HungAppTimeout` / `WM_ENDSESSION` limit).
const EXIT_PUMP_TIMEOUT: Duration = Duration::from_secs(2);
const WINDOW_LABEL: &str = "main";
/// Where Tauri serves the bundled `static/` directory.
#[cfg(any(windows, target_os = "android"))]
const STARTUP_PAGE: &str = "http://tauri.localhost/";
#[cfg(not(any(windows, target_os = "android")))]
const STARTUP_PAGE: &str = "tauri://localhost/";
/// Where the installer puts ffmpeg under the resource directory; the release
/// workflow adds it through `tauri.ffmpeg.conf.json`.
#[cfg(windows)]
const BUNDLED_FFMPEG: [&str; 2] = ["ffmpeg", "ffmpeg.exe"];
#[cfg(all(not(windows), not(target_os = "android")))]
const BUNDLED_FFMPEG: [&str; 2] = ["ffmpeg", "ffmpeg"];
/// Fonts shared by the danmaku preview and FFmpeg (`render-tools/fonts`).
/// Danmaku conversion itself is linked into this executable.
#[cfg(not(target_os = "android"))]
const BUNDLED_RENDER_TOOLS: &str = "render-tools";

struct Server {
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
    port: u16,
    bootstrap_url: Url,
    ready: Arc<AtomicBool>,
}

#[derive(Default)]
struct ServerSlot(Mutex<Option<Server>>);

#[derive(Default)]
struct LoggingSlot(Mutex<Option<Logging>>);

#[derive(Clone)]
struct StartupParams {
    install_dir: PathBuf,
    data_dir: PathBuf,
    downloads_dir: PathBuf,
}

#[derive(Default)]
struct StartupState(Mutex<Option<StartupParams>>);

static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);
static STARTING: AtomicBool = AtomicBool::new(false);

struct StartingGuard;

impl Drop for StartingGuard {
    fn drop(&mut self) {
        STARTING.store(false, Ordering::SeqCst);
    }
}

enum StartupWorkdir {
    Ready {
        install_dir: PathBuf,
        data_dir: PathBuf,
        downloads_dir: PathBuf,
    },
    Deferred {
        install_dir: PathBuf,
    },
    #[cfg(desktop)]
    NeedsPrompt {
        install_dir: PathBuf,
    },
    Failed(String),
}

fn switch_working_dir(data_dir: &Path) -> Result<(), String> {
    fs::create_dir_all(data_dir)
        .and_then(|()| std::env::set_current_dir(data_dir))
        .map_err(|err| format!("无法使用数据目录 {}：{err}", data_dir.display()))
}

#[cfg(target_os = "ios")]
fn configure_ios_downloads_env(downloads_dir: &Path) {
    // Point `biliup-cli`'s `VodDownloadManager` at the user-accessible iOS
    // `Documents/` directory while keeping `data_dir` (`cookies.json`,
    // `data/data.sqlite3`) private inside `Library/Application Support`.
    if downloads_dir.is_absolute() {
        std::env::set_var("BILIUP_VOD_DOWNLOADS_DIR", downloads_dir);
    }
}

/// Resolves and switches into the data directory before `tauri::Builder` creates
/// any plugin, runtime or WebView threads, avoiding multi-threaded `chdir`.
#[cfg(desktop)]
fn prepare_workdir_before_runtime(identifier: &str) -> StartupWorkdir {
    let Some(install_dir) = install_dir() else {
        return StartupWorkdir::Failed("无法确定程序所在目录".into());
    };
    match data_dir::resolve_before_runtime(identifier, &install_dir) {
        Some(Ok(data_dir::InitialDataDir::Ready(data_dir))) => {
            match switch_working_dir(&data_dir) {
                Ok(()) => {
                    let downloads_dir = data_dir::downloads_dir_for(&data_dir);
                    StartupWorkdir::Ready {
                        install_dir,
                        data_dir,
                        downloads_dir,
                    }
                }
                Err(message) => StartupWorkdir::Failed(message),
            }
        }
        Some(Ok(data_dir::InitialDataDir::NeedsPrompt)) => {
            StartupWorkdir::NeedsPrompt { install_dir }
        }
        Some(Err(message)) => StartupWorkdir::Failed(message),
        None => StartupWorkdir::Deferred { install_dir },
    }
}

#[cfg(mobile)]
fn prepare_workdir_before_runtime(_identifier: &str) -> StartupWorkdir {
    StartupWorkdir::Deferred {
        install_dir: PathBuf::new(),
    }
}

fn build_main_window<M: Manager<tauri::Wry>>(manager: &M) -> tauri::Result<WebviewWindow> {
    let builder = WebviewWindowBuilder::new(manager, WINDOW_LABEL, WebviewUrl::default());
    #[cfg(desktop)]
    let builder = builder.title("biliup").inner_size(1280.0, 800.0);
    builder.build()
}

fn spawn_server_startup(
    app: AppHandle,
    window: WebviewWindow,
    install_dir: PathBuf,
    data_dir: PathBuf,
    downloads_dir: PathBuf,
) {
    if let Some(startup_state) = app.try_state::<StartupState>() {
        *startup_state.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(StartupParams {
            install_dir: install_dir.clone(),
            data_dir: data_dir.clone(),
            downloads_dir: downloads_dir.clone(),
        });
    }
    if STARTING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    let starting_guard = StartingGuard;

    let resource_dir = app.path().resource_dir().ok();
    let ffmpeg = bundled_ffmpeg(resource_dir.clone());
    let render_tools = bundled_render_tools(resource_dir);
    if let Some(state) = app.try_state::<mobile::RuntimeState>() {
        state.set_paths(&data_dir, &downloads_dir, ffmpeg.is_some());
    }
    std::thread::spawn(move || {
        let legacy_roots = data_dir::legacy_roots(&install_dir);
        start(
            &app,
            &window,
            &data_dir,
            &legacy_roots,
            ffmpeg,
            render_tools,
            starting_guard,
        );
    });
}

pub(crate) fn active_server_endpoint(app: &AppHandle) -> Option<(u16, Url)> {
    let slot = app.try_state::<ServerSlot>()?;
    let guard = slot.0.lock().unwrap_or_else(PoisonError::into_inner);
    let server = guard.as_ref()?;
    if !server.ready.load(Ordering::SeqCst) {
        return None;
    }
    Some((server.port, server.bootstrap_url.clone()))
}

fn resolve_retry_params(app: &AppHandle) -> Result<StartupParams, String> {
    if let Some(startup_state) = app.try_state::<StartupState>() {
        if let Some(params) = startup_state
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        {
            switch_working_dir(&params.data_dir)?;
            return Ok(params);
        }
    }

    #[cfg(mobile)]
    {
        let (data_dir, downloads_dir) = data_dir::resolve_mobile_data_dir(app)?;
        switch_working_dir(&data_dir)?;
        #[cfg(target_os = "ios")]
        configure_ios_downloads_env(&downloads_dir);
        Ok(StartupParams {
            install_dir: PathBuf::new(),
            data_dir,
            downloads_dir,
        })
    }

    #[cfg(desktop)]
    {
        let install_dir =
            install_dir().ok_or_else(|| "无法确定程序所在目录".to_string())?;
        match data_dir::resolve_with_app(app, &install_dir)? {
            data_dir::InitialDataDir::Ready(data_dir) => {
                switch_working_dir(&data_dir)?;
                let downloads_dir = data_dir::downloads_dir_for(&data_dir);
                Ok(StartupParams {
                    install_dir,
                    data_dir,
                    downloads_dir,
                })
            }
            data_dir::InitialDataDir::NeedsPrompt => {
                Err("请重新打开 biliup 以选择数据目录".to_string())
            }
        }
    }
}

/// Retries embedded server startup when invoked from the local startup page
/// (`#retry-btn` after a startup error).
#[tauri::command]
fn retry_startup(app: AppHandle) -> Result<(), String> {
    if SHUTTING_DOWN.load(Ordering::SeqCst) {
        return Err("应用正在退出，无法重试启动".to_string());
    }
    if STARTING.load(Ordering::SeqCst) {
        return Ok(());
    }
    let window = app
        .get_webview_window(WINDOW_LABEL)
        .ok_or_else(|| "找不到主窗口，请重新打开 biliup".to_string())?;
    if let Some((_port, bootstrap_url)) = active_server_endpoint(&app) {
        window
            .navigate(bootstrap_url)
            .map_err(|err| format!("无法打开 Web UI：{err}"))?;
        return Ok(());
    }

    let params = resolve_retry_params(&app)?;
    let app_clone = app.clone();
    std::thread::spawn(move || {
        stop_server_instance(&app_clone);
        spawn_server_startup(
            app_clone,
            window,
            params.install_dir,
            params.data_dir,
            params.downloads_dir,
        );
    });
    Ok(())
}

/// Restarts the embedded loopback server on mobile when the OS reclaimed the
/// TCP listener while the app was suspended (e.g. on iOS).
#[cfg(mobile)]
pub(crate) fn restart_server_on_resume(app: &AppHandle) {
    if SHUTTING_DOWN.load(Ordering::SeqCst) || STARTING.load(Ordering::SeqCst) {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        stop_server_instance(&app);
        let Some(window) = app.get_webview_window(WINDOW_LABEL) else {
            tracing::warn!("main window unavailable while restarting server on mobile resume");
            return;
        };
        if let Ok(startup_url) = Url::parse(STARTUP_PAGE) {
            let _ = window.navigate(startup_url);
        }
        match resolve_retry_params(&app) {
            Ok(params) => {
                spawn_server_startup(
                    app,
                    window,
                    params.install_dir,
                    params.data_dir,
                    params.downloads_dir,
                );
            }
            Err(message) => {
                tracing::error!("could not resolve data dir on mobile resume restart: {message}");
                show_error(&window, &message);
            }
        }
    });
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    SHUTTING_DOWN.store(false, Ordering::SeqCst);
    STARTING.store(false, Ordering::SeqCst);
    let context = tauri::generate_context!();
    let startup_dir = prepare_workdir_before_runtime(&context.config().identifier);

    let builder = tauri::Builder::default();
    #[cfg(desktop)]
    let builder = builder
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            focus_or_reopen_main_window(app);
        }))
        .plugin(tauri_plugin_dialog::init());

    let app = builder
        .manage(ServerSlot::default())
        .manage(LoggingSlot::default())
        .manage(StartupState::default())
        .manage(mobile::RuntimeState::new(mobile::initial_runtime_info()))
        .invoke_handler(tauri::generate_handler![
            mobile::get_runtime_info,
            retry_startup
        ])
        .setup(move |app| {
            let startup_dir = match startup_dir {
                StartupWorkdir::Deferred { install_dir } => {
                    #[cfg(mobile)]
                    {
                        match data_dir::resolve_mobile_data_dir(app.handle()) {
                            Ok((data_dir, downloads_dir)) => match switch_working_dir(&data_dir) {
                                Ok(()) => {
                                    #[cfg(target_os = "ios")]
                                    configure_ios_downloads_env(&downloads_dir);
                                    StartupWorkdir::Ready {
                                        install_dir,
                                        data_dir,
                                        downloads_dir,
                                    }
                                }
                                Err(message) => StartupWorkdir::Failed(message),
                            },
                            Err(message) => StartupWorkdir::Failed(message),
                        }
                    }
                    #[cfg(desktop)]
                    match data_dir::resolve_with_app(app.handle(), &install_dir) {
                        Ok(data_dir::InitialDataDir::Ready(data_dir)) => {
                            match switch_working_dir(&data_dir) {
                                Ok(()) => {
                                    let downloads_dir = data_dir::downloads_dir_for(&data_dir);
                                    StartupWorkdir::Ready {
                                        install_dir,
                                        data_dir,
                                        downloads_dir,
                                    }
                                }
                                Err(message) => StartupWorkdir::Failed(message),
                            }
                        }
                        Ok(data_dir::InitialDataDir::NeedsPrompt) => {
                            StartupWorkdir::NeedsPrompt { install_dir }
                        }
                        Err(message) => StartupWorkdir::Failed(message),
                    }
                }
                other => other,
            };

            match startup_dir {
                StartupWorkdir::Ready {
                    install_dir,
                    data_dir,
                    downloads_dir,
                } => {
                    let window = build_main_window(app)?;
                    spawn_server_startup(
                        app.handle().clone(),
                        window,
                        install_dir,
                        data_dir,
                        downloads_dir,
                    );
                }
                StartupWorkdir::Failed(message) => {
                    let window = build_main_window(app)?;
                    show_error(&window, &message);
                }
                #[cfg(desktop)]
                StartupWorkdir::NeedsPrompt { install_dir } => {
                    // Prompt before creating any WebView window; apply `set_current_dir`
                    // on the main thread prior to building the WebView and starting the server.
                    let app_handle = app.handle().clone();
                    std::thread::spawn(move || {
                        let legacy_roots = data_dir::legacy_roots(&install_dir);
                        let picked =
                            data_dir::prompt(&app_handle, None, &install_dir, &legacy_roots);
                        let main_app = app_handle.clone();
                        let _ = app_handle.run_on_main_thread(move || match picked {
                            Ok(Some(data_dir)) => match switch_working_dir(&data_dir) {
                                Ok(()) => {
                                    let downloads_dir = data_dir::downloads_dir_for(&data_dir);
                                    if let Ok(window) = build_main_window(&main_app) {
                                        spawn_server_startup(
                                            main_app,
                                            window,
                                            install_dir,
                                            data_dir,
                                            downloads_dir,
                                        );
                                    }
                                }
                                Err(message) => {
                                    if let Ok(window) = build_main_window(&main_app) {
                                        show_error(&window, &message);
                                    }
                                }
                            },
                            Ok(None) => main_app.exit(0),
                            Err(message) => {
                                if let Ok(window) = build_main_window(&main_app) {
                                    show_error(&window, &message);
                                }
                            }
                        });
                    });
                }
                StartupWorkdir::Deferred { .. } => unreachable!(),
            }
            Ok(())
        })
        .build(context);

    match app {
        Ok(app) => app.run(|app, event| match event {
            #[cfg(desktop)]
            RunEvent::WindowEvent {
                label,
                event: tauri::WindowEvent::CloseRequested { api, .. },
                ..
            } if label == WINDOW_LABEL => {
                if request_async_shutdown(app) {
                    api.prevent_close();
                }
            }
            #[cfg(desktop)]
            RunEvent::ExitRequested {
                code: None, api, ..
            } => {
                if request_async_shutdown(app) {
                    api.prevent_exit();
                }
            }
            #[cfg(mobile)]
            RunEvent::Resumed => {
                mobile::handle_mobile_resume(app);
            }
            RunEvent::Exit => {
                stop_server(app);
            }
            _ => {}
        }),
        Err(err) => {
            eprintln!("[biliup] failed to start the app: {err}");
            #[cfg(desktop)]
            std::process::exit(1);
        }
    }
}

/// Migrates legacy data and starts the server inside the already-prepared
/// working directory (`data_dir`). Failures are shown in the window instead of
/// aborting the app.
fn start(
    app: &AppHandle,
    window: &WebviewWindow,
    data_dir: &Path,
    legacy_roots: &[PathBuf],
    ffmpeg: Option<PathBuf>,
    render_tools: Option<PathBuf>,
    starting_guard: StartingGuard,
) {
    if let Err(err) = fs::create_dir_all(data_dir) {
        show_error(
            window,
            &format!("无法使用数据目录 {}：{err}", data_dir.display()),
        );
        return;
    }
    let env_filter = std::env::var("RUST_LOG").ok();
    let logging = entry::init_tracing_with(
        &entry::log_filter_directives(None, env_filter.as_deref()),
        true,
    );
    let log_handle = logging.handle();
    if let Some(logging_slot) = app.try_state::<LoggingSlot>() {
        let mut slot = logging_slot
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // Preserve the initial `Logging` guard so its non-blocking file appender
        // stays alive across startup retries and mobile resume restarts.
        if slot.is_none() {
            *slot = Some(logging);
        }
    }
    tracing::info!(
        data_dir = %data_dir.display(),
        platform = mobile::current_platform(),
        "{}",
        if mobile::is_mobile_platform() {
            "biliup mobile starting"
        } else {
            "biliup desktop starting"
        }
    );
    match &ffmpeg {
        Some(path) => tracing::info!(path = %path.display(), "bundled ffmpeg found"),
        None => tracing::info!("no bundled ffmpeg; using the ffmpeg_path setting or PATH"),
    }

    if let Some(legacy_dir) = data_dir::find_legacy_root(legacy_roots) {
        match data_dir::migrate_legacy_data(legacy_dir, data_dir) {
            Ok(true) => tracing::info!(
                from = %legacy_dir.join("data").display(),
                to = %data_dir.join("data").display(),
                "copied data/ left by a previous version; the original is kept"
            ),
            Ok(false) => {}
            Err(err) => {
                tracing::error!("migrating legacy data failed: {err}");
                show_error(
                    window,
                    &format!(
                        "无法把旧版数据从 {} 复制到 {}：{err}\n请确认旧版 biliup 已退出后重新打开。",
                        legacy_dir.join("data").display(),
                        data_dir.join("data").display()
                    ),
                );
                return;
            }
        }
    }

    let listener = match bind_listener() {
        Ok(listener) => listener,
        Err(err) => {
            tracing::error!("could not open a local port: {err}");
            show_error(window, &format!("无法监听本地端口：{err}"));
            return;
        }
    };
    let port = match listener.local_addr() {
        Ok(addr) => addr.port(),
        Err(err) => {
            show_error(window, &format!("无法监听本地端口：{err}"));
            return;
        }
    };
    if port != DEFAULT_PORT {
        tracing::warn!(
            port,
            "port {DEFAULT_PORT} is in use, using a free port instead"
        );
    }
    if let Some(state) = app.try_state::<mobile::RuntimeState>() {
        state.set_server_port(port);
    }

    let session_token = entry::generate_desktop_session_token();
    let bootstrap_url = match desktop_bootstrap_url(port, &session_token) {
        Ok(url) => url,
        Err(err) => {
            tracing::error!("invalid desktop bootstrap url on port {port}: {err}");
            show_error(window, &format!("无法构建桌面会话引导地址：{err}"));
            return;
        }
    };

    let (stop, stopped) = oneshot::channel::<()>();
    let options = ServeOptions {
        bind: Ipv4Addr::LOCALHOST.to_string(),
        port,
        auth: false,
        secure_session_cookie: false,
        config: None,
        user_cookie: data_dir.join("cookies.json"),
        work_dir: None,
        log_handle,
        ffmpeg,
        render_tools_dir: render_tools,
        fleet: Default::default(),
        listener: Some(listener),
        shutdown: Some(Box::pin(async move {
            let _ = stopped.await;
        })),
    };

    let failed = Arc::new(AtomicBool::new(false));
    let ready = Arc::new(AtomicBool::new(false));
    let task = {
        let failed = failed.clone();
        let ready = ready.clone();
        let window = window.clone();
        async_runtime::spawn(async move {
            if let Err(err) = entry::serve_with_desktop_token(options, Some(session_token)).await {
                failed.store(true, Ordering::SeqCst);
                ready.store(false, Ordering::SeqCst);
                tracing::error!("biliup server stopped: {err:?}");
                show_error(&window, &format!("{err:?}"));
            }
        })
    };
    let server = Server {
        stop: Some(stop),
        task: Some(task),
        port,
        bootstrap_url: bootstrap_url.clone(),
        ready: ready.clone(),
    };
    if let Some(slot) = app.try_state::<ServerSlot>() {
        *slot.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(server);
    }

    let app = app.clone();
    let window = window.clone();
    async_runtime::spawn(async move {
        let _starting_guard = starting_guard;
        let started = Instant::now();
        loop {
            if failed.load(Ordering::SeqCst) {
                return;
            }
            if web_ui_ready(port).await {
                break;
            }
            if started.elapsed() > STARTUP_TIMEOUT {
                tracing::error!(port, "Web UI did not become ready in time");
                show_error(
                    &window,
                    &format!(
                        "服务在 {} 秒内没有就绪（端口 {port}）",
                        STARTUP_TIMEOUT.as_secs()
                    ),
                );
                return;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        ready.store(true, Ordering::SeqCst);
        let public_url = format!("http://127.0.0.1:{port}/");
        tracing::info!(url = %public_url, "Web UI ready");
        let target_window = app.get_webview_window(WINDOW_LABEL).unwrap_or(window);
        if let Err(err) = target_window.navigate(bootstrap_url) {
            tracing::error!("could not open the Web UI: {err}");
        }
    });
}

/// Starts asynchronous server shutdown without blocking the main UI message pump.
/// Returns `true` when an embedded server is active and exit should wait for
/// the background shutdown task to call `app.exit(0)`.
#[cfg(desktop)]
fn request_async_shutdown(app: &AppHandle) -> bool {
    let Some(slot) = app.try_state::<ServerSlot>() else {
        return false;
    };
    let has_running_server = slot
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .is_some_and(|server| server.task.is_some());
    if !has_running_server && SHUTTING_DOWN.load(Ordering::SeqCst) {
        return true;
    }
    if !has_running_server {
        return false;
    }
    if SHUTTING_DOWN
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
    {
        if let Some(window) = app.get_webview_window(WINDOW_LABEL) {
            let _ = window.hide();
        }
        let app = app.clone();
        async_runtime::spawn(async move {
            shutdown_server_with_timeout(&app, SHUTDOWN_TIMEOUT).await;
            app.exit(0);
        });
    }
    true
}

#[cfg(desktop)]
async fn shutdown_server_with_timeout(app: &AppHandle, timeout: Duration) {
    let server = app
        .try_state::<ServerSlot>()
        .and_then(|slot| take(&slot.0));
    if let Some(mut server) = server {
        server.ready.store(false, Ordering::SeqCst);
        if let Some(stop) = server.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = server.task.take() {
            match tokio::time::timeout(timeout, task).await {
                Ok(_) => tracing::info!("biliup server stopped"),
                Err(_) => tracing::warn!(
                    "biliup server did not stop within {} s, exiting anyway",
                    timeout.as_secs()
                ),
            }
        }
    }
    if let Some(logging) = app.try_state::<LoggingSlot>() {
        drop(take(&logging.0));
    }
}

/// Stops the currently managed server instance without tearing down app-wide
/// tracing file logging (used by startup retry and mobile resume recovery).
fn stop_server_instance(app: &AppHandle) {
    let server = app
        .try_state::<ServerSlot>()
        .and_then(|slot| take(&slot.0));
    let Some(mut server) = server else {
        return;
    };
    server.ready.store(false, Ordering::SeqCst);
    if let Some(stop) = server.stop.take() {
        let _ = stop.send(());
    }
    if let Some(task) = server.task.take() {
        let stopped =
            async_runtime::block_on(async { tokio::time::timeout(EXIT_PUMP_TIMEOUT, task).await });
        match stopped {
            Ok(_) => tracing::info!("biliup server stopped"),
            Err(_) => tracing::warn!(
                "biliup server did not stop within {} s, exiting anyway",
                EXIT_PUMP_TIMEOUT.as_secs()
            ),
        }
    }
}

/// Fallback cleanup inside `RunEvent::Exit` when the event loop is terminated
/// directly without `CloseRequested`. Bounded by `EXIT_PUMP_TIMEOUT` (2 s) so
/// the main UI message pump is never blocked for 10 s.
fn stop_server(app: &AppHandle) {
    stop_server_instance(app);
    if let Some(logging) = app.try_state::<LoggingSlot>() {
        drop(take(&logging.0));
    }
}

fn take<T>(slot: &Mutex<Option<T>>) -> Option<T> {
    slot.lock().unwrap_or_else(PoisonError::into_inner).take()
}

/// Binds 127.0.0.1:19159, or a free port when that one is taken.
fn bind_listener() -> io::Result<std::net::TcpListener> {
    async_runtime::block_on(async {
        match listen(DEFAULT_PORT) {
            Ok(listener) => Ok(listener),
            Err(err) => {
                tracing::warn!("could not listen on port {DEFAULT_PORT}: {err}");
                listen(0)
            }
        }
    })
}

/// Must run inside the tokio runtime.
fn listen(port: u16) -> io::Result<std::net::TcpListener> {
    let socket = tokio::net::TcpSocket::new_v4()?;
    // Same as `biliup server`: lets a restart reuse the port while old
    // connections are in TIME_WAIT. Not set on Windows, where it would allow
    // two processes to share the port.
    #[cfg(unix)]
    socket.set_reuseaddr(true)?;
    socket.bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))?;
    socket.listen(1024)?.into_std()
}

async fn web_ui_ready(port: u16) -> bool {
    let request = async {
        let mut stream = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .await?;
        let mut head = [0u8; 12];
        stream.read_exact(&mut head).await?;
        io::Result::Ok(head.starts_with(b"HTTP/1.1 200"))
    };
    matches!(
        tokio::time::timeout(Duration::from_secs(5), request).await,
        Ok(Ok(true))
    )
}

fn bundled_ffmpeg(resource_dir: Option<PathBuf>) -> Option<PathBuf> {
    #[cfg(target_os = "android")]
    {
        mobile::discover_android_ffmpeg(resource_dir.as_deref())
    }
    #[cfg(not(target_os = "android"))]
    {
        // On Windows resource_dir() is a `\\?\` path; this one ends up in logs and GET /v1/tools.
        let mut path = dunce::simplified(&resource_dir?).to_path_buf();
        path.extend(BUNDLED_FFMPEG);
        Some(path).filter(|path| path.is_file())
    }
}

fn bundled_render_tools(resource_dir: Option<PathBuf>) -> Option<PathBuf> {
    #[cfg(target_os = "android")]
    {
        // `app.path().resource_dir()` returns `asset://localhost/` on Android,
        // which is not a readable filesystem directory.
        let _ = resource_dir;
        None
    }
    #[cfg(not(target_os = "android"))]
    {
        let path = dunce::simplified(&resource_dir?)
            .to_path_buf()
            .join(BUNDLED_RENDER_TOOLS);
        Some(path).filter(|path| path.is_dir())
    }
}

/// Where this executable lives. The old PyInstaller sidecar used it as its
/// working directory, so an older install may have left data/ there.
#[cfg(desktop)]
fn install_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()?
        .parent()
        .map(Path::to_path_buf)
}

/// Shows `message` on the bundled startup page via `#error=…`.
fn show_error(window: &WebviewWindow, message: &str) {
    let current = window.url().ok().filter(|url| url.scheme() != "about");
    if current.as_ref().is_some_and(|url| url.port().is_some()) {
        // Already on the Web UI; the server stopped after it had started.
        return;
    }
    let Some(mut url) = current.or_else(|| Url::parse(STARTUP_PAGE).ok()) else {
        return;
    };
    url.set_fragment(Some(&format!("error={}", percent_encode(message))));
    if let Err(err) = window.navigate(url) {
        tracing::error!("could not show the startup error: {err}");
    }
}

fn desktop_bootstrap_url(port: u16, token: &str) -> Result<Url, String> {
    let mut url = Url::parse(&format!("http://127.0.0.1:{port}{DESKTOP_SESSION_PATH}"))
        .map_err(|err| err.to_string())?;
    url.query_pairs_mut().append_pair("token", token);
    Ok(url)
}

fn should_rebootstrap_window_url(current: Option<&Url>, port: u16) -> bool {
    let Some(url) = current else {
        return true;
    };
    if url.scheme() == "about" {
        return true;
    }
    if url.port() != Some(port) {
        // Stay on the startup error screen if startup failed; otherwise bootstrap into Web UI.
        return !url
            .fragment()
            .is_some_and(|frag| frag.starts_with("error="));
    }
    // If the WebView lost its session cookie and bounced to `/login`, re-bootstrap cleanly.
    matches!(url.path().trim_end_matches('/'), "/login" | "/login.html")
}

#[cfg(desktop)]
fn focus_or_reopen_main_window(app: &AppHandle) {
    if SHUTTING_DOWN.load(Ordering::SeqCst) {
        return;
    }
    if let Some(window) = app.get_webview_window(WINDOW_LABEL) {
        if let Some((port, bootstrap_url)) = active_server_endpoint(app) {
            let current = window.url().ok();
            if should_rebootstrap_window_url(current.as_ref(), port) {
                let _ = window.navigate(bootstrap_url);
            }
        }
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
        return;
    }

    let has_server = app
        .try_state::<ServerSlot>()
        .is_some_and(|slot| slot.0.lock().unwrap_or_else(PoisonError::into_inner).is_some());
    if !has_server {
        return;
    }
    let initial_url = match active_server_endpoint(app) {
        Some((_port, bootstrap_url)) => WebviewUrl::External(bootstrap_url),
        None => WebviewUrl::default(),
    };
    if let Ok(window) = WebviewWindowBuilder::new(app, WINDOW_LABEL, initial_url)
        .title("biliup")
        .inner_size(1280.0, 800.0)
        .build()
    {
        let _ = window.set_focus();
    }
}

fn percent_encode(text: &str) -> String {
    text.bytes().fold(String::new(), |mut out, byte| {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            out.push(byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
        out
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use biliup_cli::server::api::desktop_session::DESKTOP_CSP;

    #[test]
    fn percent_encoding_round_trips_through_decode_uri_component() {
        assert_eq!(percent_encode("a b/ç%"), "a%20b%2F%C3%A7%25");
    }

    #[test]
    fn exit_pump_fallback_timeout_stays_below_windows_hung_threshold() {
        assert!(EXIT_PUMP_TIMEOUT <= Duration::from_secs(3));
        #[cfg(desktop)]
        assert!(EXIT_PUMP_TIMEOUT < SHUTDOWN_TIMEOUT);
    }

    #[test]
    fn bundled_ffmpeg_is_used_only_when_installed() {
        let resources = std::env::temp_dir().join(format!(
            "biliup-desktop-test-resources-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&resources);
        fs::create_dir_all(&resources).unwrap();
        assert_eq!(bundled_ffmpeg(Some(resources.clone())), None);
        assert_eq!(bundled_ffmpeg(None), None);
        let ffmpeg = resources.join("ffmpeg").join(BUNDLED_FFMPEG[1]);
        fs::create_dir_all(ffmpeg.parent().unwrap()).unwrap();
        fs::write(&ffmpeg, b"").unwrap();
        assert_eq!(bundled_ffmpeg(Some(resources.clone())), Some(ffmpeg));
        fs::remove_dir_all(&resources).unwrap();
    }

    #[test]
    fn desktop_bootstrap_url_uses_256_bit_token_on_loopback_handshake_route() {
        let token = entry::generate_desktop_session_token();
        assert_eq!(token.len(), 64);
        assert!(token
            .chars()
            .all(|ch| ch.is_ascii_digit() || ('a'..='f').contains(&ch)));
        let url = desktop_bootstrap_url(19159, &token).unwrap();
        assert_eq!(url.scheme(), "http");
        assert_eq!(url.host_str(), Some("127.0.0.1"));
        assert_eq!(url.port(), Some(19159));
        assert_eq!(url.path(), DESKTOP_SESSION_PATH);
        assert_eq!(url.query(), Some(format!("token={token}")).as_deref());
    }

    #[test]
    fn single_instance_reopen_preserves_active_session_and_recovers_login_bounce() {
        let parse = |raw: &str| Url::parse(raw).unwrap();
        assert!(should_rebootstrap_window_url(None, 19159));
        assert!(should_rebootstrap_window_url(
            Some(&parse("about:blank")),
            19159
        ));
        assert!(should_rebootstrap_window_url(
            Some(&parse("http://tauri.localhost/")),
            19159
        ));
        assert!(should_rebootstrap_window_url(
            Some(&parse("tauri://localhost/")),
            19159
        ));
        assert!(!should_rebootstrap_window_url(
            Some(&parse("http://tauri.localhost/#error=boom")),
            19159
        ));
        assert!(!should_rebootstrap_window_url(
            Some(&parse("http://127.0.0.1:19159/")),
            19159
        ));
        assert!(!should_rebootstrap_window_url(
            Some(&parse("http://127.0.0.1:19159/workbench/projects")),
            19159
        ));
        assert!(should_rebootstrap_window_url(
            Some(&parse("http://127.0.0.1:19159/login?next=%2F")),
            19159
        ));
        assert!(should_rebootstrap_window_url(
            Some(&parse("http://127.0.0.1:19159/login/?next=%2F")),
            19159
        ));
        assert!(should_rebootstrap_window_url(
            Some(&parse("http://127.0.0.1:19159/login.html?next=%2F")),
            19159
        ));
    }

    #[test]
    fn tauri_conf_csp_matches_server_desktop_csp_and_blocks_remote_script_injection() {
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let csp = conf["app"]["security"]["csp"]
            .as_str()
            .expect("tauri.conf.json must define a non-null CSP string");
        assert_eq!(csp, DESKTOP_CSP);

        let directives: std::collections::HashMap<&str, &str> = csp
            .split(';')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(|part| part.split_once(' ').expect("directive with sources"))
            .collect();

        let script_src = directives["script-src"];
        assert!(script_src.contains("'self'"));
        assert!(script_src.contains("'wasm-unsafe-eval'"));
        assert!(
            !script_src
                .split_whitespace()
                .any(|token| { matches!(token, "'unsafe-eval'" | "http:" | "https:" | "*") }),
            "script-src must not permit remote scripts or arbitrary eval: {script_src}"
        );
        let style_src = directives["style-src"];
        assert!(style_src.contains("'unsafe-inline'"));
        assert!(
            !style_src
                .split_whitespace()
                .any(|token| matches!(token, "http:" | "https:" | "*")),
            "style-src must not permit remote stylesheets: {style_src}"
        );
        assert_eq!(directives["object-src"], "'none'");
        assert_eq!(directives["base-uri"], "'self'");
        assert!(directives["worker-src"].contains("blob:"));
        assert!(directives["worker-src"].contains("data:"));
        assert!(directives["img-src"]
            .split_whitespace()
            .any(|t| t == "https:"));
        assert!(directives["img-src"]
            .split_whitespace()
            .any(|t| t == "http:"));
        assert!(directives["media-src"]
            .split_whitespace()
            .any(|t| t == "https:"));
        assert!(directives["media-src"]
            .split_whitespace()
            .any(|t| t == "http:"));
        assert!(directives["media-src"].contains("blob:"));
        assert!(directives["connect-src"].contains("http://127.0.0.1:*"));
        assert!(directives["connect-src"].contains("ws://127.0.0.1:*"));
        assert!(directives["connect-src"].contains("ipc:"));
        assert!(directives["connect-src"].contains("http://ipc.localhost"));
        assert!(directives["connect-src"]
            .split_whitespace()
            .any(|t| t == "https:"));
        assert!(directives["connect-src"]
            .split_whitespace()
            .any(|t| t == "http:"));
    }

    #[test]
    fn startup_page_matches_platform_convention() {
        #[cfg(any(windows, target_os = "android"))]
        assert_eq!(STARTUP_PAGE, "http://tauri.localhost/");
        #[cfg(not(any(windows, target_os = "android")))]
        assert_eq!(STARTUP_PAGE, "tauri://localhost/");
    }

    #[test]
    fn mobile_data_dir_keeps_ios_state_private_and_maps_downloads_to_documents() {
        let ios_doc = PathBuf::from("/var/mobile/Documents");
        let ios_data = PathBuf::from("/var/mobile/Library/Application Support/com.biliup.app");
        let android_data = PathBuf::from("/data/user/0/com.biliup.app/files");

        assert_eq!(
            data_dir::select_mobile_dirs(true, Some(ios_doc.clone()), Some(ios_data.clone()))
                .unwrap(),
            (ios_data.clone(), ios_doc.clone())
        );
        assert_eq!(
            data_dir::select_mobile_dirs(true, None, Some(ios_data.clone())).unwrap(),
            (ios_data.clone(), ios_data.join("downloads"))
        );
        // Never leak private cookies/SQLite into Documents if app_data_dir is unavailable.
        assert!(data_dir::select_mobile_dirs(true, Some(ios_doc.clone()), None).is_err());

        assert_eq!(
            data_dir::select_mobile_dirs(
                false,
                Some(ios_doc),
                Some(android_data.clone())
            )
            .unwrap(),
            (android_data.clone(), android_data.join("downloads"))
        );
        assert!(data_dir::select_mobile_dirs(false, None, None).is_err());
        assert_eq!(
            data_dir::downloads_dir_for(&android_data),
            android_data.join("downloads")
        );
    }

    #[test]
    fn android_config_override_clears_unreadable_render_tools_resources() {
        fn merge_rfc7396(target: &mut serde_json::Value, patch: &serde_json::Value) {
            if let serde_json::Value::Object(patch_map) = patch {
                if !target.is_object() {
                    *target = serde_json::Value::Object(serde_json::Map::new());
                }
                let target_map = target.as_object_mut().unwrap();
                for (key, value) in patch_map {
                    if value.is_null() {
                        target_map.remove(key);
                    } else {
                        merge_rfc7396(
                            target_map
                                .entry(key.clone())
                                .or_insert(serde_json::Value::Null),
                            value,
                        );
                    }
                }
            } else {
                *target = patch.clone();
            }
        }

        let mut base: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let android: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.android.conf.json")).unwrap();
        merge_rfc7396(&mut base, &android);

        assert_eq!(base["identifier"], "com.biliup.app");
        assert_eq!(base["bundle"]["resources"], serde_json::json!([]));
    }

    #[test]
    fn runtime_info_serializes_expected_fields() {
        let info = mobile::RuntimeInfo {
            platform: mobile::current_platform().to_string(),
            is_mobile: mobile::is_mobile_platform(),
            data_dir: Some("/data/app".into()),
            downloads_dir: Some("/data/app/downloads".into()),
            server_port: Some(19159),
            bundled_ffmpeg: true,
        };
        let state = mobile::RuntimeState::new(mobile::initial_runtime_info());
        state.set_paths(Path::new("/data/app"), Path::new("/data/app/downloads"), true);
        state.set_server_port(19159);
        assert_eq!(state.snapshot(), info);

        let json = serde_json::to_value(&info).unwrap();
        assert_eq!(json["platform"], mobile::current_platform());
        assert_eq!(json["is_mobile"], mobile::is_mobile_platform());
        assert_eq!(json["data_dir"], "/data/app");
        assert_eq!(json["downloads_dir"], "/data/app/downloads");
        assert_eq!(json["server_port"], 19159);
        assert_eq!(json["bundled_ffmpeg"], true);
    }

    #[test]
    fn android_ffmpeg_discovery_parses_proc_maps_and_checks_candidates() {
        let maps = "\
7a12340000-7a12350000 r-xp 00000000 fd:00 123 /system/lib64/libc.so\n\
7a99990000-7a999a0000 r-xp 00000000 fd:00 321 /data/app/~~xyz/com.biliup.app-abc/base.apk!/lib/arm64-v8a/libbiliup_desktop_lib.so\n\
7b12340000-7b12350000 r-xp 00000000 fd:00 456 /data/app/~~xyz/com.biliup.app-abc/lib/arm64/libbiliup_desktop_lib.so\n\
7c12340000-7c12350000 r-xp 00000000 fd:00 789 /data/app/~~other/lib/arm64/libother.so\n";
        assert_eq!(
            mobile::parse_native_lib_dir_from_proc_maps(maps),
            Some(PathBuf::from("/data/app/~~xyz/com.biliup.app-abc/lib/arm64"))
        );
        let apk_only_maps = "\
7a99990000-7a999a0000 r-xp 00000000 fd:00 321 /data/app/~~xyz/com.biliup.app-abc/base.apk!/lib/arm64-v8a/libbiliup_desktop_lib.so\n";
        assert_eq!(mobile::parse_native_lib_dir_from_proc_maps(apk_only_maps), None);

        let root = std::env::temp_dir().join(format!(
            "biliup-android-ffmpeg-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let native_dir = root.join("native");
        let resource_dir = root.join("res");
        fs::create_dir_all(&native_dir).unwrap();
        fs::create_dir_all(&resource_dir).unwrap();

        let candidates =
            mobile::android_ffmpeg_candidates(Some(&native_dir), None, Some(&resource_dir));
        assert_eq!(mobile::find_existing_ffmpeg(&candidates), None);
        assert_eq!(candidates[0], native_dir.join("libffmpeg.so"));

        let libffmpeg = native_dir.join("libffmpeg.so");
        fs::write(&libffmpeg, b"").unwrap();
        assert_eq!(mobile::find_existing_ffmpeg(&candidates), Some(libffmpeg));
        fs::remove_dir_all(&root).unwrap();
    }
}
