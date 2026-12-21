use std::borrow::Cow;
use std::io::Read;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use rust_embed::{Embed, EmbeddedFile};

/// 默认首页文件名
static INDEX_HTML: &str = "index.html";

/// 嵌入的静态资源
#[derive(Embed)]
#[folder = "../../out/"]
struct Assets;

enum StoredAsset {
    Raw(EmbeddedFile),
    Brotli(EmbeddedFile),
}

fn resolve_asset(logical_path: &str) -> Option<StoredAsset> {
    if logical_path.is_empty() || logical_path.ends_with(".br") {
        return None;
    }
    if let Some(raw) = Assets::get(logical_path) {
        return Some(StoredAsset::Raw(raw));
    }
    let br_path = format!("{logical_path}.br");
    Assets::get(&br_path).map(StoredAsset::Brotli)
}

fn decompress_brotli(compressed: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    brotli_decompressor::Decompressor::new(compressed, 4096).read_to_end(&mut out)?;
    Ok(out)
}

/// 读取嵌入的静态资源原始字节（如底层为 `.br` 预压缩产物则透明解压）。
pub(crate) fn get_asset_bytes(logical_path: &str) -> Option<Cow<'static, [u8]>> {
    match resolve_asset(logical_path)? {
        StoredAsset::Raw(file) => Some(file.data),
        StoredAsset::Brotli(file) => decompress_brotli(file.data.as_ref()).ok().map(Cow::Owned),
    }
}

fn format_etag(sha256: &[u8; 32], suffix: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(2 + 32 + suffix.len());
    out.push('"');
    for &b in &sha256[..16] {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out.push_str(suffix);
    out.push('"');
    out
}

/// 按 RFC 9110 §12.5.3 解析 `Accept-Encoding` 是否接受 `br`（正确处理 `q=0` 显式拒绝）。
fn accepts_brotli(headers: &HeaderMap) -> bool {
    let mut br_q: Option<f32> = None;
    let mut wildcard_q: Option<f32> = None;

    for value in headers.get_all(header::ACCEPT_ENCODING) {
        let Ok(raw) = value.to_str() else {
            continue;
        };
        for item in raw.split(',') {
            let mut parts = item.split(';');
            let Some(coding) = parts.next().map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            let mut q = 1.0_f32;
            let mut valid_q = true;
            for param in parts {
                let param = param.trim();
                if let Some((k, v)) = param.split_once('=')
                    && k.trim().eq_ignore_ascii_case("q")
                {
                    match v.trim().parse::<f32>() {
                        Ok(parsed) if parsed.is_finite() && (0.0..=1.0).contains(&parsed) => {
                            q = parsed;
                        }
                        _ => {
                            valid_q = false;
                        }
                    }
                }
            }
            if !valid_q {
                continue;
            }
            if coding.eq_ignore_ascii_case("br") {
                br_q = Some(br_q.map_or(q, |prev| prev.max(q)));
            } else if coding == "*" {
                wildcard_q = Some(wildcard_q.map_or(q, |prev| prev.max(q)));
            }
        }
    }

    match br_q {
        Some(q) => q > 0.0,
        None => wildcard_q.is_some_and(|q| q > 0.0),
    }
}

/// 按 RFC 9110 §13.1.2 弱比较 `If-None-Match`。
fn etag_matches(headers: &HeaderMap, current_etag: &str) -> bool {
    let current = current_etag.strip_prefix("W/").unwrap_or(current_etag);
    for value in headers.get_all(header::IF_NONE_MATCH) {
        let Ok(raw) = value.to_str() else {
            continue;
        };
        for candidate in raw.split(',').map(str::trim) {
            if candidate == "*" {
                return true;
            }
            let normalized = candidate.strip_prefix("W/").unwrap_or(candidate);
            if normalized == current {
                return true;
            }
        }
    }
    false
}

fn content_type_for(logical_path: &str, force_html: bool) -> Cow<'static, str> {
    if force_html {
        return Cow::Borrowed("text/html; charset=utf-8");
    }
    let mime = mime_guess::from_path(logical_path).first_or_octet_stream();
    if mime.essence_str() == "text/html" {
        Cow::Borrowed("text/html; charset=utf-8")
    } else {
        Cow::Owned(mime.as_ref().to_string())
    }
}

