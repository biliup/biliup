//! Where the desktop app keeps the server's data (`data/`, `ds_update.log`,
//! `cookies.json` and recordings).
//!
//! An explicit `data_dir` in `desktop.json` always wins. Otherwise, on Windows
//! off the system drive the data stays next to the executable when that
//! directory is writable, falling back to the app data directory when installed
//! into a protected location (such as `D:\Program Files\biliup`). On the
//! Windows system drive the user picks a directory on first start (the app data
//! directory by default) and the choice is saved in the app config directory.
//! Other platforms have no drive letters and install into read-only locations,
//! so they use the app data directory.

use std::path::{Path, PathBuf};
use std::{fs, io};

#[cfg(desktop)]
use serde::{Deserialize, Serialize};
#[cfg(desktop)]
use tauri::WebviewWindow;
use tauri::{AppHandle, Manager};
#[cfg(desktop)]
use tauri_plugin_dialog::{
    DialogExt, MessageDialogButtons, MessageDialogKind, MessageDialogResult,
};

#[cfg(desktop)]
const SETTINGS_FILE: &str = "desktop.json";
#[cfg(desktop)]
const DIALOG_TITLE: &str = "选择 biliup 数据目录";
#[cfg(desktop)]
const USE_DEFAULT: &str = "使用默认目录";
#[cfg(desktop)]
const USE_INSTALL_DIR: &str = "使用安装目录";
#[cfg(desktop)]
const PICK_OTHER: &str = "选择其他目录…";

#[cfg(desktop)]
#[derive(Default, Serialize, Deserialize)]
struct Settings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    data_dir: Option<PathBuf>,
}

#[cfg(desktop)]
#[derive(Debug, PartialEq)]
enum Plan {
    Use(PathBuf),
    Ask,
}

#[cfg(desktop)]
#[derive(Debug, PartialEq)]
pub enum InitialDataDir {
    Ready(PathBuf),
    NeedsPrompt,
}

pub fn downloads_dir_for(data_dir: &Path) -> PathBuf {
    data_dir.join("downloads")
}

/// Resolves mobile `(data_dir, downloads_dir)`.
///
/// Always keeps private application state (`cookies.json`, `data/data.sqlite3`,
/// logs) in `app_data_dir` (`Library/Application Support` on iOS, app files dir
/// on Android) so credentials and session databases are never exposed through
/// Apple Files or USB File Sharing. On iOS, only user-facing `downloads_dir`
/// maps to `document_dir` (falling back to `<data_dir>/downloads`).
#[cfg(any(mobile, test))]
pub(crate) fn select_mobile_dirs(
    is_ios: bool,
    document_dir: Option<PathBuf>,
    app_data_dir: Option<PathBuf>,
) -> Result<(PathBuf, PathBuf), String> {
    let data_dir = app_data_dir.ok_or_else(|| "无法确定应用数据目录".to_string())?;
    let downloads_dir = if is_ios {
        document_dir.unwrap_or_else(|| downloads_dir_for(&data_dir))
    } else {
        downloads_dir_for(&data_dir)
    };
    Ok((data_dir, downloads_dir))
}

#[cfg(mobile)]
pub fn resolve_mobile_data_dir(app: &AppHandle) -> Result<(PathBuf, PathBuf), String> {
    let is_ios = cfg!(target_os = "ios");
    let document_dir = if is_ios {
        app.path().document_dir().ok()
    } else {
        None
    };
    let app_data_dir = app.path().app_data_dir().ok();
    let (data_dir, downloads_dir) = select_mobile_dirs(is_ios, document_dir, app_data_dir)?;
    fs::create_dir_all(&data_dir)
        .map_err(|err| format!("无法创建应用数据目录 {}：{err}", data_dir.display()))?;
    fs::create_dir_all(&downloads_dir)
        .map_err(|err| format!("无法创建下载目录 {}：{err}", downloads_dir.display()))?;
    Ok((data_dir, downloads_dir))
}

#[cfg(mobile)]
pub fn legacy_roots(_install_dir: &Path) -> Vec<PathBuf> {
    Vec::new()
}

