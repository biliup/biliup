//! 二.9 直播间查询与本人直播间管理子命令（`biliup live ...`）。
//!
//! - 全平台直播间信息检测：B 站房间号/URL 直查 `api.live.bilibili.com/room/v1/Room/get_info`，
//!   其他平台（斗鱼/虎牙/抖音/Twitch/YouTube 等）自动复用 `biliup::downloader::live::builtin_plugins()`！
//! - 关注开播列表、直播分区、热门直播、回放合集查询
//! - 本人直播间管理：`my-room`、`update-room`、`start`、`stop`（写操作统一受 `dry_run` / `read_only` / 高风险确认保护）

use super::{CommandOutput, CreatorContext, mask_secret_str};
use crate::downloader::load_user_cookie;
use crate::server::errors::{AppError, AppResult};
use crate::uploader::{build_stateless_client, login_by_cookies};
use biliup::downloader::live::{
    LiveCredentials, LiveOptions, LiveRequest, LiveStatus, builtin_plugins,
};
use biliup::uploader::bilibili::BiliBili;
use clap::{Args, Subcommand};
use error_stack::{Report, ResultExt, bail};
use reqwest::header::{HeaderMap, HeaderValue, REFERER, USER_AGENT};
use serde_json::{Value, json};
use url::Url;

const DEFAULT_LIVE_API_BASE: &str = "https://api.live.bilibili.com";
const DEFAULT_MAIN_API_BASE: &str = "https://api.bilibili.com";
const LIVE_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";

#[derive(Args, Debug)]
pub struct LiveArgs {
    #[command(subcommand)]
    pub action: LiveAction,
}

#[derive(Subcommand, Debug)]
pub enum LiveAction {
    /// 查询直播间详情、开播状态、标题、封面、分区与流信息（支持 B 站房间号/URL 及全平台直播链接）
    Info {
        /// 直播间房间号（纯数字按 B 站处理）或完整直播间 URL
        room_id_or_url: String,
        /// 对 B 站直播间同时用内置下载插件探测可录制流信息
        #[arg(long)]
        probe_stream: bool,
    },
    /// 查询当前登录账号关注的直播间列表
    Following {
        /// 仅显示正在直播中的关注主播
        #[arg(long)]
        online: bool,
        /// 页码（从 1 开始）
        #[arg(long, default_value = "1")]
        page: u32,
        /// 每页条数
        #[arg(long, default_value = "20")]
        page_size: u32,
    },
    /// 获取 B 站直播分区列表
    Categories,
    /// 查询 B 站热门直播间
    Hot {
        /// 子分区 ID（0 表示全部分区）
        #[arg(long, default_value = "0")]
        area_id: u32,
        /// 父分区 ID（0 表示全部父分区）
        #[arg(long, default_value = "0")]
        parent_area_id: u32,
        /// 页码
        #[arg(long, default_value = "1")]
        page: u32,
        /// 每页条数
        #[arg(long, default_value = "20")]
        page_size: u32,
    },
    /// 查询指定 UP 主或直播间的直播回放合集 / 近期录像
    Replay {
        /// UP 主 UID、B 站房间号或 `live.bilibili.com/<id>` 链接
        uid_or_room: String,
        /// 最大返回条数
        #[arg(long, default_value = "20")]
        limit: usize,
    },
    /// 查看当前登录账号自己的直播间状态
    MyRoom,
    /// 修改自己直播间的标题或分区（支持 --dry-run）
    UpdateRoom {
        /// 直播间 ID（留空则自动查询当前账号自己的直播间）
        #[arg(long)]
        room_id: Option<u64>,
        /// 新直播间标题
        #[arg(long)]
        title: Option<String>,
        /// 新分区 ID（可由 `biliup live categories` 获取）
        #[arg(long)]
        area_id: Option<u32>,
    },
    /// 开启自己直播间的直播（高风险写操作，需 --yes 或 --dry-run）
    Start {
        /// 开播分区 ID
        #[arg(long)]
        area_id: u32,
        /// 直播间 ID（留空则自动查询本人直播间）
        #[arg(long)]
        room_id: Option<u64>,
        /// 开播平台标识
        #[arg(long, default_value = "pc_link")]
        platform: String,
        /// 显示完整 RTMP 推流码（默认脱敏）
        #[arg(long)]
        show_stream_key: bool,
    },
    /// 停止自己直播间的直播（高风险写操作，需 --yes 或 --dry-run）
    Stop {
        /// 直播间 ID（留空则自动查询本人直播间）
        #[arg(long)]
        room_id: Option<u64>,
        /// 平台标识
        #[arg(long, default_value = "pc_link")]
        platform: String,
    },
}

pub async fn run(args: LiveArgs, ctx: &CreatorContext) -> AppResult<CommandOutput> {
    run_with_bases(args, ctx, DEFAULT_LIVE_API_BASE, DEFAULT_MAIN_API_BASE).await
}

