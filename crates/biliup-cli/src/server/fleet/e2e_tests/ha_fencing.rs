//! 一主一备部分网络分区（P2P 中断但主备均可连通直播源与 B 站）下的离线租约自锁与重连对账端到端回归测试。

use super::*;
use crate::server::common::upload::process_with_upload;
use crate::server::core::downloader::SegmentInfo;
use crate::server::fleet::ha::agent::{NodeHa, state_path as ha_state_path};
use crate::server::fleet::ha::pairing::{Designate, Pairing};
use crate::server::fleet::ha::params::{HaMode, HaParams};
use crate::server::fleet::ha::primary::Primary;
use crate::server::fleet::ha::standby::State as StandbyState;
use crate::server::fleet::ha::store::{self as ha_store, PrimaryState, Uploader};
use crate::server::fleet::ha::upload::double::{self, Double};
use crate::server::fleet::ha::wire::{HaAssignment, HaMessage};
use crate::server::fleet::ha::{self, Link, Unit, UnitOutput};
use crate::server::fleet::protocol::{ControllerMessage, DesiredState, NodeMessage};
use crate::server::fleet::reconcile::{self, Reconciler};
use crate::server::infrastructure::context::Context;
use futures::StreamExt;
use serde_json::json;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc;

fn make_segment(dir: &Path, name: &str, size: usize) -> SegmentInfo {
    let path = dir.join(name);
    std::fs::write(&path, vec![7u8; size]).unwrap();
    SegmentInfo::new(path, None, None, 0)
}

fn make_context(
    services: &ServiceRegister,
    worker: Arc<crate::server::infrastructure::context::Worker>,
    url: &str,
    started_at: i64,
) -> Context {
    let date = chrono::DateTime::from_timestamp_millis(started_at).unwrap();
    let stream = serde_json::from_value(json!({
        "name": "n",
        "url": url,
        "title": "分区防双投测试直播",
        "date": date.to_rfc3339(),
        "live_cover_url": "",
        "raw_stream_url": "http://127.0.0.1:9/x.flv",
        "platform": "stuck",
        "stream_headers": {},
        "suffix": "flv",
        "danmaku": null,
        "downloader_hint": "StreamGears",
        "runtime_options": null,
    }))
    .unwrap();
    Context::new(1, worker, services.pool.clone(), stream)
}

fn submitted_bvids(double: &Double) -> Vec<String> {
    double
        .entries()
        .into_iter()
        .filter(|entry| entry["op"] == "submit" && entry["ok"] == true)
        .filter_map(|entry| entry["bvid"].as_str().map(str::to_owned))
        .collect()
}

/// 接入一条可人为切断的双向 P2P 会话管道：连通时转发主备 `HaMessage`，切断时丢弃帧。
fn bridge_p2p(
    primary: Arc<Primary>,
    standby: Arc<crate::server::fleet::ha::agent::Standby>,
    severed: Arc<AtomicBool>,
) -> (Link, Link, Vec<tokio::task::JoinHandle<()>>) {
    let (p_tx, mut p_rx) = mpsc::unbounded_channel::<ControllerMessage>();
    let (s_tx, mut s_rx) = mpsc::unbounded_channel::<NodeMessage>();
    let flag_p = severed.clone();
    let standby_rx = standby.clone();
    let to_standby = tokio::spawn(async move {
        while let Some(frame) = p_rx.recv().await {
            if flag_p.load(Ordering::Acquire) {
                continue;
            }
            if let ControllerMessage::Ha(msg) = frame {
                standby_rx.primary_message(msg);
            }
        }
    });
    let flag_s = severed;
    let primary_rx = primary;
    let to_primary = tokio::spawn(async move {
        while let Some(frame) = s_rx.recv().await {
            if flag_s.load(Ordering::Acquire) {
                continue;
            }
            if let NodeMessage::Ha(msg) = frame {
                primary_rx.standby_message(msg);
            }
        }
    });
    (
        Link::Controller(p_tx),
        Link::Node(s_tx),
        vec![to_standby, to_primary],
    )
}

