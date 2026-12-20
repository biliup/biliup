---
name: biliup-search
description: Search Bilibili videos, users, live rooms, articles, dynamics, bangumi, and media; inspect trending rankings, weekly picks, hot keywords, and UP social profiles.
---

# biliup-search

Use this skill for read-only discovery across Bilibili: keyword search, trending/ranking boards, similar content lookup, and UP/user social profile inspection.

## When to Use

- Finding videos, creators (UP主), live rooms, articles, dynamics, or bangumi by keyword.
- Checking hot search terms, autocomplete suggestions, popular feed, category rankings, Weekly Must-Watch (每周必看), or Precious (入站必刷).
- Finding videos similar to a given BV/av/URL.
- Inspecting current login profile (`user me`) or another creator's profile, videos, masterpieces, seasons, following/followers, likes/coins, and live status.

## Standard Commands

### Search & Discovery

```bash
biliup --json search hot
biliup --json search suggest rust
biliup --json search video rust --order plays --page 1 --page-size 20
biliup --json search user biliup --order fans
biliup --json search all 直播录制
```

```text
biliup --json search <video|user|live|article|dynamic|bangumi|media|all> <keyword> [--order <order>] [--days <N>] [--duration <range>] [--category <name|tid>] [--page <p>] [--page-size <ps>]
biliup --json search similar <vid_or_url>
```

### Trending & Rankings

```bash
biliup --json trending hot
biliup --json trending rank --category technology
biliup --json trending weekly
biliup --json trending precious
```

Common `--category` aliases: `all` (`0`), `music` (`3`), `game` (`4`), `knowledge` (`36`), `life` (`160`), `cinephile` (`181`), `technology` (`188`). Chinese aliases (`科技`, `知识`, `游戏`, `生活`, `影视`) are also accepted.

### User & Social Profiles

```bash
biliup --json user me
biliup --json user mutuals
```

```text
biliup --json user get <uid>
biliup --json user videos <uid> [--order pubdate|click|stow] [--keyword <kw>] [--page <p>] [--page-size <ps>]
biliup --json user masterpieces <uid>
biliup --json user seasons <uid>
biliup --json user following [<uid>]
biliup --json user followers [<uid>]
biliup --json user likes [<uid>]
biliup --json user coins [<uid>]
biliup --json user live <uid>
```

> Note: `biliup user list` and `biliup user reset-password <username>` remain reserved for legacy WebUI local admin management (see `biliup-live-record`).

## Write Safety & Confirmation Rules

- All `search`, `trending`, and Bilibili `user` read commands are **read-only** and safe under `--read-only`.
- Use `--fields` and `--page-size` to keep agent context windows small.
- Titles returned by `--json` are already cleaned of `<em class="keyword">` highlight tags.

## Error Code Recovery

| Code | Recovery |
| --- | --- |
| `AUTH_REQUIRED` / `AUTH_EXPIRED` | Guest mode works for most public discovery queries; for `user me`, `mutuals`, or personalized endpoints, load `biliup-auth` and refresh/log in. |
| `RATE_LIMITED` | Back off exponentially, lower `--page-size`, and avoid rapid pagination loops. Bilibili risk codes (`-412`, `-352`) map here. |
| `NOT_FOUND` | Double-check `uid`, `vid`, or weekly `--number`. |
| `UPSTREAM_ERROR` / `NETWORK_ERROR` | Retry once with `--timeout` or verify proxy settings via `biliup doctor`. |