pub(crate) async fn run_with_bases(
    args: LiveArgs,
    ctx: &CreatorContext,
    live_base: &str,
    main_base: &str,
) -> AppResult<CommandOutput> {
    let live_base = live_base.trim_end_matches('/');
    let main_base = main_base.trim_end_matches('/');

    match args.action {
        LiveAction::Info {
            room_id_or_url,
            probe_stream,
        } => {
            if let Some(room_id) = parse_bilibili_room_id(&room_id_or_url) {
                let client = build_live_http_client(ctx)?;
                let room_http = client
                    .get(format!("{live_base}/room/v1/Room/get_info"))
                    .query(&[("room_id", room_id.to_string())])
                    .send()
                    .await
                    .map_err(|e| AppError::Custom(format!("查询 B 站直播间信息失败: {e}")))?;
                let room_resp = decode_bili_live_json(room_http, "查询 B 站直播间信息").await?;
                let data = unwrap_bili_data(&room_resp, "Room/get_info")?;

                let uid = data.get("uid").and_then(Value::as_u64).unwrap_or(0);
                let mut uname = String::new();
                if uid > 0
                    && let Ok(r) = client
                        .get(format!("{live_base}/live_user/v1/Master/info"))
                        .query(&[("uid", uid.to_string())])
                        .send()
                        .await
                    && r.status().is_success()
                    && let Ok(master) = r.json::<Value>().await
                    && let Some(name) = master.pointer("/data/info/uname").and_then(Value::as_str)
                {
                    uname = name.to_string();
                }

                let live_status = data.get("live_status").and_then(Value::as_i64).unwrap_or(0);
                let is_live = live_status == 1;
                let real_room_id = data
                    .get("room_id")
                    .and_then(Value::as_u64)
                    .unwrap_or(room_id);
                let title = data
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let area_name = data
                    .get("area_name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let parent_area_name = data
                    .get("parent_area_name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let online = data.get("online").and_then(Value::as_u64).unwrap_or(0);
                let cover = data
                    .get("user_cover")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| data.get("keyframe").and_then(Value::as_str))
                    .unwrap_or_default();
                let live_time = data
                    .get("live_time")
                    .and_then(Value::as_str)
                    .unwrap_or_default();

                let mut stream_probe = Value::Null;
                if probe_stream && is_live {
                    let url = format!("https://live.bilibili.com/{real_room_id}");
                    if let Ok(probed) = probe_live_plugin(&url, ctx).await {
                        stream_probe = probed;
                    }
                }

                let out = json!({
                    "platform": "bilibili",
                    "room_id": real_room_id,
                    "short_id": data.get("short_id").and_then(Value::as_u64).unwrap_or(0),
                    "uid": uid,
                    "streamer_name": uname,
                    "url": format!("https://live.bilibili.com/{real_room_id}"),
                    "is_live": is_live,
                    "live_status": live_status,
                    "live_status_desc": describe_live_status(live_status),
                    "title": title,
                    "cover_url": cover,
                    "area_id": data.get("area_id").and_then(Value::as_u64).unwrap_or(0),
                    "area_name": area_name,
                    "parent_area_name": parent_area_name,
                    "online": online,
                    "live_time": live_time,
                    "stream_probe": stream_probe,
                });
                let human = format!(
                    "[B站直播] 房间 {} ({})\n状态: {} | 人气: {} | 分区: {}/{}\n标题: {}\n开播时间: {}",
                    real_room_id,
                    if uname.is_empty() {
                        format!("uid:{uid}")
                    } else {
                        uname
                    },
                    describe_live_status(live_status),
                    online,
                    parent_area_name,
                    area_name,
                    title,
                    live_time
                );
                Ok((out, human))
            } else {
                // 非 B 站链接：复用仓库内置全平台 LivePlugin 检测开播状态与流信息
                let probed = probe_live_plugin(&room_id_or_url, ctx).await?;
                let is_live = probed["is_live"].as_bool().unwrap_or(false);
                let platform = probed["platform"].as_str().unwrap_or("unknown");
                let title = probed["title"].as_str().unwrap_or("-");
                let human = format!(
                    "[{platform}] {}\n状态: {} | 标题: {}",
                    room_id_or_url,
                    if is_live { "直播中" } else { "未开播" },
                    title
                );
                Ok((probed, human))
            }
        }
        LiveAction::Following {
            online,
            page,
            page_size,
        } => {
            let bili = login_by_cookies(ctx.user_cookie.clone(), ctx.proxy.as_deref()).await?;
            let http = bili
                .client
                .get(format!("{live_base}/xlive/web-ucenter/user/following"))
                .query(&[
                    ("page", page.max(1).to_string()),
                    ("page_size", page_size.clamp(1, 50).to_string()),
                ])
                .send()
                .await
                .map_err(|e| AppError::Custom(format!("查询关注直播列表失败: {e}")))?;
            let resp = decode_bili_live_json(http, "查询关注直播列表").await?;
            let data = unwrap_bili_data(&resp, "user/following")?;
            let total = data.get("totalPage").and_then(Value::as_u64).unwrap_or(0);
            let live_count = data.get("live_count").and_then(Value::as_u64).unwrap_or(0);
            let mut items: Vec<Value> = data
                .get("list")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|row| {
                    let ls = row.get("live_status").and_then(Value::as_i64).unwrap_or(0);
                    json!({
                        "room_id": row.get("roomid").and_then(Value::as_u64).unwrap_or(0),
                        "uid": row.get("uid").and_then(Value::as_u64).unwrap_or(0),
                        "uname": row.get("uname").and_then(Value::as_str).unwrap_or_default(),
                        "title": row.get("title").and_then(Value::as_str).unwrap_or_default(),
                        "area_name": row.get("area_name_v2").and_then(Value::as_str).unwrap_or_default(),
                        "live_status": ls,
                        "is_live": ls == 1,
                        "cover_url": row.get("cover_from_user").and_then(Value::as_str).unwrap_or_default(),
                    })
                })
                .collect();
            if online {
                items.retain(|i| i["is_live"].as_bool() == Some(true));
            }
            let human = if items.is_empty() {
                if online {
                    "当前没有正在直播的关注主播".to_string()
                } else {
                    "暂无关注直播间".to_string()
                }
            } else {
                let mut lines = vec![format!("关注直播（在线 {live_count} 人，本页 {} 条）:", items.len())];
                for item in &items {
                    lines.push(format!(
                        "[{}] {} (房间 {}) | {} | {}",
                        if item["is_live"].as_bool() == Some(true) {
                            "开播"
                        } else {
                            "未播"
                        },
                        item["uname"].as_str().unwrap_or("-"),
                        item["room_id"],
                        item["area_name"].as_str().unwrap_or("-"),
                        item["title"].as_str().unwrap_or("-")
                    ));
                }
                lines.join("\n")
            };
            Ok((
                json!({
                    "items": items,
                    "live_count": live_count,
                    "page": page,
                    "total_pages": total,
                    "online_only": online,
                }),
                human,
            ))
        }
        LiveAction::Categories => {
            let client = build_live_http_client(ctx)?;
            let http = client
                .get(format!("{live_base}/room/v1/Area/getList"))
                .send()
                .await
                .map_err(|e| AppError::Custom(format!("获取直播分区失败: {e}")))?;
            let resp = decode_bili_live_json(http, "获取直播分区").await?;
            let data = unwrap_bili_data(&resp, "Area/getList")?;
            let mut areas = Vec::new();
            if let Some(parents) = data.as_array() {
                for parent in parents {
                    let pid = parent.get("id").and_then(Value::as_u64).unwrap_or(0);
                    let pname = parent.get("name").and_then(Value::as_str).unwrap_or_default();
                    if let Some(list) = parent.get("list").and_then(Value::as_array) {
                        for item in list {
                            let id = item
                                .get("id")
                                .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
                                .unwrap_or(0);
                            areas.push(json!({
                                "id": id,
                                "name": item.get("name").and_then(Value::as_str).unwrap_or_default(),
                                "parent_id": pid,
                                "parent_name": pname,
                            }));
                        }
                    }
                }
            }
            let mut lines = vec!["分区 ID | 子分区 | 父分区".to_string()];
            for a in &areas {
                lines.push(format!(
                    "{} | {} | {}",
                    a["id"],
                    a["name"].as_str().unwrap_or("-"),
                    a["parent_name"].as_str().unwrap_or("-")
                ));
            }
            Ok((json!({ "items": areas, "total": areas.len() }), lines.join("\n")))
        }
        LiveAction::Hot {
            area_id,
            parent_area_id,
            page,
            page_size,
        } => {
            let client = build_live_http_client(ctx)?;
            let http = client
                .get(format!("{live_base}/xlive/web-interface/v1/second/getList"))
                .query(&[
                    ("platform", "web".to_string()),
                    ("parent_area_id", parent_area_id.to_string()),
                    ("area_id", area_id.to_string()),
                    ("sort_type", "online".to_string()),
                    ("page", page.max(1).to_string()),
                ])
                .send()
                .await
                .map_err(|e| AppError::Custom(format!("获取热门直播失败: {e}")))?;
            let resp = decode_bili_live_json(http, "获取热门直播").await?;
            let data = unwrap_bili_data(&resp, "second/getList")?;
            let list: Vec<Value> = data
                .get("list")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .take(page_size.clamp(1, 50) as usize)
                .map(|r| {
                    json!({
                        "room_id": r.get("roomid").and_then(Value::as_u64).unwrap_or(0),
                        "uid": r.get("uid").and_then(Value::as_u64).unwrap_or(0),
                        "uname": r.get("uname").and_then(Value::as_str).unwrap_or_default(),
                        "title": r.get("title").and_then(Value::as_str).unwrap_or_default(),
                        "area_name": r.get("area_name").and_then(Value::as_str).unwrap_or_default(),
                        "online": r.get("online").and_then(Value::as_u64).unwrap_or(0),
                        "cover_url": r.get("cover").and_then(Value::as_str).unwrap_or_default(),
                    })
                })
                .collect();
            let mut lines = vec![format!("热门直播（共 {} 条）:", list.len())];
            for item in &list {
                lines.push(format!(
                    "{} | {} | 人气 {} | {} | {}",
                    item["room_id"],
                    item["uname"].as_str().unwrap_or("-"),
                    item["online"],
                    item["area_name"].as_str().unwrap_or("-"),
                    item["title"].as_str().unwrap_or("-")
                ));
            }
            Ok((
                json!({
                    "area_id": area_id,
                    "parent_area_id": parent_area_id,
                    "page": page,
                    "items": list,
                }),
                lines.join("\n"),
            ))
        }
        LiveAction::Replay { uid_or_room, limit } => {
            let client = build_live_http_client(ctx)?;
            let limit = limit.clamp(1, 100);
            let mut resolved_room_id = parse_bilibili_room_id(&uid_or_room);
            let mut resolved_uid: Option<u64> = None;

            if let Some(id) = resolved_room_id {
                // 先按 room_id 查 Room/get_info，若查到真实 uid 则同步填充；否则将纯数字视作 uid
                if let Ok(r) = client
                    .get(format!("{live_base}/room/v1/Room/get_info"))
                    .query(&[("room_id", id.to_string())])
                    .send()
                    .await
                    && r.status().is_success()
                    && let Ok(v) = r.json::<Value>().await
                    && v.get("code").and_then(Value::as_i64) == Some(0)
                {
                    resolved_room_id = v.pointer("/data/room_id").and_then(Value::as_u64).or(Some(id));
                    resolved_uid = v.pointer("/data/uid").and_then(Value::as_u64);
                } else {
                    resolved_uid = Some(id);
                    resolved_room_id = None;
                }
            }
            let Some(uid) = resolved_uid else {
                bail!(AppError::Custom(format!(
                    "[INVALID_ARGUMENT] 无法从 `{uid_or_room}` 解析有效的 UP 主 UID 或 B 站房间号"
                )));
            };

            let mut replays = Vec::new();
            // 1. 尝试 B 站直播回放录像接口
            if let Some(rid) = resolved_room_id
                && let Ok(r) = client
                    .get(format!("{live_base}/xlive/web-room/v1/record/getList"))
                    .query(&[("room_id", rid.to_string()), ("page", "1".to_string())])
                    .send()
                    .await
                && r.status().is_success()
                && let Ok(v) = r.json::<Value>().await
                && v.get("code").and_then(Value::as_i64) == Some(0)
                && let Some(list) = v.pointer("/data/list").and_then(Value::as_array)
            {
                for item in list.iter().take(limit) {
                    replays.push(json!({
                        "source": "live_record",
                        "rid": item.get("rid"),
                        "bvid": item.get("bvid"),
                        "title": item.get("title"),
                        "start_time": item.get("start_time"),
                        "end_time": item.get("end_time"),
                        "cover": item.get("cover"),
                    }));
                }
            }

            // 2. 同时拉取空间合集/系列（直播回放常存放于空间合集中）
            let mut collections = Vec::new();
            if let Ok(r) = client
                .get(format!(
                    "{main_base}/x/polymer/web-space/seasons_series_list"
                ))
                .query(&[
                    ("mid", uid.to_string()),
                    ("page_num", "1".to_string()),
                    ("page_size", limit.min(20).to_string()),
                ])
                .send()
                .await
                && r.status().is_success()
                && let Ok(v) = r.json::<Value>().await
                && v.get("code").and_then(Value::as_i64) == Some(0)
            {
                for list_path in [
                    "/data/items_lists/seasons_list",
                    "/data/items_lists/series_list",
                ] {
                    if let Some(arr) = v.pointer(list_path).and_then(Value::as_array) {
                        for item in arr {
                            let meta = &item["meta"];
                            collections.push(json!({
                                "name": meta["name"],
                                "description": meta["description"],
                                "total": meta["total"],
                                "season_id": meta["season_id"],
                                "series_id": meta["series_id"],
                                "recent_archives": item.get("archives").cloned().unwrap_or_else(|| json!([])),
                            }));
                        }
                    }
                }
            }

            let human = format!(
                "UID {uid}（房间 {}）回放查询：直接回放 {} 条，空间合集/系列 {} 个",
                resolved_room_id
                    .map(|r| r.to_string())
                    .unwrap_or_else(|| "-".into()),
                replays.len(),
                collections.len()
            );
            Ok((
                json!({
                    "uid": uid,
                    "room_id": resolved_room_id,
                    "replays": replays,
                    "collections": collections,
                }),
                human,
            ))
        }
        LiveAction::MyRoom => {
            let bili = login_by_cookies(ctx.user_cookie.clone(), ctx.proxy.as_deref()).await?;
            let (room_id, room_data) = fetch_own_room(&bili, live_base).await?;
            let live_status = room_data
                .get("live_status")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let title = room_data
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let area_name = room_data
                .get("area_name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let human = format!(
                "我的直播间: {room_id} | 状态: {} | 分区: {area_name}\n标题: {title}",
                describe_live_status(live_status)
            );
            Ok((
                json!({
                    "room_id": room_id,
                    "mid": bili.login_info.token_info.mid,
                    "live_status": live_status,
                    "live_status_desc": describe_live_status(live_status),
                    "title": title,
                    "area_id": room_data.get("area_id"),
                    "area_name": area_name,
                    "url": format!("https://live.bilibili.com/{room_id}"),
                }),
                human,
            ))
        }
        LiveAction::UpdateRoom {
            room_id,
            title,
            area_id,
        } => {
            if title.is_none() && area_id.is_none() {
                bail!(AppError::Custom(
                    "[INVALID_ARGUMENT] 请至少指定 --title 或 --area-id 之一".into()
                ));
            }
            let target_label = room_id
                .map(|r| r.to_string())
                .unwrap_or_else(|| "my-room".into());
            if let Some(out) = ctx.check_write_gate(
                "live.update-room",
                &target_label,
                false,
                json!({ "room_id": room_id, "title": title, "area_id": area_id }),
            )? {
                return Ok(out);
            }
            let bili = login_by_cookies(ctx.user_cookie.clone(), ctx.proxy.as_deref()).await?;
            let rid = match room_id {
                Some(r) => r,
                None => fetch_own_room(&bili, live_base).await?.0,
            };
            let csrf = extract_csrf(&bili)?;
            let mut form: Vec<(&str, String)> = vec![
                ("room_id", rid.to_string()),
                ("csrf", csrf.clone()),
                ("csrf_token", csrf),
            ];
            if let Some(ref t) = title {
                form.push(("title", t.clone()));
            }
            if let Some(a) = area_id {
                form.push(("area_id", a.to_string()));
            }
            let http = bili
                .client
                .post(format!("{live_base}/room/v1/Room/update"))
                .form(&form)
                .send()
                .await
                .map_err(|e| AppError::Custom(format!("修改直播间信息失败: {e}")))?;
            let resp = decode_bili_live_json(http, "修改直播间信息").await?;
            let data = unwrap_bili_data(&resp, "Room/update")?;
            Ok((
                json!({ "updated": true, "room_id": rid, "title": title, "area_id": area_id, "data": data }),
                format!("已更新直播间 {rid} 设置"),
            ))
        }
        LiveAction::Start {
            area_id,
            room_id,
            platform,
            show_stream_key,
        } => {
            let target_label = room_id
                .map(|r| r.to_string())
                .unwrap_or_else(|| "my-room".into());
            if let Some(out) = ctx.check_write_gate(
                "live.start",
                &target_label,
                true,
                json!({ "room_id": room_id, "area_id": area_id, "platform": platform }),
            )? {
                return Ok(out);
            }
            let bili = login_by_cookies(ctx.user_cookie.clone(), ctx.proxy.as_deref()).await?;
            let rid = match room_id {
                Some(r) => r,
                None => fetch_own_room(&bili, live_base).await?.0,
            };
            let csrf = extract_csrf(&bili)?;
            let http = bili
                .client
                .post(format!("{live_base}/room/v1/Room/startLive"))
                .form(&[
                    ("room_id", rid.to_string()),
                    ("platform", platform.clone()),
                    ("area_v2", area_id.to_string()),
                    ("csrf", csrf.clone()),
                    ("csrf_token", csrf),
                ])
                .send()
                .await
                .map_err(|e| AppError::Custom(format!("开播请求失败: {e}")))?;
            let resp = decode_bili_live_json(http, "开播请求").await?;
            let mut data = unwrap_bili_data(&resp, "Room/startLive")?;
            if !show_stream_key {
                mask_live_start_secrets(&mut data);
            }
            let rtmp_addr = data
                .pointer("/rtmp/addr")
                .and_then(Value::as_str)
                .unwrap_or("-");
            let rtmp_code = data
                .pointer("/rtmp/code")
                .and_then(Value::as_str)
                .unwrap_or("-");
            let human = format!(
                "直播间 {rid} 已开播 (分区 {area_id})\nRTMP 地址: {rtmp_addr}\n推流码: {rtmp_code}{}",
                if show_stream_key {
                    ""
                } else {
                    "（已脱敏，如需明文请追加 --show-stream-key）"
                }
            );
            Ok((
                json!({ "started": true, "room_id": rid, "area_id": area_id, "data": data }),
                human,
            ))
        }
        LiveAction::Stop { room_id, platform } => {
            let target_label = room_id
                .map(|r| r.to_string())
                .unwrap_or_else(|| "my-room".into());
            if let Some(out) = ctx.check_write_gate(
                "live.stop",
                &target_label,
                true,
                json!({ "room_id": room_id, "platform": platform }),
            )? {
                return Ok(out);
            }
            let bili = login_by_cookies(ctx.user_cookie.clone(), ctx.proxy.as_deref()).await?;
            let rid = match room_id {
                Some(r) => r,
                None => fetch_own_room(&bili, live_base).await?.0,
            };
            let csrf = extract_csrf(&bili)?;
            let http = bili
                .client
                .post(format!("{live_base}/room/v1/Room/stopLive"))
                .form(&[
                    ("room_id", rid.to_string()),
                    ("platform", platform.clone()),
                    ("csrf", csrf.clone()),
                    ("csrf_token", csrf),
                ])
                .send()
                .await
                .map_err(|e| AppError::Custom(format!("下播请求失败: {e}")))?;
            let resp = decode_bili_live_json(http, "下播请求").await?;
            let data = unwrap_bili_data(&resp, "Room/stopLive")?;
            Ok((
                json!({ "stopped": true, "room_id": rid, "data": data }),
                format!("直播间 {rid} 已下播"),
            ))
        }
    }
}

