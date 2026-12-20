//! `biliup node join <票据> / leave / status`：在 biliup 服务的工作目录下执行，读写 `data/node.json`。

use crate::agent::{AgentError, AgentResult, GlobalAgentFlags};
#[cfg(feature = "fleet-net")]
use crate::agent::{WriteActionSpec, WriteGateOutcome, check_write_gate};
use crate::cli::NodeAction;
use crate::server::errors::AppResult;
#[cfg(feature = "fleet-net")]
use crate::server::fleet::{FLEET_DB, NODE_FILE, node};
use serde_json::Value;
#[cfg(feature = "fleet-net")]
use serde_json::json;
use std::path::Path;

pub async fn run(action: NodeAction) -> AppResult<()> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let flags = GlobalAgentFlags::default();
    let (_, human) = run_structured(action, &cwd, &flags)
        .await
        .map_err(AgentError::into_app_report)?;
    if !human.is_empty() {
        println!("{human}");
    }
    Ok(())
}

#[cfg(feature = "fleet-net")]
pub async fn run_structured(
    action: NodeAction,
    work_dir: &Path,
    flags: &GlobalAgentFlags,
) -> AgentResult<(Value, String)> {
    let node_file = work_dir.join(NODE_FILE);
    let fleet_db = work_dir.join(FLEET_DB);
    match action {
        NodeAction::Join {
            ticket,
            allow_hooks,
        } => {
            let spec = WriteActionSpec::new("node.join", NODE_FILE)
                .with_params(json!({ "allow_hooks": allow_hooks }))
                .with_effect(format!(
                    "Joins Fleet controller and writes private credentials to {NODE_FILE}"
                ))
                .high_risk(true);
            if let WriteGateOutcome::DryRun(preview) = check_write_gate(flags, &spec)? {
                return Ok((preview.to_value(), preview.render_human()));
            }
            if fleet_db.exists() {
                return Err(AgentError::conflict(format!(
                    "当前目录下有 {FLEET_DB}，这台机器是控制面，不能再作为节点加入"
                )));
            }
            let file = node::join(&ticket, allow_hooks, &node_file)
                .await
                .map_err(AgentError::from)?;
            let mut lines = vec![
                format!(
                    "已加入控制面，节点 id {}，凭据写在 {NODE_FILE}（请妥善保管，不要外传）。",
                    file.node_id
                ),
                "启动（或重启）biliup server 后开始向控制面上报状态；已经在运行的实例需要重启一次。"
                    .to_string(),
            ];
            if allow_hooks {
                lines.push("已允许控制面下发的房间使用钩子。".to_string());
            }
            let data = json!({
                "joined": true,
                "node_id": file.node_id,
                "allow_hooks": allow_hooks,
                "node_file": NODE_FILE,
            });
            Ok((data, lines.join("\n")))
        }
        NodeAction::Leave => {
            let spec = WriteActionSpec::new("node.leave", NODE_FILE)
                .with_effect(format!(
                    "Notifies Fleet controller to detach this node and removes {NODE_FILE}"
                ))
                .high_risk(true);
            if let WriteGateOutcome::DryRun(preview) = check_write_gate(flags, &spec)? {
                return Ok((preview.to_value(), preview.render_human()));
            }
            if !node_file.exists() {
                let msg = format!("这台机器没有加入任何控制面（{NODE_FILE} 不存在）。");
                return Ok((
                    json!({ "left": false, "joined": false, "notified_controller": false }),
                    msg,
                ));
            }
            let notified = node::leave(&node_file).await.map_err(AgentError::from)?;
            let mut lines = Vec::new();
            if notified {
                lines.push(format!("已通知控制面移除本节点，并删除了 {NODE_FILE}。"));
            } else {
                lines.push(format!(
                    "控制面不可达，只删除了本地凭据 {NODE_FILE}；请在控制面「节点」页手动移除这台节点。"
                ));
            }
            lines.push("正在运行的 biliup server 会在断线后停止上报，重启后即为单机模式。".to_string());
            Ok((
                json!({ "left": true, "notified_controller": notified }),
                lines.join("\n"),
            ))
        }
        NodeAction::Status => match node::status(&node_file).map_err(AgentError::from)? {
            None => Ok((
                json!({ "joined": false, "status": null }),
                format!("这台机器没有加入任何控制面（{NODE_FILE} 不存在）。"),
            )),
            Some(status) => {
                let val = serde_json::to_value(&status).map_err(AgentError::from)?;
                let human = serde_json::to_string_pretty(&status).unwrap_or_default();
                Ok((json!({ "joined": true, "status": val }), human))
            }
        },
    }
}

#[cfg(not(feature = "fleet-net"))]
pub async fn run_structured(
    _action: NodeAction,
    _work_dir: &Path,
    _flags: &GlobalAgentFlags,
) -> AgentResult<(Value, String)> {
    Err(AgentError::unsupported_platform(
        "当前构建未启用多机 Fleet 网络功能（fleet-net）",
    ))
}
