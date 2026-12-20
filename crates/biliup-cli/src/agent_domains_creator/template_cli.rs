//! 二.5 投稿模板管理子命令（`biliup template list|get|create|update|delete|export`）。
//!
//! 直接读写服务层 `uploadstreamers` 表（本地直连 SQLite 或远程 `/v1/upload/streamers`），
//! 使 WebUI 中维护的投稿模板在 CLI 与 Agent 编排中无缝复用。

use super::{CommandOutput, CreatorContext, redact_sensitive_json, write_atomic_file};
use crate::server::errors::{AppError, AppResult};
use crate::server::infrastructure::models::upload_streamer::{
    InsertUploadStreamer, UploadStreamer,
};
use biliup::uploader::bilibili::Studio;
use clap::{Args, Subcommand, ValueEnum};
use error_stack::{Report, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

#[derive(Args, Debug)]
pub struct TemplateArgs {
    #[command(subcommand)]
    pub action: TemplateAction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum ExportFormat {
    Json,
    Toml,
    Yaml,
}

#[derive(Args, Debug, Clone, Default)]
pub struct TemplateFieldsArgs {
    /// 默认稿件标题（支持 `{streamer}`、`%Y-%m-%d` 等占位符）
    #[arg(long)]
    pub title: Option<String>,
    /// 投稿分区 ID
    #[arg(long)]
    pub tid: Option<u16>,
    /// 新版投稿分区 ID (tid_v2)
    #[arg(long)]
    pub tid_v2: Option<u32>,
    /// 版权类型：1-自制，2-转载
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=2))]
    pub copyright: Option<u8>,
    /// 转载来源
    #[arg(long)]
    pub source: Option<String>,
    /// 封面路径或 URL
    #[arg(long)]
    pub cover: Option<String>,
    /// 视频简介
    #[arg(long)]
    pub desc: Option<String>,
    /// 空间动态
    #[arg(long)]
    pub dynamic: Option<String>,
    /// 延时发布秒数或时间戳
    #[arg(long)]
    pub dtime: Option<u32>,
    /// 逗号分隔标签列表（最多 12 个）
    #[arg(long)]
    pub tag: Option<String>,
    /// 杜比音效（0/1）
    #[arg(long, value_parser = clap::value_parser!(u8).range(0..=1))]
    pub dolby: Option<u8>,
    /// Hi-Res 无损音质（0/1）
    #[arg(long, value_parser = clap::value_parser!(u8).range(0..=1))]
    pub hires: Option<u8>,
    /// 充电专属（0/1）
    #[arg(long, value_parser = clap::value_parser!(u8).range(0..=1))]
    pub charging_pay: Option<u8>,
    /// 禁止转载（0/1）
    #[arg(long, value_parser = clap::value_parser!(u8).range(0..=1))]
    pub no_reprint: Option<u8>,
    /// 仅自己可见（0/1）
    #[arg(long, value_parser = clap::value_parser!(u8).range(0..=1))]
    pub is_only_self: Option<u8>,
    /// 上传器名称（如 `biliup-rs`、`bili_web`、`Noop`）
    #[arg(long)]
    pub uploader: Option<String>,
    /// 绑定的账号 Cookie 路径
    #[arg(long)]
    pub cookie_path: Option<String>,
    /// 开启精选评论（0/1）
    #[arg(long, value_parser = clap::value_parser!(u8).range(0..=1))]
    pub up_selection_reply: Option<u8>,
    /// 关闭评论（0/1）
    #[arg(long, value_parser = clap::value_parser!(u8).range(0..=1))]
    pub up_close_reply: Option<u8>,
    /// 关闭弹幕（0/1）
    #[arg(long, value_parser = clap::value_parser!(u8).range(0..=1))]
    pub up_close_danmu: Option<u8>,
    /// 额外 JSON 字段字符串
    #[arg(long)]
    pub extra_fields: Option<String>,
}

