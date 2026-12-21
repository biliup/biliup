use futures::Stream;
use rand::distributions::uniform::{UniformFloat, UniformSampler};
use std::future::Future;
use std::time::Duration;
use tokio::time::sleep;
use tracing::info;
pub mod bilibili_api;
pub mod client;
pub mod downloader;
pub mod error;
pub mod tools;
pub mod uploader;

pub use uploader::bilibili;
pub use uploader::credential;

/// Ensures `rustls` has a deterministic process-wide default `CryptoProvider` (`ring`)
/// installed before any `reqwest` client (compiled with `rustls-no-provider`) is built.
pub fn ensure_rustls_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// Constructs a `reqwest::ClientBuilder` after installing the `ring` rustls provider.
pub fn http_client_builder() -> reqwest::ClientBuilder {
    ensure_rustls_crypto_provider();
    reqwest::Client::builder()
}

/// Constructs a default `reqwest::Client` after installing the `ring` rustls provider.
pub fn http_client() -> reqwest::Client {
    ensure_rustls_crypto_provider();
    reqwest::Client::new()
}

pub(crate) fn md5_hex(input: &[u8]) -> String {
    use md5::{Digest, Md5};
    let mut hasher = Md5::new();
    hasher.update(input);
    format!("{:x}", hasher.finalize())
}

pub(crate) fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub(crate) fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + serde::Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(<Option<T> as serde::Deserialize>::deserialize(deserializer)?.unwrap_or_default())
}

pub(crate) fn decode_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp..];
        if let Some(semi) = after.find(';')
            && semi <= 12
        {
            let entity = &after[1..semi];
            let decoded = if let Some(hex) = entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"))
            {
                u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
            } else if let Some(dec) = entity.strip_prefix('#') {
                dec.parse::<u32>().ok().and_then(char::from_u32)
            } else if entity.eq_ignore_ascii_case("amp") {
                Some('&')
            } else if entity.eq_ignore_ascii_case("lt") {
                Some('<')
            } else if entity.eq_ignore_ascii_case("gt") {
                Some('>')
            } else if entity.eq_ignore_ascii_case("quot") {
                Some('"')
            } else if entity.eq_ignore_ascii_case("apos") {
                Some('\'')
            } else if entity.eq_ignore_ascii_case("nbsp") {
                Some(' ')
            } else {
                None
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = &after[1..];
    }
    out.push_str(rest);
    out
}

pub(crate) enum BoundedReadError {
    Reqwest(reqwest::Error),
    ContentLengthTooLarge { content_length: u64, max_bytes: usize },
    ExceededLimit { max_bytes: usize },
}

/// Reads an HTTP response body up to `max_bytes`, stripping URLs from any reqwest error.
pub(crate) async fn read_response_bytes_bounded(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, BoundedReadError> {
    if let Some(len) = resp.content_length()
        && len > max_bytes as u64
    {
        return Err(BoundedReadError::ContentLengthTooLarge {
            content_length: len,
            max_bytes,
        });
    }
    let cap = resp
        .content_length()
        .and_then(|l| usize::try_from(l).ok())
        .unwrap_or(0)
        .min(256 * 1024)
        .min(max_bytes);
    let mut buf = Vec::with_capacity(cap);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| BoundedReadError::Reqwest(e.without_url()))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(BoundedReadError::ExceededLimit { max_bytes });
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

pub(crate) fn resolve_write_parent(path: &std::path::Path) -> &std::path::Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."))
}

