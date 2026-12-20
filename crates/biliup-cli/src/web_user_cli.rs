//! `biliup user list` / `biliup user reset-password <用户名>`：忘记密码时的找回途径（#1717 取舍 6）。

use crate::agent::{
    AgentError, AgentResult, GlobalAgentFlags, WriteActionSpec, WriteGateOutcome, check_write_gate,
};
use crate::cli::UserAction;
use crate::server::errors::{AppError, AppResult};
use crate::server::infrastructure::connection_pool::ConnectionManager;
use crate::server::infrastructure::users::{Backend, UpdateUserError, validate_new_password};
use error_stack::{Report, ResultExt, bail};
use serde_json::{Value, json};
use std::io::{BufRead, IsTerminal};
use std::path::Path;

const DATABASE: &str = "data/data.sqlite3";

pub async fn run(action: UserAction) -> AppResult<()> {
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

/// Unified structured WebUI admin handler returning `(json_data, human_text)`.
pub async fn run_structured(
    action: UserAction,
    work_dir: &Path,
    flags: &GlobalAgentFlags,
) -> AgentResult<(Value, String)> {
    let db_path = work_dir.join(DATABASE);
    match action {
        UserAction::List => {
            if !db_path.is_file() {
                return Err(AgentError::not_found(format!(
                    "当前目录下没有 {}；请在 biliup 服务的工作目录下执行（Docker 下用 docker exec）",
                    db_path.display()
                )));
            }
            let db_str = db_path.to_string_lossy();
            let pool = ConnectionManager::new_pool(&db_str)
                .await
                .map_err(AgentError::from)?;
            let backend = Backend::new(pool);
            list_structured(&backend).await
        }
        UserAction::ResetPassword { username } => {
            let spec = WriteActionSpec::new("user.reset-password", format!("web-user:{username}"))
                .with_params(json!({ "username": username }))
                .with_effect(format!(
                    "Resets password for WebUI user '{username}' and invalidates all active sessions"
                ))
                .high_risk(true);

            if let WriteGateOutcome::DryRun(preview) = check_write_gate(flags, &spec)? {
                return Ok((preview.to_value(), preview.render_human()));
            }

            if !db_path.is_file() {
                return Err(AgentError::not_found(format!(
                    "当前目录下没有 {}；请在 biliup 服务的工作目录下执行（Docker 下用 docker exec）",
                    db_path.display()
                )));
            }
            let password = read_new_password(flags).map_err(AgentError::from)?;
            let db_str = db_path.to_string_lossy();
            let pool = ConnectionManager::new_pool(&db_str)
                .await
                .map_err(AgentError::from)?;
            let backend = Backend::new(pool);
            reset_password_structured(&backend, &username, password).await
        }
        _ => Err(AgentError::invalid_argument(
            "该子命令不是 WebUI 账号管理操作",
        )),
    }
}

async fn list_structured(backend: &Backend) -> AgentResult<(Value, String)> {
    let users = backend
        .list_users()
        .await
        .change_context(AppError::Unknown)
        .map_err(AgentError::from)?;
    let items: Vec<Value> = users
        .iter()
        .map(|user| {
            json!({
                "id": user.id,
                "username": user.username,
                "role": user.role.to_string(),
                "disabled": user.disabled,
                "status": if user.disabled { "disabled" } else { "enabled" },
            })
        })
        .collect();
    let human = if users.is_empty() {
        "还没有任何 Web 用户；打开 Web 界面即可注册第一个超级管理员。".to_string()
    } else {
        let mut lines = vec![format!("{:<6} {:<32} {:<9} 状态", "ID", "用户名", "角色")];
        for user in &users {
            lines.push(format!(
                "{:<6} {:<32} {:<9} {}",
                user.id,
                user.username,
                user.role,
                if user.disabled { "已禁用" } else { "启用" }
            ));
        }
        lines.join("\n")
    };
    Ok((
        json!({
            "items": items,
            "total": users.len(),
        }),
        human,
    ))
}

async fn reset_password_structured(
    backend: &Backend,
    username: &str,
    password: String,
) -> AgentResult<(Value, String)> {
    match backend.reset_password(username, password).await {
        Ok(user) => {
            let mut lines = vec![format!(
                "已重置 {} 的密码，其所有登录会话已失效。",
                user.username
            )];
            if user.disabled {
                lines.push(
                    "注意：该用户目前处于禁用状态，需要超级管理员在 Web 界面里启用后才能登录。"
                        .to_string(),
                );
            }
            let data = json!({
                "username": user.username,
                "disabled": user.disabled,
                "sessions_invalidated": true,
            });
            Ok((data, lines.join("\n")))
        }
        Err(UpdateUserError::NotFound) => Err(AgentError::not_found(format!(
            "用户 {username} 不存在；用 `biliup user list` 查看现有用户"
        ))),
        Err(UpdateUserError::Invalid(reason)) => Err(AgentError::invalid_argument(reason)),
        Err(error) => Err(AgentError::from(
            Report::new(error).change_context(AppError::Unknown),
        )),
    }
}

fn read_new_password(flags: &GlobalAgentFlags) -> AppResult<String> {
    let stdin_is_tty = std::io::stdin().is_terminal();
    read_new_password_with_io(flags, stdin_is_tty, std::io::stdin().lock())
}

fn read_new_password_with_io<R: BufRead>(
    flags: &GlobalAgentFlags,
    stdin_is_tty: bool,
    mut reader: R,
) -> AppResult<String> {
    let password = if !flags.is_non_interactive_with_tty(stdin_is_tty) {
        dialoguer::Password::new()
            .with_prompt("新密码")
            .with_confirmation("再输入一次", "两次输入不一致")
            .interact()
            .change_context(AppError::Unknown)?
    } else if stdin_is_tty {
        bail!(AppError::Custom(
            "[INTERACTION_REQUIRED] 非交互或机器输出模式下请通过标准输入管道提供新密码".into()
        ));
    } else {
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .change_context(AppError::Unknown)?;
        line.trim_end_matches(['\r', '\n']).to_string()
    };
    validate_new_password(&password)
        .map_err(|reason| Report::new(AppError::Custom(format!("[INVALID_ARGUMENT] {reason}"))))?;
    Ok(password)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::ErrorCode;

    #[test]
    fn json_mode_on_tty_refuses_interactive_password_prompt() {
        let json_flags = GlobalAgentFlags {
            json: true,
            yes: true,
            ..Default::default()
        };
        let err = read_new_password_with_io(&json_flags, true, std::io::Cursor::new(b""))
            .unwrap_err();
        let agent_err = AgentError::from(err);
        assert_eq!(agent_err.code, ErrorCode::InteractionRequired);

        // Piped password still works under --json
        let pw = read_new_password_with_io(
            &json_flags,
            false,
            std::io::Cursor::new(b"ValidPass123!\n"),
        )
        .unwrap();
        assert_eq!(pw, "ValidPass123!");
    }
}