#[derive(Subcommand, Debug)]
pub enum TemplateAction {
    /// 列出所有投稿模板
    List,
    /// 查看单个投稿模板详情（按 ID 或模板名）
    Get {
        /// 模板 ID 或模板名称
        id_or_name: String,
    },
    /// 创建新的投稿模板
    Create {
        /// 模板名称（唯一标识）
        template_name: String,
        /// 从 JSON/TOML/YAML 文件导入基础模板字段
        #[arg(long)]
        from_file: Option<PathBuf>,
        #[command(flatten)]
        fields: TemplateFieldsArgs,
    },
    /// 更新已有投稿模板（仅覆盖显式传入的字段）
    Update {
        /// 模板 ID 或模板名称
        id_or_name: String,
        /// 修改模板名称
        #[arg(long)]
        rename: Option<String>,
        #[command(flatten)]
        fields: TemplateFieldsArgs,
    },
    /// 删除投稿模板（若仍有主播引用则拒绝删除；高风险操作需 --yes）
    Delete {
        /// 模板 ID 或模板名称
        id_or_name: String,
    },
    /// 导出投稿模板为 JSON/TOML/YAML（默认脱敏凭据路径）
    Export {
        /// 模板 ID 或模板名称
        id_or_name: String,
        /// 导出格式
        #[arg(long, value_enum, default_value = "json")]
        format: ExportFormat,
        /// 写入到指定文件；不传时输出到标准输出
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// 包含原始 user_cookie 字段（默认隐藏）
        #[arg(long)]
        include_cookie: bool,
    },
}