fn replace_file_atomic(
    temporary_path: &std::path::Path,
    destination: &std::path::Path,
) -> std::io::Result<()> {
    #[cfg(not(windows))]
    {
        std::fs::rename(temporary_path, destination)
    }
    #[cfg(windows)]
    {
        if !destination.exists() {
            return std::fs::rename(temporary_path, destination);
        }
        let parent = resolve_write_parent(destination);
        let backup = parent.join(format!(
            ".biliup-replace-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::rename(destination, &backup)?;
        if let Err(error) = std::fs::rename(temporary_path, destination) {
            let _ = std::fs::rename(&backup, destination);
            return Err(error);
        }
        std::fs::remove_file(backup)
    }
}

/// Atomically writes `bytes` to `path` via a sibling `0o600` temp file with `sync_all`.
pub(crate) fn write_private_file_atomic(
    path: &std::path::Path,
    bytes: &[u8],
) -> std::io::Result<()> {
    use std::io::Write;

    let parent = resolve_write_parent(path);
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let mut temporary_path;
    let mut temporary_file;
    loop {
        temporary_path = parent.join(format!(
            ".{file_name}.biliup-write-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&temporary_path) {
            Ok(file) => {
                temporary_file = file;
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }

    let write_result = (|| -> std::io::Result<()> {
        temporary_file.write_all(bytes)?;
        temporary_file.sync_all()?;
        drop(temporary_file);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(
                &temporary_path,
                std::fs::Permissions::from_mode(0o600),
            );
        }
        replace_file_atomic(&temporary_path, path)
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&temporary_path);
    }
    write_result
}

pub async fn retry<F, Fut, O, E: std::fmt::Display>(f: F) -> Result<O, E>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<O, E>>,
{
    retry_with_config(f, 3, None::<fn(&E) -> bool>).await
}

pub async fn retry_with_config<F, Fut, O, E, P>(
    mut f: F,
    max_retries: usize,
    should_retry: Option<P>,
) -> Result<O, E>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<O, E>>,
    E: std::fmt::Display,
    P: Fn(&E) -> bool,
{
    let mut retries = max_retries;
    let mut wait = 1;
    let mut jittered_wait_for;
    loop {
        match f().await {
            Err(e) if retries > 0 => {
                // 如果提供了 should_retry 条件，检查是否应该重试
                if let Some(ref predicate) = should_retry
                    && !predicate(&e)
                {
                    break Err(e);
                }

                retries -= 1;
                let jitter_factor =
                    UniformFloat::<f64>::sample_single(0., 1., &mut rand::thread_rng());
                wait *= 2;

                jittered_wait_for = f64::min(jitter_factor + (wait as f64), 64.);
                info!(
                    "Retry attempt #{}. Sleeping {:?} before the next attempt. {e}",
                    max_retries - retries,
                    jittered_wait_for
                );
                sleep(Duration::from_secs_f64(jittered_wait_for)).await;
            }
            res => break res,
        }
    }
}

fn redact_proxy_for_log(raw: &str) -> String {
    if let Ok(mut parsed) = url::Url::parse(raw) {
        if parsed.password().is_some() {
            let _ = parsed.set_password(Some("[redacted]"));
        }
        return parsed.to_string();
    }
    if let Some((scheme_and_auth, host)) = raw.rsplit_once('@') {
        if let Some((scheme, _)) = scheme_and_auth.split_once("://") {
            return format!("{scheme}://[redacted]@{host}");
        }
        return format!("[redacted]@{host}");
    }
    raw.to_string()
}

struct InvalidProxyResolver {
    message: String,
}

impl reqwest::dns::Resolve for InvalidProxyResolver {
    fn resolve(&self, _name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let err: Box<dyn std::error::Error + Send + Sync> = Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            self.message.clone(),
        ));
        Box::pin(std::future::ready(Err(err)))
    }
}

pub(crate) trait ReqwestClientBuilderExt {
    fn proxy_builder<U: reqwest::IntoUrl>(proxy: Option<U>) -> reqwest::ClientBuilder;
    fn try_proxy_builder<U: reqwest::IntoUrl>(
        proxy: Option<U>,
    ) -> crate::error::Result<reqwest::ClientBuilder>;
}

impl ReqwestClientBuilderExt for reqwest::Client {
    fn try_proxy_builder<U: reqwest::IntoUrl>(
        proxy: Option<U>,
    ) -> crate::error::Result<reqwest::ClientBuilder> {
        ensure_rustls_crypto_provider();
        match proxy {
            Some(proxy) => {
                let raw = proxy.as_str();
                let redacted = redact_proxy_for_log(raw);
                tracing::debug!("使用代理: {}", redacted);
                if raw.trim().is_empty() {
                    return Err(crate::error::Kind::Custom(
                        "invalid proxy URL: proxy must not be empty".into(),
                    ));
                }
                if let Ok(parsed) = url::Url::parse(raw)
                    && parsed.has_host()
                    && !matches!(
                        parsed.scheme(),
                        "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h"
                    )
                {
                    return Err(crate::error::Kind::Custom(format!(
                        "unsupported proxy scheme '{}' in {redacted}",
                        parsed.scheme()
                    )));
                }
                let reqwest_proxy = reqwest::Proxy::all(raw).map_err(|err| {
                    crate::error::Kind::Custom(format!(
                        "invalid proxy URL '{redacted}': {}",
                        err.without_url()
                    ))
                })?;
                Ok(Self::builder().proxy(reqwest_proxy))
            }
            None => Ok(Self::builder()),
        }
    }

    fn proxy_builder<U: reqwest::IntoUrl>(proxy: Option<U>) -> reqwest::ClientBuilder {
        ensure_rustls_crypto_provider();
        match Self::try_proxy_builder(proxy) {
            Ok(builder) => builder,
            Err(err) => {
                let message = err.to_string();
                tracing::warn!("{message}");
                let fallback_proxy = reqwest::Proxy::all("http://invalid.proxy.invalid:1")
                    .expect("static invalid proxy URL must parse");
                Self::builder()
                    .proxy(fallback_proxy)
                    .dns_resolver(std::sync::Arc::new(InvalidProxyResolver { message }))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::uploader::bilibili::Vid;
    use std::str::FromStr;
    use tracing::Level;
    use tracing_subscriber::FmtSubscriber;
    use url::Url;

    #[test]
    fn it_works() {
        assert_eq!(Ok(Vid::Aid(10)), Vid::from_str("10"));
        assert_eq!(Ok(Vid::Aid(971158452)), Vid::from_str("971158452"));
        assert_eq!(Ok(Vid::Aid(971158452)), Vid::from_str("av971158452"));
        assert_eq!(
            Ok(Vid::Bvid("BV1ip4y1x7Gi".into())),
            Vid::from_str("BV1ip4y1x7Gi")
        );
    }

    #[tokio::test]
    async fn try_clone_stream() {
        let subscriber = FmtSubscriber::builder()
            .with_max_level(Level::INFO)
            .finish();
        tracing::subscriber::set_global_default(subscriber)
            .expect("setting default subscriber failed");
        Url::parse("https://bilibili.com/").unwrap();
        let chunks: Vec<Result<_, ::std::io::Error>> = vec![Ok("hello"), Ok(" "), Ok("world")];
        let _stream = futures::stream::iter(chunks);
    }

    #[tokio::test]
    async fn invalid_proxy_never_panics_or_bypasses_proxy() {
        use crate::ReqwestClientBuilderExt;
        use crate::client::{StatefulClient, StatelessClient};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            while let Ok((_sock, _)) = listener.accept().await {
                hits_srv.fetch_add(1, Ordering::SeqCst);
            }
        });
        let target_url = format!("http://{addr}/");

        for bad_proxy in [
            "",
            "   ",
            "://bad-proxy",
            "http://[::1",
            "not a valid proxy url",
            "ftp://user:secret-pass@127.0.0.1:2121",
            "http://user:secret-pass@[::1",
        ] {
            let err = reqwest::Client::try_proxy_builder(Some(bad_proxy)).unwrap_err();
            assert!(!err.to_string().contains("secret-pass"), "{err}");

            let stateless =
                StatelessClient::new(reqwest::header::HeaderMap::new(), Some(bad_proxy));
            assert!(stateless.client.get(&target_url).send().await.is_err());

            let stateful = StatefulClient::new(reqwest::header::HeaderMap::new(), Some(bad_proxy));
            assert!(stateful.client.get(&target_url).send().await.is_err());
        }

        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert!(
            !super::redact_proxy_for_log("http://alice:topsecret@127.0.0.1:7890")
                .contains("topsecret")
        );
        server.abort();
    }
}
