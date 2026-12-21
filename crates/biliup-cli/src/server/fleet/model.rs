//! 控制面上的房间与投稿模板，以及它们下发到节点时的形状。
//!
//! 房间与主库 `livestreamers` 同形，模板与 `uploadstreamers` 同形，只是模板的 `user_cookie`
//! （节点本地的凭据文件路径）换成了 `account_mid`。节点把它们转成本地行时走 serde，
//! 不手写 `InsertLiveStreamer` / `InsertUploadStreamer` 的结构体字面量，主库模型加了可空字段也不用改这里。

use crate::server::config::ConfigPatch;
use crate::server::infrastructure::models::hook_step::HookStep;
use crate::server::infrastructure::models::live_streamer::ffmpeg_args;
use biliup::downloader::live::DouyuCookieInput;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 一个房间的录制设置（不含分派状态）
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RoomSpec {
    pub url: String,
    pub remark: String,
    #[serde(default)]
    pub filename_prefix: Option<String>,
    #[serde(default)]
    pub time_range: Option<String>,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(
        default,
        rename = "override",
        serialize_with = "serialize_room_override",
        deserialize_with = "deserialize_room_override"
    )]
    pub override_cfg: Option<ConfigPatch>,
    #[serde(default)]
    pub preprocessor: Option<Vec<HookStep>>,
    #[serde(default)]
    pub segment_processor: Option<Vec<HookStep>>,
    #[serde(default)]
    pub downloaded_processor: Option<Vec<HookStep>>,
    #[serde(default)]
    pub postprocessor: Option<Vec<HookStep>>,
    #[serde(default)]
    pub opt_args: Option<Value>,
    #[serde(default)]
    pub excluded_keywords: Option<Value>,
}

/// Room overrides cross Fleet/HA machine boundaries. Passport tickets and their
/// renewal policy are local; only the normal Web-cookie portion may travel.
fn shared_room_override(mut patch: ConfigPatch) -> ConfigPatch {
    patch.douyu_ltp0 = None;
    patch.douyu_refresh_device_id = None;
    patch.douyu_auto_refresh = None;
    if let Some(Some(cookie)) = patch.douyu_cookie.as_ref() {
        patch.douyu_cookie = DouyuCookieInput::parse(cookie)
            .ok()
            .map(|parsed| Some(parsed.cookie));
    }
    patch
}

fn serialize_room_override<S: serde::Serializer>(
    patch: &Option<ConfigPatch>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    patch
        .clone()
        .map(shared_room_override)
        .serialize(serializer)
}

fn deserialize_room_override<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ConfigPatch>, D::Error> {
    Option::<ConfigPatch>::deserialize(deserializer).map(|patch| patch.map(shared_room_override))
}

impl RoomSpec {
    /// 去掉首尾空白、把空串当成没填，与本地表单保存时的处理一致
    pub fn normalized(mut self) -> Self {
        fn clean(value: Option<String>) -> Option<String> {
            value
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        }
        self.url = self.url.trim().to_string();
        self.remark = self.remark.trim().to_string();
        self.filename_prefix = clean(self.filename_prefix);
        self.time_range = clean(self.time_range);
        self.format = clean(self.format);
        self.override_cfg = self.override_cfg.map(shared_room_override);
        for value in [&mut self.opt_args, &mut self.excluded_keywords] {
            if matches!(value, Some(Value::Null)) {
                *value = None;
            }
        }
        self
    }

    /// 是否带钩子：任何一个处理器里有 `run` 步骤，或设了 ffmpeg 参数（`opt_args`）。
    ///
    /// `run` 走 `sh -c`，下发它等于控制面能在节点上执行任意命令；ffmpeg 参数原样追加在 ffmpeg 的输出参数里，
    /// 能让 ffmpeg 往任意路径多写一份输出。所以都只派给加入时带了 `--allow-hooks` 的节点（D12）。
    /// `rm`、`mv`、`remux` 是内置的文件操作，`override` 只改录制设置，都执行不了任意命令，不算钩子。
    pub fn has_hooks(&self) -> bool {
        [
            &self.preprocessor,
            &self.segment_processor,
            &self.downloaded_processor,
            &self.postprocessor,
        ]
        .iter()
        .any(|steps| {
            steps.as_ref().is_some_and(|steps| {
                steps
                    .iter()
                    .any(|step| matches!(step, HookStep::Run { .. }))
            })
        }) || !ffmpeg_args(self.opt_args.as_ref()).is_empty()
    }

