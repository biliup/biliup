//! Shared video effects and source timing for hooks and manual exports.
pub use super::encoding::EncoderConfig;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RenderRecipe {
    pub encoding: EncoderConfig,
    pub danmaku: DanmakuSettings,
    pub regions: Vec<MaskRegion>,
}
pub type RenderSettings = RenderRecipe;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DanmakuSettings {
    pub enabled: bool,
    pub font: String,
    pub font_size: f64,
    pub opacity: f64,
    pub outline: f64,
    pub scroll_seconds: f64,
    pub display_area: f64,
    pub density: i32,
    pub offset_ms: i64,
    pub segment_offsets: BTreeMap<i64, i64>,
}
impl Default for DanmakuSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            font: "Noto Sans CJK SC".into(),
            font_size: 38.,
            opacity: 0.8,
            outline: 2.,
            scroll_seconds: 12.,
            display_area: 0.4,
            density: -1,
            offset_ms: 0,
            segment_offsets: BTreeMap::new(),
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectType {
    Mosaic,
    Blur,
    SmoothBlur,
    Solid,
    Image,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MaskRegion {
    pub id: String,
    pub effect_type: EffectType,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub strength: f64,
    pub color: String,
    pub opacity: f64,
    pub asset_id: Option<i64>,
    pub lock_aspect: bool,
    pub intervals: Vec<TimeInterval>,
}
impl Default for MaskRegion {
    fn default() -> Self {
        Self {
            id: String::new(),
            effect_type: EffectType::Mosaic,
            x: 0.,
            y: 0.,
            width: 0.2,
            height: 0.2,
            strength: 12.,
            color: "#000000".into(),
            opacity: 1.,
            asset_id: None,
            lock_aspect: true,
            intervals: vec![],
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimeInterval {
    pub from_ms: i64,
    pub to_ms: i64,
}

impl RenderRecipe {
    pub fn validate(&self) -> Result<(), String> {
        self.encoding.validate()?;
        let between = |n: f64, low: f64, high: f64| n.is_finite() && n >= low && n <= high;
        let d = &self.danmaku;
        if (d.enabled && d.font != "Noto Sans CJK SC")
            || d.font.trim().is_empty()
            || d.font.len() > 128
            || d.font.chars().any(char::is_control)
        {
            return Err("弹幕字体名称无效".into());
        }
        if !between(d.font_size, 8., 200.)
            || !between(d.opacity, 0., 1.)
            || !between(d.outline, 0., 4.)
            || !between(d.scroll_seconds, 2., 60.)
            || !between(d.display_area, 0.05, 1.)
            || !(-1..=1000).contains(&d.density)
            || d.offset_ms.unsigned_abs() > 3_600_000
            || d.segment_offsets.len() > 10_000
            || d.segment_offsets
                .iter()
                .any(|(id, ms)| *id <= 0 || ms.unsigned_abs() > 3_600_000)
        {
            return Err("弹幕样式或时间偏移超出范围".into());
        }
        if self.regions.len() > 32 {
            return Err("最多添加 32 个遮挡区域".into());
        }
        let mut ids = std::collections::HashSet::new();
        for r in &self.regions {
            if r.id.is_empty() || r.id.len() > 128 || !ids.insert(&r.id) {
                return Err("遮挡区域 id 为空或重复".into());
            }
            if !between(r.x, 0., 1.)
                || !between(r.y, 0., 1.)
                || !between(r.width, 0.001, 1.)
                || !between(r.height, 0.001, 1.)
                || r.x + r.width > 1.000001
                || r.y + r.height > 1.000001
                || !between(r.opacity, 0., 1.)
                || !between(r.strength, 1., 100.)
            {
                return Err("遮挡区域的位置、大小、强度或透明度无效".into());
            }
            if r.color.len() != 7
                || !r.color.starts_with('#')
                || !r.color[1..].bytes().all(|c| c.is_ascii_hexdigit())
            {
                return Err("遮挡颜色必须是 #RRGGBB".into());
            }
            if r.effect_type == EffectType::Image && r.asset_id.is_none_or(|id| id <= 0) {
                return Err("图片遮挡需要选择图片".into());
            }
            if r.intervals.len() > 1000
                || r.intervals
                    .iter()
                    .any(|t| t.from_ms < 0 || t.to_ms <= t.from_ms)
            {
                return Err("遮挡时段必须有非负起点及更晚的终点".into());
            }
        }
        Ok(())
    }
    pub fn has_effects(&self) -> bool {
        self.danmaku.enabled || !self.regions.is_empty()
    }

    pub fn required_image_asset_ids(&self) -> Result<Vec<i64>, String> {
        let mut ids = Vec::new();
        for region in &self.regions {
            if region.effect_type != EffectType::Image {
                continue;
            }
            let id = region
                .asset_id
                .filter(|id| *id > 0)
                .ok_or_else(|| "图片遮挡缺少素材".to_string())?;
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        Ok(ids)
    }
}

/// Explicit transport-level cap for `/v1/editor/projects/{id}/imports` (aligned with
/// `workbench::editor::imports::MAX_BYTES` = 20 GiB) so `DefaultBodyLimit::disable()`
/// is never needed.
pub const EDITOR_IMPORT_MAX_BODY_BYTES: usize = match usize::MAX as u64 {
    max if max < 20 * 1024 * 1024 * 1024 => usize::MAX,
    _ => (20_u64 * 1024 * 1024 * 1024) as usize,
};

pub(crate) async fn enforce_editor_import_body_limit(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::http::{StatusCode, header};
    use axum::response::IntoResponse;

    if let Some(raw_len) = request.headers().get(header::CONTENT_LENGTH) {
        let Ok(text) = raw_len.to_str() else {
            return (StatusCode::BAD_REQUEST, "Content-Length 请求头无效").into_response();
        };
        let Ok(len) = text.trim().parse::<u64>() else {
            return (StatusCode::BAD_REQUEST, "Content-Length 请求头无效").into_response();
        };
        if len > EDITOR_IMPORT_MAX_BODY_BYTES as u64 {
            return (StatusCode::PAYLOAD_TOO_LARGE, "单个素材不能超过 20 GB").into_response();
        }
    }
    let limited = axum::RequestExt::with_limited_body(request);
    next.run(limited).await
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenderSource {
    pub segment_id: i64,
    /// Real recording owner. Legacy snapshots use the render's session_id.
    #[serde(default)]
    pub source_session_id: i64,
    pub path: PathBuf,
    pub danmaku_path: Option<PathBuf>,
    pub start_ms: i64,
    pub end_ms: i64,
    pub source_origin_ms: Option<i64>,
    pub trim_start_ms: i64,
    pub trim_end_ms: i64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Body;
    use axum::extract::DefaultBodyLimit;
    use axum::http::{Request, StatusCode, header};
    use axum::response::IntoResponse;
    use axum::routing::post;
    use futures::StreamExt;
    use tower::ServiceExt;

    #[test]
    fn required_image_asset_ids_deduplicates_and_rejects_missing_id() {
        let mut recipe = RenderRecipe {
            regions: vec![
                MaskRegion {
                    id: "m1".into(),
                    effect_type: EffectType::Image,
                    asset_id: Some(7),
                    ..Default::default()
                },
                MaskRegion {
                    id: "m2".into(),
                    effect_type: EffectType::Mosaic,
                    ..Default::default()
                },
                MaskRegion {
                    id: "m3".into(),
                    effect_type: EffectType::Image,
                    asset_id: Some(7),
                    ..Default::default()
                },
                MaskRegion {
                    id: "m4".into(),
                    effect_type: EffectType::Image,
                    asset_id: Some(12),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        assert_eq!(recipe.required_image_asset_ids().unwrap(), vec![7, 12]);

        recipe.regions[0].asset_id = None;
        assert!(recipe.required_image_asset_ids().is_err());
    }

    #[tokio::test]
    async fn editor_import_body_limit_caps_content_length_and_streaming_body() {
        let cap: usize = 1024;
        let app = Router::new().route(
            "/imports",
            post(|body: Body| async move {
                let mut total = 0usize;
                let mut stream = body.into_data_stream();
                while let Some(chunk) = stream.next().await {
                    match chunk {
                        Ok(bytes) => total += bytes.len(),
                        Err(_) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
                    }
                }
                (StatusCode::OK, total.to_string()).into_response()
            })
            .layer::<_, std::convert::Infallible>(axum::middleware::from_fn(
                enforce_editor_import_body_limit,
            ))
            .layer(DefaultBodyLimit::max(cap)),
        );

        // 1) Within cap succeeds
        let ok_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/imports")
                    .body(Body::from(vec![b'a'; 512]))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_resp.status(), StatusCode::OK);

        // 2) Declared Content-Length exceeding EDITOR_IMPORT_MAX_BODY_BYTES is rejected upfront with 413
        let huge_len = (EDITOR_IMPORT_MAX_BODY_BYTES as u64).saturating_add(1);
        let too_large_header = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/imports")
                    .header(header::CONTENT_LENGTH, huge_len.to_string())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(too_large_header.status(), StatusCode::PAYLOAD_TOO_LARGE);

        // 3) Chunked stream exceeding DefaultBodyLimit::max(cap) is cut off via with_limited_body
        let stream = futures::stream::iter([
            Ok::<_, std::io::Error>(bytes::Bytes::from(vec![b'x'; 700])),
            Ok::<_, std::io::Error>(bytes::Bytes::from(vec![b'y'; 700])),
        ]);
        let chunked_resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/imports")
                    .body(Body::from_stream(stream))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(chunked_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }
}
