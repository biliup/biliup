---
name: biliup-community
description: Manage Bilibili watch history, watch-later queue, favorites, comments and reply drafts, danmaku export/density analysis, dynamics, notifications, and direct messages.
---

# biliup-community

Use this skill for personal library management and community interactions: watch history, watch-later, favorites, comments/replies/drafts, VOD & local XML danmaku analysis/ASS export, dynamics, and notifications/DMs.

## When to Use

- Searching/exporting Bilibili watch history (optionally syncing an opt-in local full-text backup).
- Managing Watch-Later (`watchlater`) or Favorites (`favorite`), including cleaning invalid videos.
- Reading comments, filtering unanswered inbox replies, drafting replies for human review, exporting comments, or pinning/deleting comments.
- Exporting danmaku (`xml`/`ass`/`json`), finding high-energy density peaks (online or from local recorded `.xml`), or sending danmaku.
- Reading/posting/reposting/deleting dynamics and inspecting unread notifications or authorized DM sessions.

## Standard Commands

### History, Watch-Later & Favorites

```bash
biliup --json history all --days 7 --max-items 50
biliup --json watchlater list
biliup --json favorite list
```

```text
biliup --json history <video|live|article|all> [--days <N>] [--keyword <kw>] [--max-items <N>]
biliup --json history export [--days <N>] [--format json|jsonl|csv] [--output <path>]
biliup --json history sync-index
biliup --json history search-local <query>
biliup --json watchlater add <vid> --dry-run
biliup --json watchlater remove <vid> --dry-run
biliup --json watchlater clear-viewed --dry-run
biliup --json favorite items <folder_id> [--keyword <kw>] [--page <p>]
biliup --json favorite create <title> --dry-run
biliup --json favorite edit <folder_id> <title> [--intro <text>] [--private] --dry-run
biliup --json favorite delete <folder_id> --dry-run
biliup --json favorite add <folder_id> <vid> --dry-run
biliup --json favorite remove <folder_id> <vid> --dry-run
biliup --json favorite move <src_folder_id> <dst_folder_id> <vid> --dry-run
biliup --json favorite clean <folder_id> --dry-run
```

### Comments & Danmaku

```bash
biliup --json comment inbox --unanswered --limit 20
biliup --json comment draft list
```

```text
biliup --json comment list <vid> [--sort hot|time] [--page <p>] [--page-size <ps>]
biliup --json comment replies <vid> <root_rpid> [--page <p>]
biliup --json comment add <vid> <message> --dry-run
biliup --json comment reply <vid> <rpid> <message> --dry-run
biliup --json comment delete <vid> <rpid> --dry-run
biliup --json comment top <vid> <rpid> [--unpin] --dry-run
biliup --json comment export <vid> [--max-pages <n>] [--format json|jsonl|csv] [--output <file>]
biliup --json comment draft create <vid> <message> [--rpid <rpid>] [--target-user <name>]
biliup --json comment draft send <draft_id> --dry-run
biliup --json comment draft delete <draft_id> --dry-run
biliup --json danmaku list <vid> [--page <p>] [--from <sec>] [--to <sec>] [--keyword <kw>]
biliup --json danmaku history <vid> --date YYYY-MM-DD
biliup --json danmaku export <vid> --format xml|ass|json [--page <p>] [--output <file>]
biliup --json danmaku density <vid> [--bucket-secs 30] [--top 10]
biliup --json danmaku density --local-xml <file.xml> [--bucket-secs 30] [--top 10]
biliup --json danmaku send <vid> <text> --at <seconds> [--color <rgb>] [--mode scroll|top|bottom] --dry-run
```

Legacy commands remain supported: `biliup comments <vid>` and `biliup reply <vid> <rpid> <message>` (dry-run unless `--execute`).

### Dynamics & Messages

```bash
biliup --json dynamic feed --type video
biliup --json message unread
biliup --json message replies
biliup --json message likes
biliup --json message mentions
```

```text
biliup --json dynamic list <uid>
biliup --json dynamic get <dynamic_id>
biliup --json dynamic post <text> [--images <paths...>] --dry-run
biliup --json dynamic repost <dynamic_id_or_vid> [<text>] --dry-run
biliup --json dynamic delete <dynamic_id> --dry-run
biliup --json message sessions
biliup --json message history <talker_id>
biliup --json message send <talker_id> <text> --dry-run
biliup --json message ack <talker_id> --ack-seqno <seqno> --dry-run
```

## Write Safety & Confirmation Rules

1. **Public/irreversible actions require explicit human confirmation**: `comment add/reply/delete/top`, `comment draft send`, `danmaku send`, `dynamic post/repost/delete`, `message send`, `favorite delete/clean`, and `watchlater clear-viewed`.
2. **Preferred reply workflow**: draft replies locally with `comment draft create`, present the draft list to the user for review/editing, and only run `comment draft send <draft_id> --yes` after explicit approval.
3. Always preview mutating actions with `--dry-run --json --no-interactive` first.
4. `history sync-index` is strictly opt-in; do not silently archive a user's watch history locally without asking.

## Error Code Recovery

| Code | Recovery |
| --- | --- |
| `CONFIRMATION_REQUIRED` | Show the exact target (`vid`/`rpid`/`dynamic_id`/`talker_id`) and full message text from `--dry-run`, then wait for explicit approval before adding `--yes`. |
| `AUTH_REQUIRED` / `AUTH_EXPIRED` | Load `biliup-auth`, run `biliup --json auth refresh`, or ask user to log in. |
| `RATE_LIMITED` | Back off and lower `--max-pages` / `--max-items`; avoid burst replies/DMs/danmaku. |
| `NOT_FOUND` | Verify `vid`, `rpid`, `folder_id`, `draft_id`, or `dynamic_id`. |
| `READ_ONLY_MODE` | Keep using read/export/density analysis commands; inform the user writes are disabled. |
