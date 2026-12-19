mod login;
mod uploader;

use pyo3::prelude::*;
use time::macros::format_description;
use uploader::{PyCredit, StudioPre};

use crate::uploader::UploadLine;
use biliup::credential::Credential;
use biliup::downloader::util::{CallbackFn, LifecycleFile, Segmentable};
use biliup::downloader::{hls, httpflv};
use biliup::uploader::credential::save_login_info;
use pyo3::types::PyMapping;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use std::collections::HashMap;
use std::fmt::Display;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::{debug, error, info};

use biliup::client::StatelessClient;
use biliup::downloader::flv_parser::header;
use biliup::downloader::httpflv::Connection;
use pyo3::exceptions::{PyRuntimeError, PyTypeError, PyValueError};
use tracing_subscriber::layer::SubscriberExt;

pyo3::create_exception!(
    stream_gears,
    StreamGearsError,
    PyRuntimeError,
    "Raised when a download, login or upload fails. Subclass of RuntimeError."
);

/// `{:#}` 让 `error_stack::Report` 带上整条原因链，而不只是最外层的 "Unknown Error"。
fn stream_gears_err(err: impl Display) -> PyErr {
    StreamGearsError::new_err(format!("{err:#}"))
}

fn new_runtime() -> PyResult<tokio::runtime::Runtime> {
    tokio::runtime::Runtime::new()
        .map_err(|e| StreamGearsError::new_err(format!("failed to start tokio runtime: {e}")))
}

fn parse_json_arg(name: &str, value: &str) -> PyResult<serde_json::Value> {
    serde_json::from_str(value)
        .map_err(|e| PyValueError::new_err(format!("{name} is not valid JSON: {e}")))
}

fn validate_proxy(proxy: Option<&str>) -> Result<Option<&str>, String> {
    let Some(proxy) = proxy else {
        return Ok(None);
    };
    let url =
        reqwest::Url::parse(proxy).map_err(|e| format!("invalid proxy URL {proxy:?}: {e}"))?;
    match url.scheme() {
        "http" | "https" | "socks5" | "socks5h" => {}
        scheme => {
            return Err(format!(
                "invalid proxy URL {proxy:?}: unsupported scheme {scheme:?}"
            ));
        }
    }
    if url.host_str().is_none() {
        return Err(format!("invalid proxy URL {proxy:?}: missing host"));
    }
    let parsed =
        reqwest::Proxy::all(url).map_err(|e| format!("invalid proxy URL {proxy:?}: {e}"))?;
    reqwest::Client::builder()
        .proxy(parsed)
        .build()
        .map_err(|e| format!("invalid proxy URL {proxy:?}: {e}"))?;
    Ok(Some(proxy))
}

fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown panic")
}

fn catch_panic_with_reason<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    panic::catch_unwind(AssertUnwindSafe(f))
        .map_err(|payload| panic_payload_message(payload.as_ref()).to_string())
}

fn catch_ffi_panic<T>(context: &str, f: impl FnOnce() -> PyResult<T>) -> PyResult<T> {
    match catch_panic_with_reason(f) {
        Ok(result) => result,
        Err(reason) => Err(StreamGearsError::new_err(format!("{context}: {reason}"))),
    }
}

fn open_log_file_with_fallback(
    primary_dir: Option<&Path>,
    fallback_dir: &Path,
    file_name: &str,
) -> Option<std::fs::File> {
    let primary_path = match primary_dir {
        Some(dir) => dir.join(file_name),
        None => PathBuf::from(file_name),
    };
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(primary_path)
        .or_else(|_| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(fallback_dir.join(file_name))
        })
        .ok()
}

fn with_log_subscriber_in<R>(
    primary_dir: Option<&Path>,
    fallback_dir: &Path,
    file_name: &str,
    f: impl FnOnce() -> R,
) -> R {
    let local_time = tracing_subscriber::fmt::time::LocalTime::new(format_description!(
        "[year]-[month]-[day] [hour]:[minute]:[second]"
    ));
    let formatting_layer = tracing_subscriber::FmtSubscriber::builder()
        .with_writer(std::io::stderr)
        .with_timer(local_time.clone())
        .finish();
    let (file_layer, _guard) =
        match open_log_file_with_fallback(primary_dir, fallback_dir, file_name) {
            Some(file) => {
                let (non_blocking, guard) = tracing_appender::non_blocking(file);
                (
                    Some(
                        tracing_subscriber::fmt::layer()
                            .with_ansi(false)
                            .with_timer(local_time)
                            .with_writer(non_blocking),
                    ),
                    Some(guard),
                )
            }
            None => (None, None),
        };
    let collector = formatting_layer.with(file_layer);
    tracing::subscriber::with_default(collector, f)
}

