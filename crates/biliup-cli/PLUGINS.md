# Biliup Plugin Development Guide

`biliup` supports out-of-process plugins stored under `<config_dir>/plugins/<name>/` (where `<config_dir>` is `$BILIUP_CONFIG_DIR` or your OS config directory + `/biliup`).

## Directory Structure

```text
<config_dir>/plugins/<name>/
├── plugin.json      # Required plugin manifest
├── entrypoint       # Executable script or binary (relative path)
├── SKILL.md         # Optional Agent Skill instructions
└── README.md        # Optional documentation
```

## Quick Start

Scaffold a runnable example plugin:

```bash
biliup plugin init ./my-plugin --kind command
biliup plugin install ./my-plugin
biliup plugin doctor my-plugin
biliup plugin run my-plugin -- --hello world
```

## Manifest (`plugin.json`)

```json
{
  "name": "my-plugin",
  "version": "0.1.0",
  "description": "Custom biliup command plugin",
  "kind": "command",
  "entrypoint": "run.sh",
  "min_biliup_version": "1.4.0",
  "max_biliup_version": "2.0.0",
  "sha256": "<64-char-lowercase-hex>",
  "source_url": "https://example.com/my-plugin/plugin.json",
  "permissions": ["network"],
  "commands": [
    {
      "name": "hello",
      "description": "Print a structured JSON greeting",
      "args": ["--message <text>"],
      "mutating": false,
      "examples": ["biliup plugin run my-plugin -- --message world"]
    }
  ],
  "skills": ["SKILL.md"]
}
```

> **Note on `commands[].args`**: `biliup commands` and `biliup schema` support both compact CLI shorthand strings (e.g. `"--message <text>"`, `"<input>"`) and structured argument objects (e.g. `{"name": "input", "type": "path", "required": true}`). Plugins disabled via `biliup plugin disable <name>` (persisted in `<config_dir>/plugins/state.json`) are automatically hidden from command discovery and blocked from execution.

### Supported `kind` Values

- `extractor` — Custom site / stream extractor
- `downloader` — Custom media downloader
- `uploader` — Custom upload target or line
- `postprocessor` — Post-recording / post-download media processor
- `asr` — Speech-to-text / subtitle transcription provider
- `notifier` — Notification / webhook forwarder
- `command` — General-purpose CLI subcommand extension

## Security & Least-Privilege Permissions

Plugins declare the minimal permissions they need in `permissions`:

| Permission | Effect |
| --- | --- |
| `network` | Allows outbound network proxy variables; without it `BILIUP_PLUGIN_NO_NETWORK=1` is set |
| `filesystem` | Passes `BILIUP_WORK_DIR` to the plugin environment |
| `credentials` | **High sensitivity.** Must be explicitly granted via `--grant credentials`. Without it, `biliup` never passes cookie paths or credential environment variables to the plugin subprocess |
| `subprocess` | **High sensitivity.** Declares that the plugin spawns child processes |

### Integrity & Compatibility Checks

- `biliup plugin install`, `upgrade`, `doctor`, and `run` verify:
  1. Valid plugin name (`^[a-z0-9][a-z0-9_-]{0,63}$`) with no path traversal.
  2. `entrypoint` and `skills` stay strictly within the plugin directory.
  3. SemVer compatibility against `min_biliup_version` and `max_biliup_version`.
  4. SHA-256 integrity of `entrypoint` against `plugin.json` and `--sha256`.

## Health Check Contract

`biliup plugin doctor` invokes `<entrypoint> --health-check` with a sandboxed environment. Exit code `0` indicates healthy; optional JSON stdout such as `{"status":"ok","details":"ready"}` is included in diagnostics.

## Output Convention

When writing machine-readable output, emit valid JSON to `stdout` and send all diagnostic logs to `stderr`.