/// 从纯数字房间号或 `live.bilibili.com/<id>` URL 提取 B 站房间号。
pub fn parse_bilibili_room_id(input: &str) -> Option<u64> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().all(|c| c.is_ascii_digit()) {
        return trimmed.parse::<u64>().ok().filter(|&id| id > 0);
    }
    let parsed = Url::parse(trimmed).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host != "live.bilibili.com" && !host.ends_with(".live.bilibili.com") {
        return None;
    }
    let seg = parsed
        .path_segments()?
        .find(|s| !s.is_empty() && *s != "blanc" && *s != "h5")?;
    seg.parse::<u64>().ok().filter(|&id| id > 0)
}

async fn probe_live_plugin(url: &str, ctx: &CreatorContext) -> AppResult<Value> {
    let plugin = builtin_plugins()
        .into_iter()
        .find(|p| p.name() != "General" && p.matches(url))
        .or_else(|| builtin_plugins().into_iter().find(|p| p.matches(url)))
        .ok_or_else(|| {
            AppError::Custom(format!("[UNSUPPORTED_PLATFORM] 未找到支持该直播链接的插件: {url}"))
        })?;
    let client = build_stateless_client(HeaderMap::new(), ctx.proxy.as_deref())?;
    let mut credentials = LiveCredentials::default();
    if let Some(loaded) = load_user_cookie(Some(ctx.user_cookie.as_path()), url)
        && plugin.name() == "Bilibili"
    {
        credentials.bilibili_cookie = Some(loaded.header_value);
        if ctx.user_cookie.is_file() {
            credentials.bilibili_cookie_file = Some(ctx.user_cookie.clone());
        }
    }
    let req = LiveRequest {
        client: client.client,
        url: url.to_string(),
        name: url.to_string(),
        options: LiveOptions::default(),
        credentials,
    };
    let status = plugin
        .check_stream(req)
        .await
        .map_err(|e| AppError::Custom(format!("检测直播状态失败: {e}")))?;
    match status {
        LiveStatus::Live { stream } => Ok(json!({
            "platform": stream.platform,
            "plugin": plugin.name(),
            "url": url,
            "is_live": true,
            "title": stream.title,
            "streamer_name": stream.name,
            "cover_url": stream.live_cover_url,
            "avatar_url": stream.avatar_url,
            "downloader_hint": format!("{:?}", stream.downloader_hint),
            "stream_detected": !stream.raw_stream_url.is_empty(),
        })),
        LiveStatus::Offline => Ok(json!({
            "platform": plugin.name().to_ascii_lowercase(),
            "plugin": plugin.name(),
            "url": url,
            "is_live": false,
            "title": Value::Null,
        })),
    }
}

