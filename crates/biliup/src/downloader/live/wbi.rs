use crate::bilibili_api::wbi::{create_mixin_key, extract_wbi_key_from_url, sign_wbi_params};
use reqwest::Client;
use reqwest::header::HeaderMap;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use tracing::debug;

use super::{LiveError, LiveResult};

const UPDATE_INTERVAL: u64 = 2 * 60 * 60;
const DEFAULT_NAV_URL: &str = "https://api.bilibili.com/x/web-interface/nav";

#[derive(Debug, Deserialize)]
struct NavResponse {
    data: NavData,
}

#[derive(Debug, Deserialize)]
struct NavData {
    wbi_img: WbiImg,
}

#[derive(Debug, Deserialize)]
struct WbiImg {
    img_url: String,
    sub_url: String,
}

#[derive(Default)]
struct WbiState {
    key: Option<String>,
    last_update: u64,
}

/// WBI 签名器。key 状态放在 `Arc` 内共享：插件结构体持有一份，
/// 每次 `check_stream` 克隆句柄即可跨轮询复用，使 2 小时更新间隔真正生效。
#[derive(Clone)]
pub struct WbiSigner {
    state: Arc<RwLock<WbiState>>,
    nav_url: Arc<str>,
}

impl Default for WbiSigner {
    fn default() -> Self {
        Self::new()
    }
}

impl WbiSigner {
    pub fn new() -> Self {
        Self {
            state: Arc::new(RwLock::new(WbiState::default())),
            nav_url: Arc::from(DEFAULT_NAV_URL),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_nav_url(nav_url: impl Into<String>) -> Self {
        Self {
            state: Arc::new(RwLock::new(WbiState::default())),
            nav_url: Arc::from(nav_url.into()),
        }
    }

    fn is_fresh(state: &WbiState, now: u64) -> bool {
        state.key.is_some() && now.saturating_sub(state.last_update) < UPDATE_INTERVAL
    }

    async fn update_key(&self, client: &Client, headers: &HeaderMap) -> LiveResult<()> {
        let now = crate::now_unix_secs();

        if Self::is_fresh(&*self.state.read().await, now) {
            return Ok(());
        }

        // 写锁内复查，避免并发 check_stream 时重复请求 nav
        let mut state = self.state.write().await;
        if Self::is_fresh(&state, now) {
            return Ok(());
        }

        debug!("Updating WBI key...");

        let resp: NavResponse = client
            .get(self.nav_url.as_ref())
            .headers(headers.clone())
            .timeout(Duration::from_secs(5))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        let img = extract_wbi_key_from_url(&resp.data.wbi_img.img_url)
            .ok_or_else(|| LiveError::custom("提取 B 站 WBI img key 失败"))?;
        let sub = extract_wbi_key_from_url(&resp.data.wbi_img.sub_url)
            .ok_or_else(|| LiveError::custom("提取 B 站 WBI sub key 失败"))?;

        state.key = Some(create_mixin_key(&img, &sub));
        state.last_update = now;
        Ok(())
    }

    pub async fn sign(
        &self,
        client: &Client,
        params: &mut BTreeMap<String, String>,
        headers: &HeaderMap,
    ) -> LiveResult<()> {
        self.update_key(client, headers).await?;

        let key = self
            .state
            .read()
            .await
            .key
            .clone()
            .ok_or_else(|| LiveError::custom("B 站 WBI key 为空"))?;

        let signed = sign_wbi_params(params, &key, crate::now_unix_secs());
        if let Some(wts) = signed.get("wts") {
            params.insert("wts".to_string(), wts.clone());
        }
        if let Some(w_rid) = signed.get("w_rid") {
            params.insert("w_rid".to_string(), w_rid.clone());
        }
        Ok(())
    }
}
