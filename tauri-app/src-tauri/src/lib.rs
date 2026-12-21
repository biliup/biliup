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
use serde::Serialize;
use tauri::async_runtime::{self, JoinHandle};
use tauri::{AppHandle, Manager, RunEvent, Url, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::oneshot;

const DEFAULT_PORT: u16 = 19159;
const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
const STARTUP_NAVIGATE_THROTTLE: Duration = Duration::from_millis(1500);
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

#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum StartupPhase {
    #[default]
    Starting,
    Ready,
    Failed(String),
}

#[derive(Debug, Clone, Default)]
struct StartupPhaseState {
    phase: StartupPhase,
    last_navigation: Option<Instant>,
}

#[derive(Default)]
struct StartupPhaseSlot(Mutex<StartupPhaseState>);

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
enum StartupPollResult {
    Starting,
    Navigating,
    Failed { message: String },
    Ignored,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StartupPollDecision {
    Ignore,
    Starting,
    Navigate(Url),
    AlreadyNavigating,
    Failed(String),
}

/// Ensures `rustls` has a deterministic process-wide default `CryptoProvider` (`ring`).
pub(crate) fn ensure_rustls_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

fn set_startup_phase(app: &AppHandle, phase: StartupPhase) {
    if let Some(slot) = app.try_state::<StartupPhaseSlot>() {
        let mut state = slot.0.lock().unwrap_or_else(PoisonError::into_inner);
        if matches!(phase, StartupPhase::Starting | StartupPhase::Failed(_)) {
            state.last_navigation = None;
        }
        state.phase = phase;
    }
}

pub(crate) fn record_startup_navigation(app: &AppHandle) {
    if let Some(slot) = app.try_state::<StartupPhaseSlot>() {
        slot.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .last_navigation = Some(Instant::now());
    }
}

fn should_throttle_startup_navigation(last_navigation: Option<Instant>, now: Instant) -> bool {
    last_navigation
        .is_some_and(|last| now.saturating_duration_since(last) < STARTUP_NAVIGATE_THROTTLE)
}

pub(crate) fn report_startup_error(app: &AppHandle, window: &WebviewWindow, message: &str) {
    set_startup_phase(app, StartupPhase::Failed(message.to_string()));
    show_error(window, message);
}

pub(crate) fn is_trusted_startup_origin(url: &Url) -> bool {
    if url.port().is_some() {
        return false;
    }
    match url.scheme() {
        "tauri" => url.host_str() == Some("localhost"),
        "http" | "https" => url.host_str() == Some("tauri.localhost"),
        _ => false,
    }
}

fn is_retry_startup_allowed(current_url: Option<&Url>) -> bool {
    current_url.is_some_and(is_trusted_startup_origin)
}

fn decide_startup_poll(
    current_url: Option<&Url>,
    phase: StartupPhase,
    active_bootstrap_url: Option<Url>,
    last_navigation: Option<Instant>,
    now: Instant,
) -> StartupPollDecision {
    if !current_url.is_some_and(is_trusted_startup_origin) {
        return StartupPollDecision::Ignore;
    }
    match phase {
        StartupPhase::Failed(message) => StartupPollDecision::Failed(message),
        StartupPhase::Starting | StartupPhase::Ready => match active_bootstrap_url {
            Some(bootstrap_url) => {
                if should_throttle_startup_navigation(last_navigation, now) {
                    StartupPollDecision::AlreadyNavigating
                } else {
                    StartupPollDecision::Navigate(bootstrap_url)
                }
            }
            None => StartupPollDecision::Starting,
        },
    }
}

static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);
static STARTING: AtomicBool = AtomicBool::new(false);

#[cfg(mobile)]
pub(crate) fn is_startup_in_progress() -> bool {
    STARTING.load(Ordering::SeqCst)
}

#[derive(Debug)]
struct StartingGuard {
    flag: &'static AtomicBool,
}

impl StartingGuard {
    fn try_acquire() -> Option<Self> {
        Self::try_acquire_flag(&STARTING)
    }

    fn try_acquire_flag(flag: &'static AtomicBool) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| Self { flag })
    }
}

impl Drop for StartingGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
    }
}