fn build_asset_response(headers: &HeaderMap, logical_path: &str, force_html: bool) -> Option<Response> {
    let stored = resolve_asset(logical_path)?;
    let content_type = content_type_for(logical_path, force_html);
    let ct_value = HeaderValue::from_str(&content_type)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));

    match stored {
        StoredAsset::Raw(file) => {
            let etag = format_etag(&file.metadata.sha256_hash(), "");
            let etag_value = HeaderValue::from_str(&etag).ok();
            if etag_matches(headers, &etag) {
                let mut builder = Response::builder().status(StatusCode::NOT_MODIFIED);
                if let Some(ev) = etag_value {
                    builder = builder.header(header::ETAG, ev);
                }
                return Some(builder.body(Body::empty()).unwrap_or_else(|_| {
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }));
            }
            let mut builder = Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, ct_value);
            if let Some(ev) = etag_value {
                builder = builder.header(header::ETAG, ev);
            }
            Some(
                builder
                    .body(Body::from(file.data))
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
            )
        }
        StoredAsset::Brotli(file) => {
            let send_br = accepts_brotli(headers);
            let etag = format_etag(&file.metadata.sha256_hash(), if send_br { "-br" } else { "" });
            let etag_value = HeaderValue::from_str(&etag).ok();
            if etag_matches(headers, &etag) {
                let mut builder = Response::builder()
                    .status(StatusCode::NOT_MODIFIED)
                    .header(header::VARY, HeaderValue::from_static("Accept-Encoding"));
                if let Some(ev) = etag_value {
                    builder = builder.header(header::ETAG, ev);
                }
                if send_br {
                    builder = builder.header(header::CONTENT_ENCODING, HeaderValue::from_static("br"));
                }
                return Some(builder.body(Body::empty()).unwrap_or_else(|_| {
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }));
            }

            if send_br {
                let mut builder = Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, ct_value)
                    .header(header::CONTENT_ENCODING, HeaderValue::from_static("br"))
                    .header(header::VARY, HeaderValue::from_static("Accept-Encoding"));
                if let Some(ev) = etag_value {
                    builder = builder.header(header::ETAG, ev);
                }
                Some(
                    builder
                        .body(Body::from(file.data))
                        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
                )
            } else {
                let Ok(decompressed) = decompress_brotli(file.data.as_ref()) else {
                    return Some(StatusCode::INTERNAL_SERVER_ERROR.into_response());
                };
                let mut builder = Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, ct_value)
                    .header(header::VARY, HeaderValue::from_static("Accept-Encoding"));
                if let Some(ev) = etag_value {
                    builder = builder.header(header::ETAG, ev);
                }
                Some(
                    builder
                        .body(Body::from(decompressed))
                        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
                )
            }
        }
    }
}

/// 静态文件处理器，用于服务单页应用
pub async fn static_handler(headers: HeaderMap, uri: Uri) -> impl IntoResponse {
    let raw_path = uri.path().trim_start_matches('/');
    let path = uri.path().trim_matches('/');

    // 根路径或直接访问 index.html 时返回首页
    if path.is_empty() || path == INDEX_HTML {
        return index_html(&headers);
    }

    // 尝试查找对应的 HTML 文件
    let guess_html = format!("{path}.html");
    if let Some(response) = build_asset_response(&headers, &guess_html, true) {
        return response;
    }

    // 查找静态资源文件
    if let Some(response) = build_asset_response(&headers, raw_path, false) {
        return response;
    }

    not_found()
}

/// 返回首页 HTML 内容
fn index_html(headers: &HeaderMap) -> Response {
    build_asset_response(headers, INDEX_HTML, true).unwrap_or_else(not_found)
}

