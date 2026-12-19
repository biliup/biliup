use biliup::uploader::bilibili::{BiliBili, Credit, ResponseData, Studio};
use biliup::uploader::util::SubmitOption;
use pyo3::exceptions::PyTypeError;
use pyo3::prelude::*;
use pyo3::pyclass;
use pyo3::types::PyMapping;

use crate::get_field;
use biliup::client::StatelessClient;
use biliup::error::Result as AppResult;
use biliup::uploader::{
    VideoFile,
    credential::login_by_cookies,
    line::{self, Line, Probe},
};
use bon::Builder;
use futures::StreamExt;
use reqwest::header::HeaderMap;
use std::collections::HashMap;
use std::path::PathBuf;
use std::str::FromStr;

#[pyclass]
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum UploadLine {
    Bldsa,
    Cnbldsa,
    Andsa,
    Atdsa,
    Bda2,
    Cnbd,
    Anbd,
    Atbd,
    Tx,
    Cntx,
    Antx,
    Attx,
    Txa,
    Alia,
    Estx,
    Akbd,
}

impl UploadLine {
    fn line(self) -> Line {
        match self {
            Self::Bldsa => line::bldsa(),
            Self::Cnbldsa => line::cnbldsa(),
            Self::Andsa => line::andsa(),
            Self::Atdsa => line::atdsa(),
            Self::Bda2 => line::bda2(),
            Self::Cnbd => line::cnbd(),
            Self::Anbd => line::anbd(),
            Self::Atbd => line::atbd(),
            Self::Tx => line::tx(),
            Self::Cntx => line::cntx(),
            Self::Antx => line::antx(),
            Self::Attx => line::attx(),
            Self::Txa => line::txa(),
            Self::Alia => line::alia(),
            Self::Estx => line::estx(),
            Self::Akbd => line::akbd(),
        }
    }
}

/// `desc_v2` 的元素：`{"type", "raw_text", "biz_id"}` 形式的 dict，
/// 或带 `type_id` / `raw_text` / `biz_id` 属性的对象。`biz_id` 可省略。
pub struct PyCredit {
    type_id: i8,
    raw_text: String,
    biz_id: Option<String>,
}

impl<'a, 'py> FromPyObject<'a, 'py> for PyCredit {
    type Error = PyErr;

    fn extract(obj: Borrowed<'a, 'py, PyAny>) -> PyResult<Self> {
        let obj = obj.to_owned();
        let type_key = if obj.cast::<PyMapping>().is_ok() {
            "type"
        } else {
            "type_id"
        };
        let required = |key: &str| -> PyResult<Bound<'py, PyAny>> {
            get_field(&obj, key)?
                .ok_or_else(|| PyTypeError::new_err(format!("desc_v2 item is missing `{key}`")))
        };
        Ok(PyCredit {
            type_id: required(type_key)?.extract()?,
            raw_text: required("raw_text")?.extract()?,
            biz_id: get_field(&obj, "biz_id")?
                .map(|value| value.extract::<Option<String>>())
                .transpose()?
                .flatten(),
        })
    }
}

#[derive(Builder)]
pub struct StudioPre {
    video_path: Vec<PathBuf>,
    cookie_file: PathBuf,
    line: Option<UploadLine>,
    limit: usize,
    title: String,
    tid: u16,
    tid_v2: Option<u32>,
    tag: String,
    copyright: u8,
    source: String,
    desc: String,
    dynamic: String,
    cover: String,
    dtime: Option<u32>,
    dolby: u8,
    lossless_music: u8,
    no_reprint: u8,
    charging_pay: u8,
    #[builder(default = false)]
    up_close_reply: bool,
    #[builder(default = false)]
    up_selection_reply: bool,
    #[builder(default = false)]
    up_close_danmu: bool,
    desc_v2_credit: Vec<PyCredit>,
    extra_fields: Option<HashMap<String, serde_json::Value>>,
}

pub(crate) fn parse_submit_option(submit: Option<&str>) -> Result<SubmitOption, String> {
    match submit {
        None => Ok(SubmitOption::Web),
        Some(value) => SubmitOption::from_str(value.trim()),
    }
}

pub(crate) fn build_upload_client(proxy: Option<&str>) -> StatelessClient {
    StatelessClient::new(HeaderMap::new(), proxy)
}

async fn submit_studio(
    bilibili: &BiliBili,
    studio: &Studio,
    submit: SubmitOption,
    proxy: Option<&str>,
) -> AppResult<ResponseData> {
    match submit {
        SubmitOption::App => bilibili.submit_by_app(studio, proxy).await,
        SubmitOption::BCutAndroid => bilibili.submit_by_bcut_android(studio, proxy).await,
        SubmitOption::Web => bilibili.submit_by_web(studio, proxy).await,
    }
}