fn with_log_subscriber<R>(default_file_name: &str, f: impl FnOnce() -> R) -> R {
    let log_path = resolve_log_path_from_env(
        std::env::var_os(LOG_FILE_ENV).as_deref(),
        std::env::var_os(LOG_DIR_ENV).as_deref(),
        default_file_name,
    );
    match log_path {
        Some(path) => {
            if std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .is_ok()
            {
                with_configured_subscriber(Some(path.as_path()), f)
            } else {
                let fallback_dir = std::env::temp_dir();
                with_log_subscriber_in(path.parent(), &fallback_dir, default_file_name, f)
            }
        }
        None => with_configured_subscriber(None, f),
    }
}

/// 从 mapping 里按键、从其它对象上按属性取字段；字段不存在时返回 `None`。
pub(crate) fn get_field<'py>(
    obj: &Bound<'py, PyAny>,
    key: &str,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    if let Ok(mapping) = obj.cast::<PyMapping>() {
        return if mapping.contains(key)? {
            mapping.get_item(key).map(Some)
        } else {
            Ok(None)
        };
    }
    if obj.hasattr(key)? {
        obj.getattr(key).map(Some)
    } else {
        Ok(None)
    }
}

fn construct_headers(values: &HashMap<String, String>) -> Result<HeaderMap, String> {
    let mut headers = HeaderMap::new();
    for (name, value) in values {
        let key = HeaderName::from_bytes(name.as_bytes())
            .map_err(|e| format!("invalid header name {name:?}: {e}"))?;
        let value = HeaderValue::from_str(value)
            .map_err(|e| format!("invalid header value for {name:?}: {e}"))?;
        headers.insert(key, value);
    }
    Ok(headers)
}

const LOG_FILE_ENV: &str = "STREAM_GEARS_LOG_FILE";
const LOG_DIR_ENV: &str = "STREAM_GEARS_LOG_DIR";

fn resolve_log_path_from_env(
    log_file: Option<&std::ffi::OsStr>,
    log_dir: Option<&std::ffi::OsStr>,
    default_file_name: &str,
) -> Option<PathBuf> {
    if let Some(raw) = log_file {
        let text = raw.to_string_lossy();
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            if matches!(
                trimmed.to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            ) {
                return None;
            }
            if matches!(
                trimmed.to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            ) {
                return Some(PathBuf::from(default_file_name));
            }
            let path = PathBuf::from(raw);
            if path.is_dir() {
                return Some(path.join(default_file_name));
            }
            return Some(path);
        }
    }
    if let Some(raw_dir) = log_dir {
        let text = raw_dir.to_string_lossy();
        if !text.trim().is_empty() {
            return Some(PathBuf::from(raw_dir).join(default_file_name));
        }
    }
    None
}

fn with_configured_subscriber<R>(log_path: Option<&std::path::Path>, f: impl FnOnce() -> R) -> R {
    let local_time = tracing_subscriber::fmt::time::LocalTime::new(format_description!(
        "[year]-[month]-[day] [hour]:[minute]:[second]"
    ));
    let formatting_layer = tracing_subscriber::FmtSubscriber::builder()
        .with_writer(std::io::stderr)
        .with_timer(local_time.clone())
        .finish();
    let (file_layer, _guard) = match log_path.and_then(|path| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .ok()
    }) {
        Some(file) => {
            let (non_blocking, guard) = tracing_appender::non_blocking(file);
            (
                Some(
                    tracing_subscriber::fmt::layer()
                        .with_ansi(false)
                        .with_timer(local_time)
                        .with_writer(non_blocking),
                ),
                Some(guard),
            )
        }
        None => (None, None),
    };
    let collector = formatting_layer.with(file_layer);
    tracing::subscriber::with_default(collector, f)
}

fn is_hls_url(url: &str) -> bool {
    if let Ok(parsed) = reqwest::Url::parse(url) {
        return parsed.path().to_ascii_lowercase().ends_with(".m3u8");
    }
    let without_query = url.split(['?', '#']).next().unwrap_or(url);
    without_query.to_ascii_lowercase().ends_with(".m3u8")
}

fn is_hls_content_type(headers: &HeaderMap) -> bool {
    let Some(raw) = headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let essence = raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    matches!(
        essence.as_str(),
        "application/vnd.apple.mpegurl"
            | "application/x-mpegurl"
            | "audio/mpegurl"
            | "audio/x-mpegurl"
            | "vnd.apple.mpegurl"
    ) || essence.ends_with("/mpegurl")
        || essence.ends_with(".mpegurl")
}

