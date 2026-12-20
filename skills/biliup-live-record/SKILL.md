---
name: biliup-live-record
description: Check live room status and followed live streams, manage creator live rooms, configure recording tasks (local SQLite or remote server), inspect recording history/files, and operate biliup server/fleet nodes.
---

# biliup-live-record

Use this skill for live room monitoring, creator live room control, persistent recording management (working both directly against local `data/data.sqlite3` and against a remote `biliup server` via `--context`), recording cleanup, and WebUI server / fleet node operations.

## When to Use

- Checking whether a live room or followed creators are currently live.
- Managing your own Bilibili live room (metadata, start/stop live).
- Listing, adding, updating, pausing, resuming, or removing recording tasks (`record`).
- Running a one-off live recording (`record start-once`).
- Auditing `stream_sessions` history, local recording disk files, and expiring old recordings (`record cleanup`).
- Starting `biliup server`, checking server status, managing WebUI admin users (`user list`, `user reset-password`), or joining/leaving Fleet nodes (`node`).

## Standard Commands

### Live Queries & Creator Room Control

```bash
biliup --json live following --online
biliup --json live categories
biliup --json live hot
biliup --json live my-room
```

```text
biliup --json live info <room_id_or_url>
biliup --json live hot [--area-id <id>]
biliup --json live replay <uid_or_room>
biliup --json live update-room [--title <title>] [--area-id <id>] --dry-run
biliup --json live start --area-id <id> --dry-run
biliup --json live stop --dry-run
```

### Recording Tasks & Storage

```bash
biliup --json record list
biliup --json record history --limit 20
biliup --json record files
biliup --json record cleanup --older-than 30d --dry-run
```

```text
biliup --json record get <id_or_url>
biliup --json record add <url> --remark <name> [--template <name>] --dry-run
biliup --json record update <id> [--remark <name>] [--template <name>] --dry-run
biliup --json record pause <id> --dry-run
biliup --json record resume <id> --dry-run
biliup --json record remove <id> --dry-run
biliup --json record start-once <url>
biliup --json record cleanup --older-than <duration> --dry-run
```

### Server, Web Users & Fleet Nodes

```bash
biliup --json server status
biliup --json node status
biliup user list
```

```text
biliup server --bind 0.0.0.0 --port 19159 --auth
biliup server --config <config.toml>
biliup node join <ticket>
biliup node leave
biliup user reset-password <username>
```

## Write Safety & Confirmation Rules

- **High-risk actions**: `live start`, `live stop`, `record remove`, `record cleanup` (deletes disk files), and `node leave`. Always run `--dry-run --json --no-interactive` first, report exact targets and reclaimed disk space / live impact, and obtain explicit user approval before passing `--yes`.
- Remote/non-loopback `biliup server --bind` requires `--auth`; never suggest exposing an unauthenticated server to `0.0.0.0`.
- When running `record` against a running remote server, pass `--context <name>` so runtime pause/resume/cancel affects the live process.

## Error Code Recovery

| Code | Recovery |
| --- | --- |
| `CONFIRMATION_REQUIRED` | Show the `--dry-run` preview (room ID, files to delete, bytes freed) and ask before passing `--yes`. |
| `READ_ONLY_MODE` | Read queries (`live info/following`, `record list/history/files`) still work; mutating actions are blocked. |
| `AUTH_REQUIRED` / `AUTH_EXPIRED` | For `live following`, `my-room`, `start`, or `stop`, refresh/re-login via `biliup-auth`. |
| `NOT_FOUND` | Check streamer ID/URL via `biliup --json record list` or verify room ID. |
| `NETWORK_ERROR` / `TIMEOUT` | Confirm remote server reachability with `biliup --json server status` or `biliup doctor`. |
