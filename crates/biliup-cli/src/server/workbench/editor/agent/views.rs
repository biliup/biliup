//! Grounded visual tools: model-visible images and a persistent evidence record at one revision.
use super::super::{
    self as editor, ConnectionPool, Error, invalid,
    text_model::conversation::{Image, Tool},
};
use super::{
    ToolSpec, begin_turn_tx, plan,
    service::{RunContext, Service},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::sync::LazyLock;
use tokio_util::sync::CancellationToken;

static SPEC: LazyLock<ToolSpec> = LazyLock::new(|| {
    let raw = crate::server::workbench::editor::decompress_brotli_str(include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../build/editor-assets/agent-view-tools.json.br"
    )));
    ToolSpec::from_tools_json(&raw)
});
pub fn tools() -> Vec<Tool> {
    SPEC.tools()
}
#[derive(Default)]
pub(super) struct Evidence {
    pub revision: i64,
    pub stamp: String,
    pub sheet: bool,
    pub phone: bool,
    pub frames: Vec<u64>,
}
pub async fn eval(expression: &str, cancel: &CancellationToken) -> Result<Value, Error> {
    let mut browser = editor::export::browser::Browser::launch(cancel)
        .await
        .map_err(invalid)?;
    let result = browser.eval(expression).await;
    browser.close().await;
    result.map_err(invalid)
}
pub async fn keep(
    pool: &ConnectionPool,
    project: i64,
    turn: &str,
    revision: i64,
    jpeg: &[u8],
) -> Result<String, Error> {
    keep_bounded(
        pool,
        project,
        turn,
        revision,
        jpeg,
        None,
        256,
        "助手画面已达到工程或本轮上限",
    )
    .await
}
#[allow(clippy::too_many_arguments)]
pub(super) async fn keep_bounded(
    pool: &ConnectionPool,
    project: i64,
    turn: &str,
    revision: i64,
    jpeg: &[u8],
    cancel: Option<&CancellationToken>,
    max_turn_count: i64,
    limit_message: &str,
) -> Result<String, Error> {
    if jpeg.len() > 5 * 1024 * 1024 {
        return Err(invalid("助手画面超过 5 MiB"));
    }
    let id = editor::generate::random_id().map_err(invalid)?;
    let mut tx = begin_turn_tx(pool, project, turn, cancel, None).await?;
    let size: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(length(jpeg)),0) FROM editor_agent_images WHERE project_id=?",
    )
    .bind(project)
    .fetch_one(&mut *tx)
    .await?;
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM editor_agent_images WHERE turn_id=?")
        .bind(turn)
        .fetch_one(&mut *tx)
        .await?;
    if size + jpeg.len() as i64 > 256 * 1024 * 1024 || count >= max_turn_count {
        return Err(invalid(limit_message));
    }
    sqlx::query("INSERT INTO editor_agent_images(id,project_id,turn_id,revision,jpeg,created_at) VALUES(?,?,?,?,?,?)").bind(&id).bind(project).bind(turn).bind(revision).bind(jpeg).bind(editor::now_ms()).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(id)
}
impl Service {
    pub(super) async fn ui_tool(
        &self,
        project: i64,
        args: &Value,
        cancel: &CancellationToken,
    ) -> Result<Value, Error> {
        if serde_json::to_vec(args)?.len() > 32 * 1024 {
            return Err(invalid("界面定位请求过大"));
        }
        SPEC.validate("ui_show", args, "未知界面定位工具", "界面定位参数无效：")?;
        let saved = editor::get(&self.pool, project).await?;
        let mut ui = eval(
            &format!("BiliupExport.agentUi({},{args})", saved.document.project),
            cancel,
        )
        .await?;
        if editor::project_revision(&self.pool, project).await? != saved.summary.revision {
            return Err(invalid("工程已改变，请重新读取工程后定位"));
        }
        ui["id"] = json!(editor::generate::random_id().map_err(invalid)?);
        ui["revision"] = json!(saved.summary.revision);
        Ok(ui)
    }
    pub(super) async fn view_tool(
        &self,
        project: i64,
        turn: &str,
        context: &mut RunContext,
        name: &str,
        args: &Value,
        cancel: &CancellationToken,
    ) -> Result<Value, Error> {
        if serde_json::to_vec(args)?.len() > 32 * 1024 {
            return Err(invalid("查看请求过大"));
        }
        SPEC.validate(name, args, "未知查看工具", "查看参数无效：")?;
        let saved = editor::get(&self.pool, project).await?;
        let revision = saved.summary.revision;
        if name == "project_check" {
            let plan = plan::read(&self.pool, project).await?;
            let mut result = eval(
                &format!(
                    "BiliupExport.agentChecks({},{args},{plan})",
                    saved.document.project
                ),
                cancel,
            )
            .await?;
            if editor::get(&self.pool, project).await?.summary.revision != revision {
                return Err(Error::Conflict);
            }
            result["revision"] = json!(revision);
            return Ok(result);
        }
        let (stamp, _) =
            super::review::environment(&self.pool, &self.root, project, &saved.document).await?;
        let video = if name == "contact_sheet" && args["at"] == "shots" {
            let media = args["media"]
                .as_str()
                .ok_or_else(|| invalid("按镜头取帧需要指定视频素材"))?;
            if !args["every"].is_null() {
                return Err(invalid("按镜头取帧不能同时设置间隔"));
            }
            if !saved.document.project["media"]
                .as_array()
                .is_some_and(|items| {
                    items
                        .iter()
                        .any(|m| m["id"] == media && m["kind"] == "video")
                })
            {
                return Err(invalid("请选择当前工程中的视频素材"));
            }
            let result = self
                .analysis_result(
                    project,
                    media,
                    "video",
                    tokio::time::Instant::now() + std::time::Duration::from_secs(50),
                    cancel,
                )
                .await?;
            if result["state"] != "done" {
                return Ok(
                    json!({"media":media,"video":result,"note":"镜头分析尚未完成，未生成联系表；再次调用会复用任务。"}),
                );
            }
            result["result"].clone()
        } else {
            Value::Null
        };
        let view = eval(
            &format!(
                "BiliupExport.agentView({},{},{args},{video})",
                saved.document.project,
                json!(name)
            ),
            cancel,
        )
        .await?;
        let mut document = saved.document;
        document.project = view["project"].clone();
        if let Some(media) = args["media"].as_str() {
            document.sources.retain(|id, _| id == media);
            document.project["media"] = json!(
                document.project["media"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|m| m["id"] == media)
                    .cloned()
                    .collect::<Vec<_>>()
            );
        }
        let frames: Vec<u64> = serde_json::from_value(view["frames"].clone())?;
        let width = view["width"]
            .as_u64()
            .ok_or_else(|| invalid("取帧尺寸无效"))? as u32;
        let mut renderer = editor::export::frames::Session::new(cancel).map_err(invalid)?;
        let mut pictures = vec![];
        for chunk in frames.chunks(24) {
            pictures.extend(
                renderer
                    .render(
                        &self.pool,
                        &self.root,
                        project,
                        editor::export::frames::FrameRequest {
                            document: document.clone(),
                            frames: chunk,
                            width,
                            motion_blur: false,
                            census: true,
                        },
                    )
                    .await
                    .map_err(invalid)?,
            );
        }
        let mut evidence = vec![];
        let mut attachments = vec![];
        if name == "contact_sheet" {
            let cells = Value::Array(
                pictures
                    .iter()
                    .map(|p| json!({"jpeg":STANDARD.encode(&p.jpeg),"frame":p.evidence["frame"]}))
                    .collect(),
            );
            let jpeg = editor::export::frames::sheet(&cells, &view["fps"], &view["grid"], cancel)
                .await
                .map_err(invalid)?;
            let id = keep(&self.pool, project, turn, revision, &jpeg).await?;
            evidence.push(json!({"image":id,"frames":frames,"fps":view["fps"],"grid":view["grid"],"shots":view["shots"],"totalShots":view["totalShots"],"cells":pictures.iter().map(|p|&p.evidence).collect::<Vec<_>>()}));
            attachments.push(Image {
                name: format!("contact-sheet-revision-{revision}.jpg"),
                mime_type: "image/jpeg".into(),
                data: STANDARD.encode(jpeg),
            });
        } else {
            let total: usize = pictures.iter().map(|p| p.jpeg.len()).sum();
            if total > 20 * 1024 * 1024 {
                return Err(invalid("本次画面总大小超过 20 MiB，请缩小比例或减少帧数"));
            }
            for picture in pictures {
                let id = keep(&self.pool, project, turn, revision, &picture.jpeg).await?;
                let mut item = picture.evidence;
                item["image"] = json!(id);
                attachments.push(Image {
                    name: format!("revision-{revision}-frame-{}.jpg", item["frame"]),
                    mime_type: "image/jpeg".into(),
                    data: STANDARD.encode(picture.jpeg),
                });
                evidence.push(item);
            }
        }
        let current = editor::get(&self.pool, project).await?;
        if current.summary.revision != revision
            || super::review::environment(&self.pool, &self.root, project, &current.document)
                .await?
                .0
                != stamp
        {
            return Err(Error::Conflict);
        }
        if context.looked.revision != revision || context.looked.stamp != stamp {
            context.looked = Evidence {
                revision,
                stamp,
                ..Default::default()
            };
        }
        if args["media"].is_null() {
            if name == "contact_sheet" {
                context.looked.sheet = true;
            } else {
                context.looked.phone |= args["phone"] == true;
                context.looked.frames.extend(frames);
                context.looked.frames.sort_unstable();
                context.looked.frames.dedup();
            }
        }
        context.images.extend(attachments);
        Ok(
            json!({"revision":revision,"images":evidence,"phone":args["phone"]==true,"media":args["media"]}),
        )
    }
}
