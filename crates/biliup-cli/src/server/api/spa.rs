use axum::http::{StatusCode, Uri, header};
use axum::response::{Html, IntoResponse, Response};
use rust_embed::Embed;

/// 默认首页文件名
static INDEX_HTML: &str = "index.html";

/// 嵌入的静态资源
#[derive(Embed)]
#[folder = "../../out/"]
struct Assets;

/// 静态文件处理器，用于服务单页应用
pub async fn static_handler(uri: Uri) -> impl IntoResponse {
    let raw_path = uri.path().trim_start_matches('/');
    let path = uri.path().trim_matches('/');

    // 根路径或直接访问index.html时返回首页
    if path.is_empty() || path == INDEX_HTML {
        return index_html().await;
    }

    // 尝试查找对应的HTML文件
    let guess_html = format!("{path}.html");
    if let Some(html) = Assets::get(&guess_html) {
        return Html(html.data).into_response();
    }

    // 查找静态资源文件
    match Assets::get(raw_path) {
        Some(content) => {
            // 根据文件扩展名推断MIME类型
            let mime = mime_guess::from_path(raw_path).first_or_octet_stream();
            ([(header::CONTENT_TYPE, mime.as_ref())], content.data).into_response()
        }
        None => {
            // 文件不存在，返回404
            not_found().await
        }
    }
}

/// 返回首页HTML内容
async fn index_html() -> Response {
    match Assets::get(INDEX_HTML) {
        Some(content) => Html(content.data).into_response(),
        None => not_found().await,
    }
}

/// 返回404错误响应
async fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "404").into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    async fn call(uri: &str) -> (StatusCode, Option<String>, Vec<u8>) {
        let uri: Uri = uri.parse().expect("valid test uri");
        let response = static_handler(uri).await.into_response();
        let status = response.status();
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read response body")
            .to_vec();
        (status, content_type, body)
    }

    #[tokio::test]
    async fn root_and_repeated_slashes_serve_index_html() {
        assert!(
            Assets::get("index.html").is_some(),
            "embedded out/index.html must exist when running spa tests"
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

        if Assets::get("favicon.ico").is_some() {
            let (status_icon, _, _) = call("/favicon.ico").await;
            assert_eq!(status_icon, StatusCode::OK);

            let (status_icon_slash, _, _) = call("/favicon.ico/").await;
            assert_eq!(status_icon_slash, StatusCode::NOT_FOUND);
        }
    }
}