async fn fetch_own_room(bili: &BiliBili, live_base: &str) -> AppResult<(u64, Value)> {
    let info = bili.my_info().await.change_context(AppError::Unknown)?;
    let mid = info
        .pointer("/data/mid")
        .and_then(Value::as_u64)
        .unwrap_or(bili.login_info.token_info.mid);
    let old_http = bili
        .client
        .get(format!("{live_base}/room/v1/Room/getRoomInfoOld"))
        .query(&[("mid", mid.to_string())])
        .send()
        .await
        .map_err(|e| AppError::Custom(format!("获取本人直播间 ID 失败: {e}")))?;
    let old_resp = decode_bili_live_json(old_http, "获取本人直播间 ID").await?;
    let old_data = unwrap_bili_data(&old_resp, "Room/getRoomInfoOld")?;
    let room_id = old_data
        .get("roomid")
        .and_then(Value::as_u64)
        .filter(|&id| id > 0)
        .ok_or_else(|| AppError::Custom("[NOT_FOUND] 当前账号尚未开通 B 站直播间".into()))?;
    let detail_http = bili
        .client
        .get(format!("{live_base}/room/v1/Room/get_info"))
        .query(&[("room_id", room_id.to_string())])
        .send()
        .await
        .map_err(|e| AppError::Custom(format!("获取直播间详情失败: {e}")))?;
    let detail_resp = decode_bili_live_json(detail_http, "获取直播间详情").await?;
    let detail_data = unwrap_bili_data(&detail_resp, "Room/get_info")?;
    Ok((room_id, detail_data))
}