#[cfg(mobile)]
pub fn find_legacy_root(_roots: &[PathBuf]) -> Option<&Path> {
    None
}

#[cfg(mobile)]
pub fn migrate_legacy_data(_legacy_root: &Path, _data_root: &Path) -> io::Result<bool> {
    Ok(false)
}

#[cfg(desktop)]
fn plan(
    drive_rules: bool,
    install_on_system_drive: bool,
    install_dir_writable: bool,
    install_dir: &Path,
    saved: Option<PathBuf>,
    app_data_dir: &Path,
) -> Plan {
    if let Some(dir) = saved {
        return Plan::Use(dir);
    }
    if drive_rules {
        if !install_on_system_drive {
            return if install_dir_writable {
                Plan::Use(install_dir.to_path_buf())
            } else {
                Plan::Use(app_data_dir.to_path_buf())
            };
        }
        return Plan::Ask;
    }
    Plan::Use(app_data_dir.to_path_buf())
}

#[cfg(desktop)]
fn resolve_initial_dir(
    drive_rules: bool,
    system_drive: Option<&str>,
    install_dir: &Path,
    settings_file: &Path,
    app_data_dir: &Path,
) -> Result<InitialDataDir, String> {
    let saved = load_settings(settings_file).data_dir;
    let on_sys = on_system_drive(install_dir, system_drive);
    let install_writable =
        saved.is_none() && drive_rules && !on_sys && ensure_writable(install_dir).is_ok();

    match plan(
        drive_rules,
        on_sys,
        install_writable,
        install_dir,
        saved.clone(),
        app_data_dir,
    ) {
        Plan::Use(dir) if saved.as_ref() == Some(&dir) => {
            // A saved directory may be on a drive that is currently missing;
            // report it instead of silently creating an empty one elsewhere.
            ensure_writable(&dir).map_err(|err| {
                format!(
                    "无法使用数据目录 {}：{err}\n如需重新选择，请删除 {} 后重新打开。",
                    dir.display(),
                    settings_file.display()
                )
            })?;
            Ok(InitialDataDir::Ready(dir))
        }
        Plan::Use(dir) => match ensure_writable(&dir) {
            Ok(()) => Ok(InitialDataDir::Ready(dir)),
            Err(_) if drive_rules => Ok(InitialDataDir::NeedsPrompt),
            Err(err) => Err(format!("无法使用数据目录 {}：{err}", dir.display())),
        },
        Plan::Ask => Ok(InitialDataDir::NeedsPrompt),
    }
}

/// Resolves non-interactive data directories before Tauri spawns plugin,
/// runtime or WebView threads, so `std::env::set_current_dir` can run while
/// the process is still single-threaded. Returns `None` when standard OS path
/// environment variables are unavailable and `AppHandle::path()` is needed.
#[cfg(desktop)]
pub fn resolve_before_runtime(
    identifier: &str,
    install_dir: &Path,
) -> Option<Result<InitialDataDir, String>> {
    let (app_data_dir, app_config_dir) = default_app_dirs(identifier)?;
    let settings_file = app_config_dir.join(SETTINGS_FILE);
    let system_drive = std::env::var("SystemDrive").ok();
    Some(resolve_initial_dir(
        cfg!(windows),
        system_drive.as_deref(),
        install_dir,
        &settings_file,
        &app_data_dir,
    ))
}

#[cfg(desktop)]
fn app_data_and_settings(app: &AppHandle) -> Result<(PathBuf, PathBuf), String> {
    let app_data_dir = app
        .path()
        .app_data_dir()
        .map_err(|err| format!("无法确定应用数据目录：{err}"))?;
    let settings_file = app
        .path()
        .app_config_dir()
        .map_err(|err| format!("无法确定应用配置目录：{err}"))?
        .join(SETTINGS_FILE);
    Ok((app_data_dir, settings_file))
}

