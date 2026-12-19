use nom::Needed;
use std::io;
use thiserror::Error;
use tokio::time::error::Elapsed;

#[derive(Error, Debug)]
pub enum Error {
    #[error("{0}")]
    Custom(String),

    #[error(transparent)]
    ElapsedError(#[from] Elapsed),

    #[error(transparent)]
    IOError(#[from] io::Error),

    #[error(transparent)]
    ReqwestError(reqwest::Error),

    #[error(transparent)]
    UrlParseError(#[from] url::ParseError),

    #[error("Parsing {0} requires {1:?} bytes/chars.")]
    NomIncomplete(String, Needed),

    #[error(transparent)]
    SerdeJson(#[from] serde_json::Error),
}

impl From<reqwest::Error> for Error {
    fn from(err: reqwest::Error) -> Self {
        // Stream URLs frequently embed signed CDN tokens (`wsSecret`, `sFlvToken`,
        // `auth_key`, OAuth/playback tokens) in the query string; strip the URL so
        // error logs and task events never leak live stream credentials.
        Self::ReqwestError(err.without_url())
    }
}

pub type Result<T> = core::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::Error;

    #[tokio::test]
    async fn reqwest_error_conversion_strips_sensitive_stream_url_and_tokens() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let secret_url = format!(
            "http://127.0.0.1:{port}/live/stream.flv?wsSecret=super_secret_ws_token&sFlvToken=flv_tok_999&auth_key=ak_123"
        );
        let raw_err = reqwest::Client::new()
            .get(&secret_url)
            .send()
            .await
            .expect_err("closed local port must fail");
        assert!(
            raw_err.url().is_some(),
            "precondition: raw reqwest::Error carries the request URL"
        );
        assert!(
            raw_err
                .to_string()
                .contains("wsSecret=super_secret_ws_token"),
            "precondition: raw Display includes sensitive query parameters: {raw_err}"
        );

        let err: Error = raw_err.into();
        let Error::ReqwestError(inner) = &err else {
            panic!("expected Error::ReqwestError, got {err:?}");
        };
        assert!(inner.url().is_none(), "converted error must strip URL");

        let display = format!("{err}");
        let alt_display = format!("{err:#}");
        let debug = format!("{err:?}");
        for rendered in [&display, &alt_display, &debug] {
            assert!(!rendered.contains("super_secret_ws_token"), "{rendered}");
            assert!(!rendered.contains("flv_tok_999"), "{rendered}");
            assert!(!rendered.contains("ak_123"), "{rendered}");
            assert!(!rendered.contains("/live/stream.flv"), "{rendered}");
        }
    }
}