pub async fn run(args: TemplateArgs, ctx: &CreatorContext) -> AppResult<CommandOutput> {
    let bridge = ctx.service_bridge()?;
    match args.action {
        TemplateAction::List => {
            let templates = bridge.list_templates().await?;
            let items: Vec<Value> = templates.iter().map(redacted_template_json).collect();
            let human = if templates.is_empty() {
                "暂无投稿模板".to_string()
            } else {
                let mut lines = vec!["ID | 模板名称 | 分区 | 版权 | 标签 | 上传器".to_string()];
                for t in &templates {
                    lines.push(format!(
                        "{} | {} | {} | {} | {} | {}",
                        t.id,
                        t.template_name,
                        t.tid
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "-".into()),
                        match t.copyright {
                            Some(1) => "自制",
                            Some(2) => "转载",
                            _ => "-",
                        },
                        if t.tags.is_empty() {
                            "-".to_string()
                        } else {
                            t.tags.join(",")
                        },
                        t.uploader.as_deref().unwrap_or("-")
                    ));
                }
                lines.join("\n")
            };
            Ok((
                json!({
                    "items": items,
                    "total": templates.len(),
                }),
                human,
            ))
        }
        TemplateAction::Get { id_or_name } => {
            let tpl = bridge
                .get_template(&id_or_name)
                .await?
                .ok_or_else(|| AppError::Custom(format!("[NOT_FOUND] 投稿模板不存在: {id_or_name}")))?;
            let data = redacted_template_json(&tpl);
            let human = serde_json::to_string_pretty(&data).unwrap_or_default();
            Ok((data, human))
        }
        TemplateAction::Create {
            template_name,
            from_file,
            fields,
        } => {
            let trimmed_name = template_name.trim();
            if trimmed_name.is_empty() {
                bail!(AppError::Custom("[INVALID_ARGUMENT] 模板名称不能为空".into()));
            }
            let mut payload = if let Some(path) = from_file {
                load_template_file(&path, trimmed_name)?
            } else {
                empty_insert_template(trimmed_name)
            };
            apply_fields_to_insert(&mut payload, &fields)?;

            let mut preview = serde_json::to_value(&payload).unwrap_or_default();
            redact_sensitive_json(&mut preview);
            if let Some(out) =
                ctx.check_write_gate("template.create", trimmed_name, false, preview)?
            {
                return Ok(out);
            }

            let created = bridge.create_template(payload).await?;
            let data = redacted_template_json(&created);
            let human = format!(
                "已创建投稿模板 #{} `{}`",
                created.id, created.template_name
            );
            Ok((data, human))
        }
        TemplateAction::Update {
            id_or_name,
            rename,
            fields,
        } => {
            let current = bridge
                .get_template(&id_or_name)
                .await?
                .ok_or_else(|| AppError::Custom(format!("[NOT_FOUND] 投稿模板不存在: {id_or_name}")))?;
            let mut payload = upload_streamer_to_insert(&current);
            if let Some(new_name) = rename {
                let trimmed = new_name.trim();
                if trimmed.is_empty() {
                    bail!(AppError::Custom("[INVALID_ARGUMENT] 新模板名称不能为空".into()));
                }
                payload.template_name = trimmed.to_string();
            }
            apply_fields_to_insert(&mut payload, &fields)?;

            let mut preview = serde_json::to_value(&payload).unwrap_or_default();
            redact_sensitive_json(&mut preview);
            if let Some(out) = ctx.check_write_gate(
                "template.update",
                &format!("#{} ({})", current.id, current.template_name),
                false,
                preview,
            )? {
                return Ok(out);
            }

            let updated = bridge.update_template(current.id, payload).await?;
            let data = redacted_template_json(&updated);
            let human = format!(
                "已更新投稿模板 #{} `{}`",
                updated.id, updated.template_name
            );
            Ok((data, human))
        }
        TemplateAction::Delete { id_or_name } => {
            let current = bridge
                .get_template(&id_or_name)
                .await?
                .ok_or_else(|| AppError::Custom(format!("[NOT_FOUND] 投稿模板不存在: {id_or_name}")))?;
            if let Some(out) = ctx.check_write_gate(
                "template.delete",
                &format!("#{} ({})", current.id, current.template_name),
                true,
                json!({ "id": current.id, "template_name": current.template_name }),
            )? {
                return Ok(out);
            }
            bridge.delete_template(current.id).await?;
            let data = json!({
                "deleted": true,
                "id": current.id,
                "template_name": current.template_name,
            });
            let human = format!(
                "已删除投稿模板 #{} `{}`",
                current.id, current.template_name
            );
            Ok((data, human))
        }
        TemplateAction::Export {
            id_or_name,
            format,
            output,
            include_cookie,
        } => {
            let mut tpl = bridge
                .get_template(&id_or_name)
                .await?
                .ok_or_else(|| AppError::Custom(format!("[NOT_FOUND] 投稿模板不存在: {id_or_name}")))?;
            if !include_cookie {
                tpl.user_cookie = None;
            }
            let exported_text = serialize_template(&tpl, format)?;
            if let Some(path) = output {
                if let Some(out) = ctx.check_write_gate(
                    "template.export",
                    &path.display().to_string(),
                    false,
                    json!({ "id": tpl.id, "format": format!("{format:?}").to_lowercase(), "output": path.display().to_string() }),
                )? {
                    return Ok(out);
                }
                write_atomic_file(&path, exported_text.as_bytes(), include_cookie)?;
                let data = json!({
                    "id": tpl.id,
                    "template_name": tpl.template_name,
                    "format": format!("{format:?}").to_lowercase(),
                    "output_path": path.display().to_string(),
                    "bytes": exported_text.len(),
                });
                let human = format!(
                    "已将模板 `{}` 导出到 {}",
                    tpl.template_name,
                    path.display()
                );
                return Ok((data, human));
            }
            let data = json!({
                "id": tpl.id,
                "template_name": tpl.template_name,
                "format": format!("{format:?}").to_lowercase(),
                "content": exported_text,
                "template": serde_json::to_value(&tpl).unwrap_or_default(),
            });
            Ok((data, exported_text))
        }
    }
}