async fn decode_bili_live_json(resp: reqwest::Response, action_desc: &str) -> AppResult<Value> {
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        let snippet: String = body.trim().chars().take(200).collect();
        let tag = match status.as_u16() {
            401 => "[AUTH_REQUIRED]",
            403 => "[PERMISSION_DENIED]",
            404 => "[NOT_FOUND]",
            412 | 429 => "[RATE_LIMITED]",
            _ => "[UPSTREAM_ERROR]",
        };
        bail!(AppError::Custom(format!(
            "{tag} {action_desc} 返回 HTTP {}: {}",
            status.as_u16(),
            if snippet.is_empty() {
                status.canonical_reason().unwrap_or("Error").to_string()
            } else {
                snippet
            }
        )));
    }
    resp.json::<Value>()
        .await
        .map_err(|e| Report::new(AppError::Custom(format!("解析{action_desc}响应失败: {e}"))))
}

/// 掩码开播响应中的所有推流密钥字段（含 `rtmp`、`srt` 与 `protocols[*]` 中的 `code`/`new_link`）。
fn mask_live_start_secrets(data: &mut Value) {
    for ptr in ["/rtmp/code", "/rtmp/new_link", "/srt/code", "/srt/new_link"] {
        if let Some(val) = data.pointer_mut(ptr)
            && let Some(raw) = val.as_str()
        {
            *val = Value::String(mask_secret_str(raw));
        }
    }
    if let Some(protocols) = data.get_mut("protocols").and_then(Value::as_array_mut) {
        for proto in protocols {
            if let Some(obj) = proto.as_object_mut() {
                for key in ["code", "new_link"] {
                    if let Some(val) = obj.get_mut(key)
                        && let Some(raw) = val.as_str()
                    {
                        *val = Value::String(mask_secret_str(raw));
                    }
                }
            }
        }
    }
}

