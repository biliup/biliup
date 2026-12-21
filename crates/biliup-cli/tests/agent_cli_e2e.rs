//! End-to-end CLI binary integration tests for Issue #1963:
//! - Pure JSON / JSONL envelopes on stdout (logs isolated to stderr)
//! - Field projection (`--fields`), `--stdin-json` validation, and secret redaction
//! - Semantic error codes and stable exit codes (`0`, `2`, `3`, `4`, `5`)
//! - Write safety gates (`--read-only`, `--dry-run`, `--no-interactive` / `--yes`) and `audit.jsonl`
//! - `biliup skill verify` against the real CLI command tree
//! - In-process `biliup mcp serve --read-only` over stdio JSON-RPC 2.0
//! - External command plugin subcommand dispatch via `<config_dir>/plugins/`

use serde_json::{Value, json};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn biliup_bin() -> &'static str {
    env!("CARGO_BIN_EXE_biliup")
}

fn run_biliup(config_dir: &Path, work_dir: &Path, args: &[&str], stdin_data: Option<&str>) -> Output {
    let mut cmd = Command::new(biliup_bin());
    cmd.current_dir(work_dir)
        .env("BILIUP_CONFIG_DIR", config_dir)
        .env_remove("RUST_LOG")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if stdin_data.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }

    let mut child = cmd.spawn().expect("spawn biliup binary");
    if let Some(input) = stdin_data {
        child
            .stdin
            .as_mut()
            .expect("stdin handle")
            .write_all(input.as_bytes())
            .expect("write stdin");
    }
    child.wait_with_output().expect("wait biliup")
}

#[test]
fn help_and_version_exit_zero_and_parse_error_with_json_exits_two() {
    let tmp = tempfile::tempdir().unwrap();

    let help = run_biliup(tmp.path(), tmp.path(), &["--help"], None);
    assert_eq!(help.status.code(), Some(0), "flag --help failed");

    let version = run_biliup(tmp.path(), tmp.path(), &["--version"], None);
    assert_eq!(version.status.code(), Some(0), "flag --version failed");
    assert_eq!(
        String::from_utf8_lossy(&version.stdout).trim(),
        concat!("biliup-cli ", env!("CARGO_PKG_VERSION"))
    );

    let bad = run_biliup(tmp.path(), tmp.path(), &["--json", "--definitely-unknown-flag"], None);
    assert_eq!(bad.status.code(), Some(2));
    let stdout = String::from_utf8_lossy(&bad.stdout);
    let parsed: Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("stdout was not pure JSON: {e}\nstdout={stdout}"));
    assert_eq!(parsed["success"], false);
    assert_eq!(parsed["error"]["code"], "INVALID_ARGUMENT");
}