#[cfg(desktop)]
fn show_message_dialog(
    app: &AppHandle,
    window: Option<&WebviewWindow>,
    message: String,
    kind: MessageDialogKind,
) {
    let mut dialog = app.dialog().message(message).title(DIALOG_TITLE).kind(kind);
    if let Some(window) = window {
        dialog = dialog.parent(window);
    }
    dialog.blocking_show();
}

/// Resolves non-interactive data directories via `AppHandle::path()` on the
/// main setup thread before any WebView or background worker is spawned.
#[cfg(desktop)]
pub fn resolve_with_app(app: &AppHandle, install_dir: &Path) -> Result<InitialDataDir, String> {
    let (app_data_dir, settings_file) = app_data_and_settings(app)?;
    let system_drive = std::env::var("SystemDrive").ok();
    resolve_initial_dir(
        cfg!(windows),
        system_drive.as_deref(),
        install_dir,
        &settings_file,
        &app_data_dir,
    )
}

/// Prompts the user to pick a writable data directory and persists the choice.
/// `Ok(None)` means the dialog was closed without a choice.
#[cfg(desktop)]
pub fn prompt(
    app: &AppHandle,
    window: Option<&WebviewWindow>,
    install_dir: &Path,
    legacy_roots: &[PathBuf],
) -> Result<Option<PathBuf>, String> {
    let (app_data_dir, settings_file) = app_data_and_settings(app)?;
    let system_drive = std::env::var("SystemDrive").ok();
    let on_sys = on_system_drive(install_dir, system_drive.as_deref());
    let legacy = find_legacy_root(legacy_roots);
    let Some(dir) = ask(app, window, &app_data_dir, install_dir, on_sys, legacy) else {
        return Ok(None);
    };
    let settings = Settings {
        data_dir: Some(dir.clone()),
    };
    if let Err(err) = save_settings(&settings_file, &settings) {
        show_message_dialog(
            app,
            window,
            format!(
                "无法保存数据目录的选择到 {}：{err}\n本次仍使用 {}，下次启动会再次询问。",
                settings_file.display(),
                dir.display()
            ),
            MessageDialogKind::Warning,
        );
    }
    Ok(Some(dir))
}

#[cfg(desktop)]
fn ask(
    app: &AppHandle,
    window: Option<&WebviewWindow>,
    default_dir: &Path,
    install_dir: &Path,
    install_on_system_drive: bool,
    legacy_root: Option<&Path>,
) -> Option<PathBuf> {
    let reason = if install_on_system_drive {
        "biliup 安装在系统盘上"
    } else {
        "当前目录无法直接写入数据"
    };
    let mut message = format!(
        "{reason}，请选择数据目录。数据库、登录信息、日志和录像默认都保存在这里。\n\n\
         默认目录：{}\n安装目录：{}",
        default_dir.display(),
        install_dir.display()
    );
    match legacy_root {
        Some(root) if root == install_dir => message.push_str(
            "\n\n安装目录下有旧版数据（data）：选安装目录会直接使用，选其他目录会复制过去，原处保留。",
        ),
        Some(root) => message.push_str(&format!(
            "\n\n发现旧版数据 {}，会复制到所选目录，原处保留。",
            root.join("data").display()
        )),
        None => {}
    }
    message.push_str("\n\n选择会被记住，之后不再询问。");

    loop {
        let mut dialog = app
            .dialog()
            .message(&message)
            .title(DIALOG_TITLE)
            .kind(MessageDialogKind::Info)
            // The third button is what closing the dialog maps to on Linux,
            // so it must not commit to a directory.
            .buttons(MessageDialogButtons::YesNoCancelCustom(
                USE_DEFAULT.into(),
                USE_INSTALL_DIR.into(),
                PICK_OTHER.into(),
            ));
        if let Some(window) = window {
            dialog = dialog.parent(window);
        }
        let choice = dialog.blocking_show_with_result();
        let dir = match choice {
            MessageDialogResult::Custom(label) if label == USE_DEFAULT => default_dir.to_path_buf(),
            MessageDialogResult::Custom(label) if label == USE_INSTALL_DIR => {
                install_dir.to_path_buf()
            }
            MessageDialogResult::Custom(_) => {
                let mut picker = app
                    .dialog()
                    .file()
                    .set_title(DIALOG_TITLE)
                    .set_directory(default_dir.parent().unwrap_or(default_dir));
                if let Some(window) = window {
                    picker = picker.set_parent(window);
                }
                let picked = picker.blocking_pick_folder();
                match picked.and_then(|path| path.into_path().ok()) {
                    Some(dir) => dir,
                    None => continue,
                }
            }
            _ => return None,
        };
        match ensure_writable(&dir) {
            Ok(()) => return Some(dir),
            Err(err) => {
                show_message_dialog(
                    app,
                    window,
                    format!("无法使用 {}：{err}\n请换一个目录。", dir.display()),
                    MessageDialogKind::Error,
                );
            }
        }
    }
}

