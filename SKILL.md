---
name: biliup
description: Use the biliup CLI to discover commands, authenticate accounts/contexts, search and analyze Bilibili content, upload and manage videos, record live streams, download media from 12 platforms, manage community interactions, and automate workflows via MCP, plugins, events, and skills.
---

# biliup

`biliup` is a Bilibili creator, live-recording, media-processing, and AI-agent-friendly CLI toolkit. This root skill is the **entry router**: keep it lightweight, preserve the install flow below, discover capabilities dynamically at runtime, and load only the domain skill under `skills/` needed for the user's task.

## Install flow

When the user needs to install `biliup`, choose one installation path based on the user's operating system and preference.

### GitHub Releases prebuilt package

Use this path when the user wants to install a prebuilt binary from GitHub Releases.

For Linux or macOS, generate and run this script. Set `INSTALL_DIR` to the user's target directory when needed.

```bash
set -euo pipefail

REPO="biliup/biliup"
INSTALL_DIR="${INSTALL_DIR:-$HOME/.local/bin}"
OS="$(uname -s)"
ARCH="$(uname -m)"

case "$OS" in
  Linux) os="linux" ;;
  Darwin) os="macos" ;;
  *) echo "Unsupported OS: $OS" >&2; exit 1 ;;
esac

case "$ARCH" in
  x86_64|amd64) arch="x86_64" ;;
  aarch64|arm64) arch="aarch64" ;;
  armv7l|armv7*) arch="arm" ;;
  *) echo "Unsupported architecture: $ARCH" >&2; exit 1 ;;
esac

asset="$(curl -fsSL "https://api.github.com/repos/${REPO}/releases/latest" \
  | python3 -c 'import json,sys; data=json.load(sys.stdin); os=sys.argv[1]; arch=sys.argv[2]; assets=[a["name"] for a in data["assets"]]; matches=[n for n in assets if n.endswith(".tar.xz") and f"-{arch}-{os}.tar.xz" in n]; print(matches[0] if matches else "")' "$os" "$arch")"

if [ -z "$asset" ]; then
  echo "No matching biliup release asset for ${arch}-${os}" >&2
  exit 1
fi

url="https://github.com/${REPO}/releases/latest/download/${asset}"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

curl -fL "$url" -o "$tmp/$asset"
tar -xJf "$tmp/$asset" -C "$tmp"
mkdir -p "$INSTALL_DIR"
bin_path="$(find "$tmp" -type f -name biliup | head -n 1)"
if [ -z "$bin_path" ]; then
  echo "biliup binary not found in release archive" >&2
  exit 1
fi
pkg_dir="$(dirname "$bin_path")"
install -m 755 "$bin_path" "$INSTALL_DIR/biliup"
if [ -d "$pkg_dir/render-tools" ]; then
  rm -rf "$INSTALL_DIR/render-tools"
  cp -R "$pkg_dir/render-tools" "$INSTALL_DIR/render-tools"
fi
if [ -f "$pkg_dir/THIRD-PARTY-NOTICES.txt" ]; then
  install -m 644 "$pkg_dir/THIRD-PARTY-NOTICES.txt" "$INSTALL_DIR/THIRD-PARTY-NOTICES.txt"
fi

"$INSTALL_DIR/biliup" --help
```

For Windows PowerShell, generate and run this script. Set `$InstallDir` to the user's target directory when needed.

```powershell
$ErrorActionPreference = "Stop"

$Repo = "biliup/biliup"
$InstallDir = if ($env:INSTALL_DIR) { $env:INSTALL_DIR } else { Join-Path $env:USERPROFILE "bin" }
$Arch = if ([Environment]::Is64BitOperatingSystem) { "x86_64" } else { throw "Unsupported Windows architecture" }

$Release = Invoke-RestMethod "https://api.github.com/repos/$Repo/releases/latest"
$Asset = $Release.assets | Where-Object { $_.name -like "biliupR-v*-$Arch-windows.zip" } | Select-Object -First 1
if (-not $Asset) { throw "No matching biliup release asset for $Arch-windows" }

$Tmp = New-Item -ItemType Directory -Force (Join-Path ([IO.Path]::GetTempPath()) ([Guid]::NewGuid().ToString()))
try {
  $Zip = Join-Path $Tmp.FullName $Asset.name
  Invoke-WebRequest $Asset.browser_download_url -OutFile $Zip
  Expand-Archive $Zip -DestinationPath $Tmp.FullName -Force
  New-Item -ItemType Directory -Force $InstallDir | Out-Null
  $Exe = Get-ChildItem $Tmp.FullName -Recurse -Filter biliup.exe | Select-Object -First 1
  if (-not $Exe) { throw "biliup.exe not found in release archive" }
  $PkgDir = $Exe.DirectoryName
  Copy-Item -LiteralPath $Exe.FullName -Destination (Join-Path $InstallDir "biliup.exe") -Force
  $RenderTools = Join-Path $PkgDir "render-tools"
  if (Test-Path -LiteralPath $RenderTools -PathType Container) {
    $DestRenderTools = Join-Path $InstallDir "render-tools"
    if (Test-Path -LiteralPath $DestRenderTools) {
      Remove-Item -LiteralPath $DestRenderTools -Recurse -Force
    }
    Copy-Item -LiteralPath $RenderTools -Destination $DestRenderTools -Recurse -Force
  }
  $Notices = Join-Path $PkgDir "THIRD-PARTY-NOTICES.txt"
  if (Test-Path -LiteralPath $Notices -PathType Leaf) {
    Copy-Item -LiteralPath $Notices -Destination (Join-Path $InstallDir "THIRD-PARTY-NOTICES.txt") -Force
  }
  & (Join-Path $InstallDir "biliup.exe") --help
} finally {
  Remove-Item $Tmp.FullName -Recurse -Force
}
```