#[test]
fn json_envelopes_fields_projection_jsonl_and_skill_verify_keep_stdout_pure() {
    let tmp = tempfile::tempdir().unwrap();

    // 1. `biliup --json self version --fields version,protocol_version`
    let ver = run_biliup(
        tmp.path(),
        tmp.path(),
        &["--json", "--fields", "version,protocol_version", "self", "version"],
        None,
    );
    assert_eq!(ver.status.code(), Some(0));
    let ver_json: Value = serde_json::from_str(String::from_utf8_lossy(&ver.stdout).trim())
        .expect("pure JSON stdout for self version");
    assert_eq!(ver_json["success"], true);
    assert_eq!(ver_json["data"]["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(ver_json["data"]["protocol_version"], "1.0");
    assert!(ver_json["data"].get("os").is_none(), "fields projection must strip unrequested keys");

    // 2. `biliup --jsonl commands --domain auth --flat`
    let cmds = run_biliup(
        tmp.path(),
        tmp.path(),
        &["--jsonl", "commands", "--domain", "auth", "--flat"],
        None,
    );
    assert_eq!(cmds.status.code(), Some(0));
    let lines: Vec<&str> = std::str::from_utf8(&cmds.stdout)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .collect();
    assert!(lines.len() >= 6, "expected multiple JSONL auth commands, got {}", lines.len());
    for line in &lines {
        let obj: Value = serde_json::from_str(line).expect("each JSONL line must be valid JSON");
        assert_eq!(obj["domain"], "auth");
    }

    // 3. `biliup --json skill verify`
    let verify = run_biliup(tmp.path(), tmp.path(), &["--json", "skill", "verify"], None);
    assert_eq!(
        verify.status.code(),
        Some(0),
        "skill verify stderr={}",
        String::from_utf8_lossy(&verify.stderr)
    );
    let verify_json: Value = serde_json::from_str(String::from_utf8_lossy(&verify.stdout).trim())
        .expect("pure JSON stdout for skill verify");
    assert_eq!(verify_json["success"], true);
    assert_eq!(verify_json["data"]["ok"], true);
    assert!(
        verify_json["data"]["skills_checked"]
            .as_u64()
            .is_some_and(|n| n >= 9),
        "expected skills_checked >= 9, got {}",
        verify_json["data"]["skills_checked"]
    );
    assert!(
        verify_json["data"]["invalid_examples"]
            .as_array()
            .is_some_and(Vec::is_empty),
        "expected empty invalid_examples, got {}",
        verify_json["data"]["invalid_examples"]
    );

    // 4. `biliup --json doctor --offline`
    let doc = run_biliup(tmp.path(), tmp.path(), &["--json", "doctor", "--offline"], None);
    assert_eq!(doc.status.code(), Some(0));
    let doc_json: Value = serde_json::from_str(String::from_utf8_lossy(&doc.stdout).trim())
        .expect("pure JSON stdout for doctor");
    assert_eq!(doc_json["success"], true);
    assert!(doc_json["data"]["checks"].as_array().is_some_and(|c| c.len() >= 8));
}

#[test]
fn semantic_exit_codes_safety_gates_stdin_json_and_audit_log() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = tmp.path().join("cfg");
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&work).unwrap();

    // Exit 2: unknown external command
    let ext = run_biliup(&cfg, &work, &["--json", "unknown-cmd-xyz"], None);
    assert_eq!(ext.status.code(), Some(2));
    let ext_json: Value = serde_json::from_str(String::from_utf8_lossy(&ext.stdout).trim()).unwrap();
    assert_eq!(ext_json["success"], false);
    assert_eq!(ext_json["error"]["code"], "INVALID_ARGUMENT");

    // Exit 2: `--stdin-json` with empty or non-JSON stdin
    let bad_stdin = run_biliup(&cfg, &work, &["--json", "--stdin-json", "self", "version"], Some("not json"));
    assert_eq!(bad_stdin.status.code(), Some(2));
    let bad_stdin_json: Value =
        serde_json::from_str(String::from_utf8_lossy(&bad_stdin.stdout).trim()).unwrap();
    assert_eq!(bad_stdin_json["error"]["code"], "INVALID_ARGUMENT");

    // Exit 3: auth-required command without cookies
    let no_auth = run_biliup(&cfg, &work, &["--json", "user", "me"], None);
    assert_eq!(no_auth.status.code(), Some(3));
    let no_auth_json: Value =
        serde_json::from_str(String::from_utf8_lossy(&no_auth.stdout).trim()).unwrap();
    assert_eq!(no_auth_json["success"], false);
    assert_eq!(no_auth_json["error"]["code"], "AUTH_REQUIRED");

    // Exit 4: `--read-only` blocks writes
    let ro = run_biliup(
        &cfg,
        &work,
        &["--json", "--read-only", "favorite", "delete", "12345"],
        None,
    );
    assert_eq!(ro.status.code(), Some(4));
    let ro_json: Value = serde_json::from_str(String::from_utf8_lossy(&ro.stdout).trim()).unwrap();
    assert_eq!(ro_json["error"]["code"], "READ_ONLY_MODE");

    // Exit 4: high-risk command without `--yes` in non-interactive JSON mode
    let confirm = run_biliup(
        &cfg,
        &work,
        &["--json", "--no-interactive", "video", "delete", "BV1xx411c7mD"],
        None,
    );
    assert_eq!(confirm.status.code(), Some(4));
    let confirm_json: Value =
        serde_json::from_str(String::from_utf8_lossy(&confirm.stdout).trim()).unwrap();
    assert_eq!(confirm_json["error"]["code"], "CONFIRMATION_REQUIRED");

    // Exit 5: `schema` for nonexistent command returns NOT_FOUND
    let nf = run_biliup(&cfg, &work, &["--json", "schema", "does-not-exist"], None);
    assert_eq!(nf.status.code(), Some(5));
    let nf_json: Value = serde_json::from_str(String::from_utf8_lossy(&nf.stdout).trim()).unwrap();
    assert_eq!(nf_json["error"]["code"], "NOT_FOUND");

    // Exit 0: `--dry-run` returns DryRunPreview and writes `<config_dir>/audit.jsonl`
    let dry = run_biliup(
        &cfg,
        &work,
        &["--json", "--dry-run", "message", "send", "12345", "hello"],
        None,
    );
    assert_eq!(dry.status.code(), Some(0));
    let dry_json: Value = serde_json::from_str(String::from_utf8_lossy(&dry.stdout).trim()).unwrap();
    assert_eq!(dry_json["success"], true);
    assert_eq!(dry_json["data"]["dry_run"], true);
    assert_eq!(dry_json["data"]["action"], "message.send");

    // Exit 0: `message ack --dry-run` returns DryRunPreview with action `message.ack`
    let ack_dry = run_biliup(
        &cfg,
        &work,
        &[
            "--json",
            "message",
            "ack",
            "12345",
            "--ack-seqno",
            "99",
            "--dry-run",
        ],
        None,
    );
    assert_eq!(ack_dry.status.code(), Some(0));
    let ack_dry_json: Value =
        serde_json::from_str(String::from_utf8_lossy(&ack_dry.stdout).trim()).unwrap();
    assert_eq!(ack_dry_json["success"], true);
    assert_eq!(ack_dry_json["data"]["dry_run"], true);
    assert_eq!(ack_dry_json["data"]["action"], "message.ack");

    let audit_raw = std::fs::read_to_string(cfg.join("audit.jsonl")).expect("audit.jsonl written");
    assert!(audit_raw.contains("message.send"));
    assert!(audit_raw.contains("message.ack"));
    assert!(audit_raw.contains("READ_ONLY_MODE"));
}