#[cfg(desktop)]
fn default_app_dirs(identifier: &str) -> Option<(PathBuf, PathBuf)> {
    fn abs_env(key: &str) -> Option<PathBuf> {
        let path = PathBuf::from(std::env::var_os(key)?);
        path.is_absolute().then_some(path)
    }

    #[cfg(windows)]
    {
        let roaming = abs_env("APPDATA")?;
        let dir = roaming.join(identifier);
        Some((dir.clone(), dir))
    }
    #[cfg(target_os = "macos")]
    {
        let base = abs_env("HOME")?
            .join("Library")
            .join("Application Support")
            .join(identifier);
        Some((base.clone(), base))
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let home = abs_env("HOME");
        let data = abs_env("XDG_DATA_HOME")
            .or_else(|| home.as_ref().map(|h| h.join(".local").join("share")))?
            .join(identifier);
        let config = abs_env("XDG_CONFIG_HOME")
            .or_else(|| home.map(|h| h.join(".config")))?
            .join(identifier);
        Some((data, config))
    }
}

#[cfg(desktop)]
fn load_settings(path: &Path) -> Settings {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

#[cfg(desktop)]
fn save_settings(path: &Path, settings: &Settings) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_vec_pretty(settings)?)
}

#[cfg(desktop)]
fn ensure_writable(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let probe = dir.join(format!(".biliup-write-test-{}", std::process::id()));
    fs::write(&probe, b"")?;
    fs::remove_file(probe)
}

/// `system_drive` is `%SystemDrive%` (`C:` when unset).
#[cfg(desktop)]
fn on_system_drive(dir: &Path, system_drive: Option<&str>) -> bool {
    let system = system_drive.and_then(drive_letter).unwrap_or('C');
    dir.to_str().and_then(drive_letter) == Some(system)
}

#[cfg(desktop)]
fn drive_letter(path: &str) -> Option<char> {
    let path = path.strip_prefix(r"\\?\").unwrap_or(path);
    let mut chars = path.chars();
    match (chars.next(), chars.next()) {
        (Some(letter), Some(':')) if letter.is_ascii_alphabetic() => {
            Some(letter.to_ascii_uppercase())
        }
        _ => None,
    }
}

/// Directories an older desktop build may have left `data/` in, most relevant
/// first: the current install directory, then where the old `bbup-app`
/// installers put the app (a different directory now that the product name
/// changed).
#[cfg(desktop)]
pub fn legacy_roots(install_dir: &Path) -> Vec<PathBuf> {
    std::iter::once(install_dir.to_path_buf())
        .chain(bbup_app_install_dirs())
        .collect()
}

#[cfg(desktop)]
pub fn find_legacy_root(roots: &[PathBuf]) -> Option<&Path> {
    roots
        .iter()
        .find(|root| root.join("data").is_dir())
        .map(PathBuf::as_path)
}

#[cfg(windows)]
fn bbup_app_install_dirs() -> Vec<PathBuf> {
    use windows_registry::{CURRENT_USER, LOCAL_MACHINE};
    // Written by the old NSIS (default value) and MSI (`InstallDir`)
    // installers; the manufacturer came from the old identifier
    // `com.tauri-app.app`.
    const KEY: &str = r"Software\tauri-app\bbup-app";
    let mut dirs: Vec<PathBuf> = [
        (CURRENT_USER, ""),
        (CURRENT_USER, "InstallDir"),
        (LOCAL_MACHINE, ""),
    ]
    .into_iter()
    .filter_map(|(root, name)| root.open(KEY).and_then(|key| key.get_string(name)).ok())
    .filter(|dir| !dir.is_empty())
    .map(|dir| PathBuf::from(dir.trim_matches('"')))
    .collect();
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        dirs.push(PathBuf::from(local).join("bbup-app"));
    }
    dirs
}