fn build_live_http_client(ctx: &CreatorContext) -> AppResult<reqwest::Client> {
    let mut headers = HeaderMap::new();
    headers.insert(USER_AGENT, HeaderValue::from_static(LIVE_UA));
    headers.insert(
        REFERER,
        HeaderValue::from_static("https://live.bilibili.com/"),
    );
    Ok(build_stateless_client(headers, ctx.proxy.as_deref())?.client)
}

fn unwrap_bili_data(resp: &Value, api_name: &str) -> AppResult<Value> {
    let code = resp.get("code").and_then(Value::as_i64).unwrap_or(-1);
    if code == 0 {
        return Ok(resp.get("data").cloned().unwrap_or(Value::Null));
    }
    let msg = resp
        .get("message")
        .or_else(|| resp.get("msg"))
        .and_then(Value::as_str)
        .unwrap_or("未知错误");
    let tag = match code {
        -101 | -111 => "[AUTH_EXPIRED]",
        -404 | 1 => "[NOT_FOUND]",
        -412 | -352 => "[RATE_LIMITED]",
        _ => "[UPSTREAM_ERROR]",
    };
    bail!(AppError::Custom(format!(
        "{tag} B 站直播接口 {api_name} 返回错误 (code={code}): {msg}"
    )));
}

fn extract_csrf(bili: &BiliBili) -> AppResult<String> {
    bili.login_info
        .cookie_info
        .get("cookies")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .find(|c| c.get("name").and_then(Value::as_str) == Some("bili_jct"))
                .and_then(|c| c.get("value").and_then(Value::as_str))
        })
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            Report::new(AppError::Custom(
                "[AUTH_REQUIRED] 登录凭据中缺少 bili_jct，请重新登录".into(),
            ))
        })
}

