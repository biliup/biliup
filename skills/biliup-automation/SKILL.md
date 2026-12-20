---
name: biliup-automation
description: Operate biliup MCP server, plugins, event listeners/webhooks, multi-step workflows, AI agent profiles/knowledge base/approvals, unified tasks, config, doctor diagnostics, self-updates, and skill management.
---

# biliup-automation

Use this skill for integrating `biliup` into AI Agents and automation pipelines: MCP stdio serving, plugin lifecycle, event streaming & webhooks, YAML/TOML workflows, account persona/knowledge base & approval queues, unified task/config management, environment diagnostics, self-updates, and Agent Skills management.

## When to Use

- Exposing `biliup` tools over MCP (`stdio`, JSON-RPC 2.0) with `--read-only` / `--domains` / `--allow-write` least-privilege controls.
- Installing, verifying, diagnosing, or scaffolding plugins (`plugin`).
- Subscribing to live/record/download/video/auth/storage events as JSONL or webhooks (`events`).
- Validating or running multi-step YAML/TOML workflows with safe variable interpolation and human approval gates (`workflow`).
- Managing per-account creator personas, FAQ knowledge bases, structured prompt context packs, and unified human approval queues (`agent`).
- Monitoring unified VOD/render/auto-clip/upload tasks (`task`), editing config (`config`), running diagnostics (`doctor`), checking updates/completions (`self`), or managing bundled/plugin skills (`skill`).

## Standard Commands

### MCP Server

```bash
biliup mcp serve --read-only
biliup mcp serve --domains search,video,analytics
```

```text
biliup mcp serve [--read-only] [--domains <csv>] [--allow-write]
```

- All logs go to `stderr` so `stdout` stays clean JSON-RPC 2.0.
- Without `--allow-write`, mutating tools require `"confirm": true` and otherwise return a two-stage confirmation preview.

### Plugin Management

```bash
biliup --json plugin list
biliup --json plugin doctor
```

```text
biliup --json plugin info <name>
biliup --json plugin search <keyword>
biliup --json plugin install <path_or_url_or_name> [--sha256 <hex>] [--grant <perms>]
biliup --json plugin upgrade <name>
biliup --json plugin remove <name> --dry-run
biliup --json plugin enable <name>
biliup --json plugin disable <name>
biliup --json plugin doctor [<name>]
biliup plugin run <name> [args...]
biliup plugin init <dir> [--kind command]
```

Plugins without granted `credentials` permission never receive cookie paths or credential environment variables.

### Events & Workflows

```bash
biliup --json events list --limit 20
biliup events listen --once
biliup --json workflow list
```

```text
biliup --json events list [--type <glob_or_prefix>] [--limit <n>]
biliup events listen [--type <types...>] [--webhook <url>] [--interval <dur>] [--once]
biliup --json workflow show <name>
biliup --json workflow validate <file>
biliup --json workflow run <file> --dry-run
biliup workflow init <file>
```

### AI Agent Data Layer & Approvals

```bash
biliup --json agent profile list
biliup --json agent kb list
biliup --json agent approvals list
```

```text
biliup --json agent profile get <account>
biliup --json agent profile set <account> [--positioning <text>] [--tone <text>]
biliup --json agent profile delete <account> --dry-run
biliup --json agent kb add --title <title> --content <content> [--kind faq|fact|style_example|reply_template|note]
biliup --json agent kb search <query>
biliup --json agent kb remove <id> --dry-run
biliup --json agent context-pack <topic|publish|reply|report>
biliup --json agent approvals show <id>
biliup --json agent approvals approve <id> --dry-run
biliup --json agent approvals reject <id> --dry-run
```

### Unified Tasks, Config, Doctor, Self & Skills

```bash
biliup --json task list
biliup --json config show
biliup --json config validate
biliup --json doctor
biliup --json self version
biliup --json skill list
biliup --json skill verify
```

```text
biliup --json task get <id>
biliup --json task cancel <id> --dry-run
biliup --json task retry <id> --dry-run
biliup --json task logs <id>
biliup --json config get <key>
biliup --json config set <key> <value> --dry-run
biliup config init
biliup self completions <bash|zsh|fish|powershell>
biliup --json self update --check
biliup --json skill show <name>
biliup --json skill install [<skill_name>|--all] [--agent claude|codex|cursor|gemini|antigravity | --target-dir <dir>] --dry-run
biliup --json skill update [--agent <agent> | --target-dir <dir>] --dry-run
biliup --json skill remove <skill_name> [--agent <agent> | --target-dir <dir>] --dry-run
```

## Write Safety & Confirmation Rules

- **Least privilege**: prefer `biliup mcp serve --read-only` or tight `--domains` scopes. Only grant `--allow-write` or plugin `credentials` permission after explicit user confirmation.
- **SSRF guard**: `events listen --webhook` blocks private/loopback URLs unless the user explicitly enables private webhooks.
- **Approval gates**: workflows with `approval_required: true` pause into `agent approvals` unless `--yes` is explicitly approved. Never auto-approve queued items without showing them to the user.
- **Skill / Plugin safety**: preview `plugin install/remove`, `skill install/update/remove`, `config set`, and `task cancel` with `--dry-run --json` first; verify SHA-256 on external plugins.

## Error Code Recovery

| Code | Recovery |
| --- | --- |
| `CONFIRMATION_REQUIRED` | Show the preview (plugin permissions, workflow approval step, skill target path, or MCP tool args) and ask user before re-running with `--yes` / `"confirm": true`. |
| `READ_ONLY_MODE` | Session or MCP server is read-only; stop mutating calls or ask user to restart with write access if appropriate. |
| `PERMISSION_DENIED` | Domain is outside MCP `--domains` or plugin lacks required permission; do not bypass. |
| `INVALID_ARGUMENT` | Run `biliup --json workflow validate <file>` or `biliup --json skill verify` to locate schema/example errors. |
| `UPSTREAM_ERROR` / `NETWORK_ERROR` | Run `biliup --json doctor` and `biliup --json plugin doctor` to diagnose connectivity and health checks. |