#[cfg(any(mobile, test))]
fn try_spawn_guarded<B, F>(
    flag: &'static AtomicBool,
    before_spawn: B,
    work: F,
) -> Option<std::thread::JoinHandle<()>>
where
    B: FnOnce(),
    F: FnOnce(StartingGuard) + Send + 'static,
{
    let guard = StartingGuard::try_acquire_flag(flag)?;
    before_spawn();
    Some(std::thread::spawn(move || work(guard)))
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

fn spawn_server_startup_inner(
    app: &AppHandle,
    window: &WebviewWindow,
    install_dir: &Path,
    data_dir: &Path,
    downloads_dir: &Path,
    starting_guard: StartingGuard,
) {
    if let Some(startup_state) = app.try_state::<StartupState>() {
        *startup_state
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(StartupParams {
            install_dir: install_dir.to_path_buf(),
            data_dir: data_dir.to_path_buf(),
            downloads_dir: downloads_dir.to_path_buf(),
        });
    }
    set_startup_phase(app, StartupPhase::Starting);

    let resource_dir = app.path().resource_dir().ok();
    let app_data_dir = app.path().app_data_dir().ok();
    let ffmpeg = bundled_ffmpeg(resource_dir.clone());
    let render_tools =
        bundled_render_tools(resource_dir, app_data_dir.as_deref().or(Some(data_dir)));
    if let Some(state) = app.try_state::<mobile::RuntimeState>() {
        state.set_paths(data_dir, downloads_dir, ffmpeg.is_some());
    }
    let legacy_roots = data_dir::legacy_roots(install_dir);
    start(
        app,
        window,
        data_dir,
        &legacy_roots,
        ffmpeg,
        render_tools,
        starting_guard,
    );
}

fn spawn_server_startup_with_guard(
    app: AppHandle,
    window: WebviewWindow,
    install_dir: PathBuf,
    data_dir: PathBuf,
    downloads_dir: PathBuf,
    starting_guard: StartingGuard,
) {
    set_startup_phase(&app, StartupPhase::Starting);
    std::thread::spawn(move || {
        spawn_server_startup_inner(
            &app,
            &window,
            &install_dir,
            &data_dir,
            &downloads_dir,
            starting_guard,
        );
    });
}

fn spawn_server_startup(
    app: AppHandle,
    window: WebviewWindow,
    install_dir: PathBuf,
    data_dir: PathBuf,
    downloads_dir: PathBuf,
) {
    let Some(starting_guard) = StartingGuard::try_acquire() else {
        return;
    };
    spawn_server_startup_with_guard(
        app,
        window,
        install_dir,
        data_dir,
        downloads_dir,
        starting_guard,
    );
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

/// Self-healing startup probe invoked by the bundled `static/index.html` page.
///
/// For security, this command only acts when the calling window is still on the
/// trusted local Tauri startup origin (`tauri.localhost` / `tauri://localhost`)
/// and navigates directly from Rust without exposing the session `bootstrap_url`
/// to JavaScript.
#[tauri::command]
fn poll_startup_navigation(app: AppHandle, window: WebviewWindow) -> StartupPollResult {
    if SHUTTING_DOWN.load(Ordering::SeqCst) {
        return StartupPollResult::Ignored;
    }
    let current_url = window.url().ok();
    let active_bootstrap = active_server_endpoint(&app).map(|(_port, url)| url);
    let now = Instant::now();
    let decision = if let Some(slot) = app.try_state::<StartupPhaseSlot>() {
        let mut state = slot.0.lock().unwrap_or_else(PoisonError::into_inner);
        let decision = decide_startup_poll(
            current_url.as_ref(),
            state.phase.clone(),
            active_bootstrap,
            state.last_navigation,
            now,
        );
        if matches!(decision, StartupPollDecision::Navigate(_)) {
            state.last_navigation = Some(now);
        }
        decision
    } else {
        decide_startup_poll(
            current_url.as_ref(),
            StartupPhase::default(),
            active_bootstrap,
            None,
            now,
        )
    };
    match decision {
        StartupPollDecision::Ignore => StartupPollResult::Ignored,
        StartupPollDecision::Starting => StartupPollResult::Starting,
        StartupPollDecision::AlreadyNavigating => StartupPollResult::Navigating,
        StartupPollDecision::Failed(message) => StartupPollResult::Failed { message },
        StartupPollDecision::Navigate(bootstrap_url) => match window.navigate(bootstrap_url) {
            Ok(()) => StartupPollResult::Navigating,
            Err(err) => {
                let message = format!("无法打开 Web UI：{err}");
                tracing::error!("could not open the Web UI from startup poll: {err}");
                set_startup_phase(&app, StartupPhase::Failed(message.clone()));
                StartupPollResult::Failed { message }
            }
        },
    }
}

/// Retries embedded server startup when invoked from the local startup page
/// (`#retry-btn` after a startup error).
#[tauri::command]
fn retry_startup(app: AppHandle, window: WebviewWindow) -> Result<(), String> {
    if SHUTTING_DOWN.load(Ordering::SeqCst) {
        return Err("应用正在退出，无法重试启动".to_string());
    }
    let current_url = window.url().ok();
    if !is_retry_startup_allowed(current_url.as_ref()) {
        return Err("仅允许从内置启动页重试启动".to_string());
    }
    let Some(starting_guard) = StartingGuard::try_acquire() else {
        return Ok(());
    };
    let target_window = app.get_webview_window(WINDOW_LABEL).unwrap_or(window);
    if let Some((_port, bootstrap_url)) = active_server_endpoint(&app) {
        set_startup_phase(&app, StartupPhase::Ready);
        record_startup_navigation(&app);
        drop(starting_guard);
        target_window.navigate(bootstrap_url).map_err(|err| {
            let message = format!("无法打开 Web UI：{err}");
            set_startup_phase(&app, StartupPhase::Failed(message.clone()));
            message
        })?;
        return Ok(());
    }

    set_startup_phase(&app, StartupPhase::Starting);
    let params = match resolve_retry_params(&app) {
        Ok(params) => params,
        Err(message) => {
            set_startup_phase(&app, StartupPhase::Failed(message.clone()));
            return Err(message);
        }
    };
    let app_clone = app.clone();
    std::thread::spawn(move || {
        stop_server_instance(&app_clone);
        spawn_server_startup_inner(
            &app_clone,
            &target_window,
            &params.install_dir,
            &params.data_dir,
            &params.downloads_dir,
            starting_guard,
        );
    });
    Ok(())
}

/// Restarts the embedded loopback server on mobile when the OS reclaimed the
/// TCP listener while the app was suspended (e.g. on iOS).
#[cfg(mobile)]
pub(crate) fn restart_server_on_resume(app: &AppHandle) {
    if SHUTTING_DOWN.load(Ordering::SeqCst) {
        return;
    }
    let app_for_thread = app.clone();
    let _ = try_spawn_guarded(
        &STARTING,
        || set_startup_phase(app, StartupPhase::Starting),
        move |starting_guard| {
            stop_server_instance(&app_for_thread);
            let Some(window) = app_for_thread.get_webview_window(WINDOW_LABEL) else {
                tracing::warn!("main window unavailable while restarting server on mobile resume");
                return;
            };
            if let Ok(startup_url) = Url::parse(STARTUP_PAGE) {
                let _ = window.navigate(startup_url);
            }
            match resolve_retry_params(&app_for_thread) {
                Ok(params) => {
                    spawn_server_startup_inner(
                        &app_for_thread,
                        &window,
                        &params.install_dir,
                        &params.data_dir,
                        &params.downloads_dir,
                        starting_guard,
                    );
                }
                Err(message) => {
                    tracing::error!(
                        "could not resolve data dir on mobile resume restart: {message}"
                    );
                    report_startup_error(&app_for_thread, &window, &message);
                }
            }
        },
    );
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    ensure_rustls_crypto_provider();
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
        .manage(StartupPhaseSlot::default())
        .manage(mobile::RuntimeState::new(mobile::initial_runtime_info()))
        .invoke_handler(tauri::generate_handler![
            mobile::get_runtime_info,
            poll_startup_navigation,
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
                    set_startup_phase(app.handle(), StartupPhase::Failed(message.clone()));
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
                                    set_startup_phase(&main_app, StartupPhase::Failed(message.clone()));
                                    if let Ok(window) = build_main_window(&main_app) {
                                        show_error(&window, &message);
                                    }
                                }
                            },
                            Ok(None) => main_app.exit(0),
                            Err(message) => {
                                set_startup_phase(&main_app, StartupPhase::Failed(message.clone()));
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
            #[cfg(mobile)]
            RunEvent::WindowEvent {
                label,
                event: tauri::WindowEvent::Resumed,
                ..
            } if label == WINDOW_LABEL => {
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
        report_startup_error(
            app,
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
    match &render_tools {
        Some(path) => tracing::info!(path = %path.display(), "bundled render tools found"),
        None => tracing::info!("no bundled render tools directory found"),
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
                report_startup_error(
                    app,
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
            report_startup_error(app, window, &format!("无法监听本地端口：{err}"));
            return;
        }
    };
    let port = match listener.local_addr() {
        Ok(addr) => addr.port(),
        Err(err) => {
            report_startup_error(app, window, &format!("无法监听本地端口：{err}"));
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
            report_startup_error(app, window, &format!("无法构建桌面会话引导地址：{err}"));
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
        let app = app.clone();
        let failed = failed.clone();
        let ready = ready.clone();
        let window = window.clone();
        async_runtime::spawn(async move {
            if let Err(err) = entry::serve_with_desktop_token(options, Some(session_token)).await {
                failed.store(true, Ordering::SeqCst);
                ready.store(false, Ordering::SeqCst);
                tracing::error!("biliup server stopped: {err:?}");
                report_startup_error(&app, &window, &format!("{err:?}"));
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
                report_startup_error(
                    &app,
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
        set_startup_phase(&app, StartupPhase::Ready);
        let public_url = format!("http://127.0.0.1:{port}/");
        tracing::info!(url = %public_url, "Web UI ready");
        let target_window = app.get_webview_window(WINDOW_LABEL).unwrap_or(window);
        record_startup_navigation(&app);
        if let Err(err) = target_window.navigate(bootstrap_url) {
            tracing::error!("could not open the Web UI: {err}");
            report_startup_error(&app, &target_window, &format!("无法打开 Web UI：{err}"));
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

async fn stop_server_async(app: &AppHandle, timeout: Duration) {
    let Some(mut server) = app
        .try_state::<ServerSlot>()
        .and_then(|slot| take(&slot.0))
    else {
        return;
    };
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

#[cfg(desktop)]
async fn shutdown_server_with_timeout(app: &AppHandle, timeout: Duration) {
    stop_server_async(app, timeout).await;
    if let Some(logging) = app.try_state::<LoggingSlot>() {
        drop(take(&logging.0));
    }
}

/// Stops the currently managed server instance without tearing down app-wide
/// tracing file logging (used by startup retry and mobile resume recovery).
fn stop_server_instance(app: &AppHandle) {
    async_runtime::block_on(stop_server_async(app, EXIT_PUMP_TIMEOUT));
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

#[cfg(any(target_os = "android", test))]
fn android_extracted_render_tools(app_data_dir: Option<&Path>) -> Option<PathBuf> {
    let base = app_data_dir?;
    // On Android, Tauri's `app.path().app_data_dir()` resolves to `/data/data/<pkg>`
    // (`Context.dataDir`), while `MainActivity.onCreate` extracts bundled fonts into
    // `Context.filesDir/render-tools/fonts/` (`<app_data_dir>/files/render-tools/fonts/`).
    // Check `<app_data_dir>/files/render-tools` first, then fall back to `<app_data_dir>/render-tools`.
    [
        base.join("files").join(BUNDLED_RENDER_TOOLS),
        base.join(BUNDLED_RENDER_TOOLS),
    ]
    .into_iter()
    .find(|dir| dir.join("fonts").is_dir())
}

fn bundled_render_tools(
    resource_dir: Option<PathBuf>,
    app_data_dir: Option<&Path>,
) -> Option<PathBuf> {
    #[cfg(target_os = "android")]
    {
        // `app.path().resource_dir()` returns `asset://localhost/` on Android,
        // which is not a readable filesystem directory. `MainActivity.onCreate`
        // extracts `assets/render-tools/fonts/*` into `<filesDir>/render-tools/fonts/`.
        let _ = resource_dir;
        android_extracted_render_tools(app_data_dir)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = app_data_dir;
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

pub(crate) fn should_rebootstrap_window_url(current: Option<&Url>, port: u16) -> bool {
    let Some(url) = current else {
        return true;
    };
    if url.scheme() == "about" {
        return true;
    }
    if is_trusted_startup_origin(url) {
        // Stay on the startup error screen if startup failed; otherwise bootstrap into Web UI.
        return !url
            .fragment()
            .is_some_and(|frag| frag.starts_with("error="));
    }
    if url.port() != Some(port) {
        // Stay on the startup error screen if startup failed; otherwise bootstrap into Web UI.
        return !url
            .fragment()
            .is_some_and(|frag| frag.starts_with("error="));
    }
    // If the WebView lost its session cookie and bounced to `/login`, re-bootstrap cleanly.
    let normalized_path = url.path().trim_end_matches('/').to_ascii_lowercase();
    matches!(
        normalized_path.as_str(),
        "/login" | "/login.html" | "/login/index.html"
    )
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
        assert!(should_rebootstrap_window_url(
            Some(&parse("http://127.0.0.1:19159/login/index.html")),
            19159
        ));
        assert!(should_rebootstrap_window_url(
            Some(&parse("https://tauri.localhost/")),
            19159
        ));
        assert!(should_rebootstrap_window_url(
            Some(&parse("http://tauri.localhost/index.html")),
            19159
        ));
        assert!(should_rebootstrap_window_url(
            Some(&parse("http://127.0.0.1:19160/")),
            19159
        ));
    }

    #[test]
    fn startup_poll_decision_gates_by_trusted_origin_port_phase_and_throttle() {
        let parse = |raw: &str| Url::parse(raw).unwrap();
        let bootstrap = parse("http://127.0.0.1:19159/__desktop_session?token=abc");
        let now = Instant::now();

        // Untrusted / external origins, custom ports on tauri.localhost, and active loopback WebUI pages are ignored.
        for origin in [
            None,
            Some(parse("https://example.com/")),
            Some(parse("http://evil.tauri.localhost/")),
            Some(parse("http://tauri.localhost:8080/")),
            Some(parse("https://tauri.localhost:8443/")),
            Some(parse("tauri://localhost:19159/")),
            Some(parse("http://127.0.0.1:19159/")),
            Some(parse("about:blank")),
        ] {
            assert!(!is_retry_startup_allowed(origin.as_ref()));
            assert_eq!(
                decide_startup_poll(
                    origin.as_ref(),
                    StartupPhase::Ready,
                    Some(bootstrap.clone()),
                    None,
                    now,
                ),
                StartupPollDecision::Ignore,
                "origin should be ignored: {origin:?}"
            );
        }

        // Trusted startup origins navigate directly when ready, throttle within 1500ms, and surface failures cleanly.
        for origin in [
            parse("http://tauri.localhost/"),
            parse("http://tauri.localhost/#error=boom"),
            parse("https://tauri.localhost/index.html"),
            parse("tauri://localhost/"),
        ] {
            assert!(is_trusted_startup_origin(&origin));
            assert!(is_retry_startup_allowed(Some(&origin)));
            assert_eq!(
                decide_startup_poll(Some(&origin), StartupPhase::Starting, None, None, now),
                StartupPollDecision::Starting
            );
            assert_eq!(
                decide_startup_poll(
                    Some(&origin),
                    StartupPhase::Ready,
                    Some(bootstrap.clone()),
                    None,
                    now,
                ),
                StartupPollDecision::Navigate(bootstrap.clone())
            );
            // Within 1500ms of last navigation, poll reports AlreadyNavigating instead of re-navigating.
            assert_eq!(
                decide_startup_poll(
                    Some(&origin),
                    StartupPhase::Ready,
                    Some(bootstrap.clone()),
                    Some(now),
                    now + Duration::from_millis(600),
                ),
                StartupPollDecision::AlreadyNavigating
            );
            assert_eq!(
                decide_startup_poll(
                    Some(&origin),
                    StartupPhase::Ready,
                    Some(bootstrap.clone()),
                    Some(now),
                    now + Duration::from_millis(1499),
                ),
                StartupPollDecision::AlreadyNavigating
            );
            // Once throttle window elapses (>= 1500ms), poll retries navigation.
            assert_eq!(
                decide_startup_poll(
                    Some(&origin),
                    StartupPhase::Ready,
                    Some(bootstrap.clone()),
                    Some(now),
                    now + STARTUP_NAVIGATE_THROTTLE,
                ),
                StartupPollDecision::Navigate(bootstrap.clone())
            );
            assert_eq!(
                decide_startup_poll(
                    Some(&origin),
                    StartupPhase::Failed("端口占用".into()),
                    Some(bootstrap.clone()),
                    Some(now),
                    now + Duration::from_millis(100),
                ),
                StartupPollDecision::Failed("端口占用".into())
            );
        }
    }

    #[test]
    fn starting_guard_serializes_concurrent_restarts_and_prevents_overlapping_stop_start() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::{Barrier, mpsc};

        static TEST_STARTING: AtomicBool = AtomicBool::new(false);
        TEST_STARTING.store(false, Ordering::SeqCst);

        let active_in_flight = Arc::new(AtomicUsize::new(0));
        let max_concurrent = Arc::new(AtomicUsize::new(0));
        let completed_restarts = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));

        let thread_count = 8;
        let barrier = Arc::new(Barrier::new(thread_count));
        let mut callers = Vec::with_capacity(thread_count);

        for _ in 0..thread_count {
            let barrier = barrier.clone();
            let active_in_flight = active_in_flight.clone();
            let max_concurrent = max_concurrent.clone();
            let completed_restarts = completed_restarts.clone();
            let entered_tx = entered_tx.clone();
            let release_rx = release_rx.clone();
            callers.push(std::thread::spawn(move || {
                barrier.wait();
                try_spawn_guarded(
                    &TEST_STARTING,
                    || {},
                    move |guard| {
                        let _guard = guard;
                        let now_active = active_in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                        max_concurrent.fetch_max(now_active, Ordering::SeqCst);
                        // Simulate stop_server_instance followed by server startup while holding the guard.
                        let _ = entered_tx.send(());
                        let _ = release_rx.lock().unwrap().recv();
                        completed_restarts.fetch_add(1, Ordering::SeqCst);
                        active_in_flight.fetch_sub(1, Ordering::SeqCst);
                    },
                )
            }));
        }

        // Wait until the single winning worker thread enters stop+start.
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("one guarded restart worker must run");
        // While the winner holds StartingGuard, another restart attempt must be rejected immediately.
        assert!(StartingGuard::try_acquire_flag(&TEST_STARTING).is_none());

        release_tx.send(()).unwrap();

        let mut spawned = 0usize;
        for caller in callers {
            if let Some(worker) = caller.join().unwrap() {
                spawned += 1;
                worker.join().unwrap();
            }
        }

        assert_eq!(spawned, 1, "only one concurrent restart may acquire StartingGuard");
        assert_eq!(max_concurrent.load(Ordering::SeqCst), 1);
        assert_eq!(completed_restarts.load(Ordering::SeqCst), 1);
        assert!(!TEST_STARTING.load(Ordering::SeqCst));

        // After the worker finishes and drops StartingGuard, a subsequent restart succeeds.
        let completed_for_second = completed_restarts.clone();
        let second = try_spawn_guarded(&TEST_STARTING, || {}, move |_guard| {
            completed_for_second.fetch_add(1, Ordering::SeqCst);
        });
        assert!(second.is_some());
        second.unwrap().join().unwrap();
        assert_eq!(completed_restarts.load(Ordering::SeqCst), 2);
        assert!(!TEST_STARTING.load(Ordering::SeqCst));
    }

    #[test]
    fn startup_poll_result_serializes_expected_tagged_json() {
        assert_eq!(
            serde_json::to_value(StartupPollResult::Starting).unwrap(),
            serde_json::json!({ "status": "starting" })
        );
        assert_eq!(
            serde_json::to_value(StartupPollResult::Navigating).unwrap(),
            serde_json::json!({ "status": "navigating" })
        );
        assert_eq!(
            serde_json::to_value(StartupPollResult::Ignored).unwrap(),
            serde_json::json!({ "status": "ignored" })
        );
        assert_eq!(
            serde_json::to_value(StartupPollResult::Failed {
                message: "init failed".into()
            })
            .unwrap(),
            serde_json::json!({ "status": "failed", "message": "init failed" })
        );
    }

    #[test]
    fn rustls_default_crypto_provider_installs_idempotently() {
        ensure_rustls_crypto_provider();
        ensure_rustls_crypto_provider();
        assert!(rustls::crypto::CryptoProvider::get_default().is_some());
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

    #[test]
    fn android_extracted_render_tools_requires_fonts_directory() {
        let root = std::env::temp_dir().join(format!(
            "biliup-android-render-tools-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let files_dir = root.join("files");
        let res_dir = root.join("resources");
        fs::create_dir_all(&files_dir).unwrap();
        fs::create_dir_all(&res_dir).unwrap();

        assert_eq!(android_extracted_render_tools(None), None);
        assert_eq!(android_extracted_render_tools(Some(&files_dir)), None);

        let render_tools = files_dir.join(BUNDLED_RENDER_TOOLS);
        fs::create_dir_all(&render_tools).unwrap();
        // `render-tools/` alone without `fonts/` must not be treated as extracted.
        assert_eq!(android_extracted_render_tools(Some(&files_dir)), None);

        let fonts_path = render_tools.join("fonts");
        fs::write(&fonts_path, b"not-a-dir").unwrap();
        assert_eq!(android_extracted_render_tools(Some(&files_dir)), None);
        fs::remove_file(&fonts_path).unwrap();

        fs::create_dir_all(&fonts_path).unwrap();
        fs::write(fonts_path.join("NotoSansSC-Regular.otf"), b"font-bytes").unwrap();
        assert_eq!(
            android_extracted_render_tools(Some(&files_dir)),
            Some(render_tools.clone())
        );
        // Real Android passes `Context.dataDir` (`root`), under which `files/render-tools/fonts/` lives.
        assert_eq!(
            android_extracted_render_tools(Some(&root)),
            Some(render_tools.clone())
        );

        #[cfg(not(target_os = "android"))]
        {
            assert_eq!(bundled_render_tools(Some(res_dir.clone()), Some(&files_dir)), None);
            let bundled = res_dir.join(BUNDLED_RENDER_TOOLS);
            fs::create_dir_all(bundled.join("fonts")).unwrap();
            assert_eq!(
                bundled_render_tools(Some(res_dir.clone()), None),
                Some(bundled)
            );
        }

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn android_overlay_script_bundles_fonts_and_gates_legacy_jni_packaging() {
        let root = std::env::temp_dir().join(format!(
            "biliup-android-overlay-script-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let scratch_src_tauri = root.join("src-tauri");
        let app_dir = scratch_src_tauri.join("gen/android/app");
        let app_main = app_dir.join("src/main");
        let java_dir = app_main.join("java/com/biliup/app");
        let fonts_src = root.join("fonts-src");
        let empty_fonts_src = root.join("fonts-empty");
        fs::create_dir_all(&java_dir).unwrap();
        fs::create_dir_all(&fonts_src).unwrap();
        fs::create_dir_all(&empty_fonts_src).unwrap();

        fs::write(
            app_main.join("AndroidManifest.xml"),
            "<manifest xmlns:android=\"http://schemas.android.com/apk/res/android\">\n    <application android:label=\"biliup\">\n    </application>\n</manifest>\n",
        )
        .unwrap();
        fs::write(
            java_dir.join("MainActivity.kt"),
            "package com.biliup.app\nclass MainActivity : TauriActivity()\n",
        )
        .unwrap();
        fs::write(
            app_dir.join("build.gradle.kts"),
            "import java.util.Properties\n\nandroid {\n    buildTypes {\n        getByName(\"release\") {\n            isMinifyEnabled = true\n        }\n    }\n}\n\ndependencies {\n}\n",
        )
        .unwrap();
        fs::write(fonts_src.join("NotoSansSC-Regular.otf"), b"fake-cjk-font").unwrap();
        fs::write(fonts_src.join("NotoEmoji.ttf"), b"fake-emoji").unwrap();
        fs::write(fonts_src.join("OFL.txt"), b"OFL license").unwrap();

        let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("mobile/android/apply-android-overlays.mjs");
        let run_overlay = |fonts_dir: &Path| {
            let output = std::process::Command::new("node")
                .arg(&script)
                .env("BILIUP_SRC_TAURI_DIR", &scratch_src_tauri)
                .env("BILIUP_RENDER_FONTS_DIR", fonts_dir)
                .output()
                .expect("failed to run apply-android-overlays.mjs via node");
            assert!(
                output.status.success(),
                "apply-android-overlays.mjs failed:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        };

        // 1. Standard build (no libffmpeg.so): bundles fonts + manifest, no legacy jniLibs packaging.
        run_overlay(&fonts_src);
        let assets_fonts = app_main.join("assets/render-tools/fonts");
        assert_eq!(
            fs::read(assets_fonts.join("NotoSansSC-Regular.otf")).unwrap(),
            b"fake-cjk-font"
        );
        assert_eq!(
            fs::read(assets_fonts.join("NotoEmoji.ttf")).unwrap(),
            b"fake-emoji"
        );
        assert_eq!(
            fs::read(assets_fonts.join("OFL.txt")).unwrap(),
            b"OFL license"
        );
        let manifest = fs::read_to_string(assets_fonts.join("manifest.txt")).unwrap();
        assert_eq!(
            manifest,
            "NotoEmoji.ttf\t10\nNotoSansSC-Regular.otf\t13\nOFL.txt\t11\n"
        );
        let gradle_without_ffmpeg = fs::read_to_string(app_dir.join("build.gradle.kts")).unwrap();
        assert!(!gradle_without_ffmpeg.contains("useLegacyPackaging"));

        let main_activity = fs::read_to_string(java_dir.join("MainActivity.kt")).unwrap();
        assert!(main_activity.contains("APP_NATIVE_LIB_DIR"));
        assert!(main_activity.contains("extractBundledRenderFonts()"));
        assert!(main_activity.contains("DocumentAnyFileChooserParams"));
        assert!(main_activity.contains("ACTION_OPEN_DOCUMENT"));
        assert!(main_activity.contains("FLAG_GRANT_READ_URI_PERMISSION"));

        // 2. Idempotent re-run produces identical gradle and manifest.
        run_overlay(&fonts_src);
        assert_eq!(
            fs::read_to_string(app_dir.join("build.gradle.kts")).unwrap(),
            gradle_without_ffmpeg
        );
        assert_eq!(
            fs::read_to_string(assets_fonts.join("manifest.txt")).unwrap(),
            manifest
        );

        // 3. Optional bundled libffmpeg.so enables jniLibs.useLegacyPackaging = true.
        let libffmpeg = app_main.join("jniLibs/arm64-v8a/libffmpeg.so");
        fs::create_dir_all(libffmpeg.parent().unwrap()).unwrap();
        fs::write(&libffmpeg, b"elf").unwrap();
        run_overlay(&fonts_src);
        let gradle_with_ffmpeg = fs::read_to_string(app_dir.join("build.gradle.kts")).unwrap();
        assert!(gradle_with_ffmpeg.contains("useLegacyPackaging = true"));
        // Idempotent with libffmpeg.so present.
        run_overlay(&fonts_src);
        assert_eq!(
            fs::read_to_string(app_dir.join("build.gradle.kts")).unwrap(),
            gradle_with_ffmpeg
        );

        // 4. Removing libffmpeg.so and fonts restores standard gradle and cleans stale font assets.
        fs::remove_file(&libffmpeg).unwrap();
        run_overlay(&empty_fonts_src);
        assert_eq!(
            fs::read_to_string(app_dir.join("build.gradle.kts")).unwrap(),
            gradle_without_ffmpeg
        );
        assert!(!assets_fonts.exists());

        fs::remove_dir_all(&root).unwrap();
    }
}