#[cfg(all(desktop, not(windows)))]
fn bbup_app_install_dirs() -> Vec<PathBuf> {
    Vec::new()
}

/// Copies `legacy_root/data` to `data_root/data` once, when the former exists
/// and the latter does not. The original is left in place. Returns whether a
/// copy was made.
#[cfg(desktop)]
pub fn migrate_legacy_data(legacy_root: &Path, data_root: &Path) -> io::Result<bool> {
    let from = legacy_root.join("data");
    let to = data_root.join("data");
    if !from.is_dir() || to.exists() || to.symlink_metadata().is_ok() || same_dir(&from, &to) {
        return Ok(false);
    }
    // Copy to a temporary name first so an interrupted copy is retried on the
    // next start instead of being mistaken for migrated data.
    let partial = data_root.join("data.migrating");
    if partial.exists() || partial.symlink_metadata().is_ok() {
        fs::remove_dir_all(&partial)?;
    }
    copy_dir(&from, &partial)
        .and_then(|()| fs::rename(&partial, &to))
        .inspect_err(|_| {
            let _ = fs::remove_dir_all(&partial);
        })?;
    Ok(true)
}

#[cfg(desktop)]
fn same_dir(a: &Path, b: &Path) -> bool {
    matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

#[cfg(desktop)]
fn is_directory_reparse_point(entry: &fs::DirEntry) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0010;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        entry.metadata().is_ok_and(|meta| {
            meta.file_attributes() & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)
                == (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)
        })
    }
    #[cfg(not(windows))]
    {
        let _ = entry;
        false
    }
}

#[cfg(desktop)]
fn copy_dir(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_symlink() || is_directory_reparse_point(&entry) {
            tracing::warn!(
                path = %entry.path().display(),
                "skipping symlink or directory reparse point while migrating legacy data"
            );
            continue;
        }
        let target = to.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else if file_type.is_file() {
            fs::copy(entry.path(), &target)?;
        } else {
            tracing::warn!(
                path = %entry.path().display(),
                "skipping special file while migrating legacy data"
            );
        }
    }
    Ok(())
}

#[cfg(all(test, desktop))]
mod tests {
    use super::*;

    #[test]
    fn windows_off_the_system_drive_keeps_data_in_writable_install_dir() {
        let install = Path::new(r"D:\biliup");
        let appdata = Path::new(r"C:\Users\u\AppData\Roaming\com.biliup.desktop");
        assert_eq!(
            plan(true, false, true, install, None, appdata),
            Plan::Use(install.to_path_buf())
        );
    }

    #[test]
    fn windows_off_the_system_drive_respects_saved_and_falls_back_when_read_only() {
        let install = Path::new(r"D:\Program Files\biliup");
        let appdata = Path::new(r"C:\Users\u\AppData\Roaming\com.biliup.desktop");
        let saved = PathBuf::from(r"E:\elsewhere");

        assert_eq!(
            plan(true, false, true, install, Some(saved.clone()), appdata),
            Plan::Use(saved.clone())
        );
        assert_eq!(
            plan(true, false, false, install, Some(saved.clone()), appdata),
            Plan::Use(saved)
        );
        assert_eq!(
            plan(true, false, false, install, None, appdata),
            Plan::Use(appdata.to_path_buf())
        );
    }