If the target directory is not on `PATH`, tell the user to run `biliup` by its full path or add the target directory to `PATH`.

### npm

Use this path when the user has Node.js (npm) available:

```bash
npm i -g @biliup/cli
```

Then verify:

```bash
biliup --help
```

## Self-Discovery & Diagnostics

Before assuming exact flags or subcommand availability in the user's installed version, run:

```bash
biliup --json commands
biliup --json schema video upload
biliup doctor
biliup skill list
```

- `biliup --json commands`: lists the full runtime command tree (including installed plugins).
- `biliup --json schema <command_path>`: returns parameter types, defaults, enum values, conflicts, mutating/high-risk flags, output schema, and error codes.
- `biliup doctor`: checks binary version, FFmpeg/ffprobe, render fonts, config syntax, login cookies, SQLite DB, remote context, plugins, and disk space.
- `biliup skill list` / `biliup skill show <name>`: inspects built-in and plugin-bundled skills offline.

## Global Machine-Readable & Safety Flags

All global agent flags use **long options only** (no single-letter aliases that conflict with subcommands such as `-u`, `-p`, `-q`, `-l`, `-c`):

| Flag | Purpose |
| --- | --- |
| `--json` | Emit structured JSON envelope (`{"success":true,"data":...}` / `{"success":false,"error":{...}}`) with automatic secret redaction |
| `--jsonl` | Emit JSON Lines records to stdout for streaming/batch commands |
| `--fields <a,b,c>` | Project only specified fields in `data` or `data.items[]` |
| `--stdin-json` | Read JSON parameters from stdin (invalid/empty JSON yields `INVALID_ARGUMENT`) |
| `--dry-run` | Preview a write operation without executing side effects |
| `--yes` | Confirm high-risk or mutating actions after explicit user approval |
| `--no-interactive` | Disable interactive prompts; fail with `INTERACTION_REQUIRED` / `CONFIRMATION_REQUIRED` when input or approval is missing |
| `--read-only` | Block all mutating commands (`READ_ONLY_MODE`) |
| `--quiet` | Suppress non-essential human progress output |
| `--timeout <duration>` | Abort command with retryable `TIMEOUT` error if exceeded |
| `--account <name>` | Select a named account from `accounts/<name>.json` (legacy `-u/--user-cookie` still takes precedence when explicitly passed) |
| `--context <name>` | Select a `local` or `remote` server context for this invocation |

### Stable Exit Codes

| Exit Code | Meaning | Typical Error Codes |
| --- | --- | --- |
| `0` | Success | — |
| `1` | Internal error | `INTERNAL_ERROR`, `UPSTREAM_ERROR` |
| `2` | Invalid args / missing input | `INVALID_ARGUMENT`, `MISSING_INPUT`, `INTERACTION_REQUIRED`, `UNSUPPORTED_PLATFORM` |
| `3` | Authentication error | `AUTH_REQUIRED`, `AUTH_EXPIRED` |
| `4` | Permission / safety gate | `PERMISSION_DENIED`, `READ_ONLY_MODE`, `CONFIRMATION_REQUIRED` |
| `5` | Resource not found | `NOT_FOUND` |
| `6` | Retryable transient error | `RATE_LIMITED`, `NETWORK_ERROR`, `TIMEOUT` |
| `7` | Conflict / duplicate | `CONFLICT`, `DUPLICATE_SUBMISSION` |

## Domain Skill Routing (Load On Demand)

Load **only** the modular skill matching the user's intent via `skills/<name>/SKILL.md` (or `biliup skill show <name>`):