fn looks_like_hls_playlist(bytes: &[u8]) -> bool {
    let without_bom = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    without_bom.trim_ascii_start().starts_with(b"#EXTM3U")
}

async fn download_stream(
    url: &str,
    headers: HeaderMap,
    file_name: &str,
    segment: Segmentable,
    file_name_hook: CallbackFn<'_>,
    proxy: Option<&str>,
) -> Result<(), String> {
    let client = StatelessClient::new(headers, proxy);
    if is_hls_url(url) {
        let file = LifecycleFile::with_hook(file_name, "ts", file_name_hook);
        return hls::download(url, &client, file, segment, None)
            .await
            .map_err(|e| format!("HLS download from {url} failed: {e}"));
    }

    let response = client
        .retryable(url)
        .await
        .map_err(|e| format!("failed to connect to {url}: {e}"))?;
    if is_hls_content_type(response.headers()) {
        drop(response);
        let file = LifecycleFile::with_hook(file_name, "ts", file_name_hook);
        return hls::download(url, &client, file, segment, None)
            .await
            .map_err(|e| format!("HLS download from {url} failed: {e}"));
    }

    let mut connection = Connection::new(response);
    let bytes = connection
        .read_frame(9)
        .await
        .map_err(|e| format!("failed to read from {url}: {e}"))?;
    if looks_like_hls_playlist(&bytes) {
        debug!("Detected #EXTM3U playlist prefix from {url}; switching to HLS downloader");
        drop(connection);
        let file = LifecycleFile::with_hook(file_name, "ts", file_name_hook);
        return hls::download(url, &client, file, segment, None)
            .await
            .map_err(|e| format!("HLS download from {url} failed: {e}"));
    }

    match header(&bytes) {
        Ok((_i, header)) => {
            debug!("header: {header:#?}");
            info!("Downloading {}...", url);
            let file = LifecycleFile::with_hook(file_name, "flv", file_name_hook);
            httpflv::parse_flv(connection, file, segment, None)
                .await
                .map_err(|e| format!("FLV download from {url} failed: {e}"))?;
            info!("Done... {}", file_name);
        }
        Err(nom::Err::Incomplete(needed)) => {
            return Err(format!(
                "incomplete FLV header from {url}: got {} bytes, needed {needed:?} more",
                bytes.len()
            ));
        }
        Err(e) => {
            debug!("non-FLV header from {url} ({e}); falling back to HLS downloader");
            drop(connection);
            let file = LifecycleFile::with_hook(file_name, "ts", file_name_hook);
            hls::download(url, &client, file, segment, None)
                .await
                .map_err(|e| format!("HLS download from {url} failed: {e}"))?;
        }
    }
    Ok(())
}

pub async fn download_with_hook(
    url: &str,
    headers: HeaderMap,
    file_name: &str,
    segment: Segmentable,
    file_name_hook: CallbackFn<'_>,
    proxy: Option<&str>,
) -> PyResult<()> {
    let proxy = validate_proxy(proxy).map_err(PyValueError::new_err)?;
    download_stream(url, headers, file_name, segment, file_name_hook, proxy)
        .await
        .map_err(StreamGearsError::new_err)
}

#[derive(Debug, Clone)]
#[pyclass(get_all, set_all)]
pub struct PySegment {
    time: Option<u64>,
    size: Option<u64>,
}

#[pymethods]
impl PySegment {
    #[new]
    fn new() -> Self {
        PySegment {
            time: None,
            size: None,
        }
    }
}

/// `download` 的 `segment` 参数：`PySegment`、带 `time` / `size` 键的 dict，
/// 或带 `time` / `size` 属性的对象。
struct SegmentArg {
    time: Option<u64>,
    size: Option<u64>,
}

impl<'a, 'py> FromPyObject<'a, 'py> for SegmentArg {
    type Error = PyErr;

    fn extract(obj: Borrowed<'a, 'py, PyAny>) -> PyResult<Self> {
        if let Ok(segment) = obj.cast::<PySegment>() {
            let segment = segment.borrow();
            return Ok(SegmentArg {
                time: segment.time,
                size: segment.size,
            });
        }
        let obj = obj.to_owned();
        if obj.cast::<PyMapping>().is_err() && !(obj.hasattr("time")? || obj.hasattr("size")?) {
            return Err(PyTypeError::new_err(format!(
                "segment must be a PySegment, a dict or an object with `time` / `size` attributes, not {}",
                obj.get_type().name()?
            )));
        }
        let field = |key| -> PyResult<Option<u64>> {
            Ok(get_field(&obj, key)?
                .map(|value| value.extract::<Option<u64>>())
                .transpose()?
                .flatten())
        };
        Ok(SegmentArg {
            time: field("time")?,
            size: field("size")?,
        })
    }
}