/// 将 SQLite/远端投稿模板应用到 `Studio` 元数据中（仅填充 `Studio` 尚未显式覆盖的字段）。
pub fn apply_template_to_studio(template: &UploadStreamer, studio: &mut Studio) {
    if studio.title.trim().is_empty()
        && let Some(title) = template.title.as_deref().filter(|s| !s.trim().is_empty())
    {
        studio.title = title.to_string();
    }
    if studio.tid == 171
        && let Some(tid) = template.tid
        && tid > 0
    {
        studio.tid = tid;
    }
    if studio.tid_v2.is_none() {
        studio.tid_v2 = template.tid_v2;
    }
    if studio.copyright == 1
        && let Some(c) = template.copyright
    {
        studio.copyright = c;
    }
    if studio.source.trim().is_empty()
        && let Some(src) = template
            .copyright_source
            .as_deref()
            .filter(|s| !s.trim().is_empty())
    {
        studio.source = src.to_string();
    }
    if studio.cover.trim().is_empty()
        && let Some(cover) = template
            .cover_path
            .as_deref()
            .filter(|s| !s.trim().is_empty())
    {
        studio.cover = cover.to_string();
    }
    if studio.desc.trim().is_empty()
        && let Some(desc) = template.description.as_deref()
    {
        studio.desc = desc.to_string();
    }
    if studio.dynamic.trim().is_empty()
        && let Some(dyn_text) = template.dynamic.as_deref()
    {
        studio.dynamic = dyn_text.to_string();
    }
    if studio.tag.trim().is_empty() && !template.tags.is_empty() {
        studio.tag = template.tags.join(",");
    }
    if studio.dtime.is_none() {
        studio.dtime = template.dtime;
    }
    if studio.dolby == 0
        && let Some(d) = template.dolby
    {
        studio.dolby = d;
    }
    if studio.lossless_music == 0
        && let Some(h) = template.hires
    {
        studio.lossless_music = h;
    }
    if studio.charging_pay == 0
        && let Some(c) = template.charging_pay
    {
        studio.charging_pay = c;
    }
    if studio.no_reprint == 0
        && let Some(n) = template.no_reprint
    {
        studio.no_reprint = n;
    }
    if studio.is_only_self.is_none() {
        studio.is_only_self = template.is_only_self;
    }
    if !studio.up_selection_reply && template.up_selection_reply == Some(true) {
        studio.up_selection_reply = true;
    }
    if !studio.up_close_reply && template.up_close_reply == Some(true) {
        studio.up_close_reply = true;
    }
    if !studio.up_close_danmu && template.up_close_danmu == Some(true) {
        studio.up_close_danmu = true;
    }
    if studio.extra_fields.is_none()
        && let Some(raw) = template.extra_fields.as_deref()
        && let Ok(parsed) = serde_json::from_str(raw)
    {
        studio.extra_fields = Some(parsed);
    }
}

fn redacted_template_json(tpl: &UploadStreamer) -> Value {
    let mut v = serde_json::to_value(tpl).unwrap_or_default();
    redact_sensitive_json(&mut v);
    v
}

fn empty_insert_template(name: &str) -> InsertUploadStreamer {
    InsertUploadStreamer {
        id: None,
        template_name: name.to_string(),
        title: None,
        tid: Some(171),
        tid_v2: None,
        copyright: Some(1),
        copyright_source: None,
        cover_path: None,
        description: None,
        dynamic: None,
        dtime: None,
        dolby: None,
        hires: None,
        charging_pay: None,
        no_reprint: None,
        uploader: Some("biliup-rs".to_string()),
        user_cookie: None,
        tags: Vec::new(),
        credits: None,
        up_selection_reply: None,
        up_close_reply: None,
        up_close_danmu: None,
        extra_fields: None,
        is_only_self: None,
    }
}

fn upload_streamer_to_insert(t: &UploadStreamer) -> InsertUploadStreamer {
    InsertUploadStreamer {
        id: Some(t.id),
        template_name: t.template_name.clone(),
        title: t.title.clone(),
        tid: t.tid,
        tid_v2: t.tid_v2,
        copyright: t.copyright,
        copyright_source: t.copyright_source.clone(),
        cover_path: t.cover_path.clone(),
        description: t.description.clone(),
        dynamic: t.dynamic.clone(),
        dtime: t.dtime,
        dolby: t.dolby,
        hires: t.hires,
        charging_pay: t.charging_pay,
        no_reprint: t.no_reprint,
        uploader: t.uploader.clone(),
        user_cookie: t.user_cookie.clone(),
        tags: t.tags.clone(),
        credits: t.credits.clone(),
        up_selection_reply: t.up_selection_reply.map(u8::from),
        up_close_reply: t.up_close_reply.map(u8::from),
        up_close_danmu: t.up_close_danmu.map(u8::from),
        extra_fields: t.extra_fields.clone(),
        is_only_self: t.is_only_self,
    }
}

