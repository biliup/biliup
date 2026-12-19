//! WBI signature implementation for Bilibili API.
//!
//! Bilibili uses WBI (Web Browser Interface) signing for API requests.
//! This involves:
//! 1. Fetching img_key and sub_key from the nav API
//! 2. Creating a mixin key using a fixed mapping
//! 3. Signing query parameters with MD5

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::header::HeaderMap;
use serde::Deserialize;
use tokio::sync::RwLock;
use tokio::time::Instant;
use tracing::debug;

/// Default Bilibili navigation API endpoint for fetching WBI keys.
const DEFAULT_NAV_URL: &str = "https://api.bilibili.com/x/web-interface/nav";

/// WBI key mapping table.
const KEY_MAP: [usize; 64] = [
    46, 47, 18, 2, 53, 8, 23, 32, 15, 50, 10, 31, 58, 3, 45, 35, 27, 43, 5, 49, 33, 9, 42, 19, 29,
    28, 14, 39, 12, 38, 41, 13, 37, 48, 7, 16, 24, 55, 40, 61, 26, 17, 0, 1, 60, 51, 30, 4, 22, 25,
    54, 21, 56, 59, 6, 63, 57, 62, 11, 36, 20, 34, 44, 52,
];

/// WBI key cache update interval (2 hours).
const UPDATE_INTERVAL: u64 = 2 * 60 * 60;

/// Shared HTTP client reused across Bilibili / WBI requests.
static SHARED_HTTP_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
});

/// Process-wide TTL-cached WBI signer reused across Bilibili danmaku recorders.
static SHARED_WBI_SIGNER: LazyLock<WbiSigner> =
    LazyLock::new(|| WbiSigner::new(SHARED_HTTP_CLIENT.clone()));

/// Return the shared HTTP client with bounded connect and request timeouts.
pub(crate) fn shared_http_client() -> &'static reqwest::Client {
    &SHARED_HTTP_CLIENT
}

/// Navigation API response.
#[derive(Debug, Deserialize)]
struct NavResponse {
    code: i64,
    #[serde(default)]
    message: String,
    data: Option<NavData>,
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

#[derive(Debug, Clone)]
struct CachedWbiKey {
    mixin_key: String,
    fetched_at: Instant,
}

/// WBI signer for Bilibili API requests with TTL-cached mixin keys.
#[derive(Clone)]
pub struct WbiSigner {
    client: reqwest::Client,
    nav_url: Arc<str>,
    ttl: Duration,
    cache: Arc<RwLock<Option<CachedWbiKey>>>,
}

impl WbiSigner {
    /// Create a new WBI signer with the default 2-hour cache TTL.
    pub fn new(client: reqwest::Client) -> Self {
        Self::with_endpoint_and_ttl(
            client,
            DEFAULT_NAV_URL,
            Duration::from_secs(UPDATE_INTERVAL),
        )
    }

    /// Return the shared process-wide WBI signer backed by [`shared_http_client`].
    pub fn shared() -> Self {
        SHARED_WBI_SIGNER.clone()
    }

    pub(crate) fn with_endpoint_and_ttl(
        client: reqwest::Client,
        nav_url: impl Into<Arc<str>>,
        ttl: Duration,
    ) -> Self {
        Self {
            client,
            nav_url: nav_url.into(),
            ttl,
            cache: Arc::new(RwLock::new(None)),
        }
    }

