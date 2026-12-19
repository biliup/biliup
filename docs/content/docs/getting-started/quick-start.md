+++
title = "Quick Start"
description = "One-page summary of how to install and run biliup."
date = 2021-05-01T08:20:00+00:00
updated = 2026-12-16T00:00:00+00:00
draft = false
weight = 20
sort_by = "weight"
template = "docs/page.html"

[extra]
language_code = "en-US"
lead = "Install and start the biliup live-stream recording, editing, and Bilibili upload service."
toc = true
top = false
+++

## Requirements

`biliup` ships as a standalone native Rust application with an embedded WebUI and built-in `mesio` / `stream-gears` downloaders — **Python is not required** to run the server or CLI.

> **Note:** The PyPI `biliup` package (`pip install biliup`) only provides `stream_gears` Python library bindings and does not include the `biliup` CLI or Web server.

Optional external tools:
- **FFmpeg**: required when using the `ffmpeg` downloader, video masking, danmaku burn-in, remuxing, or frame-accurate clipping (already bundled in the Windows Desktop installer and official Docker image).
- **yt-dlp** / **streamlink**: required for platforms such as YouTube, niconico, or generic `http(s)` extractor fallback (already bundled in the official Docker image).

## Run biliup Directly

### Option 1: npm (`@biliup/cli`)

```bash
npx @biliup/cli server --auth
# or install globally:
npm i -g @biliup/cli
biliup server --auth
```

### Option 2: GitHub Releases (Desktop & Native CLI)

- **Windows Desktop**: Download `biliup_*_x64-setup.exe` (or `.msi`) from [GitHub Releases](https://github.com/biliup/biliup/releases/latest) and launch it directly.
- **Linux / macOS / Windows CLI**: Download the matching `biliupR-*` archive from [GitHub Releases](https://github.com/biliup/biliup/releases/latest), extract `biliup` together with the `render-tools/` directory, and start the server:

```bash
mkdir -p biliup-work && cd biliup-work
biliup server --auth
```

Visit `http://127.0.0.1:19159/` in your browser and set the initial `biliup` administrator password on first visit.

> By default `biliup server` binds to `127.0.0.1:19159` (loopback only). To access the WebUI from another machine on a trusted LAN, pass `--bind 0.0.0.0 --auth`:
>
> ```bash
> biliup server --bind 0.0.0.0 --auth
> ```

### Option 3: Docker / Docker Compose

Using `docker compose` (with the repository [`docker-compose.yml`](https://github.com/biliup/biliup/blob/master/docker-compose.yml)):

```bash
docker compose up -d
```

Or with `docker run` (the container entrypoint runs `biliup server --bind 0.0.0.0 --auth` by default):

```bash
docker run -d --name biliup \
  --restart unless-stopped \
  -p 19159:19159 \
  -v "$(pwd)/data:/opt" \
  ghcr.io/biliup/caution:latest
```

Open `http://<your-ip>:19159/` immediately after starting the container to register the `biliup` administrator password. Recordings and `data/data.sqlite3` are persisted in the mounted `/opt` volume.

## Configuration

You can log into Bilibili, create upload templates, and add live rooms directly in the WebUI (`data/data.sqlite3`), or pass an optional [`config.toml`](https://github.com/biliup/biliup/tree/master/public/config.toml) / [`config.yaml`](https://github.com/biliup/biliup/tree/master/public/config.yaml) file via `--config`:

```toml
# config.toml
[streamers."1xx直播录像"]
url = ["https://www.twitch.tv/1xx"]
tags = ["biliup"]

[streamers."2xx直播录像"]
url = ["https://www.twitch.tv/2xx"]
tags = ["biliup"]
```

```yaml
# config.yaml
streamers:
  xxx直播录像:
    url:
      - https://www.twitch.tv/xxx
    tags:
      - biliup
```

Start the server with the configuration file:

```bash
biliup server --auth --config ./config.toml
```
