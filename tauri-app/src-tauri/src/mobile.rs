//! Cross-platform runtime metadata, Android bundled FFmpeg discovery, and
//! mobile foreground-resume helpers.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimeInfo {
    pub platform: String,
    pub is_mobile: bool,
    pub data_dir: Option<String>,
    pub downloads_dir: Option<String>,
    pub server_port: Option<u16>,
    pub bundled_ffmpeg: bool,
}

pub struct RuntimeState(Mutex<RuntimeInfo>);

impl RuntimeState {
    pub fn new(info: RuntimeInfo) -> Self {
        Self(Mutex::new(info))
    }

    pub fn snapshot(&self) -> RuntimeInfo {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub fn set_paths(&self, data_dir: &Path, downloads_dir: &Path, bundled_ffmpeg: bool) {
        let mut info = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        info.data_dir = Some(data_dir.display().to_string());
        info.downloads_dir = Some(downloads_dir.display().to_string());
        info.bundled_ffmpeg = bundled_ffmpeg;
    }

    pub fn set_server_port(&self, port: u16) {
        let mut info = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        info.server_port = Some(port);
    }
}

pub fn current_platform() -> &'static str {
    if cfg!(target_os = "android") {
        "android"
    } else if cfg!(target_os = "ios") {
        "ios"
    } else if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        std::env::consts::OS
    }
}

pub const fn is_mobile_platform() -> bool {
    cfg!(any(target_os = "android", target_os = "ios"))
}

pub fn initial_runtime_info() -> RuntimeInfo {
    RuntimeInfo {
        platform: current_platform().to_string(),
        is_mobile: is_mobile_platform(),
        data_dir: None,
        downloads_dir: None,
        server_port: None,
        bundled_ffmpeg: false,
    }
}

/// Exposes native shell runtime information to the embedded WebView UI.
#[tauri::command]
pub fn get_runtime_info(app: AppHandle) -> RuntimeInfo {
    if let Some(state) = app.try_state::<RuntimeState>() {
        return state.snapshot();
    }
    let mut info = initial_runtime_info();
    if let Ok(data_dir) = app.path().app_data_dir() {
        let downloads_dir = crate::data_dir::downloads_dir_for(&data_dir);
        info.data_dir = Some(data_dir.display().to_string());
        info.downloads_dir = Some(downloads_dir.display().to_string());
    }
    info
}

/// Builds candidate locations for an optional bundled Android FFmpeg binary.
///
/// Android 10+ (W^X) forbids executing binaries extracted into app data
/// directories; native binaries packaged as `libffmpeg.so` under
/// `nativeLibraryDir` can be executed directly by the OS loader.
#[cfg(any(target_os = "android", test))]
pub(crate) fn android_ffmpeg_candidates(
    native_lib_dir: Option<&Path>,
    proc_maps_lib_dir: Option<&Path>,
    resource_dir: Option<&Path>,
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    for dir in [native_lib_dir, proc_maps_lib_dir].into_iter().flatten() {
        let candidate = dir.join("libffmpeg.so");
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }
    if let Some(res) = resource_dir {
        for rel in ["ffmpeg/ffmpeg", "libffmpeg.so", "ffmpeg/libffmpeg.so"] {
            let candidate = res.join(rel);
            if !candidates.contains(&candidate) {
                candidates.push(candidate);
            }
        }
    }
    candidates
}

/// Extracts an app `nativeLibraryDir` from `/proc/self/maps` lines, preferring
/// the library directory hosting the app's own `.so` file.
#[cfg(any(target_os = "android", test))]
pub(crate) fn parse_native_lib_dir_from_proc_maps(maps: &str) -> Option<PathBuf> {
    let mut fallback = None;
    for line in maps.lines() {
        let Some(path_str) = line.split_whitespace().last() else {
            continue;
        };
        if !path_str.starts_with('/') || !path_str.ends_with(".so") || !path_str.contains("/lib/") {
            continue;
        }
        let path = Path::new(path_str);
        let Some(parent) = path.parent() else {
            continue;
        };
        let is_app_lib = path_str.contains("biliup")
            || path_str.starts_with("/data/app/")
            || path_str.starts_with("/data/user/");
        if is_app_lib {
            if path_str.contains("biliup") {
                return Some(parent.to_path_buf());
            }
            if fallback.is_none() {
                fallback = Some(parent.to_path_buf());
            }
        }
    }
    fallback
}

#[cfg(any(target_os = "android", test))]
pub(crate) fn find_existing_ffmpeg(candidates: &[PathBuf]) -> Option<PathBuf> {
    candidates.iter().find(|p| p.is_file()).cloned()
}

/// Android-safe optional FFmpeg discovery probing `APP_NATIVE_LIB_DIR`,
/// `/proc/self/maps`, and the app resource directory.
#[cfg(target_os = "android")]
pub fn discover_android_ffmpeg(resource_dir: Option<&Path>) -> Option<PathBuf> {
    let env_lib_dir = std::env::var_os("APP_NATIVE_LIB_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let proc_maps_lib_dir = std::fs::read_to_string("/proc/self/maps")
        .ok()
        .and_then(|maps| parse_native_lib_dir_from_proc_maps(&maps));
    let candidates = android_ffmpeg_candidates(
        env_lib_dir.as_deref(),
        proc_maps_lib_dir.as_deref(),
        resource_dir,
    );
    find_existing_ffmpeg(&candidates)
}

/// Verifies the embedded loopback server is still responsive after Android/iOS
/// resumes the app from background, and re-bootstraps the WebView if it was
/// discarded (`about:blank`) or bounced back to `/login`.
#[cfg(mobile)]
pub fn handle_mobile_resume(app: &AppHandle) {
    if crate::SHUTTING_DOWN.load(std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let Some(server) = app.try_state::<crate::Server>() else {
        return;
    };
    if !server.ready.load(std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let port = server.port;
    let bootstrap_url = server.bootstrap_url.clone();
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        if !crate::web_ui_ready(port).await {
            tracing::warn!(port, "embedded loopback server did not respond on mobile resume");
            return;
        }
        let main_app = app.clone();
        let _ = app.run_on_main_thread(move || {
            let Some(window) = main_app.get_webview_window(crate::WINDOW_LABEL) else {
                return;
            };
            let current = window.url().ok();
            if crate::should_rebootstrap_window_url(current.as_ref(), port) {
                tracing::info!(port, "re-bootstrapping WebView after mobile resume");
                if let Err(err) = window.navigate(bootstrap_url) {
                    tracing::warn!("could not re-bootstrap WebView on mobile resume: {err}");
                }
            }
        });
    });
}
