---
name: biliup-video
description: Inspect Bilibili video details, subtitles, AI transcripts, chapters, and summaries; upload files/covers separately, publish videos, manage drafts, audit status, templates, and seasons.
---

# biliup-video

Use this skill for both **video content understanding** (metadata, subtitles, transcripts, chapters, platform AI summaries, related videos) and **creator publishing lifecycle** (split upload/cover/publish, drafts, prechecks, edits, visibility, append, delete, templates, and seasons).

## When to Use

- Summarizing or reading a video (`BV...`, `av...`, full URL, or `b23.tv/...` short link).
- Exporting subtitles (`srt`/`vtt`/`json`/`txt`) or extracting AI-ready transcripts with fallback metadata.
- Uploading media files and covers independently from final archive submission.
- Creating/managing drafts, scheduling timed publishing (`--dtime`), running `precheck`, checking review status/reject reasons, editing metadata, changing visibility, deleting archives, managing upload templates, or organizing collections (`season`).

## Standard Commands

### Read & Content Understanding

```text
biliup --json video get <target>
biliup --json video stats <target>
biliup --json video subtitle <target> [--lang <lan>] [--page <p>] [--format srt|vtt|json|txt] [--output <file>]
biliup --json video text <target> [--page <p>] [--timestamps]
biliup --json video chapters <target> [--page <p>]
biliup --json video summary <target> [--page <p>]
biliup --json video related <target> [--limit <n>]
```

- Prefer `video text` for AI summarization: it returns subtitle transcripts when available, or structured description/tags/chapters with `transcript_available: false` otherwise.

### Split Upload, Publish & Lifecycle

```bash
biliup --json video categories
biliup --json video list
biliup --json video draft list
biliup --json template list
biliup --json season list
```

```text
biliup --json video precheck --config <file>
biliup --json video upload-file <video_paths...> [--line <line>] [--limit 3] [--chunk-size <size>]
biliup --json video upload-cover <image_path>
biliup --json video publish [--config <toml|yaml|json> | --draft <name>] [--videos-json <file_or_inline>] --dry-run
biliup --json video upload <video_paths...> [--template <name>] [--title <title>] [--tid <tid>] --dry-run
biliup --json video draft save <name> --from-config <file> [--dtime <unix_ts>]
biliup --json video draft get <name>
biliup --json video draft publish <name> --dry-run
biliup --json video draft delete <name> --dry-run
biliup --json video status <vid>
biliup --json video edit <vid> [--title <title>] [--desc <desc>] [--tag <tags>] [--to-end] --dry-run
biliup --json video visibility <vid> --only-self|--public --dry-run
biliup --json video append <vid> <files...> --dry-run
biliup --json video delete <vid> --dry-run
biliup --json video recommend-tags [--title <title>] [--tid <tid>]
```

### Templates & Collections (合集)

```text
biliup --json template get <name>
biliup --json template create <name> [--from-file <file>] [--title <title>] [--tid <tid>]
biliup --json template update <name> [--title <title>] [--tid <tid>]
biliup --json template delete <name> --dry-run
biliup --json template export <name> [--output <file>]
biliup --json season sections <season_id>
biliup --json season add <section_id> --vid <BV or av>
biliup --json season remove <episode_id>
biliup --json season sort <section_id> <episode_id>...
```

Legacy top-level commands (`show`, `upload`, `append`, `edit`, `list`) remain supported.

## Write Safety & Confirmation Rules

1. Always run `video precheck` before publishing to verify title length (<= 80 chars), tag count (<= 12), category `tid`, cover file, and readable video paths.
2. Always preview `upload`, `publish`, `draft publish`, `edit`, `visibility`, `append`, `delete`, `template delete`, and `season remove` with `--dry-run --json --no-interactive`.
3. **Never pass `--yes` without explicit user approval**—especially for `video publish`, `video upload`, `video delete`, and `video visibility --public`.
4. Note scheduled publishing (`--dtime`) must be at least 4 hours in the future.
5. `upload-file` supports resumable checkpoints; reuse returned `filename` entries in `video publish --videos-json` to avoid re-uploading large files.

## Error Code Recovery

| Code | Recovery |
| --- | --- |
| `DUPLICATE_SUBMISSION` | Idempotency ledger detected an identical submission for this account. Show the existing `bvid` to the user and ask before passing `--force`. |
| `CONFIRMATION_REQUIRED` | Show the `--dry-run` preview (title, category, tags, files, target `vid`) and obtain user approval before re-running with `--yes`. |
| `AUTH_EXPIRED` | Load `biliup-auth` and run `biliup --json auth refresh` (or re-login). |
| `INVALID_ARGUMENT` | Run `biliup --json video precheck` or `biliup --json schema video publish` to inspect invalid fields. |
| `RATE_LIMITED` / `TIMEOUT` | Retry upload/status check with backoff; adjust `--limit` or `--chunk-size` for unstable uplinks. |
| `NOT_FOUND` | Verify `vid` / `draft` / `template` / `season_id` / `episode_id` (note `season remove` takes `episode_id`, not `aid`). |
