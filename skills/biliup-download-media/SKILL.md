---
name: biliup-download-media
description: Download videos, audio, covers, subtitles, and multi-page series across 12 supported platforms, inspect FLV metadata, and process local media (info, repair, remux, clip, split, concat, mux, keyframes, thumbnail, danmaku burn-in, transcribe, highlights).
---

# biliup-download-media

Use this skill for multi-platform VOD/live downloads and local post-processing via `biliup media` (including pure-Rust FLV/HLS/MP4 fallback operations that work even without FFmpeg).

## When to Use

- Listing available qualities or downloading videos/audio/covers/subtitles/multi-page series from supported platforms (Bilibili, YouTube, TikTok, Douyin, Kuaishou, Xiaohongshu, Weibo, AcFun, Twitch, Vimeo, X/Twitter, and direct media URLs).
- Inspecting FLV metadata (`dump-flv`) or local video/audio stream properties (`media info`).
- Repairing damaged `.flv`/`.ts` recordings, remuxing, clipping, splitting, concatenating, extracting audio, or muxing video+audio.
- Generating thumbnails/keyframes, burning XML/ASS danmaku into video (`danmaku-factory` + FFmpeg), transcribing speech (OpenAI-compatible ASR), or detecting highlight clip ranges.

## Standard Commands

### Multi-Platform Download

```text
biliup --json download <url> --list-formats
biliup --json download <url> --quality 1080p --output "./video/{title}"
biliup --json download <url> --page 2 --vod
biliup --json download <url> --all-pages
biliup --json download <url> --audio-only
biliup --json download <url> --cover-only
biliup --json download <url> --subtitle-only
biliup --json download <url> --live --split-size 2G
biliup --json download <url> --live --split-time 1h
```

Note: `--quality`, `--list-formats`, `--page`, and `--vod` conflict with `--live`.

### Local Media Toolbox

```text
biliup --json dump-flv <file.flv>
biliup --json media info <file>
biliup --json media repair <input> [--output <out>]
biliup --json media remux <input> <output>
biliup --json media clip <input> --start <time> --end <time> -o <out>
biliup --json media split <input> --segment-time <dur>
biliup --json media concat <inputs...> -o <out>
biliup --json media extract-audio <input> -o <out>
biliup --json media mux --video <video> --audio <audio> -o <out>
biliup --json media keyframes <input>
biliup --json media thumbnail <input> [--at 00:00:05] -o <cover.jpg>
biliup --json media render-danmaku --video <video> --danmaku <danmaku.xml|ass> -o <out.mp4>
biliup --json media transcribe <input> [-o <out.srt|json>]
biliup --json media highlights <video_or_danmaku> [--subtitle <srt|json>] [--top 5]
```

## Write Safety & Confirmation Rules

- Before downloading large files or multi-page series, run `download <url> --list-formats --json` first to inspect size/quality/codec options and confirm the output path with the user.
- For `media` commands that write or overwrite outputs, check destination paths and use `--dry-run` where supported; never silently overwrite source recordings.
- For `media transcribe`, ensure the user has configured an OpenAI-compatible ASR endpoint/key (otherwise show the configuration hint instead of inventing credentials).
- For protected or member-only VODs, pass `--account <name>` or `-u <cookies.json>` only for the matching domain; never leak cookies across domains.

## Error Code Recovery

| Code | Recovery |
| --- | --- |
| `UNSUPPORTED_PLATFORM` | Report unsupported host/format; suggest checking `download --list-formats` or installing an extractor plugin (`biliup-automation`). |
| `AUTH_REQUIRED` / `AUTH_EXPIRED` | Higher qualities or member-only content require valid cookies for that platform (`biliup-auth`). |
| `RATE_LIMITED` / `TIMEOUT` / `NETWORK_ERROR` | Retry with backoff (downloads resume safely via `.part` files) or configure `-p/--proxy`. |
| `INVALID_ARGUMENT` | Check conflicting flags (e.g., `--vod` vs `--live`, `--quality` vs `--live`) via `biliup --json schema download`. |
| `INTERNAL_ERROR` | Run `biliup doctor` to check FFmpeg/ffprobe availability, render fonts, and writable disk space. |