pub async fn upload(
    studio_pre: StudioPre,
    submit: SubmitOption,
    proxy: Option<&str>,
) -> AppResult<ResponseData> {
    // let file = std::fs::File::options()
    //     .read(true)
    //     .write(true)
    //     .open(&cookie_file);
    let StudioPre {
        video_path,
        cookie_file,
        line,
        limit,
        title,
        tid,
        tid_v2,
        tag,
        copyright,
        source,
        desc,
        dynamic,
        cover,
        dtime,
        dolby,
        lossless_music,
        no_reprint,
        charging_pay,
        up_close_reply,
        up_selection_reply,
        up_close_danmu,
        desc_v2_credit,
        extra_fields,
    } = studio_pre;

    let bilibili = login_by_cookies(&cookie_file, proxy)
        .await
        .map_err(|error| {
            biliup::error::Kind::Custom(format!("cookies file {}: {error}", cookie_file.display()))
        })?;
    let client = build_upload_client(proxy);
    let line = match line {
        Some(line) => line.line(),
        None => Probe::probe(&client.client).await.unwrap_or_else(|error| {
            tracing::warn!(%error, "AUTO line probe failed; using default");
            Line::default()
        }),
    };
    let mut videos = Vec::with_capacity(video_path.len());
    for path in video_path {
        let parcel = line.pre_upload(&bilibili, VideoFile::new(&path)?).await?;
        videos.push(
            parcel
                .upload(client.clone(), limit, |stream| {
                    stream.map(|chunk| {
                        chunk
                            .map(|bytes| {
                                let len = bytes.len();
                                (bytes, len)
                            })
                            .map_err(Into::into)
                    })
                })
                .await?,
        );
    }

    let mut desc_v2 = Vec::new();
    for credit in desc_v2_credit {
        desc_v2.push(Credit {
            type_id: credit.type_id,
            raw_text: credit.raw_text,
            biz_id: credit.biz_id,
        });
    }

    let mut studio: Studio = Studio::builder()
        .desc(desc)
        .maybe_dtime(dtime)
        .copyright(copyright)
        .cover(cover)
        .dynamic(dynamic)
        .source(source)
        .tag(tag)
        .tid(tid)
        .maybe_tid_v2(tid_v2)
        .title(title)
        .videos(videos)
        .dolby(dolby)
        .lossless_music(lossless_music)
        .no_reprint(no_reprint)
        .charging_pay(charging_pay)
        .up_close_reply(up_close_reply)
        .up_selection_reply(up_selection_reply)
        .up_close_danmu(up_close_danmu)
        .desc_v2(desc_v2)
        .maybe_extra_fields(extra_fields)
        .build();

    if !studio.cover.is_empty() {
        let url = bilibili.cover_up(&std::fs::read(&studio.cover)?).await?;
        println!("{url}");
        studio.cover = url;
    }

    submit_studio(&bilibili, &studio, submit, proxy).await
}

