use axum::http::{HeaderMap, HeaderName, HeaderValue};
use std::collections::HashMap;
use std::str::FromStr;

pub mod download;
pub(crate) mod downloaded;
/// 直播间封面 / 主播头像的抓取与落盘
pub mod live_image;
pub(crate) mod process_tree;
pub mod processing;
pub(crate) mod public_http;
/// 录制准入策略
pub mod recording_policy;
pub mod room_metadata;
/// 边录边传（ffmpeg stdout → 流式投稿）
pub mod sync;
/// 控制台首页的系统状态采样
pub mod system_stats;
/// 录制写盘速率采样
pub mod throughput;
/// 录制时间范围判定
pub mod timerange;
pub mod upload;
pub mod upload_observation;
/// 通用工具函数
pub mod util;
pub mod webhook;

pub fn construct_headers(hash_map: &HashMap<String, String>) -> Result<HeaderMap, String> {
    let mut headers = HeaderMap::new();
    for (key, value) in hash_map.iter() {
        let name =
            HeaderName::from_str(key).map_err(|e| format!("invalid header name {key:?}: {e}"))?;
        let value = HeaderValue::from_str(value)
            .map_err(|e| format!("invalid header value for {key:?}: {e}"))?;
        headers.insert(name, value);
    }
    Ok(headers)
}
