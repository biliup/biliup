---
name: biliup
description: Use the biliup command-line tool to start the WebUI server, run recording tasks from config files, inspect help, and operate common upload/download commands.
---

# biliup

Use this skill when the user wants to install or operate the `biliup` command-line tool.

`biliup` can start the WebUI server, run recording tasks from config files, log in, upload videos, append videos, inspect video information, download videos, list uploaded videos, and manage the user's collections (合集).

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

## Operation flow

When the user asks to start the WebUI server with authentication, use:

```bash
biliup server --auth
```

When the user provides an address or port, include them explicitly:

```bash
biliup server --bind 0.0.0.0 --port 19159 --auth
```

When the user asks to run from a biliup 1.0.7 style config file, use:

```bash
biliup server --config config.toml
```

Replace `config.toml` with the user's config file path.

When the user wants to run the server in the background on Linux or macOS, use:

```bash
nohup biliup server --auth &
```

When the user asks to manage their collections (合集), use the `season` subcommands. They read the login from the cookie file (`-u/--user-cookie`, default `cookies.json`), so run `biliup login` first if it does not exist. Add `--json` for machine-readable output.

```bash
biliup season list
biliup season sections <season_id>
biliup season add <section_id> --vid <BV or av>
biliup season remove <episode_id>
biliup season sort <section_id> <episode_id>...
```

`list` shows season and section IDs; `sections` shows each episode's `episode_id` (not the aid), which `remove` and `sort` take. `add` looks up the cid and title automatically and accepts `--vid` more than once. `sort` moves the listed episodes to the front in the given order and keeps the rest in their current order; `--reverse` reverses the whole section instead.

## Help flow

When the user asks what commands are available, show:

```bash
biliup --help
```

When the user asks about server options, show:

```bash
biliup server --help
```

When the user asks about a specific command, use:

```bash
biliup <command> --help
```

Replace `<command>` with the requested subcommand.

## Commands

The CLI includes these subcommands:

```text
login
renew
upload
append
show
comments
reply
dump-flv
download
server
season
user
list
```

When generating a command, include the concrete paths required by that command, such as cookie files, config files, and video file paths.