#[pyfunction]
#[pyo3(signature = (url,header_map,file_name,segment,proxy = None))]
fn download(
    py: Python<'_>,
    url: &str,
    header_map: HashMap<String, String>,
    file_name: &str,
    segment: SegmentArg,
    proxy: Option<String>,
) -> PyResult<()> {
    download_with_callback(py, url, header_map, file_name, segment, None, proxy)
}

/// 回调在每个分段文件写完时被调用。回调抛出的异常会立即记进日志，下载继续；
/// 下载结束后重新抛出第一个回调异常。下载本身也失败时抛 `StreamGearsError`，
/// 回调异常挂在它的 `__cause__` 上。
#[pyfunction]
#[pyo3(signature = (url,header_map,file_name,segment,file_name_callback_fn = None,proxy = None))]
fn download_with_callback(
    py: Python<'_>,
    url: &str,
    header_map: HashMap<String, String>,
    file_name: &str,
    segment: SegmentArg,
    file_name_callback_fn: Option<Py<PyAny>>,
    proxy: Option<String>,
) -> PyResult<()> {
    if let Some(callback_fn) = &file_name_callback_fn
        && !callback_fn.bind(py).is_callable()
    {
        return Err(PyTypeError::new_err(format!(
            "file_name_callback_fn must be callable, not {}",
            callback_fn.bind(py).get_type().name()?
        )));
    }
    let proxy_ref = validate_proxy(proxy.as_deref()).map_err(PyValueError::new_err)?;
    let callback_error: Arc<Mutex<Option<PyErr>>> = Arc::default();
    let file_name_hook = file_name_callback_fn.map(|callback_fn| -> CallbackFn {
        let callback_error = Arc::clone(&callback_error);
        Box::new(move |fmt_file_name| {
            Python::attach(|py| {
                if let Err(err) = callback_fn.call1(py, (fmt_file_name,)) {
                    error!("file_name_callback_fn({fmt_file_name:?}) raised {err}");
                    if let Ok(mut first) = callback_error.lock() {
                        first.get_or_insert(err);
                    }
                }
            })
        })
    });

    let result = py.detach(|| {
        catch_ffi_panic(&format!("download from {url} failed"), || {
            let map = construct_headers(&header_map).map_err(StreamGearsError::new_err)?;
            let segmentable = match (segment.time, segment.size) {
                (Some(time), Some(size)) => {
                    Segmentable::new(Some(Duration::from_secs(time)), Some(size))
                }
                (Some(time), None) => Segmentable::new(Some(Duration::from_secs(time)), None),
                (None, Some(size)) => Segmentable::new(None, Some(size)),
                (None, None) => Segmentable::default(),
            };

            with_log_subscriber("download.log", || -> PyResult<()> {
                let rt = new_runtime()?;
                rt.block_on(download_with_hook(
                    url,
                    map,
                    file_name,
                    segmentable,
                    file_name_hook.unwrap_or(Box::new(|_| {})),
                    proxy_ref,
                ))
            })
        })
    });

    let callback_error = callback_error
        .lock()
        .ok()
        .and_then(|mut first| first.take());
    match (result, callback_error) {
        (Ok(()), None) => Ok(()),
        (Ok(()), Some(callback_error)) => Err(callback_error),
        (Err(err), callback_error) => {
            if callback_error.is_some() {
                err.set_cause(py, callback_error);
            }
            Err(err)
        }
    }
}

#[pyfunction]
#[pyo3(signature = (file, proxy=None))]
fn login_by_cookies(py: Python<'_>, file: String, proxy: Option<String>) -> PyResult<bool> {
    let proxy = validate_proxy(proxy.as_deref()).map_err(PyValueError::new_err)?;
    py.detach(|| {
        catch_ffi_panic("login_by_cookies failed", || {
            new_runtime()?
                .block_on(login::login_by_cookies(&file, proxy))
                .map(|_| true)
                .map_err(stream_gears_err)
        })
    })
}

#[pyfunction]
#[pyo3(signature = (country_code, phone, proxy=None))]
fn send_sms(
    py: Python<'_>,
    country_code: u32,
    phone: u64,
    proxy: Option<String>,
) -> PyResult<String> {
    let proxy = validate_proxy(proxy.as_deref()).map_err(PyValueError::new_err)?;
    py.detach(|| {
        catch_ffi_panic("send_sms failed", || {
            new_runtime()?
                .block_on(login::send_sms(country_code, phone, proxy))
                .map(|res| res.to_string())
                .map_err(stream_gears_err)
        })
    })
}

