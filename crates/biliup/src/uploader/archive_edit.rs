//! Edits start with the existing archive, not `Studio`'s defaults for a new submission.
use super::{BiliBili, MIN_SCHEDULE_AHEAD, Vid, format_timestamp, unix_timestamp};
use crate::error::{Kind, Result};
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Debug, Default, Serialize)]
#[cfg_attr(feature = "cli", derive(clap::Args))]
pub struct ArchiveEdit {
    /// 视频标题
    #[cfg_attr(feature = "cli", arg(long))]
    pub title: Option<String>,
    /// 视频简介（纯文本；传空字符串可清空）
    #[cfg_attr(feature = "cli", arg(long))]
    pub desc: Option<String>,
    /// 视频标签，多个标签用逗号分隔；替换原标签
    #[cfg_attr(feature = "cli", arg(long))]
    pub tag: Option<String>,
    /// 视频封面：本地图片路径或已上传的封面 URL
    #[cfg_attr(feature = "cli", arg(long))]
    pub cover: Option<String>,
    /// 投稿分区
    #[cfg_attr(feature = "cli", arg(long, value_parser = clap::value_parser!(u16).range(1..)))]
    pub tid: Option<u16>,
    /// 新版投稿分区
    #[cfg_attr(feature = "cli", arg(long, value_parser = clap::value_parser!(u32).range(1..)))]
    pub tid_v2: Option<u32>,
    /// 1 自制，2 转载
    #[cfg_attr(feature = "cli", arg(long, value_parser = clap::value_parser!(u8).range(1..=2)))]
    pub copyright: Option<u8>,
    /// 转载来源
    #[cfg_attr(feature = "cli", arg(long))]
    pub source: Option<String>,
    /// 空间动态（传空字符串可清空）
    #[cfg_attr(feature = "cli", arg(long))]
    pub dynamic: Option<String>,
    /// 互动投稿，0 关闭，1 开启
    #[cfg_attr(feature = "cli", arg(long, value_parser = clap::value_parser!(u8).range(0..=1)))]
    pub interactive: Option<u8>,
    /// 活动 ID
    #[cfg_attr(feature = "cli", arg(long))]
    pub mission_id: Option<u32>,
    /// 杜比音效，0 关闭，1 开启
    #[cfg_attr(feature = "cli", arg(long, value_parser = clap::value_parser!(u8).range(0..=1)))]
    pub dolby: Option<u8>,
    /// Hi-Res，0 关闭，1 开启
    #[cfg_attr(feature = "cli", arg(long = "hires", value_parser = clap::value_parser!(u8).range(0..=1)))]
    pub lossless_music: Option<u8>,
    /// 0 允许转载，1 禁止转载
    #[cfg_attr(feature = "cli", arg(long, value_parser = clap::value_parser!(u8).range(0..=1)))]
    pub no_reprint: Option<u8>,
    /// 仅自己可见，0 关闭，1 开启
    #[cfg_attr(feature = "cli", arg(long, value_parser = clap::value_parser!(u8).range(0..=1)))]
    pub is_only_self: Option<u8>,
    /// 充电，0 关闭，1 开启
    #[cfg_attr(feature = "cli", arg(long, value_parser = clap::value_parser!(u8).range(0..=1)))]
    pub charging_pay: Option<u8>,
    /// 修改已定时稿件的发布时间，须晚于现在 4 小时，使用秒级时间戳
    #[cfg_attr(feature = "cli", arg(long))]
    pub dtime: Option<u32>,
}

impl ArchiveEdit {
    fn payload(self, mut view: Value, vid: &Vid, now: u64) -> Result<Value> {
        let archive = view["archive"]
            .as_object_mut()
            .ok_or_else(|| Kind::Custom("未获取到原稿信息".into()))?;
        let aid = archive
            .get("aid")
            .and_then(Value::as_u64)
            .filter(|aid| *aid != 0)
            .ok_or_else(|| Kind::Custom("原稿缺少 aid，未提交修改".into()))?;
        let mismatch = match vid {
            Vid::Aid(expected) => *expected != aid,
            Vid::Bvid(expected) => archive
                .get("bvid")
                .and_then(Value::as_str)
                .is_some_and(|id| id != expected),
        };
        if mismatch {
            return Err(Kind::Custom(format!(
                "返回的稿件与 {vid} 不一致，未提交修改"
            )));
        }
        let mut archive = std::mem::take(archive);
        let videos = view["videos"].take();
        if !videos.as_array().is_some_and(|parts| {
            !parts.is_empty()
                && parts.iter().all(|p| {
                    p["cid"].as_u64().is_some_and(|cid| cid > 0)
                        && p["filename"].as_str().is_some_and(|s| !s.is_empty())
                })
        }) {
            return Err(Kind::Custom("原稿分 P 信息不完整，未提交修改".into()));
        }
        if let Some(dtime) = self.dtime {
            if u64::from(dtime) <= now + MIN_SCHEDULE_AHEAD.as_secs() {
                return Err(Kind::Custom(format!(
                    "发布时间 {} 须晚于现在 4 小时",
                    format_timestamp(dtime.into())
                )));
            }
            if archive
                .get("dtime")
                .and_then(Value::as_u64)
                .is_none_or(|t| t <= now)
            {
                return Err(Kind::Custom(format!(
                    "稿件 {vid} 未定时或已发布，无法修改发布时间"
                )));
            }
        }
        if self.title.as_ref().is_some_and(|s| s.trim().is_empty()) {
            return Err(Kind::Custom("稿件标题不能为空".into()));
        }
        // archive/view uses `type_id` for rich-text nodes; web/edit expects `type`.
        if let Some(rich) = archive.get_mut("desc_v2").filter(|v| !v.is_null()) {
            if let Some(desc) = &self.desc {
                *rich = if desc.is_empty() {
                    json!([])
                } else {
                    json!([{"type": 1, "raw_text": desc, "biz_id": ""}])
                };
            } else if let Some(nodes) = rich.as_array_mut() {
                for node in nodes.iter_mut().filter_map(Value::as_object_mut) {
                    if let Some(kind) = node.remove("type_id") {
                        node.entry("type").or_insert(kind);
                    }
                }
            }
        }
        let Value::Object(mut fields) = serde_json::to_value(self)? else {
            unreachable!("ArchiveEdit serializes as an object")
        };
        fields.retain(|_, v| !v.is_null());
        if fields.is_empty() {
            return Err(Kind::Custom("至少指定一个需要修改的字段".into()));
        }
        // As in studio_data, limited_free is read-only. Leave unmodelled metadata
        // and the original parts (including order, cid and per-part settings) intact.
        archive.remove("limited_free");
        archive.insert("videos".into(), videos);
        archive.extend(fields);
        Ok(Value::Object(archive))
    }
}

