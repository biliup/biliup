//! Fleet 与 HA 单元/端到端测试共用的无外网桩与迁移后临时连接池辅助。

use super::FLEET_MIGRATOR;
use crate::server::infrastructure::connection_pool::{ConnectionManager, ConnectionPool};
use biliup::downloader::live::{LivePlugin, LiveRequest, LiveResult, LiveStatus, LiveStream};
use serde_json::json;
use std::path::Path;

/// 只认 `https://stuck.example/` 的平台；检测一直不返回，不会向任何真实平台发请求。
pub(crate) struct StuckPlatform;

#[async_trait::async_trait]
impl LivePlugin for StuckPlatform {
    fn name(&self) -> &'static str {
        "stuck"
    }

    fn matches(&self, url: &str) -> bool {
        url.starts_with("https://stuck.example/")
    }

    async fn check_stream(&self, _request: LiveRequest) -> LiveResult<LiveStatus> {
        std::future::pending().await
    }
}

/// 在给定目录下创建并迁移独立的 `fleet.sqlite3` 连接池。
pub(crate) async fn fleet_pool_in(dir: &Path) -> ConnectionPool {
    let path = dir.join("fleet.sqlite3");
    ConnectionManager::new_pool_with(path.to_str().unwrap(), &FLEET_MIGRATOR)
        .await
        .unwrap()
}

/// 创建临时目录及完成迁移的 `fleet.sqlite3` 连接池。
pub(crate) async fn fleet_pool() -> (tempfile::TempDir, ConnectionPool) {
    let dir = tempfile::tempdir().unwrap();
    let pool = fleet_pool_in(dir.path()).await;
    (dir, pool)
}

/// 构造用于 HA/E2E 回归测试的占位 `LiveStream`（指向无效环回端口，不发外网请求）。
pub(crate) fn fake_live_stream(url: &str, title: &str, date: &str) -> LiveStream {
    serde_json::from_value(json!({
        "name": "n",
        "url": url,
        "title": title,
        "date": date,
        "live_cover_url": "",
        "raw_stream_url": "http://127.0.0.1:9/x.flv",
        "platform": "stuck",
        "stream_headers": {},
        "suffix": "flv",
        "danmaku": null,
        "downloader_hint": "StreamGears",
        "runtime_options": null,
    }))
    .unwrap()
}