    #[test]
    fn resolve_initial_dir_falls_back_when_non_system_install_dir_is_unwritable() {
        let root = tempfile_dir("non-sys-readonly");
        let blocker = root.join("ProgramFilesBlocker");
        fs::write(&blocker, b"not-a-directory").unwrap();
        let unwritable_install = blocker.join("biliup");
        let appdata = root.join("appdata");
        let settings_file = root.join("config").join(SETTINGS_FILE);

        // Make `unwritable_install` look off the system drive relative to a synthetic `Z:` system drive.
        assert_eq!(
            resolve_initial_dir(
                true,
                Some("Z:"),
                &unwritable_install,
                &settings_file,
                &appdata,
            )
            .unwrap(),
            InitialDataDir::Ready(appdata.clone())
        );
        assert!(appdata.is_dir());

        // An explicit `desktop.json` choice overrides both `install_dir` and `appdata`.
        let custom = root.join("custom-data");
        save_settings(
            &settings_file,
            &Settings {
                data_dir: Some(custom.clone()),
            },
        )
        .unwrap();
        assert_eq!(
            resolve_initial_dir(
                true,
                Some("Z:"),
                &unwritable_install,
                &settings_file,
                &appdata,
            )
            .unwrap(),
            InitialDataDir::Ready(custom.clone())
        );
        assert!(custom.is_dir());

        // An unusable saved path in `desktop.json` surfaces an explicit error instead of silently switching.
        let broken_saved = blocker.join("broken-saved");
        save_settings(
            &settings_file,
            &Settings {
                data_dir: Some(broken_saved),
            },
        )
        .unwrap();
        let err = resolve_initial_dir(
            true,
            Some("Z:"),
            &unwritable_install,
            &settings_file,
            &appdata,
        )
        .unwrap_err();
        assert!(err.contains(SETTINGS_FILE), "unexpected error: {err}");
    }

    #[test]
    fn windows_on_the_system_drive_asks_once() {
        let install = Path::new(r"C:\biliup");
        assert_eq!(
            plan(true, true, true, install, None, Path::new("appdata")),
            Plan::Ask
        );
        assert_eq!(
            plan(
                true,
                true,
                false,
                install,
                Some(PathBuf::from(r"C:\data")),
                Path::new("appdata")
            ),
            Plan::Use(PathBuf::from(r"C:\data"))
        );
    }

    #[test]
    fn other_platforms_use_the_app_data_dir_unless_saved() {
        let install = Path::new("/usr/bin");
        assert_eq!(
            plan(
                false,
                false,
                false,
                install,
                None,
                Path::new("/home/u/.local/share/x")
            ),
            Plan::Use(PathBuf::from("/home/u/.local/share/x"))
        );
        assert_eq!(
            plan(
                false,
                false,
                true,
                install,
                Some(PathBuf::from("/srv/biliup")),
                Path::new("x")
            ),
            Plan::Use(PathBuf::from("/srv/biliup"))
        );
    }

    #[test]
    fn system_drive_comes_from_the_environment() {
        assert!(on_system_drive(Path::new(r"C:\Program Files\biliup"), None));
        assert!(on_system_drive(Path::new(r"c:\biliup"), Some("C:")));
        assert!(on_system_drive(Path::new(r"\\?\D:\biliup"), Some("D:")));
        assert!(!on_system_drive(Path::new(r"C:\biliup"), Some("D:")));
        assert!(!on_system_drive(Path::new(r"D:\biliup"), None));
        assert!(!on_system_drive(Path::new(r"\\server\share\biliup"), None));
        assert!(!on_system_drive(Path::new("/usr/bin"), None));
    }

    #[test]
    fn settings_round_trip() {
        let dir = tempfile_dir("settings");
        let file = dir.join("nested").join(SETTINGS_FILE);
        assert!(load_settings(&file).data_dir.is_none());
        let settings = Settings {
            data_dir: Some(dir.join("data root")),
        };
        save_settings(&file, &settings).unwrap();
        assert_eq!(load_settings(&file).data_dir, Some(dir.join("data root")));
        fs::write(&file, b"not json").unwrap();
        assert!(load_settings(&file).data_dir.is_none());
    }