/// (a) & (b)：在模式 1（DualRecord）与模式 2（Takeover）下模拟主备 P2P 网络分区持续超过
/// `offline_grace + standby_upload_delay`（双端均能正常访问直播源与 B 站替身）：
/// - 分区期间最多只产生 **1 份** B 站投稿（备机兜底投出，主机在最终提交前自锁挂起）；
/// - P2P 恢复重连后，备机经 `StandbyReport` 上报已代投，主机自动抑制重复提交并保留本地录像。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn partial_p2p_partition_past_grace_and_delay_submits_once_in_both_modes() {
    let _role = ha::test_guard().await;
    const ROOM: i64 = 7;
    const URL: &str = "https://stuck.example/partition-room";

    for mode in [HaMode::DualRecord, HaMode::Takeover] {
        let dir = tempfile::tempdir().unwrap();
        let control = dir.path().join("control");
        std::fs::create_dir_all(&control).unwrap();
        let double = Arc::new(Double::new(
            dir.path().join("double.jsonl"),
            control,
            0,
            "HA",
        ));
        double::install(Some(double.clone()));

        let params = HaParams {
            offline_grace: 1,
            standby_upload_delay: 2,
            progress_interval: 1,
            upload_stall_timeout: 60,
            upload_start_timeout: 60,
            manual_timeout: 120,
            delete_standby_copy: false,
        };

        // 1. 启动真实主机 Primary（含 SQLite ha_sessions 与周期 tick_loop）
        let primary_dir = dir.path().join("primary");
        let primary_services = node_services(&primary_dir).await;
        let p_tpl = local_template(&primary_services, "主备模板").await;
        let p_row = local_streamer(
            &primary_services,
            json!({
                "url": URL,
                "remark": "分区测试房",
                "upload_streamers_id": p_tpl,
                "postprocessor": ["rm"],
            }),
        )
        .await;
        let p_worker = primary_services
            .managers
            .get_room_by_id(p_row)
            .await
            .unwrap();
        let fleet_pool = ConnectionManager::new_pool_with(
            primary_dir.join("fleet.sqlite3").to_str().unwrap(),
            &FLEET_MIGRATOR,
        )
        .await
        .unwrap();
        let primary = Primary::start(
            fleet_pool.clone(),
            primary_services.clone(),
            mode,
            params,
            10 * 60_000,
        )
        .await
        .unwrap();
        primary.set_rooms(HashMap::from([(URL.to_string(), ROOM)]));

        // 2. 启动真实备机 NodeHa / Standby（含 ha-state.json 与周期 tick_loop）
        let standby_dir = dir.path().join("standby");
        let standby_services = node_services(&standby_dir).await;
        let node_file = standby_dir.join("node.json");
        let mut reconciler = Reconciler::resume(
            reconcile::state_path(&node_file),
            "ctrl-ep",
            "127.0.0.1".into(),
            false,
            false,
            standby_services.clone(),
            ManagedHandle::default(),
        )
        .await;
        let desired: DesiredState = serde_json::from_value(json!({
            "version": 1,
            "rooms": [{ "id": ROOM, "epoch": 1, "template_id": 1, "url": URL, "remark": "分区测试房" }],
            "templates": [{ "id": 1, "template_name": "主备模板", "title": "{title}", "tags": ["ha"] }],
        }))
        .unwrap();
        assert!(reconciler.apply(desired).await.failed.is_empty());
        let mut node_ha = NodeHa::resume(
            &node_file,
            "ctrl-ep",
            false,
            standby_services.clone(),
            reconciler.state(),
        )
        .await;
        let assignment = HaAssignment {
            mode,
            params,
            primary: 1,
            rooms: vec![ROOM],
            leader: ha::sync::Side::Controller,
        };
        let (dummy_tx, _dummy_rx) = mpsc::unbounded_channel();
        let initial_report = node_ha
            .assign(Some(assignment.clone()), &[], &Link::Node(dummy_tx))
            .await
            .expect("首次配对产生 StandbyReport");
        node_ha.set_rooms(reconciler.state());
        let standby = ha::standby().expect("备机角色已激活");
        standby.clone().link_down();

        // 建立主备 P2P 连接并完成首轮对账
        let severed = Arc::new(AtomicBool::new(false));
        let (p_link, s_link, mut pumps) =
            bridge_p2p(primary.clone(), standby.clone(), severed.clone());
        primary.connected(p_link);
        let up_report = standby.clone().link_up(s_link);
        let _ = initial_report;
        assert!(matches!(up_report, HaMessage::StandbyReport { .. }));
        primary.standby_message(up_report);
        assert!(primary.reported(), "mode={mode}: 首轮对账完成");

        // 3. 切断主备之间的 P2P 连接（部分网络分区），等待超过 offline_grace（1s）
        severed.store(true, Ordering::Release);
        primary.disconnected();
        standby.clone().link_down();
        for pump in pumps.drain(..) {
            pump.abort();
        }
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert_eq!(
            standby.hold(URL),
            None,
            "mode={mode}: 超过 offline_grace 后备机放开录制"
        );

        // 4. 直播开播并下播：主备各自录下完整分段，双方都能访问 B 站上传替身
        let started_at = now_ms();
        let s_worker = standby_services
            .managers
            .get_rooms()
            .await
            .into_iter()
            .find(|w| w.live_streamer.url == URL)
            .unwrap();
        let p_ctx = make_context(&primary_services, p_worker, URL, started_at);
        let s_ctx = make_context(&standby_services, s_worker, URL, started_at + 200);
        let p_unit = Unit {
            url: URL.to_string(),
            started_at,
            session: p_ctx.id(),
        };
        let s_unit = Unit {
            url: URL.to_string(),
            started_at: started_at + 200,
            session: s_ctx.id(),
        };
        let p_rec = primary_dir.join("rec");
        let s_rec = standby_dir.join("rec");
        std::fs::create_dir_all(&p_rec).unwrap();
        std::fs::create_dir_all(&s_rec).unwrap();
        let p_seg = make_segment(&p_rec, "primary-seg.flv", 4096);
        let s_seg = make_segment(&s_rec, "standby-seg.flv", 4096);

        primary.unit_started(&p_unit);
        standby.clone().unit_started(&s_unit, &s_ctx);
        primary.unit_ended(&p_unit, UnitOutput { seen: 1, sent: 1 });

        let p_plan = primary.plan(&p_unit).expect("主机配对投稿计划");
        let p_upload_cfg = p_ctx.upload_config().clone().unwrap();
        let p_task = tokio::spawn(async move {
            p_plan
                .run(futures::stream::iter(vec![p_seg]), &p_ctx, &p_upload_cfg)
                .await
        });

        let s_plan = standby.clone().plan(&s_unit).expect("备机收集计划");
        let s_upload_cfg = s_ctx.upload_config().clone().unwrap();
        s_plan
            .run(futures::stream::iter(vec![s_seg]), &s_ctx, &s_upload_cfg)
            .await
            .unwrap();
        standby
            .clone()
            .unit_ended(&s_unit, UnitOutput { seen: 1, sent: 1 });

        // 5. 等待超过 offline_grace + standby_upload_delay：备机兜底提交成功，主机挂起不盲投
        eventually(
            "standby finishes backup upload during partition",
            Duration::from_secs(15),
            || {
                let (standby, node_file) = (standby.clone(), node_file.clone());
                async move {
                    let saved = ha::agent::load(&ha_state_path(&node_file));
                    saved.is_some_and(|st| {
                        st.sessions
                            .first()
                            .is_some_and(|s| s.state == StandbyState::Uploaded)
                    }) && standby.view()["sessions"][0]["state"] == "uploaded"
                }
            },
        )
        .await;
        // 分区继续保持一段时间，确认主机绝不会双投
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(
            submitted_bvids(&double),
            ["BVHA0001"],
            "mode={mode}: 分区期间最多只能产生一份 B 站稿件"
        );
        assert!(
            !p_task.is_finished(),
            "mode={mode}: 主机在失联未对账前必须挂起最终提交"
        );
        assert!(
            p_rec.join("primary-seg.flv").exists(),
            "mode={mode}: 挂起期间主机本地录像保留"
        );

        // 6. P2P 恢复重连：备机发送 StandbyReport，主机识别备机已投成并抑制重复提交
        severed.store(false, Ordering::Release);
        let (p_link2, s_link2, pumps2) =
            bridge_p2p(primary.clone(), standby.clone(), severed.clone());
        primary.connected(p_link2);
        let reconnect_report = standby.clone().link_up(s_link2);
        primary.standby_message(reconnect_report);

        tokio::time::timeout(Duration::from_secs(10), p_task)
            .await
            .expect("重连对账后主机挂起任务立即收尾")
            .unwrap()
            .unwrap();
        primary.flush().await;

        assert_eq!(
            submitted_bvids(&double),
            ["BVHA0001"],
            "mode={mode}: 重连对账后主机抑制重复提交，总提交数仍为 1"
        );
        assert!(
            p_rec.join("primary-seg.flv").exists(),
            "mode={mode}: 被围栏抑制的主机分段不跑删除后处理"
        );
        let p_key = ha::key::primary_key(ROOM, started_at);
        let stored = ha_store::session(&fleet_pool, &p_key)
            .await
            .unwrap()
            .expect("ha_sessions 记录存在");
        assert_eq!(stored.primary_state, PrimaryState::HandedOver);
        assert_eq!(stored.uploader, Some(Uploader::Standby));
        assert_eq!(stored.bvid.as_deref(), Some("BVHA0001"));

        for pump in pumps2 {
            pump.abort();
        }
        node_ha.shutdown().await;
        primary.stop_and_close().await;
        ha::set_role(None);
        double::install(None);
    }
}