/// 成功时返回 `True`，并把登录信息写入 `file`（默认当前目录的 `cookies.json`）。
/// 登录失败抛 `StreamGearsError`（消息里带原因），`ret` 不是合法 JSON 时抛 `ValueError`。
#[pyfunction]
#[pyo3(signature = (code, ret, proxy=None, file=PathBuf::from("cookies.json")))]
#[pyo3(text_signature = "(code, ret, proxy=None, file='cookies.json')")]
fn login_by_sms(
    py: Python<'_>,
    code: u32,
    ret: String,
    proxy: Option<String>,
    file: PathBuf,
) -> PyResult<bool> {
    let ret = parse_json_arg("ret", &ret)?;
    let proxy = validate_proxy(proxy.as_deref()).map_err(PyValueError::new_err)?;
    py.detach(|| {
        catch_ffi_panic("login_by_sms failed", || {
            new_runtime()?
                .block_on(login::login_by_sms(code, ret, proxy, &file))
                .map_err(stream_gears_err)
        })
    })
}

#[pyfunction]
#[pyo3(signature = (proxy=None))]
fn get_qrcode(py: Python<'_>, proxy: Option<String>) -> PyResult<String> {
    let proxy = validate_proxy(proxy.as_deref()).map_err(PyValueError::new_err)?;
    py.detach(|| {
        catch_ffi_panic("get_qrcode failed", || {
            new_runtime()?
                .block_on(login::get_qrcode(proxy))
                .map(|res| res.to_string())
                .map_err(stream_gears_err)
        })
    })
}

/// 返回登录信息的 JSON 字符串；给了 `file` 时同时写入该文件。
#[pyfunction]
#[pyo3(signature = (ret, proxy=None, file=None))]
fn login_by_qrcode(
    py: Python<'_>,
    ret: String,
    proxy: Option<String>,
    file: Option<PathBuf>,
) -> PyResult<String> {
    let ret = parse_json_arg("ret", &ret)?;
    let proxy = validate_proxy(proxy.as_deref()).map_err(PyValueError::new_err)?;
    py.detach(|| {
        catch_ffi_panic("login_by_qrcode failed", || {
            let rt = new_runtime()?;
            let info = rt
                .block_on(Credential::new(proxy).login_by_qrcode(ret))
                .map_err(stream_gears_err)?;
            if let Some(file) = &file {
                rt.block_on(save_login_info(file, &info))
                    .map_err(stream_gears_err)?;
            }
            serde_json::to_string_pretty(&info).map_err(stream_gears_err)
        })
    })
}

#[pyfunction]
#[pyo3(signature = (sess_data, bili_jct, proxy=None, file=PathBuf::from("cookies.json")))]
#[pyo3(text_signature = "(sess_data, bili_jct, proxy=None, file='cookies.json')")]
fn login_by_web_cookies(
    py: Python<'_>,
    sess_data: String,
    bili_jct: String,
    proxy: Option<String>,
    file: PathBuf,
) -> PyResult<bool> {
    let proxy = validate_proxy(proxy.as_deref()).map_err(PyValueError::new_err)?;
    py.detach(|| {
        catch_ffi_panic("login_by_web_cookies failed", || {
            new_runtime()?
                .block_on(login::login_by_web_cookies(
                    &sess_data, &bili_jct, proxy, &file,
                ))
                .map_err(stream_gears_err)
        })
    })
}

#[pyfunction]
#[pyo3(signature = (sess_data, dede_user_id, proxy=None, file=PathBuf::from("cookies.json")))]
#[pyo3(text_signature = "(sess_data, dede_user_id, proxy=None, file='cookies.json')")]
fn login_by_web_qrcode(
    py: Python<'_>,
    sess_data: String,
    dede_user_id: String,
    proxy: Option<String>,
    file: PathBuf,
) -> PyResult<bool> {
    let proxy = validate_proxy(proxy.as_deref()).map_err(PyValueError::new_err)?;
    py.detach(|| {
        catch_ffi_panic("login_by_web_qrcode failed", || {
            new_runtime()?
                .block_on(login::login_by_web_qrcode(
                    &sess_data,
                    &dede_user_id,
                    proxy,
                    &file,
                ))
                .map_err(stream_gears_err)
        })
    })
}