    #[test]
    fn finds_the_first_root_with_data() {
        let empty = tempfile_dir("roots-empty");
        let old = tempfile_dir("roots-old");
        fs::create_dir_all(old.join("data")).unwrap();
        let roots = vec![empty.clone(), old.clone()];
        assert_eq!(find_legacy_root(&roots), Some(old.as_path()));
        assert_eq!(find_legacy_root(&roots[..1]), None);
    }

    #[test]
    fn migrates_legacy_data_once_and_keeps_the_original() {
        let legacy = tempfile_dir("legacy");
        let data = tempfile_dir("appdata");
        fs::create_dir_all(legacy.join("data/nested")).unwrap();
        fs::write(legacy.join("data/data.sqlite3"), b"db").unwrap();
        fs::write(legacy.join("data/nested/42.json"), b"{}").unwrap();

        assert!(migrate_legacy_data(&legacy, &data).unwrap());
        assert_eq!(fs::read(data.join("data/data.sqlite3")).unwrap(), b"db");
        assert_eq!(fs::read(data.join("data/nested/42.json")).unwrap(), b"{}");
        assert!(legacy.join("data/data.sqlite3").exists());
        assert!(!data.join("data.migrating").exists());

        fs::write(legacy.join("data/data.sqlite3"), b"newer").unwrap();
        assert!(!migrate_legacy_data(&legacy, &data).unwrap());
        assert_eq!(fs::read(data.join("data/data.sqlite3")).unwrap(), b"db");
    }

    #[test]
    fn migrates_legacy_data_skips_junctions_and_symlinks_safely() {
        let legacy = tempfile_dir("legacy-links");
        let external = tempfile_dir("legacy-external");
        let data = tempfile_dir("appdata-links");
        fs::create_dir_all(legacy.join("data/nested")).unwrap();
        fs::write(legacy.join("data/data.sqlite3"), b"db").unwrap();
        fs::write(legacy.join("data/nested/42.json"), b"{}").unwrap();
        fs::write(external.join("huge.flv"), b"video").unwrap();

        #[cfg(windows)]
        let (ext_link, cycle_link) = {
            let ext_link = legacy.join("data").join("recordings-junction");
            let cycle_link = legacy.join("data").join("self-junction");
            for (link, target) in [(&ext_link, &external), (&cycle_link, &legacy.join("data"))] {
                let status = std::process::Command::new("cmd")
                    .args(["/c", "mklink", "/J"])
                    .arg(link)
                    .arg(target)
                    .status()
                    .expect("failed to invoke cmd mklink /J");
                assert!(status.success(), "mklink /J failed: {status}");
            }
            (ext_link, cycle_link)
        };

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(&external, legacy.join("data/recordings-junction")).unwrap();
            symlink(legacy.join("data"), legacy.join("data/self-junction")).unwrap();
            symlink(
                legacy.join("does-not-exist"),
                legacy.join("data/dangling-symlink"),
            )
            .unwrap();
        }

        assert!(migrate_legacy_data(&legacy, &data).unwrap());
        assert_eq!(fs::read(data.join("data/data.sqlite3")).unwrap(), b"db");
        assert_eq!(fs::read(data.join("data/nested/42.json")).unwrap(), b"{}");
        assert!(data
            .join("data/recordings-junction")
            .symlink_metadata()
            .is_err());
        assert!(data.join("data/self-junction").symlink_metadata().is_err());
        assert!(!data.join("data.migrating").exists());

        #[cfg(windows)]
        {
            let _ = fs::remove_dir(ext_link);
            let _ = fs::remove_dir(cycle_link);
        }
        let _ = fs::remove_dir_all(&legacy);
        let _ = fs::remove_dir_all(&external);
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn skips_migration_without_legacy_data_or_into_itself() {
        let legacy = tempfile_dir("empty-legacy");
        let data = tempfile_dir("empty-appdata");
        assert!(!migrate_legacy_data(&legacy, &data).unwrap());
        assert!(!data.join("data").exists());

        fs::create_dir_all(legacy.join("data")).unwrap();
        assert!(!migrate_legacy_data(&legacy, &legacy).unwrap());
    }

    fn tempfile_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("biliup-desktop-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }
}