    /// 复制受 `streamer.hooks` 保护的 6 个钩子/覆写字段（与 `strip_hooks` 对应）。
    pub(crate) fn copy_hooks_from(&mut self, source: &RoomSpec) {
        self.override_cfg = source.override_cfg.clone();
        self.preprocessor = source.preprocessor.clone();
        self.segment_processor = source.segment_processor.clone();
        self.downloaded_processor = source.downloaded_processor.clone();
        self.postprocessor = source.postprocessor.clone();
        self.opt_args = source.opt_args.clone();
    }
}

/// 一个投稿模板（不含 id 与时间戳）
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TemplateSpec {
    pub template_name: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub tid: Option<u16>,
    #[serde(default)]
    pub tid_v2: Option<u32>,
    #[serde(default)]
    pub copyright: Option<u8>,
    #[serde(default)]
    pub copyright_source: Option<String>,
    #[serde(default)]
    pub cover_path: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub dynamic: Option<String>,
    #[serde(default)]
    pub dtime: Option<u32>,
    #[serde(default)]
    pub dolby: Option<u8>,
    #[serde(default)]
    pub hires: Option<u8>,
    #[serde(default)]
    pub charging_pay: Option<u8>,
    #[serde(default)]
    pub no_reprint: Option<u8>,
    #[serde(default)]
    pub is_only_self: Option<u8>,
    #[serde(default)]
    pub uploader: Option<String>,
    /// 投稿用的 B 站账号；节点在本地已登记的凭据文件里按 `token_info.mid` 找
    #[serde(default)]
    pub account_mid: Option<u64>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub credits: Option<Value>,
    #[serde(default)]
    pub up_selection_reply: Option<u8>,
    #[serde(default)]
    pub up_close_reply: Option<u8>,
    #[serde(default)]
    pub up_close_danmu: Option<u8>,
    #[serde(default)]
    pub extra_fields: Option<String>,
}

impl TemplateSpec {
    pub fn is_noop_uploader(&self) -> bool {
        crate::server::infrastructure::models::upload_streamer::is_noop_uploader(
            self.uploader.as_deref(),
        )
    }

    pub fn normalized(mut self) -> Self {
        self.template_name = self.template_name.trim().to_string();
        if matches!(self.credits, Some(Value::Null)) {
            self.credits = None;
        }
        self
    }
}

/// 分派状态里「这台节点应该录这个房间」的那一份：下发到节点的房间
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesiredRoom {
    pub id: i64,
    pub epoch: i64,
    #[serde(default)]
    pub paused: bool,
    /// 用哪个 Fleet 模板投稿；`None` 表示不投稿
    #[serde(default)]
    pub template_id: Option<i64>,
    #[serde(flatten)]
    pub spec: RoomSpec,
}

/// 节点上报的一个 B 站账号：只有 mid 与昵称，凭据文件不出节点
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub mid: u64,
    #[serde(default)]
    pub uname: String,
}