    /// Extract non-empty key stem from URL.
    /// E.g., `"https://...abc123.png"` -> `Some("abc123")`.
    fn extract_key(url: &str) -> Option<String> {
        url.rsplit('/')
            .next()
            .and_then(|s| s.split('.').next())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    /// Create mixin key from img and sub keys.
    fn create_mixin_key(img: &str, sub: &str) -> String {
        let full: Vec<char> = format!("{}{}", img, sub).chars().collect();
        KEY_MAP
            .iter()
            .take(32)
            .filter_map(|&i| full.get(i).copied())
            .collect()
    }

    fn is_fresh(cached: &Option<CachedWbiKey>, ttl: Duration) -> Option<String> {
        cached
            .as_ref()
            .filter(|entry| entry.fetched_at.elapsed() < ttl)
            .map(|entry| entry.mixin_key.clone())
    }

    /// Return a fresh cached WBI mixin key or fetch and validate a new one from Bilibili's `nav` API.
    async fn get_or_update_key(
        &self,
        headers: &HeaderMap,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        if let Some(key) = Self::is_fresh(&*self.cache.read().await, self.ttl) {
            return Ok(key);
        }

        // Re-check under write lock so concurrent rooms coalesce into a single nav request.
        let mut cache = self.cache.write().await;
        if let Some(key) = Self::is_fresh(&cache, self.ttl) {
            return Ok(key);
        }

        debug!("Updating WBI key from {}...", self.nav_url);

        let resp: NavResponse = self
            .client
            .get(self.nav_url.as_ref())
            .headers(headers.clone())
            .timeout(Duration::from_secs(5))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        if resp.code != 0 {
            let msg = if resp.message.is_empty() {
                "unknown"
            } else {
                resp.message.as_str()
            };
            return Err(format!("Bilibili nav API returned code {}: {}", resp.code, msg).into());
        }

        let data = resp.data.ok_or("Missing data in Bilibili nav response")?;
        let img = Self::extract_key(&data.wbi_img.img_url).ok_or("Failed to extract img key")?;
        let sub = Self::extract_key(&data.wbi_img.sub_url).ok_or("Failed to extract sub key")?;

        let mixin_key = Self::create_mixin_key(&img, &sub);
        if mixin_key.len() != 32 {
            return Err("Bilibili WBI mixin key has invalid length".into());
        }
        debug!("WBI mixin key created");

        *cache = Some(CachedWbiKey {
            mixin_key: mixin_key.clone(),
            fetched_at: Instant::now(),
        });

        Ok(mixin_key)
    }

    /// Sign query parameters with WBI.
    ///
    /// Adds `wts` (timestamp) and `w_rid` (signature) to the params.
    pub async fn sign(
        &self,
        params: &mut BTreeMap<String, String>,
        headers: &HeaderMap,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let key = self.get_or_update_key(headers).await?;

        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        params.insert("wts".to_string(), ts.to_string());

        // Sanitize and sort params
        let sanitized: BTreeMap<String, String> = params
            .iter()
            .map(|(k, v)| {
                let sanitized_v: String = v
                    .chars()
                    .filter(|c| !['!', '\'', '(', ')', '*'].contains(c))
                    .collect();
                (k.clone(), sanitized_v)
            })
            .collect();

        // Build query string
        let query_string: String = sanitized
            .iter()
            .map(|(k, v)| format!("{}={}", urlencoding::encode(k), urlencoding::encode(v)))
            .collect::<Vec<_>>()
            .join("&");

        // Calculate MD5 signature
        let to_sign = format!("{}{}", query_string, key);
        let digest = md5::compute(to_sign.as_bytes());
        let w_rid = format!("{:x}", digest);

        params.insert("w_rid".to_string(), w_rid);

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn test_extract_key() {
        assert_eq!(
            WbiSigner::extract_key("https://i0.hdslb.com/bfs/wbi/abc123.png"),
            Some("abc123".to_string())
        );
        assert_eq!(WbiSigner::extract_key(""), None);
        assert_eq!(
            WbiSigner::extract_key("https://i0.hdslb.com/bfs/wbi/.png"),
            None
        );
    }

    #[test]
    fn test_create_mixin_key() {
        let img = "0123456789abcdef0123456789abcdef";
        let sub = "fedcba9876543210fedcba9876543210";
        let key = WbiSigner::create_mixin_key(img, sub);
        assert_eq!(key.len(), 32);
    }

    async fn spawn_nav_server<F>(
        handler: F,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>)
    where
        F: Fn(usize) -> (u16, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let handler = Arc::new(handler);

        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let call_idx = hits_clone.fetch_add(1, Ordering::SeqCst);
                let handler = handler.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf).await;
                    let (status, body) = handler(call_idx);
                    let reason = if status == 200 {
                        "OK"
                    } else {
                        "Internal Server Error"
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        (format!("http://{addr}/x/web-interface/nav"), hits, task)
    }

    #[tokio::test]
    async fn wbi_signer_caches_keys_across_clones_and_refreshes_after_ttl() {
        let (nav_url, hits, server) = spawn_nav_server(|call_idx| {
            let body = if call_idx == 0 {
                r#"{"code":0,"message":"0","data":{"wbi_img":{"img_url":"https://i0.hdslb.com/bfs/wbi/0123456789abcdef0123456789abcdef.png","sub_url":"https://i0.hdslb.com/bfs/wbi/fedcba9876543210fedcba9876543210.png"}}}"#
            } else {
                r#"{"code":0,"message":"0","data":{"wbi_img":{"img_url":"https://i0.hdslb.com/bfs/wbi/abcdef0123456789abcdef0123456789.png","sub_url":"https://i0.hdslb.com/bfs/wbi/9876543210fedcba9876543210fedcba.png"}}}"#
            };
            (200, body.to_string())
        })
        .await;

        let signer = WbiSigner::with_endpoint_and_ttl(
            shared_http_client().clone(),
            nav_url,
            Duration::from_millis(120),
        );
        let headers = HeaderMap::new();

        // Launch 8 concurrent signers sharing the same cache; only 1 HTTP request must occur.
        let mut tasks = Vec::new();
        for room in 0..8 {
            let signer_clone = signer.clone();
            let headers_clone = headers.clone();
            tasks.push(tokio::spawn(async move {
                let mut params = BTreeMap::new();
                params.insert("id".to_string(), room.to_string());
                signer_clone
                    .sign(&mut params, &headers_clone)
                    .await
                    .unwrap();
                assert!(params.contains_key("w_rid"));
                assert!(params.contains_key("wts"));
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "concurrent calls must share cached WBI key"
        );

        // Wait for TTL to expire, then verify key refreshes on the next call.
        tokio::time::sleep(Duration::from_millis(150)).await;
        let mut params = BTreeMap::new();
        params.insert("id".to_string(), "99".to_string());
        signer.sign(&mut params, &headers).await.unwrap();
        assert_eq!(
            hits.load(Ordering::SeqCst),
            2,
            "expired WBI key must be refreshed"
        );

        server.abort();
    }

    #[tokio::test]
    async fn wbi_signer_validates_code_zero_and_recovers_on_subsequent_valid_nav() {
        let (nav_url, hits, server) = spawn_nav_server(|call_idx| match call_idx {
            0 => (
                200,
                r#"{"code":-352,"message":"risk control","data":{"wbi_img":{"img_url":"https://i0.hdslb.com/bfs/wbi/0123456789abcdef0123456789abcdef.png","sub_url":"https://i0.hdslb.com/bfs/wbi/fedcba9876543210fedcba9876543210.png"}}}"#.to_string(),
            ),
            1 => (
                200,
                r#"{"code":-101,"message":"not logged in","data":null}"#.to_string(),
            ),
            _ => (
                200,
                r#"{"code":0,"message":"0","data":{"wbi_img":{"img_url":"https://i0.hdslb.com/bfs/wbi/0123456789abcdef0123456789abcdef.png","sub_url":"https://i0.hdslb.com/bfs/wbi/fedcba9876543210fedcba9876543210.png"}}}"#.to_string(),
            ),
        })
        .await;

        let signer = WbiSigner::with_endpoint_and_ttl(
            shared_http_client().clone(),
            nav_url,
            Duration::from_secs(3600),
        );
        let headers = HeaderMap::new();
        let mut params = BTreeMap::new();
        params.insert("id".to_string(), "1000".to_string());

        let err1 = signer.sign(&mut params, &headers).await.unwrap_err();
        assert!(
            err1.to_string().contains("-352"),
            "unexpected error: {err1}"
        );

        let err2 = signer.sign(&mut params, &headers).await.unwrap_err();
        assert!(
            err2.to_string().contains("-101"),
            "unexpected error: {err2}"
        );

        // Recovery: valid `code == 0` response succeeds and caches key.
        signer.sign(&mut params, &headers).await.unwrap();
        assert_eq!(params.get("w_rid").map(String::len), Some(32));
        assert_eq!(hits.load(Ordering::SeqCst), 3);

        // Next call hits cache without another HTTP request.
        signer.sign(&mut params, &headers).await.unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 3);

        server.abort();
    }
}