#[allow(clippy::too_many_arguments)]
#[pyfunction]
#[pyo3(signature = (video_path, cookie_file, title, tid=171, tid_v2=None, tag="".to_string(), copyright=2, source="".to_string(), desc="".to_string(), dynamic="".to_string(), cover="".to_string(), dolby=0, lossless_music=0, no_reprint=0, charging_pay=0, up_close_reply=false, up_selection_reply=false, up_close_danmu=false, limit=3, desc_v2=vec![], dtime=None, line=None, extra_fields="".to_string(), submit=None, proxy=None))]
#[pyo3(
    text_signature = "(video_path, cookie_file, title, tid=171, tid_v2=None, tag='', copyright=2, source='', desc='', dynamic='', cover='', dolby=0, lossless_music=0, no_reprint=0, charging_pay=0, up_close_reply=False, up_selection_reply=False, up_close_danmu=False, limit=3, desc_v2=[], dtime=None, line=None, extra_fields='', submit=None, proxy=None)"
)]
fn upload(
    py: Python<'_>,
    video_path: Vec<PathBuf>,
    cookie_file: PathBuf,
    title: String,
    tid: u16,
    tid_v2: Option<u32>,
    tag: String,
    copyright: u8,
    source: String,
    desc: String,
    dynamic: String,
    cover: String,
    dolby: u8,
    lossless_music: u8,
    no_reprint: u8,
    charging_pay: u8,
    up_close_reply: bool,
    up_selection_reply: bool,
    up_close_danmu: bool,
    limit: usize,
    desc_v2: Vec<PyCredit>,
    dtime: Option<u32>,
    line: Option<UploadLine>,
    extra_fields: Option<String>,
    submit: Option<String>,
    proxy: Option<String>,
) -> PyResult<()> {
    let extra_fields = parse_extra_fields(extra_fields.as_deref()).map_err(|e| {
        PyValueError::new_err(format!("extra_fields is not a valid JSON object: {e}"))
    })?;
    let submit = uploader::parse_submit_option(submit.as_deref()).map_err(PyValueError::new_err)?;
    let proxy = validate_proxy(proxy.as_deref()).map_err(PyValueError::new_err)?;
    py.detach(|| {
        catch_ffi_panic("upload failed", || {
            let rt = new_runtime()?;
            with_log_subscriber("upload.log", || -> PyResult<()> {
                let studio_pre = StudioPre::builder()
                    .video_path(video_path)
                    .cookie_file(cookie_file)
                    .maybe_line(line)
                    .limit(limit)
                    .title(title)
                    .tid(tid)
                    .maybe_tid_v2(tid_v2)
                    .tag(tag)
                    .copyright(copyright)
                    .source(source)
                    .desc(desc)
                    .dynamic(dynamic)
                    .cover(cover)
                    .maybe_dtime(dtime)
                    .dolby(dolby)
                    .lossless_music(lossless_music)
                    .no_reprint(no_reprint)
                    .charging_pay(charging_pay)
                    .up_close_reply(up_close_reply)
                    .up_selection_reply(up_selection_reply)
                    .up_close_danmu(up_close_danmu)
                    .desc_v2_credit(desc_v2)
                    .extra_fields(extra_fields)
                    .build();

                rt.block_on(uploader::upload(studio_pre, submit, proxy))
                    .map(|_| ())
                    .map_err(stream_gears_err)
            })
        })
    })
}

/// A Python module implemented in Rust.
#[pymodule]
fn stream_gears(m: &Bound<'_, PyModule>) -> PyResult<()> {
    // let file_appender = tracing_appender::rolling::daily("", "upload.log");
    // let (non_blocking, _guard) = tracing_appender::non_blocking(file_appender);
    // tracing_subscriber::fmt()
    //     .with_writer(non_blocking)
    //     .init();
    m.add_function(wrap_pyfunction!(upload, m)?)?;
    // m.add_function(wrap_pyfunction!(upload_by_app, m)?)?;
    m.add_function(wrap_pyfunction!(download, m)?)?;
    m.add_function(wrap_pyfunction!(download_with_callback, m)?)?;
    m.add_function(wrap_pyfunction!(login_by_cookies, m)?)?;
    m.add_function(wrap_pyfunction!(send_sms, m)?)?;
    m.add_function(wrap_pyfunction!(login_by_qrcode, m)?)?;
    m.add_function(wrap_pyfunction!(get_qrcode, m)?)?;
    m.add_function(wrap_pyfunction!(login_by_sms, m)?)?;
    m.add_function(wrap_pyfunction!(login_by_web_cookies, m)?)?;
    m.add_function(wrap_pyfunction!(login_by_web_qrcode, m)?)?;
    m.add_class::<UploadLine>()?;
    m.add_class::<PySegment>()?;
    m.add("StreamGearsError", m.py().get_type::<StreamGearsError>())?;
    Ok(())
}

