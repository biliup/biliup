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
