---
name: biliup-analytics
description: Analyze Bilibili creator performance overview, per-video engagement rates, multi-video comparisons, local metric snapshots and growth trends, and weekly/monthly CSV or JSON reports.
---

# biliup-analytics

Use this skill to collect and analyze creator metrics, track follower/view growth over time via local snapshots, compare published videos side by side, and export reports.

## When to Use

- Summarizing channel performance over the past 7, 30, or 90 days.
- Drilling into a single video's engagement ratio, coin/favorite/like rates, and per-page stats.
- Comparing two or more videos side by side to evaluate titles, timing, or topics.
- Saving periodic local metric snapshots and diffing growth deltas.
- Generating weekly/monthly creator reports or exporting RFC 4180 CSV / JSON files.

## Standard Commands

```bash
biliup --json analytics overview --days 30
biliup --json analytics snapshot save
biliup --json analytics snapshot list
biliup --json analytics report --period weekly
biliup --json analytics export --format json
```

```text
biliup --json analytics overview [--days 7|30|90]
biliup --json analytics video <vid>
biliup --json analytics compare <vid1> <vid2> [<vid3>...]
biliup --json analytics snapshot diff [<from_snapshot>] [<to_snapshot>]
biliup --json analytics report [--period weekly|monthly] [--days <N>]
biliup --json analytics export [--format json|csv] [--output <file>]
```

Snapshots are stored locally under `<config_dir>/analytics/snapshots/*.json`.

## Write Safety & Confirmation Rules

- Analytics reads (`overview`, `video`, `compare`, `snapshot list/diff`, `report`) are **read-only**.
- `snapshot save` and `analytics export --output <file>` write local files only; confirm before overwriting an existing report path.
- Never publish or leak raw private cookie credentials when sharing generated reports.

## Error Code Recovery

| Code | Recovery |
| --- | --- |
| `AUTH_REQUIRED` / `AUTH_EXPIRED` | Creator center metrics require an active login; load `biliup-auth` to refresh or log in. |
| `RATE_LIMITED` | Increase interval between snapshot runs and retry with backoff. |
| `NOT_FOUND` | Check `vid` or list available snapshots via `biliup --json analytics snapshot list`. |
| `UPSTREAM_ERROR` | Creator center APIs may be restricted; `analytics overview` automatically falls back to space stats + archive listings when possible. Report any remaining upstream error clearly. |