/// `None`、空串或只含空白视为没有额外字段；其余必须是 JSON 对象。
fn parse_extra_fields(s: Option<&str>) -> serde_json::Result<HashMap<String, serde_json::Value>> {
    match s.map(str::trim) {
        None | Some("") => Ok(HashMap::new()),
        Some(value) => serde_json::from_str(value),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        catch_panic_with_reason, download_stream, is_hls_content_type, is_hls_url,
        looks_like_hls_playlist, open_log_file_with_fallback, parse_extra_fields,
        resolve_log_path_from_env, validate_proxy, with_configured_subscriber,
        with_log_subscriber_in,
    };
    use biliup::downloader::util::Segmentable;
    use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderValue};
    use serde_json::json;
    use std::ffi::OsStr;
    use std::path::PathBuf;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use std::time::{SystemTime, UNIX_EPOCH};
    use tracing_subscriber::layer::SubscriberExt;

    fn unique_test_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "stream_gears_{prefix}_{}_{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn missing_or_blank_extra_fields_are_empty() {
        assert!(parse_extra_fields(None).unwrap().is_empty());
        assert!(parse_extra_fields(Some("")).unwrap().is_empty());
        assert!(parse_extra_fields(Some("  \n")).unwrap().is_empty());
    }

    #[test]
    fn extra_fields_json_object_is_parsed() {
        let fields = parse_extra_fields(Some(r#"{"a": 1, "b": {"c": "d"}}"#)).unwrap();
        assert_eq!(fields.len(), 2);
        assert_eq!(fields["a"], json!(1));
        assert_eq!(fields["b"], json!({"c": "d"}));
    }

    #[test]
    fn malformed_extra_fields_are_rejected() {
        for input in [r#"{"a":1,}"#, "{", "[1, 2]", "null", "1", r#""a""#] {
            assert!(parse_extra_fields(Some(input)).is_err(), "{input}");
        }
    }

    #[test]
    fn validate_proxy_accepts_valid_and_rejects_malformed_urls_without_panicking() {
        assert_eq!(validate_proxy(None).unwrap(), None);
        for valid in [
            "http://127.0.0.1:8080",
            "https://user:pass@proxy.example.com:8443",
        ] {
            assert_eq!(validate_proxy(Some(valid)).unwrap(), Some(valid));
        }

        for invalid in [
            "",
            "   ",
            "not-a-url",
            "://bad",
            "http://",
            "127.0.0.1:8080",
            "ftp://127.0.0.1:21",
            "http://[::1",
            "http://127.0.0.1:99999",
        ] {
            assert!(validate_proxy(Some(invalid)).is_err(), "{invalid}");
        }
    }

    #[test]
    fn catch_panic_extracts_str_and_string_payloads() {
        let err1 = catch_panic_with_reason::<()>(|| panic!("static boom")).unwrap_err();
        assert_eq!(err1, "static boom");

        let err2 = catch_panic_with_reason::<()>(|| panic!("owned {}", 42)).unwrap_err();
        assert_eq!(err2, "owned 42");
    }

    #[test]
    fn log_subscriber_falls_back_cleanly_when_log_paths_are_unwritable() {
        let primary = unique_test_dir("primary");
        let fallback = unique_test_dir("fallback");

        // Block primary `download.log` by creating a directory with the same name.
        std::fs::create_dir_all(primary.join("download.log")).unwrap();
        assert!(
            open_log_file_with_fallback(Some(&primary), &fallback, "download.log").is_some(),
            "should fall back to temp_dir when primary path cannot be opened"
        );
        assert!(fallback.join("download.log").is_file());

        // Block BOTH primary and fallback `upload.log` so file appender is completely unavailable.
        std::fs::create_dir_all(primary.join("upload.log")).unwrap();
        std::fs::create_dir_all(fallback.join("upload.log")).unwrap();
        assert!(open_log_file_with_fallback(Some(&primary), &fallback, "upload.log").is_none());

        // Subscriber initialization must still succeed via stderr fallback without panicking.
        let value = with_log_subscriber_in(Some(&primary), &fallback, "upload.log", || {
            tracing::info!("fallback log smoke test");
            7u32
        });
        assert_eq!(value, 7);

        let _ = std::fs::remove_dir_all(&primary);
        let _ = std::fs::remove_dir_all(&fallback);
    }

    #[test]
    fn log_file_is_disabled_by_default_and_enabled_only_on_explicit_opt_in() {
        assert_eq!(resolve_log_path_from_env(None, None, "download.log"), None);
        assert_eq!(
            resolve_log_path_from_env(Some(OsStr::new("")), None, "download.log"),
            None
        );
        assert_eq!(
            resolve_log_path_from_env(Some(OsStr::new("0")), None, "download.log"),
            None
        );
        assert_eq!(
            resolve_log_path_from_env(Some(OsStr::new("false")), None, "upload.log"),
            None
        );
        assert_eq!(
            resolve_log_path_from_env(Some(OsStr::new("1")), None, "download.log"),
            Some(PathBuf::from("download.log"))
        );
        assert_eq!(
            resolve_log_path_from_env(Some(OsStr::new("true")), None, "upload.log"),
            Some(PathBuf::from("upload.log"))
        );
        assert_eq!(
            resolve_log_path_from_env(Some(OsStr::new("custom/my.log")), None, "download.log"),
            Some(PathBuf::from("custom/my.log"))
        );
        assert_eq!(
            resolve_log_path_from_env(None, Some(OsStr::new("logs")), "upload.log"),
            Some(PathBuf::from("logs").join("upload.log"))
        );

        let temp = std::env::temp_dir().join(format!(
            "stream_gears_log_opt_in_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&temp).unwrap();
        with_configured_subscriber(None, || {
            tracing::info!("default console-only subscriber must not create files");
        });
        assert_eq!(std::fs::read_dir(&temp).unwrap().count(), 0);

        let explicit_log = temp.join("explicit.log");
        with_configured_subscriber(Some(&explicit_log), || {
            tracing::info!("explicit opt-in log entry");
        });
        assert!(explicit_log.is_file());
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn hls_url_content_type_and_prefix_detection_cover_all_variants() {
        assert!(is_hls_url(
            "https://cdn.example.com/live/index.m3u8?token=abc"
        ));
        assert!(is_hls_url("http://127.0.0.1:8080/STREAM.M3U8#live"));
        assert!(!is_hls_url(
            "https://cdn.example.com/live/stream.flv?ext=.m3u8"
        ));

        for ct in [
            "application/vnd.apple.mpegurl",
            "application/vnd.apple.mpegurl; charset=utf-8",
            "application/x-mpegurl",
            "audio/mpegurl",
            "audio/x-mpegurl",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(CONTENT_TYPE, HeaderValue::from_static(ct));
            assert!(is_hls_content_type(&headers), "{ct}");
        }
        let mut flv_headers = HeaderMap::new();
        flv_headers.insert(CONTENT_TYPE, HeaderValue::from_static("video/x-flv"));
        assert!(!is_hls_content_type(&flv_headers));

        assert!(looks_like_hls_playlist(b"#EXTM3U\n#EXT-X-VERSION:3\n"));
        assert!(looks_like_hls_playlist(b"\xEF\xBB\xBF  #EXTM3U\r\n"));
        assert!(!looks_like_hls_playlist(b"FLV\x01\x05\x00\x00\x00\x09"));
    }

    struct ErrorCounter(Arc<AtomicUsize>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for ErrorCounter {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if *event.metadata().level() == tracing::Level::ERROR {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    #[tokio::test]
    async fn m3u8_download_skips_flv_probe_requests_playlist_once_and_emits_no_error_log() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let playlist_hits = Arc::new(AtomicUsize::new(0));
        let playlist_hits_srv = playlist_hits.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let hits = playlist_hits_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.starts_with("GET /live/index.m3u8") {
                        hits.fetch_add(1, Ordering::SeqCst);
                        let body = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:1.0,\nseg0.ts\n#EXT-X-ENDLIST\n";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if req.starts_with("GET /live/seg0.ts") {
                        let body = [0x47u8; 188];
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(header.as_bytes()).await;
                        let _ = sock.write_all(&body).await;
                    }
                });
            }
        });

        let temp = std::env::temp_dir().join(format!(
            "stream_gears_m3u8_once_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&temp).unwrap();
        let out_prefix = temp.join("recorded");

        let error_events = Arc::new(AtomicUsize::new(0));
        let subscriber = tracing_subscriber::registry().with(ErrorCounter(error_events.clone()));
        let _guard = tracing::subscriber::set_default(subscriber);

        let url = format!("http://127.0.0.1:{port}/live/index.m3u8?token=one-time");
        download_stream(
            &url,
            HeaderMap::new(),
            out_prefix.to_str().unwrap(),
            Segmentable::default(),
            Box::new(|_| {}),
            None,
        )
        .await
        .expect("HLS .m3u8 download should succeed");

        assert_eq!(
            playlist_hits.load(Ordering::SeqCst),
            1,
            ".m3u8 playlist must be requested only once without a preliminary 9-byte FLV probe"
        );
        assert_eq!(
            error_events.load(Ordering::SeqCst),
            0,
            "HLS download must not emit false ERROR logs"
        );
        assert!(temp.join("recorded.ts").is_file());

        server.abort();
        let _ = std::fs::remove_dir_all(&temp);
    }
}