#[test]
fn mcp_serve_stdio_uses_in_process_executor_with_pure_jsonrpc_stdout() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = tmp.path().join("cfg");
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&work).unwrap();

    let xml_path = work.join("demo.xml");
    std::fs::write(
        &xml_path,
        r#"<?xml version="1.0" encoding="UTF-8"?><i><d p="5.0,1,25,16777215,1700000000,0,a,1">高能预警</d></i>"#,
    )
    .unwrap();

    let session = [
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "e2e-test", "version": "1.0" }
            }
        })
        .to_string(),
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {}
        })
        .to_string(),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        })
        .to_string(),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "biliup_danmaku_density",
                "arguments": {
                    "local_xml": xml_path.display().to_string(),
                    "bucket_secs": 30,
                    "top": 5
                }
            }
        })
        .to_string(),
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "biliup_comment_reply",
                "arguments": {
                    "vid": "BV1xx411c7mD",
                    "rpid": 1,
                    "message": "blocked in read-only"
                }
            }
        })
        .to_string(),
    ]
    .join("\n")
        + "\n";

    let out = run_biliup(&cfg, &work, &["mcp", "serve", "--read-only"], Some(&session));
    assert_eq!(
        out.status.code(),
        Some(0),
        "mcp serve failed; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    let responses: Vec<Value> = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            serde_json::from_str::<Value>(l)
                .unwrap_or_else(|e| panic!("non-JSON-RPC line on MCP stdout: {e}\nline={l}"))
        })
        .collect();
    assert_eq!(responses.len(), 4, "expected 4 responses (notification produces none): {responses:?}");

    let init = responses.iter().find(|r| r["id"] == 1).unwrap();
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");

    let list = responses.iter().find(|r| r["id"] == 2).unwrap();
    let tools = list["result"]["tools"].as_array().unwrap();
    assert!(!tools.is_empty());
    assert!(
        tools
            .iter()
            .all(|t| t["annotations"]["readOnlyHint"] == true),
        "read-only MCP server must only list read-only tools"
    );

    let call = responses.iter().find(|r| r["id"] == 3).unwrap();
    assert_eq!(call["result"]["isError"], false);
    let payload: Value =
        serde_json::from_str(call["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["total_danmaku"], 1);

    let blocked = responses.iter().find(|r| r["id"] == 4).unwrap();
    assert!(blocked.get("error").is_some());
    assert_eq!(blocked["error"]["data"]["code"], "READ_ONLY_MODE");
}

#[test]
fn external_command_plugin_is_dispatched_and_respects_dry_run() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = tmp.path().join("cfg");
    let work = tmp.path().join("work");
    let plugin_src = tmp.path().join("demo-ext");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&work).unwrap();

    // Scaffold a command plugin with `biliup plugin init` and install it
    let init = run_biliup(
        &cfg,
        &work,
        &[
            "--json",
            "plugin",
            "init",
            plugin_src.to_str().unwrap(),
            "--name",
            "demo-ext",
            "--kind",
            "command",
        ],
        None,
    );
    assert_eq!(
        init.status.code(),
        Some(0),
        "plugin init failed: stdout={} stderr={}",
        String::from_utf8_lossy(&init.stdout),
        String::from_utf8_lossy(&init.stderr)
    );

    let install = run_biliup(
        &cfg,
        &work,
        &[
            "--json",
            "--yes",
            "plugin",
            "install",
            plugin_src.to_str().unwrap(),
        ],
        None,
    );
    assert_eq!(
        install.status.code(),
        Some(0),
        "plugin install failed: stdout={} stderr={}",
        String::from_utf8_lossy(&install.stdout),
        String::from_utf8_lossy(&install.stderr)
    );

    // Invoke the installed command plugin directly via top-level `biliup --json --dry-run demo-ext hello`
    let run = run_biliup(
        &cfg,
        &work,
        &["--json", "--dry-run", "demo-ext", "hello"],
        None,
    );
    assert_eq!(
        run.status.code(),
        Some(0),
        "external plugin dispatch failed: stdout={} stderr={}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    let run_json: Value = serde_json::from_str(String::from_utf8_lossy(&run.stdout).trim()).unwrap();
    assert_eq!(run_json["success"], true);
    assert_eq!(run_json["data"]["dry_run"], true);
    assert_eq!(run_json["data"]["plugin"], "demo-ext");
    assert_eq!(run_json["data"]["args"], json!(["hello"]));
}