fn describe_live_status(status: i64) -> &'static str {
    match status {
        0 => "未开播",
        1 => "直播中",
        2 => "轮播中",
        _ => "未知",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: LiveArgs,
    }

    #[test]
    fn live_room_id_parser_and_clap_subcommands_work() {
        assert_eq!(parse_bilibili_room_id("21452505"), Some(21452505));
        assert_eq!(
            parse_bilibili_room_id("https://live.bilibili.com/21452505?from=search"),
            Some(21452505)
        );
        assert_eq!(
            parse_bilibili_room_id("https://live.bilibili.com/blanc/7777"),
            Some(7777)
        );
        assert_eq!(parse_bilibili_room_id("https://www.douyu.com/99999"), None);

        assert!(Wrapper::try_parse_from(["live", "info", "21452505"]).is_ok());
        assert!(Wrapper::try_parse_from(["live", "following", "--online"]).is_ok());
        assert!(Wrapper::try_parse_from(["live", "categories"]).is_ok());
        assert!(Wrapper::try_parse_from(["live", "hot", "--area-id", "235"]).is_ok());
        assert!(Wrapper::try_parse_from(["live", "replay", "123456"]).is_ok());
        assert!(Wrapper::try_parse_from(["live", "my-room"]).is_ok());
        assert!(Wrapper::try_parse_from(["live", "update-room", "--title", "新标题", "--area-id", "235"]).is_ok());
        assert!(Wrapper::try_parse_from(["live", "start", "--area-id", "235"]).is_ok());
        assert!(Wrapper::try_parse_from(["live", "stop"]).is_ok());
    }

    #[tokio::test]
    async fn live_info_and_categories_and_write_gates_work_with_mock_api() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let line = req.lines().next().unwrap_or("");
                    let body = if line.contains("/room/v1/Room/get_info") {
                        json!({
                            "code": 0,
                            "data": {
                                "room_id": 21452505,
                                "uid": 10086,
                                "live_status": 1,
                                "title": "Rust 直播写代码",
                                "area_id": 235,
                                "area_name": "知识",
                                "parent_area_name": "学习",
                                "online": 5432,
                                "user_cover": "https://i0.hdslb.com/cover.jpg",
                                "live_time": "2026-12-20 20:00:00"
                            }
                        })
                        .to_string()
                    } else if line.contains("/live_user/v1/Master/info") {
                        json!({"code": 0, "data": {"info": {"uname": "测试主播"}}}).to_string()
                    } else if line.contains("/room/v1/Area/getList") {
                        json!({
                            "code": 0,
                            "data": [{
                                "id": 11,
                                "name": "知识",
                                "list": [{"id": "235", "name": "科技"}]
                            }]
                        })
                        .to_string()
                    } else {
                        json!({"code": 0, "data": {}}).to_string()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let base = format!("http://{addr}");
        let mut ctx = CreatorContext::default();

        let (info, human) = run_with_bases(
            LiveArgs {
                action: LiveAction::Info {
                    room_id_or_url: "21452505".into(),
                    probe_stream: false,
                },
            },
            &ctx,
            &base,
            &base,
        )
        .await
        .unwrap();
        assert_eq!(info["is_live"], true);
        assert_eq!(info["streamer_name"], "测试主播");
        assert!(human.contains("Rust 直播写代码"));

        let (cats, _) = run_with_bases(
            LiveArgs {
                action: LiveAction::Categories,
            },
            &ctx,
            &base,
            &base,
        )
        .await
        .unwrap();
        assert_eq!(cats["total"], 1);
        assert_eq!(cats["items"][0]["id"], 235);

        // High-risk startLive blocked without --yes, allowed as dry-run preview
        assert!(
            run_with_bases(
                LiveArgs {
                    action: LiveAction::Start {
                        area_id: 235,
                        room_id: Some(21452505),
                        platform: "pc_link".into(),
                        show_stream_key: false,
                    }
                },
                &ctx,
                &base,
                &base,
            )
            .await
            .is_err()
        );

        ctx.dry_run = true;
        let (preview, _) = run_with_bases(
            LiveArgs {
                action: LiveAction::Start {
                    area_id: 235,
                    room_id: Some(21452505),
                    platform: "pc_link".into(),
                    show_stream_key: false,
                },
            },
            &ctx,
            &base,
            &base,
        )
        .await
        .unwrap();
        assert_eq!(preview["dry_run"], true);
        assert_eq!(preview["action"], "live.start");
    }

    #[tokio::test]
    async fn live_start_masks_all_stream_keys_and_http_412_surfaces_rate_limited() {
        let mut data = json!({
            "rtmp": {
                "addr": "rtmp://live-push.bilivideo.com/live-bvc/",
                "code": "?streamname=live_123456&key=super_secret_rtmp_key_999"
            },
            "srt": {
                "addr": "srt://live-push.bilivideo.com:4000",
                "code": "super_secret_srt_key_888"
            },
            "protocols": [
                {
                    "protocol": "rtmp",
                    "addr": "rtmp://live-push.bilivideo.com/live-bvc/",
                    "code": "proto_secret_code_777777",
                    "new_link": "rtmp://push.example/live?key=proto_new_link_secret_666"
                }
            ]
        });
        mask_live_start_secrets(&mut data);
        let serialized = data.to_string();
        for secret in [
            "super_secret_rtmp_key_999",
            "super_secret_srt_key_888",
            "proto_secret_code_777777",
            "proto_new_link_secret_666",
        ] {
            assert!(!serialized.contains(secret), "secret leaked: {secret}");
        }

        // HTTP 412 HTML response surfaces [RATE_LIMITED] HTTP 412 rather than JSON parse failure.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf).await;
                let body = "<html><body>412 Precondition Failed</body></html>";
                let resp = format!(
                    "HTTP/1.1 412 Precondition Failed\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });
        let base = format!("http://{addr}");
        let ctx = CreatorContext::default();
        let err = run_with_bases(
            LiveArgs {
                action: LiveAction::Categories,
            },
            &ctx,
            &base,
            &base,
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("RATE_LIMITED") && msg.contains("HTTP 412"), "got: {msg}");
    }
}
