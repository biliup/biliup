---
name: biliup-auth
description: Manage biliup multi-account Bilibili login credentials, session refresh, legacy cookie files, and local/remote server contexts.
---

# biliup-auth

Use this skill when authenticating Bilibili accounts, switching between multiple accounts, refreshing expired credentials, or pointing `biliup` at a local workspace vs. a remote `biliup server`.

## When to Use

- First-time login or re-login after `AUTH_REQUIRED` / `AUTH_EXPIRED`.
- Switching between creator, test, or bot accounts (`--account`).
- Checking account status (`uid`, nickname, expiration) without leaking cookie secrets.
- Managing `local` and `remote` execution contexts (`--context`).
- Migrating or integrating with legacy `-u/--user-cookie cookies.json`.

## Credential Resolution Precedence

1. Explicit non-default `-u / --user-cookie <path>` (highest priority; legacy compatibility).
2. Explicit `--account <name>` -> `<config_dir>/accounts/<name>.json`.
3. Active default account configured via `biliup auth switch <name>`.
4. Fallback `cookies.json` in the current working directory.

`<config_dir>` resolves to `$BILIUP_CONFIG_DIR` if set, otherwise `dirs::config_dir()/biliup`.

## Standard Commands

### Account Management

```bash
biliup --json auth status
biliup --json auth list
biliup --json auth refresh
biliup --json auth export-meta
```

```text
biliup auth login [--name <name>] [--method qrcode|browser|web-cookies|webqr-cookies|sms|password] [--activate]
biliup auth switch <name>
biliup auth import <cookie_file> --name <name> [--activate]
biliup auth logout [--name <name>] --dry-run --json
biliup auth logout [--name <name>] --yes --json
```

Legacy single-cookie equivalents remain available:

```bash
biliup login
biliup renew
```

### Context Management (Local vs Remote Server)

```bash
biliup --json context list
biliup --json context show
```

```text
biliup context set <name> --kind remote --server-url <http://host:19159> [--activate]
biliup context use <name>
biliup context delete <name> --dry-run --json
biliup context delete <name> --yes --json
biliup --context <name> --json record list
```

## Write Safety & Confirmation Rules

- `auth logout` and `context delete` remove local credential/context files. Run with `--dry-run --json --no-interactive` first, present the target name and effects to the user, and execute with `--yes` only after confirmation.
- Never print raw `SESSDATA`, `bili_jct`, `DedeUserID__ckMd5`, `access_token`, `refresh_token`, or raw cookie JSON into chat or logs. Rely on `--json` auto-redaction.
- In non-interactive environments, `auth login` requires QR/interactive confirmation (`INTERACTION_REQUIRED`); ask the user to complete login interactively or import an approved cookie file.

## Error Code Recovery

| Code | Recovery |
| --- | --- |
| `AUTH_REQUIRED` | Run `biliup --json auth list`; if accounts exist switch via `auth switch`, otherwise ask the user to run `biliup auth login`. |
| `AUTH_EXPIRED` | Try `biliup --json auth refresh` first. If refresh fails, ask the user to re-authenticate with `biliup auth login`. |
| `INTERACTION_REQUIRED` | Stop automated retry and ask the user to run the interactive login command in a terminal. |
| `CONFIRMATION_REQUIRED` | Re-run with `--dry-run --json`, show the preview, obtain user consent, then re-run with `--yes`. |
| `READ_ONLY_MODE` | Avoid `logout`/`switch`/`set`/`delete` while `--read-only` is active. |
| `NETWORK_ERROR` / `TIMEOUT` | Verify proxy (`-p/--proxy`) or remote context URL with `biliup doctor` and retry with backoff. |