/// (c)：经真实 QUIC（`Controller` + `EmbeddedRelay` + `Pairing` + `NodeAgent`）验证：
/// - 备机真正崩溃下线后：主机本地非配对独立房间照常立即投稿，绝不阻塞；
/// - 配对房间在备机离线超过 `offline_grace + standby_upload_delay` 期间挂起最终提交；
/// - 备机重启重连上报 `StandbyReport`（备机未提交该场次）后，主机立即放行并完成唯一一次提交！
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn standby_crash_and_quic_reconnect_allows_primary_submit_while_unpaired_never_blocks() {
    let _role = ha::test_guard().await;
    let dir = tempfile::tempdir().unwrap();
    let control = dir.path().join("control");
    std::fs::create_dir_all(&control).unwrap();
    let double = Arc::new(Double::new(
        dir.path().join("double.jsonl"),
        control,
        0,
        "Q",
    ));
    double::install(Some(double.clone()));

    let (controller, relay_url, pool) = start_controller(dir.path()).await;
    let fx = LocalFixture::new(dir.path()).await;
    let pairing = Arc::new(Pairing::new(fx.services.clone(), dir.path()));
    controller.attach_ha(pairing.clone());
    let local = fx.attach(&controller).await;
    controller.attach_local(local.clone());
    pairing.resume(&controller, local.node_id()).await;
    let primary_node = local.enable(&controller, false).await.unwrap().unwrap();
    wait_for_node(&controller, primary_node, true, Duration::from_secs(30)).await;

    // 控制面本机上的独立非配对房间（不加入 Fleet / HA）
    let unpaired_url = "https://stuck.example/local-only";
    let local_tpl = local_template(&fx.services, "本地独立模板").await;
    let unpaired_id = local_streamer(
        &fx.services,
        json!({
            "url": unpaired_url,
            "remark": "独立非配对房",
            "upload_streamers_id": local_tpl,
            "postprocessor": ["rm"],
        }),
    )
    .await;

    // 启动真实备机节点代理
    let s_root = dir.path().join("standby");
    let node_file = s_root.join("data/node.json");
    let joined = node::join(
        &ticket_for(&controller, &pool, &relay_url).await,
        false,
        &node_file,
    )
    .await
    .unwrap();
    let standby_id = joined.node_id;
    let s_services = node_services(&s_root).await;
    let s_managed = ManagedHandle::default();
    let s_agent = start_standby(&node_file, &s_services, &s_managed).await;
    wait_for_node(&controller, standby_id, true, Duration::from_secs(30)).await;

    let fleet_tpl = controller
        .create_template(
            serde_json::from_value(json!({ "template_name": "ha-tpl", "title": "{title}" }))
                .unwrap(),
        )
        .await
        .unwrap();
    let paired_url = "https://stuck.example/paired-crash";
    let paired_room = controller
        .create_room(
            serde_json::from_value(json!({
                "url": paired_url,
                "remark": "配对崩溃恢复房",
                "template_id": fleet_tpl.id,
                "node_id": primary_node,
                "postprocessor": ["rm"],
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    eventually(
        "paired room lands on local primary",
        Duration::from_secs(20),
        || {
            let services = fx.services.clone();
            async move { row_by_url(&services, paired_url).await.is_some() }
        },
    )
    .await;

    let designate: Designate = serde_json::from_value(json!({
        "standby": standby_id,
        "mode": 1,
        "params": {
            "offline_grace": 1,
            "standby_upload_delay": 2,
            "progress_interval": 1,
            "upload_stall_timeout": 60,
            "upload_start_timeout": 60,
            "manual_timeout": 120
        },
        "adopt": { "streamers": [], "templates": [] }
    }))
    .unwrap();
    pairing
        .designate(&controller, designate)
        .await
        .unwrap()
        .unwrap();
    eventually(
        "standby linked and reported",
        Duration::from_secs(20),
        || {
            let (pairing, controller) = (pairing.clone(), controller.clone());
            async move {
                let view = pairing.view(&controller).await.unwrap();
                view["standby"]["linked"] == true && view["standby"]["reported"] == true
            }
        },
    )
    .await;
    let primary_handle = pairing.primary_for_test().expect("控制面主机实例在位");

    // 模拟备机进程真正崩溃退出，等待控制面及 HA 主机都观察到备机离线
    s_agent.shutdown().await;
    wait_for_node(&controller, standby_id, false, Duration::from_secs(20)).await;
    eventually(
        "primary observes standby offline",
        Duration::from_secs(10),
        || {
            let primary_handle = primary_handle.clone();
            async move { !primary_handle.linked() }
        },
    )
    .await;
    // 同进程内备机关闭时清空了全局钩子 ROLE，这里恢复为控制面的 Primary 实例
    ha::set_role(Some(ha::Role::Primary(primary_handle.clone())));
    tokio::time::sleep(Duration::from_millis(1200)).await;

    let rec_dir = dir.path().join("rec");
    std::fs::create_dir_all(&rec_dir).unwrap();

    // 1) 验证非配对独立房间：备机崩溃离线期间完全不阻塞开录与投稿计划分派
    assert_eq!(
        ha::hold_recording(unpaired_url),
        None,
        "非配对房间开录绝不阻塞"
    );
    let unpaired_worker = fx
        .services
        .managers
        .get_room_by_id(unpaired_id)
        .await
        .unwrap();
    let unpaired_ctx = make_context(
        &fx.services,
        unpaired_worker,
        unpaired_url,
        now_ms() - 5_000,
    );
    ha::unit_started(&unpaired_ctx);
    ha::unit_ended(&unpaired_ctx, UnitOutput { seen: 1, sent: 1 });
    let unpaired_plan =
        tokio::time::timeout(Duration::from_millis(500), ha::upload_plan(&unpaired_ctx))
            .await
            .expect("非配对房间绝不能因备机离线而挂起");
    assert!(
        unpaired_plan.is_none(),
        "非配对独立房间直接走本地普通投稿链路，不受 HA 自锁拦截"
    );

    // 2) 验证配对房间：备机崩溃未恢复前（哪怕超过 offline_grace + standby_upload_delay），主机传完分段后挂起等待对账
    let paired_local_id = row_by_url(&fx.services, paired_url).await.unwrap().id;
    let paired_worker = fx
        .services
        .managers
        .get_room_by_id(paired_local_id)
        .await
        .unwrap();
    let paired_start = now_ms();
    let paired_ctx = make_context(
        &fx.services,
        paired_worker.clone(),
        paired_url,
        paired_start,
    );
    ha::unit_started(&paired_ctx);
    let (p_tx, p_rx) = async_channel::unbounded();
    p_tx.send(make_segment(&rec_dir, "paired.flv", 4096))
        .await
        .unwrap();
    drop(p_tx);
    ha::unit_ended(&paired_ctx, UnitOutput { seen: 1, sent: 1 });
    let paired_cfg = paired_ctx.upload_config().clone().unwrap();
    let paired_upload = tokio::spawn(async move {
        process_with_upload(p_rx.inspect(|_| {}), &paired_ctx, &paired_cfg).await
    });

    eventually(
        "primary uploads segment before holding submit",
        Duration::from_secs(10),
        || {
            let double = double.clone();
            async move {
                double
                    .entries()
                    .iter()
                    .any(|e| e["op"] == "upload" && e["file"] == "paired.flv")
            }
        },
    )
    .await;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(
        submitted_bvids(&double).is_empty(),
        "备机未重连对账前主机挂起配对房间的最终提交"
    );
    assert!(!paired_upload.is_finished());

    // 3) 备机崩溃恢复重启并经 QUIC 重连上报 StandbyReport（备机未录未投）：主机立即完成提交 BVQ0001
    let s_agent = start_standby(&node_file, &s_services, &s_managed).await;
    tokio::time::timeout(Duration::from_secs(30), paired_upload)
        .await
        .expect("备机重连上报后主机应立即完成挂起的投稿")
        .unwrap()
        .unwrap();
    primary_handle.flush().await;

    assert_eq!(submitted_bvids(&double), ["BVQ0001"]);
    assert!(!rec_dir.join("paired.flv").exists(), "提交成功后执行后处理");
    let p_key = ha::key::primary_key(paired_room.id, paired_start);
    let stored = ha_store::session(controller.pool(), &p_key)
        .await
        .unwrap()
        .expect("配对场次已落库");
    assert_eq!(stored.primary_state, PrimaryState::Uploaded);
    assert_eq!(stored.uploader, Some(Uploader::Primary));
    assert_eq!(stored.bvid.as_deref(), Some("BVQ0001"));

    // 4) 备机再次下线且永久失联，操作员主动解除配对（dissolve）：挂起中的在投场次立即释放提交 BVQ0002，绝不卡死
    s_agent.shutdown().await;
    wait_for_node(&controller, standby_id, false, Duration::from_secs(20)).await;
    eventually(
        "primary observes second standby disconnect",
        Duration::from_secs(10),
        || {
            let primary_handle = primary_handle.clone();
            async move { !primary_handle.linked() }
        },
    )
    .await;
    ha::set_role(Some(ha::Role::Primary(primary_handle.clone())));

    let paired_start_2 = paired_start + 10 * 60_000;
    let paired_ctx_2 = make_context(&fx.services, paired_worker, paired_url, paired_start_2);
    ha::unit_started(&paired_ctx_2);
    let (d_tx, d_rx) = async_channel::unbounded();
    d_tx.send(make_segment(&rec_dir, "paired2.flv", 4096))
        .await
        .unwrap();
    drop(d_tx);
    ha::unit_ended(&paired_ctx_2, UnitOutput { seen: 1, sent: 1 });
    let paired_cfg_2 = paired_ctx_2.upload_config().clone().unwrap();
    let dissolve_upload = tokio::spawn(async move {
        process_with_upload(d_rx.inspect(|_| {}), &paired_ctx_2, &paired_cfg_2).await
    });
    eventually(
        "second session uploads segment before holding submit",
        Duration::from_secs(10),
        || {
            let double = double.clone();
            async move {
                double
                    .entries()
                    .iter()
                    .any(|e| e["op"] == "upload" && e["file"] == "paired2.flv")
            }
        },
    )
    .await;
    assert!(!dissolve_upload.is_finished());
    assert!(pairing.dissolve(&controller).await.unwrap());
    tokio::time::timeout(Duration::from_secs(10), dissolve_upload)
        .await
        .expect("解除配对后挂起的投稿应立即放行完成")
        .unwrap()
        .unwrap();
    assert_eq!(submitted_bvids(&double), ["BVQ0001", "BVQ0002"]);

    pairing.shutdown();
    local.shutdown().await;
    controller.shutdown().await;
    ha::set_role(None);
    double::install(None);
}