/// 下发到节点的投稿模板
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesiredTemplate {
    pub id: i64,
    #[serde(flatten)]
    pub spec: TemplateSpec,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn room(json: Value) -> RoomSpec {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn douyu_room_transport_strips_passport_fields_in_both_directions() {
        let cookie = serde_json::json!([
            {"name":"acf_uid","value":"42","domain":"www.douyu.com"},
            {"name":"acf_auth","value":"web","domain":"www.douyu.com"},
            {"name":"LTP0","value":"private-ticket","domain":"passport.douyu.com"},
            {"name":"dy_did","value":"private-device","domain":"passport.douyu.com"},
        ])
        .to_string();
        let patch: ConfigPatch = serde_json::from_value(serde_json::json!({
            "douyu_cookie":cookie,
            "douyu_ltp0":"explicit-private-ticket",
            "douyu_refresh_device_id":"explicit-private-device",
            "douyu_auto_refresh":true,
            "douyu_rate":0,
        }))
        .unwrap();
        let spec = RoomSpec {
            url: "https://www.douyu.com/1".into(),
            remark: "r".into(),
            override_cfg: Some(patch),
            ..Default::default()
        };
        let outgoing = serde_json::to_value(&spec).unwrap();
        assert!(!outgoing.to_string().contains("private"));
        assert_eq!(
            outgoing["override"]["douyu_cookie"],
            "acf_auth=web; acf_uid=42"
        );
        assert_eq!(outgoing["override"]["douyu_rate"], 0);
        for parsed in [
            room(
                serde_json::json!({"url":"u","remark":"r","override":{"douyu_cookie":cookie,"douyu_ltp0":"private-ticket","douyu_refresh_device_id":"private-device","douyu_auto_refresh":false}}),
            ),
            spec.normalized(),
        ] {
            let patch = parsed.override_cfg.unwrap();
            assert!(patch.douyu_ltp0.is_none());
            assert!(patch.douyu_refresh_device_id.is_none());
            assert!(patch.douyu_auto_refresh.is_none());
            assert_eq!(
                patch.douyu_cookie.as_ref().and_then(|v| v.as_deref()),
                Some("acf_auth=web; acf_uid=42")
            );
        }
        let invalid = room(
            serde_json::json!({"url":"u","remark":"r","override":{"douyu_cookie":"private-invalid"}}),
        );
        assert!(invalid.override_cfg.unwrap().douyu_cookie.is_none());
    }

    #[test]
    fn only_run_steps_are_hooks() {
        assert!(!room(serde_json::json!({ "url": "u", "remark": "r" })).has_hooks());
        // 内置的文件操作不算
        assert!(
            !room(serde_json::json!({ "url": "u", "remark": "r", "postprocessor": ["rm"] }))
                .has_hooks()
        );
        assert!(
            !room(serde_json::json!({
                "url": "u",
                "remark": "r",
                "segment_processor": [{ "remux": "mp4" }],
                "postprocessor": [{ "mv": "backup/" }, "rm"]
            }))
            .has_hooks()
        );
        // override 只改录制设置，不算
        assert!(
            !room(serde_json::json!({ "url": "u", "remark": "r", "override": { "downloader": "ffmpeg" } }))
                .has_hooks()
        );
        // 任何一个处理器里有 run 就算
        assert!(
            room(serde_json::json!({ "url": "u", "remark": "r", "postprocessor": ["rm", { "run": "echo" }] }))
                .has_hooks()
        );
        assert!(
            room(serde_json::json!({ "url": "u", "remark": "r", "preprocessor": [{ "run": "echo" }] }))
                .has_hooks()
        );
    }

    #[test]
    fn ffmpeg_args_are_hooks() {
        // 追加在 ffmpeg 输出参数里，能让 ffmpeg 往任意路径写文件
        assert!(
            room(serde_json::json!({ "url": "u", "remark": "r", "opt_args": ["-ss", "00:00:16"] }))
                .has_hooks()
        );
        for empty in [serde_json::json!([]), serde_json::json!(null)] {
            assert!(
                !room(serde_json::json!({ "url": "u", "remark": "r", "opt_args": empty }))
                    .has_hooks()
            );
        }
    }

    #[test]
    fn specs_round_trip_through_the_wire_shape() {
        let desired = DesiredRoom {
            id: 3,
            epoch: 2,
            paused: true,
            template_id: Some(7),
            spec: room(serde_json::json!({
                "url": "https://live.example/1",
                "remark": "主播",
                "override": { "segment_time": "01:00:00" },
                "excluded_keywords": ["回放"],
            })),
        };
        let wire = serde_json::to_value(&desired).unwrap();
        assert_eq!(wire["override"]["segment_time"], "01:00:00");
        assert_eq!(wire["url"], "https://live.example/1");
        let back: DesiredRoom = serde_json::from_value(wire).unwrap();
        assert_eq!(back.epoch, 2);
        assert!(back.paused);
        assert_eq!(back.spec.remark, "主播");

        let template: TemplateSpec = serde_json::from_value(serde_json::json!({
            "template_name": " 模板 ",
            "account_mid": 42,
            "tags": ["a"],
            "user_cookie": "cookies.json",
        }))
        .unwrap();
        let template = template.normalized();
        assert_eq!(template.template_name, "模板");
        let wire = serde_json::to_value(DesiredTemplate {
            id: 1,
            spec: template,
        })
        .unwrap();
        // 凭据路径不在线上的形状里，传进来也会被丢掉
        assert!(wire.get("user_cookie").is_none());
        assert_eq!(wire["account_mid"], 42);
    }
}
