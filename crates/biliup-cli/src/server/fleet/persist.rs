//! Fleet 运行时 JSON 状态文件的原子落盘与容错读取。

use crate::server::errors::{AppError, AppResult};
use error_stack::ResultExt;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::io::Write;
use std::path::Path;
use tracing::{info, warn};

/// 原子写入 JSON（先写 `*.json.tmp`、`sync_all` 再改名）。
pub(crate) fn save_json<T: Serialize>(path: &Path, value: &T) -> AppResult<()> {
    save_json_inner(path, value, false)
}

/// 原子写入含敏感凭据/私钥的 JSON：Unix 上创建及写盘均收紧到 `0600`。
pub(crate) fn save_json_private<T: Serialize>(path: &Path, value: &T) -> AppResult<()> {
    save_json_inner(path, value, true)
}

fn save_json_inner<T: Serialize>(path: &Path, value: &T, private: bool) -> AppResult<()> {
    #[cfg(not(unix))]
    let _ = private;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).change_context(AppError::Unknown)?;
    }
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_vec_pretty(value).change_context(AppError::Unknown)?;
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&tmp)
            .change_context(AppError::Unknown)
            .attach_with(|| format!("could not write {}", tmp.display()))?;
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .change_context(AppError::Unknown)
                .attach_with(|| format!("could not set 0600 on {}", tmp.display()))?;
        }
        file.write_all(&body).change_context(AppError::Unknown)?;
        file.sync_all().change_context(AppError::Unknown)?;
    }
    std::fs::rename(&tmp, path)
        .change_context(AppError::Unknown)
        .attach_with(|| format!("could not write {}", path.display()))
}

/// 读取 JSON 状态文件；文件不存在返回 `None`，损坏时记警告后返回 `None`。
pub(crate) fn load_json_opt<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let text = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str::<T>(&text) {
        Ok(value) => Some(value),
        Err(e) => {
            warn!(error = %e, "{} is not valid, ignoring it", path.display());
            None
        }
    }
}

/// 读取带版本号的 JSON 状态文件；版本不符时记警告后返回 `None`。
pub(crate) fn load_versioned_json<T: DeserializeOwned>(
    path: &Path,
    expected_version: u32,
    version_of: impl FnOnce(&T) -> u32,
) -> Option<T> {
    let value = load_json_opt::<T>(path)?;
    let version = version_of(&value);
    if version == expected_version {
        Some(value)
    } else {
        warn!(
            version,
            "{} has an unsupported version, ignoring it",
            path.display()
        );
        None
    }
}

/// 删除状态文件（不存在时静默跳过）。
pub(crate) fn remove_file_if_exists(path: &Path, note: Option<&str>) {
    match std::fs::remove_file(path) {
        Ok(()) => match note {
            Some(msg) => info!("{} removed, {msg}", path.display()),
            None => info!("{} removed", path.display()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => warn!(error = %e, "could not remove {}", path.display()),
    }
}
