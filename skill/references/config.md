# Reference: configuration (`dc.toml`)

`dc` reads an optional TOML config file. Search order, first hit wins:

1. `--config <path>` (overrides everything; a missing file is a hard error)
2. `$DC_CONFIG` (full path; a missing file warns on stderr and the search continues)
3. platform config dir: `%APPDATA%/dc/dc.toml` on Windows, else
   `$XDG_CONFIG_HOME/dc/dc.toml` or `~/.config/dc/dc.toml`

No file anywhere: built-in defaults, silently — zero-config runs exactly as before.

Every setting resolves as `--flag` > environment > config file > built-in default.
Boolean env vars accept `1/true/yes/on` and `0/false/no/off`.

| flag | env | config key |
|---|---|---|
| `--config <path>` | `$DC_CONFIG` | — (selects the file itself) |
| `--json` / `--dry-run` / `--fresh` / `--type` | `DC_JSON` / `DC_DRY_RUN` / `DC_FRESH` / `DC_TYPE` | `[defaults] json` / `dry_run` / `fresh` / `typing` |
| `--timeout N` | `DC_TIMEOUT` | `[defaults] timeout_secs` |
| `-n N` | `DC_N` | `[defaults] n` |
| `--width N` | `DC_WIDTH` | `[defaults] width` |
| `--cdp URL` | `DC_CDP` | `[defaults] cdp` |
| `--since` / `--before` / `--author X` | `DC_SINCE` / `DC_BEFORE` / `DC_AUTHOR` | `[defaults] since` / `before` / `author` |
| `--listen PORT` | `DC_LISTEN` | `[daemon] port` |
| `--idle SECS` | `DC_IDLE` | `[daemon] idle_timeout_secs` |
| — | `DC_CACHE_TTL` | `[defaults] cache_ttl_secs` |
| — | `DC_AUTO_SPAWN` | `[daemon] auto_spawn` |
| `--token <t>` | `$DISCORD_TOKEN` | `token_env` / `token_cmd` / `token_envfile` (references only) |
| `--account <id>` | `DC_ACCOUNT` | `[defaults] account` |

`DC_BROWSER` / `DC_BROWSER_PROFILE` are unchanged and not config-file keys.

`[daemon]` owns `port` (default 8790 — the loopback port the daemon binds and the client
dials), `idle_timeout_secs` (600), `auto_spawn` (true; false runs commands in-process
instead of spawning a daemon). The daemon binds 127.0.0.1 only, always.

Example:

```toml
[daemon]
port = 8790
idle_timeout_secs = 600
auto_spawn = true

[defaults]
json = false
timeout_secs = 60
n = 10
width = 80
cache_ttl_secs = 30
account = "work"        # see accounts.md

token_env = "DISCORD_TOKEN"
```

## Token references (secrets never in the file)

Top-level keys, resolved at runtime and held in memory only — first set wins:

```toml
token_env = "DISCORD_TOKEN"        # read this env var
token_envfile = "/run/dc-token"    # raw token line, or KEY=value (DISCORD_TOKEN wins)
token_cmd = "pass show discord"    # run this command, take stdout
```

Effective token order: `--token` → `$DISCORD_TOKEN` → `.env` (`./`, `$HOME`, or next to
the binary) → config reference → CDP browser. A token literal in the file is refused: a
`token = "..."` key, or any string matching the Discord token shape (even a run embedded
in a longer string, e.g. inside `token_cmd`), makes `dc` warn on stderr and exit 2. The
offending value is never printed, and TOML parse errors report line/column with any
token-shaped run redacted. Prefer env/.env over `--token` — argv is visible in the
process list.

Unknown dash-flags are not fatal: the parser forwards them into the positional args in
order, so subcommand-local flags (e.g. `dc profile status hi --emoji x`) work end-to-end.

Related: [accounts.md](accounts.md) (`[accounts.*]`, envelope v2),
[mcp.md](mcp.md) (`[mcp]` policy matrix).
