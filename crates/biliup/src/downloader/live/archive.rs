use libsm::sm3::hash::Sm3Hash;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tokio::fs;
use tracing::warn;

pub(super) const ENV_DOWNLOAD_ARCHIVE: &str = "BILIUP_DOWNLOAD_ARCHIVE";
pub(super) const ENV_ARCHIVE_DIR: &str = "BILIUP_ARCHIVE_DIR";

pub(super) fn env_non_empty_path(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|val| !val.is_empty())
        .map(PathBuf::from)
}

pub(super) fn canonical_archive_key(platform: &str, raw_url: &str) -> String {
    let trimmed = raw_url.trim();
    if let Ok(mut parsed) = url::Url::parse(trimmed) {
        parsed.set_fragment(None);
        let normalized_path = parsed.path().trim_end_matches('/').to_string();
        parsed.set_path(if normalized_path.is_empty() {
            "/"
        } else {
            &normalized_path
        });
        format!("{platform}:{parsed}")
    } else {
        format!("{platform}:{}", trimmed.trim_end_matches('/'))
    }
}

pub(super) fn archive_slug(raw_url: &str, streamer_name: &str) -> String {
    let source = if !streamer_name.trim().is_empty() {
        streamer_name.trim()
    } else {
        raw_url.trim()
    };
    source
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '-' || *ch == '_')
        .take(24)
        .collect::<String>()
        .to_ascii_lowercase()
}

pub(super) fn hex16_sm3(input: &str) -> String {
    let mut hash = Sm3Hash::new(input.as_bytes());
    let digest = hash.get_hash();
    let mut out = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

pub(super) fn scoped_archive_filename(
    platform: &str,
    raw_url: &str,
    streamer_name: &str,
) -> String {
    let hash = hex16_sm3(&canonical_archive_key(platform, raw_url));
    let slug = archive_slug(raw_url, streamer_name);
    if slug.is_empty() {
        format!("{platform}-{hash}.txt")
    } else {
        format!("{platform}-{slug}-{hash}.txt")
    }
}

pub(super) fn resolve_scoped_archive_path(
    platform: &str,
    raw_url: &str,
    streamer_name: &str,
    explicit_file: Option<&Path>,
    archive_dir: Option<&Path>,
) -> PathBuf {
    if let Some(file) = explicit_file {
        return file.to_path_buf();
    }
    let base_dir = archive_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("data").join("archives"));
    base_dir.join(scoped_archive_filename(platform, raw_url, streamer_name))
}

pub(super) fn fallback_temp_archive_path(
    platform: &str,
    raw_url: &str,
    streamer_name: &str,
) -> PathBuf {
    let cwd_key = std::env::current_dir()
        .map(|dir| dir.to_string_lossy().into_owned())
        .unwrap_or_default();
    let dir_hash = hex16_sm3(&cwd_key);
    std::env::temp_dir()
        .join(format!("biliup-archives-{dir_hash}"))
        .join(scoped_archive_filename(platform, raw_url, streamer_name))
}

pub(super) fn archive_read_paths(
    platform: &str,
    raw_url: &str,
    streamer_name: &str,
    explicit_file: Option<&Path>,
    archive_dir: Option<&Path>,
    legacy_cwd_archive: Option<&Path>,
) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let primary =
        resolve_scoped_archive_path(platform, raw_url, streamer_name, explicit_file, archive_dir);
    paths.push(primary);
    let temp_fallback = fallback_temp_archive_path(platform, raw_url, streamer_name);
    if !paths.contains(&temp_fallback) {
        paths.push(temp_fallback);
    }
    if let Some(dir) = archive_dir {
        let dir_legacy = dir.join("archive.txt");
        if !paths.contains(&dir_legacy) {
            paths.push(dir_legacy);
        }
    }
    if let Some(legacy) = legacy_cwd_archive
        && !paths.iter().any(|existing| existing == legacy)
    {
        paths.push(legacy.to_path_buf());
    }
    paths
}

pub(super) async fn ensure_archive_path_writable(
    preferred: PathBuf,
    platform: &str,
    raw_url: &str,
    streamer_name: &str,
) -> PathBuf {
    let parent_ok = match preferred.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => fs::create_dir_all(parent).await.is_ok(),
        _ => true,
    };
    if parent_ok {
        return preferred;
    }
    let fallback = fallback_temp_archive_path(platform, raw_url, streamer_name);
    if let Some(parent) = fallback.parent() {
        let _ = fs::create_dir_all(parent).await;
    }
    warn!(
        preferred = %preferred.display(),
        fallback = %fallback.display(),
        "无法创建归档目录，回退至临时归档目录"
    );
    fallback
}

pub(super) async fn read_archive_ids_from_paths(paths: &[PathBuf]) -> HashSet<String> {
    let mut ids = HashSet::new();
    for path in paths {
        if let Ok(content) = fs::read_to_string(path).await {
            for line in content.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                if let Some(id) = trimmed.split_whitespace().last() {
                    ids.insert(id.to_string());
                }
            }
        }
    }
    ids
}

pub(super) async fn load_archive_ids(
    platform: &str,
    raw_url: &str,
    streamer_name: &str,
) -> HashSet<String> {
    let explicit_file = env_non_empty_path(ENV_DOWNLOAD_ARCHIVE);
    let archive_dir = env_non_empty_path(ENV_ARCHIVE_DIR);
    let paths = archive_read_paths(
        platform,
        raw_url,
        streamer_name,
        explicit_file.as_deref(),
        archive_dir.as_deref(),
        Some(Path::new("archive.txt")),
    );
    read_archive_ids_from_paths(&paths).await
}

pub(super) async fn prepare_download_archive_path(
    platform: &str,
    raw_url: &str,
    streamer_name: &str,
) -> PathBuf {
    let explicit_file = env_non_empty_path(ENV_DOWNLOAD_ARCHIVE);
    let archive_dir = env_non_empty_path(ENV_ARCHIVE_DIR);
    let preferred = resolve_scoped_archive_path(
        platform,
        raw_url,
        streamer_name,
        explicit_file.as_deref(),
        archive_dir.as_deref(),
    );
    ensure_archive_path_writable(preferred, platform, raw_url, streamer_name).await
}