#[test]
fn subtitle_output_read_only_workflow_failure_exit_nonzero_and_mcp_read_only_split_tools() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = tmp.path().join("cfg");
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&work).unwrap();

    // 1. `video subtitle --output` under `--read-only` MUST exit 4 with READ_ONLY_MODE
    let sub_ro = run_biliup(
        &cfg,
        &work,
        &[
            "--json",
            "--read-only",
            "video",
            "subtitle",
            "BV1xx411c7mD",
            "--output",
            "out.srt",
        ],
        None,
    );
    assert_eq!(sub_ro.status.code(), Some(4));
    let sub_json: Value =
        serde_json::from_str(String::from_utf8_lossy(&sub_ro.stdout).trim()).unwrap();
    assert_eq!(sub_json["success"], false);
    assert_eq!(sub_json["error"]["code"], "READ_ONLY_MODE");

    // 2. Failing workflow MUST return non-zero exit code and `success: false`
    let wf_path = work.join("fail-e2e.yaml");
    std::fs::write(
        &wf_path,
        r#"
name: fail-e2e
steps:
  - id: bad_cmd
    command: ["biliup", "schema", "definitely-nonexistent-command"]
"#,
    )
    .unwrap();
    let wf_out = run_biliup(
        &cfg,
        &work,
        &["--json", "workflow", "run", wf_path.to_str().unwrap()],
        None,
    );
    assert_ne!(
        wf_out.status.code(),
        Some(0),
        "failed workflow must exit non-zero; stdout={} stderr={}",
        String::from_utf8_lossy(&wf_out.stdout),
        String::from_utf8_lossy(&wf_out.stderr)
    );
    let wf_json: Value =
        serde_json::from_str(String::from_utf8_lossy(&wf_out.stdout).trim()).unwrap();
    assert_eq!(wf_json["success"], false);

    // 3. `mcp serve --read-only` exposes split read-only tools and blocks flag/subcommand injection
    let session = [
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/list",
            "params": {}
        })
        .to_string(),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "biliup_trending",
                "arguments": { "kind": "hot --yes" }
            }
        })
        .to_string(),
    ]
    .join("\n")
        + "\n";
    let mcp_out = run_biliup(&cfg, &work, &["mcp", "serve", "--read-only"], Some(&session));
    assert_eq!(mcp_out.status.code(), Some(0));
    let responses: Vec<Value> = String::from_utf8_lossy(&mcp_out.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .collect();
    let tools = responses
        .iter()
        .find(|r| r["id"] == 1)
        .unwrap()["result"]["tools"]
        .as_array()
        .unwrap();
    assert!(tools.iter().any(|t| t["name"] == "biliup_favorite_get"));
    assert!(tools.iter().any(|t| t["name"] == "biliup_record_get"));
    assert!(tools.iter().any(|t| t["name"] == "biliup_task_get"));

    let inj = responses.iter().find(|r| r["id"] == 2).unwrap();
    assert_eq!(inj["error"]["data"]["code"], "INVALID_ARGUMENT");
}