impl BiliBili {
    /// Edit metadata and/or a scheduled release in one submission. `cover`, if set, is an uploaded URL.
    pub async fn edit_archive(
        &self,
        vid: &Vid,
        changes: ArchiveEdit,
        proxy: Option<&str>,
    ) -> Result<Value> {
        let view = self.video_data(vid, proxy).await?;
        let payload = changes.payload(view, vid, unix_timestamp())?;
        self.send_web_edit(&payload).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn original() -> Value {
        json!({"archive":{"aid":123,"title":"旧标题","tid":171,"desc":"@旧名字","desc_v2":[{"type_id":2,"raw_text":"旧名字","biz_id":"9"}],"tag":"旧标签","dtime":0,"limited_free":1,"no_reprint":1,"unmodelled":{"x":2}},
            "videos":[{"cid":9,"filename":"b","title":"下","desc":"1","extra":12},{"cid":3,"filename":"a","title":"上","desc":"2"}]})
    }
    fn apply(edit: ArchiveEdit, view: Value) -> Result<Value> {
        edit.payload(view, &Vid::Aid(123), 1_800_000_000)
    }

    #[test]
    fn published_metadata_edit_keeps_unset_fields_mentions_and_original_parts() {
        let view = original();
        let edited = apply(
            ArchiveEdit {
                title: Some("新标题".into()),
                no_reprint: Some(0),
                ..Default::default()
            },
            view.clone(),
        )
        .unwrap();
        let mut expected = view["archive"].clone();
        expected.as_object_mut().unwrap().remove("limited_free");
        expected["videos"] = view["videos"].clone();
        expected["title"] = json!("新标题");
        expected["no_reprint"] = json!(0);
        expected["desc_v2"][0]
            .as_object_mut()
            .unwrap()
            .remove("type_id");
        expected["desc_v2"][0]["type"] = json!(2);
        assert_eq!(edited, expected);
    }

    #[test]
    fn description_replaces_old_mentions_and_accepts_explicit_empty_text() {
        for text in ["新简介", ""] {
            let edited = apply(
                ArchiveEdit {
                    desc: Some(text.into()),
                    ..Default::default()
                },
                original(),
            )
            .unwrap();
            assert_eq!(edited["desc"], text);
            assert_eq!(
                edited["desc_v2"],
                if text.is_empty() {
                    json!([])
                } else {
                    json!([{"type":1,"raw_text":text,"biz_id":""}])
                }
            );
        }
    }

    #[test]
    fn schedule_constraints_apply_even_when_also_editing_metadata() {
        let now = 1_800_000_000;
        let patch = |dtime| ArchiveEdit {
            title: Some("新标题".into()),
            dtime: Some(dtime),
            ..Default::default()
        };
        assert!(apply(patch(now + 20_000), original()).is_err());
        let mut view = original();
        view["archive"]["dtime"] = json!(now + 40_000);
        assert!(apply(patch(now + 14_400), view.clone()).is_err());
        let edited = apply(patch(now + 14_401), view).unwrap();
        assert_eq!(edited["title"], "新标题");
        assert_eq!(edited["dtime"], now + 14_401);
    }

    #[test]
    fn refuses_no_fields_or_an_incomplete_original_instead_of_losing_parts() {
        assert!(apply(ArchiveEdit::default(), original()).is_err());
        let mut view = original();
        view["videos"][0].as_object_mut().unwrap().remove("cid");
        assert!(
            apply(
                ArchiveEdit {
                    tag: Some("tag".into()),
                    ..Default::default()
                },
                view
            )
            .is_err()
        );
    }
}