/// 返回 404 错误响应
fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "404").into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    async fn call_with_headers(
        uri: &str,
        headers: HeaderMap,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let uri: Uri = uri.parse().expect("valid test uri");
        let response = static_handler(headers, uri).await.into_response();
        let status = response.status();
        let resp_headers = response.headers().clone();
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read response body")
            .to_vec();
        (status, resp_headers, body)
    }

    async fn call(uri: &str) -> (StatusCode, Option<String>, Vec<u8>) {
        let (status, headers, body) = call_with_headers(uri, HeaderMap::new()).await;
        let content_type = headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        (status, content_type, body)
    }

    #[tokio::test]
    async fn root_and_repeated_slashes_serve_index_html() {
        assert!(
            resolve_asset("index.html").is_some(),
            "embedded out/index.html(.br) must exist when running spa tests"
        );
        let (status_root, ct_root, body_root) = call("/").await;
        assert_eq!(status_root, StatusCode::OK);
        assert!(
            ct_root
                .as_deref()
                .unwrap_or_default()
                .starts_with("text/html"),
            "unexpected content-type: {ct_root:?}"
        );

        let (status_multi, _, body_multi) = call("///").await;
        assert_eq!(status_multi, StatusCode::OK);
        assert_eq!(body_multi, body_root);

        let (status_index, _, body_index) = call("/index.html").await;
        assert_eq!(status_index, StatusCode::OK);
        assert_eq!(body_index, body_root);
    }

    #[tokio::test]
    async fn trailing_slash_routes_resolve_exported_html_pages() {
        for (plain, slashed) in [
            ("/streamers", "/streamers/"),
            ("/replay?share=abc123", "/replay/?share=abc123"),
            ("/upload-manager/edit?id=1", "/upload-manager/edit/?id=1"),
            ("/workbench/projects", "/workbench/projects/"),
        ] {
            let (status_plain, ct_plain, body_plain) = call(plain).await;
            let (status_slashed, ct_slashed, body_slashed) = call(slashed).await;
            assert_eq!(status_plain, StatusCode::OK, "plain route failed: {plain}");
            assert_eq!(
                status_slashed,
                StatusCode::OK,
                "trailing-slash route failed: {slashed}"
            );
            assert!(
                ct_plain
                    .as_deref()
                    .unwrap_or_default()
                    .starts_with("text/html"),
                "unexpected content-type for {plain}: {ct_plain:?}"
            );
            assert_eq!(ct_slashed, ct_plain);
            assert_eq!(body_slashed, body_plain, "body mismatch for {slashed}");
        }
    }

    #[tokio::test]
    async fn unknown_routes_and_slashed_static_assets_return_not_found() {
        let (status_unknown, _, _) = call("/nonexistent-route/").await;
        assert_eq!(status_unknown, StatusCode::NOT_FOUND);

        if resolve_asset("favicon.ico").is_some() {
            let (status_icon, _, _) = call("/favicon.ico").await;
            assert_eq!(status_icon, StatusCode::OK);

            let (status_icon_slash, _, _) = call("/favicon.ico/").await;
            assert_eq!(status_icon_slash, StatusCode::NOT_FOUND);
        }

        // Direct requests for internal .br sidecars and excluded doc configs must 404.
        for blocked in ["/index.html.br", "/config.yaml", "/config.toml"] {
            let (status, _, _) = call(blocked).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "should not serve {blocked}");
        }
    }

    #[tokio::test]
    async fn brotli_content_negotiation_q_zero_and_etag_304_separation() {
        // 1. Plain request (no Accept-Encoding) returns decompressed HTML + plain ETag.
        let (plain_status, plain_headers, plain_body) =
            call_with_headers("/", HeaderMap::new()).await;
        assert_eq!(plain_status, StatusCode::OK);
        assert!(plain_headers.get(header::CONTENT_ENCODING).is_none());
        let plain_etag = plain_headers
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
            .expect("plain response must include ETag")
            .to_string();
        assert!(!plain_etag.ends_with("-br\""));

        // 2. Client accepting br gets zero-copy Brotli bytes, Content-Encoding: br, Vary, distinct -br ETag.
        let mut br_req = HeaderMap::new();
        br_req.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("gzip, deflate, br"),
        );
        let (br_status, br_headers, br_body) = call_with_headers("/", br_req).await;
        assert_eq!(br_status, StatusCode::OK);
        assert_eq!(
            br_headers
                .get(header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some("br")
        );
        assert_eq!(
            br_headers.get(header::VARY).and_then(|v| v.to_str().ok()),
            Some("Accept-Encoding")
        );
        assert!(
            br_headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .starts_with("text/html")
        );
        let br_etag = br_headers
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
            .expect("br response must include ETag")
            .to_string();
        assert!(br_etag.ends_with("-br\""), "unexpected br etag: {br_etag}");
        assert_ne!(br_etag, plain_etag);
        assert_eq!(
            decompress_brotli(&br_body).expect("valid brotli payload"),
            plain_body
        );

        // 3. Explicit q=0 rejects br even when combined with wildcard *;q=1.
        for reject in ["br;q=0", "gzip, br; q=0.000, *;q=1", "*;q=0"] {
            let mut req = HeaderMap::new();
            req.insert(header::ACCEPT_ENCODING, HeaderValue::from_static(reject));
            let (status, headers, body) = call_with_headers("/", req).await;
            assert_eq!(status, StatusCode::OK, "header={reject}");
            assert!(
                headers.get(header::CONTENT_ENCODING).is_none(),
                "must not send br for {reject}"
            );
            assert_eq!(body, plain_body, "body mismatch for {reject}");
        }

        // 4. ETag 304 must be strictly separated between br and plain representations.
        let mut inm_br_match = HeaderMap::new();
        inm_br_match.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("br"));
        inm_br_match.insert(header::IF_NONE_MATCH, HeaderValue::from_str(&br_etag).unwrap());
        let (st, _, body) = call_with_headers("/", inm_br_match).await;
        assert_eq!(st, StatusCode::NOT_MODIFIED);
        assert!(body.is_empty());

        let mut inm_br_on_plain = HeaderMap::new();
        inm_br_on_plain.insert(header::IF_NONE_MATCH, HeaderValue::from_str(&br_etag).unwrap());
        let (st, _, body) = call_with_headers("/", inm_br_on_plain).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, plain_body);

        let mut inm_plain_match = HeaderMap::new();
        inm_plain_match.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_str(&plain_etag).unwrap(),
        );
        let (st, _, body) = call_with_headers("/", inm_plain_match).await;
        assert_eq!(st, StatusCode::NOT_MODIFIED);
        assert!(body.is_empty());

        let mut inm_plain_on_br = HeaderMap::new();
        inm_plain_on_br.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("br"));
        inm_plain_on_br.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_str(&plain_etag).unwrap(),
        );
        let (st, _, body) = call_with_headers("/", inm_plain_on_br).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, br_body);
    }
}