| User Intent | Skill | Path | Core Commands |
| --- | --- | --- | --- |
| 登录、多账号切换、刷新凭证、本地/远程上下文 | `biliup-auth` | [skills/biliup-auth/SKILL.md](skills/biliup-auth/SKILL.md) | `auth`, `context`, `login`, `renew` |
| 搜索视频/UP主/直播、热搜、联想、排行榜、每周必看、UP主社交关系 | `biliup-search` | [skills/biliup-search/SKILL.md](skills/biliup-search/SKILL.md) | `search`, `trending`, `user` |
| 视频详情、字幕/逐字稿、章节与 AI 总结、分离上传、投稿、草稿、审核状态、合集与模板 | `biliup-video` | [skills/biliup-video/SKILL.md](skills/biliup-video/SKILL.md) | `video`, `template`, `season`, `upload`, `append`, `edit`, `show`, `list` |
| 直播间状态、关注开播列表、本人开播管理、录制任务增删改启停、历史场次与清理、Web 服务 | `biliup-live-record` | [skills/biliup-live-record/SKILL.md](skills/biliup-live-record/SKILL.md) | `live`, `record`, `server`, `node` |
| 12 平台视频/音频/封面/分P下载、FLV 元数据、修复/裁剪/合并/弹幕压制/转写/高光提取 | `biliup-download-media` | [skills/biliup-download-media/SKILL.md](skills/biliup-download-media/SKILL.md) | `download`, `dump-flv`, `media` |
| 观看历史、稍后再看、收藏夹、评论与回复草稿、弹幕导出与高能密度、动态与消息/私信 | `biliup-community` | [skills/biliup-community/SKILL.md](skills/biliup-community/SKILL.md) | `history`, `watchlater`, `favorite`, `comment`, `danmaku`, `dynamic`, `message`, `comments`, `reply` |
| 创作者数据概览、单稿分析、多稿对比、快照趋势、周报/月报与 CSV/JSON 导出 | `biliup-analytics` | [skills/biliup-analytics/SKILL.md](skills/biliup-analytics/SKILL.md) | `analytics` |
| MCP Server、插件管理、事件监听、工作流编排、AI 运营助手上下文/审批、统一任务/配置/诊断/Skill 管理 | `biliup-automation` | [skills/biliup-automation/SKILL.md](skills/biliup-automation/SKILL.md) | `mcp`, `plugin`, `events`, `workflow`, `agent`, `task`, `config`, `doctor`, `self`, `skill` |

## Write Safety & Error Recovery

1. **Always preview mutating/high-risk commands first** using `--dry-run --json` (and `--no-interactive`).
2. **Never pass `--yes` without explicit user confirmation** for publishing, deleting, replying, reposting, sending DMs/danmaku, starting/stopping live rooms, or removing records/files.
3. **Always redact credentials**: never echo raw `SESSDATA`, `bili_jct`, `access_token`, `refresh_token`, or cookie file contents.
4. **Recover deterministically from structured errors**:
   - `AUTH_REQUIRED` / `AUTH_EXPIRED`: load `biliup-auth`, run `biliup auth refresh` or guide the user through `biliup auth login`.
   - `CONFIRMATION_REQUIRED`: inspect the dry-run preview, show target and side effects to the user, then re-run with `--yes` only after approval.
   - `READ_ONLY_MODE`: inform the user that the session or MCP server is read-only; do not bypass.
   - `DUPLICATE_SUBMISSION`: show the existing `bvid` returned by the idempotency ledger; ask before using `--force`.
   - `RATE_LIMITED` / `NETWORK_ERROR` / `TIMEOUT`: retry with backoff (`retryable: true`) and reduce page size / concurrency.

## Quick Operation Flow

Start the WebUI server with authentication:

```bash
biliup server --auth
```

Bind a custom address and port (non-loopback binds require `--auth`):

```bash
biliup server --bind 0.0.0.0 --port 19159 --auth
```

Run from a biliup 1.0.7 style config file:

```bash
biliup server --config config.toml
```

Run the server in the background on Linux or macOS:

```bash
nohup biliup server --auth &
```

Manage collections (合集) with `season` (reads `-u/--user-cookie`, default `cookies.json`, or `--account`):

```text
biliup season list
biliup season sections <season_id>
biliup season add <section_id> --vid <BV or av>
biliup season remove <episode_id>
biliup season sort <section_id> <episode_id>...
```

## Help Flow

```text
biliup --help
biliup <command> --help
biliup --json commands
biliup --json schema <command>
```

When generating a command, include the concrete paths required by that command (cookie files, config files, input/output media paths) and prefer `--json --no-interactive` for automated agent runs.