#[cfg(test)]
mod tests {
    use super::{build_upload_client, parse_submit_option, submit_studio};
    use biliup::uploader::bilibili::{BiliBili, Studio};
    use biliup::uploader::credential::LoginInfo;
    use biliup::uploader::line::Probe;
    use biliup::uploader::util::SubmitOption;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_recording_proxy() -> (
        String,
        tokio::sync::mpsc::UnboundedReceiver<String>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    if let Ok(n) = stream.read(&mut buf).await
                        && n > 0
                    {
                        let req = String::from_utf8_lossy(&buf[..n]);
                        if let Some(first_line) = req.lines().next() {
                            let _ = tx.send(first_line.to_string());
                        }
                    }
                    let _ = stream
                        .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                        .await;
                });
            }
        });
        (format!("http://{addr}"), rx, handle)
    }

    fn dummy_bilibili(proxy: Option<&str>, with_csrf: bool) -> BiliBili {
        let cookies = if with_csrf {
            json!({
                "cookies": [
                    { "name": "SESSDATA", "value": "sess" },
                    { "name": "bili_jct", "value": "csrf_token" }
                ],
                "domains": [".bilibili.com"]
            })
        } else {
            json!({ "cookies": [], "domains": [] })
        };
        let login_info: LoginInfo = serde_json::from_value(json!({
            "cookie_info": cookies,
            "sso": [],
            "token_info": {
                "access_token": "dummy_access_token",
                "expires_in": 3600,
                "mid": 1,
                "refresh_token": "dummy_refresh_token"
            },
            "platform": null
        }))
        .unwrap();
        BiliBili {
            client: build_upload_client(proxy).client,
            login_info,
        }
    }

    fn dummy_studio() -> Studio {
        Studio::builder()
            .title("test".to_string())
            .tid(171)
            .tag("tag".to_string())
            .copyright(2)
            .source("".to_string())
            .desc("".to_string())
            .dynamic("".to_string())
            .cover("".to_string())
            .dolby(0)
            .lossless_music(0)
            .no_reprint(0)
            .charging_pay(0)
            .up_close_reply(false)
            .up_selection_reply(false)
            .up_close_danmu(false)
            .desc_v2(vec![])
            .videos(vec![])
            .build()
    }

    #[test]
    fn submit_option_supports_all_aliases_and_rejects_unknown() {
        assert!(matches!(parse_submit_option(None), Ok(SubmitOption::Web)));
        for web in ["web", "WEB", " Web "] {
            assert!(
                matches!(parse_submit_option(Some(web)), Ok(SubmitOption::Web)),
                "{web}"
            );
        }
        for app in ["app", "APP", " App "] {
            assert!(
                matches!(parse_submit_option(Some(app)), Ok(SubmitOption::App)),
                "{app}"
            );
        }
        for bcut in [
            "b-cut-android",
            "B-Cut-Android",
            "bcutandroid",
            "BCutAndroid",
            "bcut_android",
        ] {
            assert!(
                matches!(
                    parse_submit_option(Some(bcut)),
                    Ok(SubmitOption::BCutAndroid)
                ),
                "{bcut}"
            );
        }
        for invalid in ["", "   ", "unknown", "client", "web2"] {
            assert!(parse_submit_option(Some(invalid)).is_err(), "{invalid}");
        }
    }

    #[tokio::test]
    async fn upload_client_and_all_submit_paths_route_through_proxy() {
        let (proxy_url, mut rx, server_handle) = spawn_recording_proxy().await;
        let studio = dummy_studio();

        // 1. Probe / UPOS chunk upload StatelessClient routes through proxy.
        let upload_client = build_upload_client(Some(&proxy_url));
        let _ = Probe::probe(&upload_client.client).await;
        let first_req = rx.recv().await.expect("probe must hit configured proxy");
        assert!(
            first_req.contains("member.bilibili.com"),
            "unexpected proxy request: {first_req}"
        );
        while rx.try_recv().is_ok() {}

        let _ = upload_client
            .client
            .put("http://upos-sz-upcdnbda2.bilivideo.com/upgcxcode/chunk")
            .body("chunk-bytes")
            .send()
            .await;
        let chunk_req = rx
            .recv()
            .await
            .expect("UPOS chunk upload client must hit configured proxy");
        assert!(
            chunk_req.contains("upos-sz-upcdnbda2.bilivideo.com"),
            "unexpected proxy request: {chunk_req}"
        );
        while rx.try_recv().is_ok() {}

        // 2. "b-cut-android" routes to BCutAndroid (does not require web bili_jct cookie)
        //    and sends its request through the configured proxy.
        let submit_bcut = parse_submit_option(Some("b-cut-android")).unwrap();
        let bili_no_csrf = dummy_bilibili(Some(&proxy_url), false);
        let _ = submit_studio(&bili_no_csrf, &studio, submit_bcut, Some(&proxy_url)).await;
        let bcut_req = rx
            .recv()
            .await
            .expect("b-cut-android submit must hit configured proxy");
        assert!(
            bcut_req.contains("member.bilibili.com"),
            "unexpected proxy request: {bcut_req}"
        );
        while rx.try_recv().is_ok() {}

        // 3. App and Web submit also route through the configured proxy instead of hardcoded None.
        let _ = submit_studio(&bili_no_csrf, &studio, SubmitOption::App, Some(&proxy_url)).await;
        let app_req = rx
            .recv()
            .await
            .expect("app submit must hit configured proxy");
        assert!(app_req.contains("member.bilibili.com"));
        while rx.try_recv().is_ok() {}

        let bili_with_csrf = dummy_bilibili(Some(&proxy_url), true);
        let _ = submit_studio(
            &bili_with_csrf,
            &studio,
            SubmitOption::Web,
            Some(&proxy_url),
        )
        .await;
        let web_req = rx
            .recv()
            .await
            .expect("web submit must hit configured proxy");
        assert!(web_req.contains("member.bilibili.com"));

        server_handle.abort();
    }
}