fn apply_fields_to_insert(
    payload: &mut InsertUploadStreamer,
    fields: &TemplateFieldsArgs,
) -> AppResult<()> {
    if let Some(ref title) = fields.title {
        payload.title = Some(title.clone());
    }
    if let Some(tid) = fields.tid {
        if tid == 0 {
            bail!(AppError::Custom("[INVALID_ARGUMENT] 分区 ID (tid) 必须大于 0".into()));
        }
        payload.tid = Some(tid);
    }
    if let Some(tid_v2) = fields.tid_v2 {
        payload.tid_v2 = Some(tid_v2);
    }
    if let Some(copyright) = fields.copyright {
        payload.copyright = Some(copyright);
    }
    if let Some(ref source) = fields.source {
        payload.copyright_source = Some(source.clone());
    }
    if let Some(ref cover) = fields.cover {
        payload.cover_path = Some(cover.clone());
    }
    if let Some(ref desc) = fields.desc {
        payload.description = Some(desc.clone());
    }
    if let Some(ref dynamic) = fields.dynamic {
        payload.dynamic = Some(dynamic.clone());
    }
    if let Some(dtime) = fields.dtime {
        payload.dtime = Some(dtime);
    }
    if let Some(ref tag_str) = fields.tag {
        let tags: Vec<String> = tag_str
            .split([',', '，'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        if tags.len() > 12 {
            bail!(AppError::Custom(format!(
                "[INVALID_ARGUMENT] 标签数量超过 B 站 12 个上限（当前 {} 个）",
                tags.len()
            )));
        }
        payload.tags = tags;
    }
    if let Some(dolby) = fields.dolby {
        payload.dolby = Some(dolby);
    }
    if let Some(hires) = fields.hires {
        payload.hires = Some(hires);
    }
    if let Some(charging_pay) = fields.charging_pay {
        payload.charging_pay = Some(charging_pay);
    }
    if let Some(no_reprint) = fields.no_reprint {
        payload.no_reprint = Some(no_reprint);
    }
    if let Some(only_self) = fields.is_only_self {
        payload.is_only_self = Some(only_self);
    }
    if let Some(ref uploader) = fields.uploader {
        payload.uploader = Some(uploader.clone());
    }
    if let Some(ref cookie_path) = fields.cookie_path {
        payload.user_cookie = Some(cookie_path.clone());
    }
    if let Some(v) = fields.up_selection_reply {
        payload.up_selection_reply = Some(v);
    }
    if let Some(v) = fields.up_close_reply {
        payload.up_close_reply = Some(v);
    }
    if let Some(v) = fields.up_close_danmu {
        payload.up_close_danmu = Some(v);
    }
    if let Some(ref extra) = fields.extra_fields {
        let _: Value = serde_json::from_str(extra)
            .map_err(|e| AppError::Custom(format!("[INVALID_ARGUMENT] extra_fields 不是合法 JSON: {e}")))?;
        payload.extra_fields = Some(extra.clone());
    }
    Ok(())
}

fn load_template_file(path: &Path, fallback_name: &str) -> AppResult<InsertUploadStreamer> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| Report::new(AppError::Custom(format!("读取模板文件 {} 失败: {e}", path.display()))))?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    let mut value: Value = match ext.as_deref() {
        Some("toml") => {
            let tv: toml::Value = toml::from_str(&raw)
                .map_err(|e| AppError::Custom(format!("解析 TOML 模板失败: {e}")))?;
            serde_json::to_value(tv)
                .map_err(|e| AppError::Custom(format!("转换 TOML 模板失败: {e}")))?
        }
        Some("yaml" | "yml") => serde_yaml::from_str(&raw)
            .map_err(|e| AppError::Custom(format!("解析 YAML 模板失败: {e}")))?,
        _ => serde_json::from_str(&raw)
            .map_err(|e| AppError::Custom(format!("解析 JSON 模板失败: {e}")))?,
    };
    if let Some(obj) = value.as_object_mut() {
        obj.remove("id");
        obj.insert(
            "template_name".to_string(),
            Value::String(fallback_name.to_string()),
        );
        obj.entry("tags".to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
    }
    serde_json::from_value(value)
        .map_err(|e| Report::new(AppError::Custom(format!("模板数据结构无效: {e}"))))
}

fn serialize_template(tpl: &UploadStreamer, format: ExportFormat) -> AppResult<String> {
    match format {
        ExportFormat::Json => serde_json::to_string_pretty(tpl)
            .map_err(|e| Report::new(AppError::Custom(format!("序列化 JSON 失败: {e}")))),
        ExportFormat::Yaml => serde_yaml::to_string(tpl)
            .map_err(|e| Report::new(AppError::Custom(format!("序列化 YAML 失败: {e}")))),
        ExportFormat::Toml => {
            // TOML 不支持 null 值，因此先过滤掉 JSON 对象中的 null 键再转 TOML。
            let mut val = serde_json::to_value(tpl)
                .map_err(|e| AppError::Custom(format!("序列化模板失败: {e}")))?;
            if let Some(map) = val.as_object_mut() {
                map.retain(|_, v| !v.is_null());
            }
            let tv: toml::Value = serde_json::from_value(val)
                .map_err(|e| AppError::Custom(format!("转换 TOML 值失败: {e}")))?;
            toml::to_string_pretty(&tv)
                .map_err(|e| Report::new(AppError::Custom(format!("序列化 TOML 失败: {e}"))))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: TemplateArgs,
    }

    #[test]
    fn template_subcommands_parse_cleanly() {
        let parsed = Wrapper::try_parse_from([
            "template",
            "create",
            "daily-rec",
            "--title",
            "{streamer} 录像",
            "--tid",
            "171",
            "--tag",
            "游戏,直播录像",
            "--no-reprint",
            "1",
        ])
        .unwrap();
        assert!(matches!(
            parsed.args.action,
            TemplateAction::Create { ref template_name, .. } if template_name == "daily-rec"
        ));

        let export = Wrapper::try_parse_from([
            "template",
            "export",
            "daily-rec",
            "--format",
            "toml",
        ])
        .unwrap();
        assert!(matches!(
            export.args.action,
            TemplateAction::Export {
                format: ExportFormat::Toml,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn template_cli_full_crud_and_export_on_tempdir_sqlite() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = CreatorContext::with_dirs(
            dir.path().to_path_buf(),
            dir.path().join("cfg"),
            dir.path().join("cookies.json"),
        );

        // 1. Empty list on fresh dir does not create DB
        let (list_data, _) = run(TemplateArgs { action: TemplateAction::List }, &ctx)
            .await
            .unwrap();
        assert_eq!(list_data["total"], 0);
        assert!(!dir.path().join("data/data.sqlite3").exists());

        // 2. Create
        let (created, _) = run(
            TemplateArgs {
                action: TemplateAction::Create {
                    template_name: "vtuber".into(),
                    from_file: None,
                    fields: TemplateFieldsArgs {
                        title: Some("录播标题".into()),
                        tid: Some(171),
                        tag: Some("虚拟主播,录播".into()),
                        cookie_path: Some("/secret/my_cookies.json".into()),
                        ..Default::default()
                    },
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(created["template_name"], "vtuber");
        assert!(!created.to_string().contains("/secret/my_cookies.json"));

        // 3. Update partial fields preserves existing tags
        let (updated, _) = run(
            TemplateArgs {
                action: TemplateAction::Update {
                    id_or_name: "vtuber".into(),
                    rename: None,
                    fields: TemplateFieldsArgs {
                        desc: Some("更新简介".into()),
                        ..Default::default()
                    },
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(updated["description"], "更新简介");
        assert_eq!(updated["tags"], json!(["虚拟主播", "录播"]));

        // 4. Export to TOML file redacts cookie by default
        let export_path = dir.path().join("vtuber.toml");
        run(
            TemplateArgs {
                action: TemplateAction::Export {
                    id_or_name: "vtuber".into(),
                    format: ExportFormat::Toml,
                    output: Some(export_path.clone()),
                    include_cookie: false,
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        let toml_text = std::fs::read_to_string(&export_path).unwrap();
        assert!(toml_text.contains("vtuber"));
        assert!(!toml_text.contains("my_cookies.json"));

        // 5. Delete requires confirmation
        assert!(
            run(
                TemplateArgs {
                    action: TemplateAction::Delete {
                        id_or_name: "vtuber".into()
                    }
                },
                &ctx
            )
            .await
            .is_err()
        );
        ctx.confirmed = true;
        let (deleted, _) = run(
            TemplateArgs {
                action: TemplateAction::Delete {
                    id_or_name: "vtuber".into()
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(deleted["deleted"], true);
    }
}
