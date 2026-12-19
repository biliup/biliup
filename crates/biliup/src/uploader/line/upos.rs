use crate::error::{Kind, Result};
use futures::Stream;
use futures::StreamExt;

use reqwest::header::CONTENT_LENGTH;
use reqwest::{Body, header};

use serde::{Deserialize, Serialize};
use serde_json::json;
use std::ffi::OsStr;
use std::path::Path;
use std::time::Duration;

use crate::client::StatelessClient;
use crate::uploader::bilibili::Video;
use crate::uploader::line::UploadObserver;
use crate::{retry, retry_with_config};

#[cfg(test)]
#[path = "upos_observation_tests.rs"]
mod observation_tests;

struct RequestTimer<'a>(&'a dyn UploadObserver);
impl<'a> RequestTimer<'a> {
    fn start(observer: &'a dyn UploadObserver) -> Self {
        observer.chunk_request_started();
        Self(observer)
    }
}
impl Drop for RequestTimer<'_> {
    fn drop(&mut self) {
        self.0.chunk_request_finished();
    }
}

pub struct Upos {
    client: StatelessClient,
    bucket: Bucket,
    url: String,
    upload_id: String,
}

/// 单个分片 PUT 的超时：10 MiB 及以下为 240 秒，更大的分片按比例延长，
/// 所需的最低上传速度与 10 MiB 分片相同。
fn chunk_timeout(chunk_size: usize) -> Duration {
    const BASE_SECS: u64 = 240;
    const BASE_CHUNK: u64 = 10 * 1024 * 1024;
    let secs = (chunk_size as u64)
        .saturating_mul(BASE_SECS)
        .div_ceil(BASE_CHUNK);
    Duration::from_secs(secs.max(BASE_SECS))
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Bucket {
    pub chunk_size: usize,
    auth: String,
    endpoint: String,
    biz_id: usize,
    upos_uri: String,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Protocol<'a> {
    upload_id: &'a str,
    chunks: usize,
    total: u64,
    chunk: usize,
    size: usize,
    part_number: usize,
    start: u64,
    end: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UposPart {
    pub(crate) part_number: usize,
    e_tag: String,
}

impl Upos {
    pub async fn from(client: StatelessClient, bucket: Bucket) -> Result<Self> {
        if bucket.chunk_size == 0 {
            return Err(Kind::Custom(
                "UPOS chunk_size must be greater than zero".into(),
            ));
        }
        let url = format!(
            "https:{}/{}",
            bucket.endpoint,
            bucket.upos_uri.replace("upos://", "")
        ); // 视频上传路径
        let upload_id: serde_json::Value = client
            .client_with_middleware
            .post(format!("{url}?uploads&output=json"))
            .header("X-Upos-Auth", header::HeaderValue::from_str(&bucket.auth)?)
            .timeout(Duration::from_secs(60))
            .send()
            .await?
            .json()
            .await?;
        let upload_id = upload_id
            .get("upload_id")
            .and_then(|s| s.as_str())
            .ok_or_else(|| Kind::Custom(upload_id.to_string()))?
            .into();
        // = upload_id["upload_id"].as_str().unwrap().into();
        // let ret =  &upload.ret;
        // let chunk_size = ret["chunk_size"].as_u64().unwrap() as usize;
        // let auth = ret["auth"].as_str().unwrap();
        // let endpoint = ret["endpoint"].as_str().unwrap();
        // let biz_id = &ret["biz_id"];
        // let upos_uri = ret["upos_uri"].as_str().unwrap();
        Ok(Upos {
            client,
            bucket,
            url,
            upload_id,
        })
    }

    pub(crate) async fn upload_stream_with_observer<'a, F, B>(
        &'a self,
        stream: F,
        total_size: u64,
        limit: usize,
        observer: Option<&'a dyn UploadObserver>,
    ) -> Result<impl Stream<Item = Result<(UposPart, usize)>> + 'a>
    where
        F: Stream<Item = Result<(B, usize)>> + 'a,
        B: Into<Body> + Clone + 'a,
    {
        // let mut parts = Vec::new();

        // let total_size = file.metadata()?.len();
        // let parts = Vec::new();
        // let parts_cell = &RefCell::new(parts);
        let chunk_size = self.bucket.chunk_size;
        // 获取分块数量
        let chunks_num = total_size.div_ceil(chunk_size as u64) as usize;
        // let file = tokio::io::BufReader::with_capacity(chunk_size, file);
        let client = &self.client.client;
        let url = &self.url;
        let upload_id = &*self.upload_id;
        let stream = stream
            // let mut chunks = read_chunk(file, chunk_size)
            .enumerate()
            .scan((0u64, false), move |(next_offset, failed), (i, chunk)| {
                if *failed {
                    return std::future::ready(None);
                }
                let prepared = match chunk {
                    Ok((chunk, len)) => {
                        if len == 0 {
                            *failed = true;
                            Err(Kind::Custom(
                                "UPOS stream chunk size must be greater than zero".into(),
                            ))
                        } else {
                            match next_offset.checked_add(len as u64) {
                                Some(end) if end <= total_size => {
                                    let start = *next_offset;
                                    *next_offset = end;
                                    Ok((i, start, end, chunk, len))
                                }
                                Some(end) => {
                                    *failed = true;
                                    Err(Kind::Custom(format!(
                                        "UPOS stream chunk {} exceeds declared total_size (end={} > total={})",
                                        i + 1,
                                        end,
                                        total_size
                                    )))
                                }
                                None => {
                                    *failed = true;
                                    Err(Kind::Custom("UPOS stream byte offset overflow".into()))
                                }
                            }
                        }
                    }
                    Err(err) => {
                        *failed = true;
                        Err(err)
                    }
                };
                std::future::ready(Some(prepared))
            })
            .map(move |prepared| async move {
                let (i, start, end, chunk, len) = prepared?;
                if observer.is_some_and(|observer| !observer.can_upload()) {
                    return Err(Kind::Custom("上传已取消".into()));
                }
                let timeout = chunk_timeout(len.max(chunk_size));
                let params = Protocol {
                    upload_id,
                    chunks: chunks_num.max(i + 1),
                    total: total_size,
                    chunk: i,
                    size: len,
                    part_number: i + 1,
                    start,
                    end,
                };
                let mut attempts = 0;
                retry(|| {
                    if attempts > 0
                        && let Some(observer) = observer
                    {
                        observer.chunk_retry(i + 1);
                    }
                    attempts += 1;
                    async {
                        let _timer = observer.map(RequestTimer::start);
                        let response = client
                            .put(url)
                            .header(
                                "X-Upos-Auth",
                                header::HeaderValue::from_str(&self.bucket.auth)?,
                            )
                            .query(&params)
                            .timeout(timeout)
                            .header(CONTENT_LENGTH, len)
                            .body(chunk.clone())
                            .send()
                            .await?;
                        response.error_for_status()?;
                        Ok::<_, Kind>(())
                    }
                })
                .await?;

                if observer.is_some_and(|observer| {
                    !observer.chunk_confirmed_range(i + 1, params.start, len)
                }) {
                    return Err(Kind::Custom("上传已取消".into()));
                }

                Ok::<_, Kind>((
                    UposPart {
                        part_number: params.chunk + 1,
                        e_tag: "etag".to_string(),
                    },
                    len,
                ))
            })
            // `buffer_unordered(0)` 永远不拉取分块、也不唤醒，上传会无声挂死；
            // `--limit 0` / `limit=0` / `threads: 0` 都按 1 处理。
            .buffer_unordered(limit.max(1));
        Ok(stream)
    }

    /// 通知视频上传完成并获取视频信息
    pub(crate) async fn get_ret_video_info(
        &self,
        parts: &[UposPart],
        path: &Path,
    ) -> Result<Video> {
        let parts = sorted_parts(parts)?;

        // println!("{:?}", parts_cell.borrow());
        let url = reqwest::Url::parse_with_params(
            &self.url,
            [
                (
                    "name",
                    path.file_name().and_then(OsStr::to_str).unwrap_or_default(),
                ),
                ("uploadId", &self.upload_id),
                ("biz_id", &self.bucket.biz_id.to_string()),
                ("output", "json"),
                ("profile", "ugcupos/bup"),
            ],
        )
        .map_err(|e| Kind::Custom(e.to_string()))?;
        let res = retry_with_config(
            || async {
                let response = self
                    .client
                    .client_with_middleware
                    .post(url.clone())
                    .header(
                        "X-Upos-Auth",
                        header::HeaderValue::from_str(&self.bucket.auth)?,
                    )
                    .json(&json!({ "parts": parts }))
                    .timeout(Duration::from_secs(60))
                    .send()
                    .await?
                    .error_for_status()?;
                let value: serde_json::Value = response.json().await?;
                if value["OK"] != 1 {
                    return Err(Kind::Custom(value.to_string()));
                }
                Ok(value)
            },
            2,
            None::<fn(&Kind) -> bool>,
        )
        .await?;
        debug_assert_eq!(res["OK"], 1);
        uploaded_video(&self.bucket.upos_uri)
    }
}

fn uploaded_video(upos_uri: &str) -> Result<Video> {
    let filename = Path::new(upos_uri)
        .file_stem()
        .and_then(OsStr::to_str)
        .filter(|filename| !filename.is_empty())
        .ok_or_else(|| Kind::Custom("UPOS response contains no video filename".into()))?;
    // This is the uploaded object's key. Only the human-readable P title can be truncated.
    Ok(Video {
        title: None,
        filename: filename.to_string(),
        desc: "".into(),
        cid: None,
    })
}

fn sorted_parts(parts: &[UposPart]) -> Result<Vec<UposPart>> {
    let mut parts = parts.to_vec();
    parts.sort_by_key(|part| part.part_number);
    for (index, part) in parts.iter().enumerate() {
        if part.part_number != index + 1 {
            return Err(Kind::Custom(format!(
                "UPOS parts 不连续：期望 partNumber={}，实际={}",
                index + 1,
                part.part_number
            )));
        }
    }
    Ok(parts)
}

#[cfg(test)]
mod tests {
    use super::{Bucket, Upos, UposPart, chunk_timeout, sorted_parts, uploaded_video};
    use crate::client::StatelessClient;
    use crate::error::Kind;
    use bytes::Bytes;
    use futures::TryStreamExt;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// 接受任意请求并返回 200 的假 UPOS，记录每个 PUT 的查询参数。
    async fn fake_upos() -> (Upos, Arc<Mutex<Vec<HashMap<String, String>>>>) {
        let puts = Arc::new(Mutex::new(Vec::new()));
        let recorded = puts.clone();
        let app =
            axum::Router::new().fallback(move |uri: axum::http::Uri, _body: axum::body::Bytes| {
                let recorded = recorded.clone();
                async move {
                    let query: HashMap<String, String> =
                        serde_urlencoded::from_str(uri.query().unwrap_or_default()).unwrap();
                    recorded.lock().unwrap().push(query);
                    ""
                }
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let upos = Upos {
            client: StatelessClient::default(),
            bucket: Bucket {
                chunk_size: 4,
                auth: "auth".into(),
                endpoint: format!("//{addr}"),
                biz_id: 1,
                upos_uri: "upos://bucket/file.mp4".into(),
            },
            url: format!("http://{addr}/bucket/file.mp4"),
            upload_id: "upload-id".into(),
        };
        (upos, puts)
    }

    #[test]
    fn chunk_timeout_scales_above_ten_mib() {
        assert_eq!(chunk_timeout(4 * 1024 * 1024), Duration::from_secs(240));
        assert_eq!(chunk_timeout(10 * 1024 * 1024), Duration::from_secs(240));
        assert_eq!(chunk_timeout(100 * 1024 * 1024), Duration::from_secs(2400));
        assert_eq!(chunk_timeout(100_000_000), Duration::from_secs(2289));
    }

    /// 并发上限为 0（CLI `--limit 0`、stream-gears `limit=0`、服务端 `threads: 0`）时
    /// 也必须把每个分块传完，而不是永远挂起。
    #[tokio::test]
    async fn zero_concurrency_limit_still_uploads_every_chunk() {
        let (upos, puts) = fake_upos().await;
        let chunks = vec![
            Ok::<_, Kind>((Bytes::from_static(b"abcd"), 4)),
            Ok((Bytes::from_static(b"ef"), 2)),
        ];

        let uploaded = tokio::time::timeout(Duration::from_secs(20), async {
            upos.upload_stream_with_observer(futures::stream::iter(chunks), 6, 0, None)
                .await?
                .try_collect::<Vec<_>>()
                .await
        })
        .await
        .expect("upload with limit 0 hung")
        .unwrap();

        let mut numbers: Vec<_> = uploaded
            .iter()
            .map(|(part, len)| (part.part_number, *len))
            .collect();
        numbers.sort();
        assert_eq!(numbers, [(1, 4), (2, 2)]);

        let mut puts = puts.lock().unwrap().clone();
        puts.sort_by_key(|query| query["partNumber"].clone());
        let ranges: Vec<_> = puts
            .iter()
            .map(|q| {
                (
                    q["partNumber"].as_str(),
                    q["start"].as_str(),
                    q["end"].as_str(),
                    q["chunks"].as_str(),
                    q["total"].as_str(),
                )
            })
            .collect();
        assert_eq!(
            ranges,
            [("1", "0", "4", "2", "6"), ("2", "4", "6", "2", "6")]
        );
    }

    #[tokio::test]
    async fn diskless_short_stream_completes_only_acknowledged_parts() {
        // A live stream announced 4 chunks but stopped after 2. Never send a
        // fabricated partNumber to the complete endpoint.
        use axum::{
            Json, Router,
            routing::{post, put},
        };
        use serde_json::{Value, json};
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = Router::new().route("/live", put(|| async {})).route(
            "/live",
            post(move |Json(body): Json<Value>| {
                let tx = tx.clone();
                async move {
                    tx.send(body).await.unwrap();
                    Json(json!({"OK": 1}))
                }
            }),
        );
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let (mut upos, _) = fake_upos().await;
        upos.url = format!("http://{addr}/live");
        let chunks = [b"abcd", b"e\0\0\0"].map(|b| Ok::<_, Kind>((Bytes::from_static(b), 4)));
        let parts = upos
            .upload_stream_with_observer(futures::stream::iter(chunks), 16, 3, None)
            .await
            .unwrap()
            .map_ok(|(part, _)| part)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        let video = upos
            .get_ret_video_info(&parts, std::path::Path::new("live.mkv"))
            .await
            .unwrap();
        assert_eq!(video.filename, "file");
        let manifest = rx.recv().await.unwrap();
        assert_eq!(
            manifest["parts"],
            json!([{"partNumber":1,"eTag":"etag"},{"partNumber":2,"eTag":"etag"}])
        );
    }

    fn part(part_number: usize) -> UposPart {
        UposPart {
            part_number,
            e_tag: "etag".to_string(),
        }
    }

    #[test]
    fn complete_parts_are_sorted_by_part_number() {
        let parts = sorted_parts(&[part(3), part(1), part(2)]).unwrap();
        assert_eq!(
            parts
                .into_iter()
                .map(|part| part.part_number)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
    }

    #[test]
    fn complete_parts_must_be_contiguous() {
        assert!(sorted_parts(&[part(1), part(3)]).is_err());
        assert!(sorted_parts(&[part(1), part(1)]).is_err());
    }

    #[test]
    fn uploaded_object_key_is_preserved_even_when_longer_than_a_title() {
        let key = "a".repeat(120);
        let video = uploaded_video(&format!("upos://bucket/{key}.mp4")).unwrap();
        assert_eq!(video.filename, key);
        assert!(video.title.is_none());
        assert!(video.cid.is_none());
        assert!(serde_json::to_value(&video).unwrap().get("cid").is_none());
        assert!(uploaded_video("").is_err());
    }

    #[tokio::test]
    async fn zero_chunk_size_is_rejected_before_requesting_an_upload_id() {
        let bucket = Bucket {
            chunk_size: 0,
            auth: "auth".into(),
            endpoint: "//127.0.0.1:1".into(),
            biz_id: 1,
            upos_uri: "upos://bucket/file.mp4".into(),
        };
        let error = Upos::from(StatelessClient::default(), bucket)
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("chunk_size"));
    }

    #[tokio::test]
    async fn variable_sized_chunks_use_cumulative_byte_offsets_under_concurrency() {
        use crate::uploader::line::UploadObserver;

        #[derive(Default)]
        struct RangeRecorder {
            ranges: Mutex<Vec<(usize, u64, usize)>>,
        }
        impl UploadObserver for RangeRecorder {
            fn chunk_confirmed(&self, _part_number: usize, _bytes: usize) -> bool {
                true
            }
            fn chunk_confirmed_range(&self, part_number: usize, offset: u64, bytes: usize) -> bool {
                self.ranges
                    .lock()
                    .unwrap()
                    .push((part_number, offset, bytes));
                true
            }
        }

        let puts = Arc::new(Mutex::new(Vec::new()));
        let recorded = puts.clone();
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let release_first = Arc::new(tokio::sync::Notify::new());
        let barrier_srv = barrier.clone();
        let release_first_srv = release_first.clone();

        let app =
            axum::Router::new().fallback(move |uri: axum::http::Uri, body: axum::body::Bytes| {
                let recorded = recorded.clone();
                let barrier = barrier_srv.clone();
                let release_first = release_first_srv.clone();
                async move {
                    let query: HashMap<String, String> =
                        serde_urlencoded::from_str(uri.query().unwrap_or_default()).unwrap();
                    let part = query.get("partNumber").cloned();
                    if part.as_deref() == Some("1") {
                        barrier.wait().await;
                        release_first.notified().await;
                    } else if part.as_deref() == Some("2") {
                        barrier.wait().await;
                    }
                    assert_eq!(body.len().to_string(), query["size"]);
                    recorded.lock().unwrap().push(query);
                    if part.as_deref() == Some("2") {
                        release_first.notify_one();
                    }
                    ""
                }
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let upos = Upos {
            client: StatelessClient::default(),
            bucket: Bucket {
                chunk_size: 4,
                auth: "auth".into(),
                endpoint: format!("//{addr}"),
                biz_id: 1,
                upos_uri: "upos://bucket/file.mp4".into(),
            },
            url: format!("http://{addr}/bucket/file.mp4"),
            upload_id: "upload-id".into(),
        };

        // Variable-sized chunks: 3 + 5 + 2 = 10 bytes (with bucket.chunk_size = 4).
        let chunks = vec![
            Ok::<_, Kind>((Bytes::from_static(b"abc"), 3)),
            Ok((Bytes::from_static(b"defgh"), 5)),
            Ok((Bytes::from_static(b"ij"), 2)),
        ];
        let observer = RangeRecorder::default();
        let uploaded = upos
            .upload_stream_with_observer(futures::stream::iter(chunks), 10, 3, Some(&observer))
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(uploaded.len(), 3);

        let mut puts = puts.lock().unwrap().clone();
        puts.sort_by_key(|q| q["partNumber"].parse::<usize>().unwrap());
        let wire_ranges: Vec<_> = puts
            .iter()
            .map(|q| {
                (
                    q["partNumber"].as_str(),
                    q["chunk"].as_str(),
                    q["size"].as_str(),
                    q["start"].as_str(),
                    q["end"].as_str(),
                )
            })
            .collect();
        assert_eq!(
            wire_ranges,
            [
                ("1", "0", "3", "0", "3"),
                ("2", "1", "5", "3", "8"),
                ("3", "2", "2", "8", "10"),
            ]
        );

        let mut observed = observer.ranges.lock().unwrap().clone();
        observed.sort_by_key(|(part, _, _)| *part);
        assert_eq!(observed, vec![(1, 0, 3), (2, 3, 5), (3, 8, 2)]);
        server.abort();
    }

    #[tokio::test]
    async fn empty_or_overflowing_stream_chunks_fail_cleanly() {
        let (upos, _) = fake_upos().await;
        let zero_err = upos
            .upload_stream_with_observer(
                futures::stream::iter([Ok::<_, Kind>((Bytes::new(), 0))]),
                4,
                2,
                None,
            )
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap_err();
        assert!(zero_err.to_string().contains("greater than zero"));

        let overflow_err = upos
            .upload_stream_with_observer(
                futures::stream::iter([
                    Ok::<_, Kind>((Bytes::from_static(b"abcd"), 4)),
                    Ok((Bytes::from_static(b"efg"), 3)),
                ]),
                6,
                2,
                None,
            )
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap_err();
        assert!(
            overflow_err
                .to_string()
                .contains("exceeds declared total_size")
        );
    }
}
