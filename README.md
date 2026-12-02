# dc — low-profile Discord CLI for agents

A single-binary Discord client built for scripted/agent use: short commands, compact
output, no TUI, and a warm daemon so reads come back in tens of milliseconds.

```
dc me                                  who the token belongs to
dc dms                                 DM / group channels with ids
dc read <ch> -n 10                     recent messages, id author: text
dc find <ch> <needle>                  id of the newest message containing needle
dc send <ch> <text>                    plain message
dc reply <ch> <msg_id> <text>          message with an exact quote
dc del <ch> <msg_id>                   delete own message
dc poll <ch> --since <id>              only messages newer than id
dc stop                                stop the daemon
dc serve                               run the daemon (auto-spawned)
dc mcp                                 stdio MCP server for agent hosts (Phase 2)
```

`--json` on any command returns one compact JSON line. `--dry-run` on `send`/`reply`
prints the payload instead of posting. `<ch>` accepts a numeric channel id, `me`, or a
case-insensitive substring of a DM/group name.

## Install

```bash
cargo build --release
# binary at target/release/dc (dc.exe on Windows)
```

Three dependencies: `ureq` (rustls TLS), `serde_json`, and `toml` (config files). The CDP
websocket used for the optional browser-token path is hand-rolled on `TcpStream`, so no
websocket crate.

## Token

Resolution order, first hit wins:

1. `--token <t>` (argv is logged — avoid)
2. `$DISCORD_TOKEN`
3. a `.env` file: `./.env`, `$HOME/.env`, or next to the binary
4. CDP — read `localStorage['token']` from a Discord page on `127.0.0.1:9222`

With 1-3 the browser is never touched; the CLI works headless. Only step 4 needs a
Chromium running with remote debugging — and if none is running, `dc` **launches one
itself** (dedicated profile, `--remote-debugging-port=9222`, opening the Discord channel),
then reads the token. No shortcut, no manual step; log in once in that window and the
profile remembers it.

```bash
# ~/.env
DISCORD_TOKEN=your-user-token
```

Override the binary or profile dir with `DC_BROWSER` / `DC_BROWSER_PROFILE` if the
defaults (Helium, Chrome, Edge) don't fit.

The token is read once, held in the daemon's memory, and never written, logged, or
echoed on errors.

## Configuration

`dc` reads an optional TOML config file. Search order, first hit wins:

1. `--config <path>` (overrides everything; a missing file is a hard error)
2. `$DC_CONFIG` (full path; a missing file warns on stderr and the search continues)
3. platform config dir: `%APPDATA%/dc/dc.toml` on Windows, else
   `$XDG_CONFIG_HOME/dc/dc.toml` or `~/.config/dc/dc.toml`

No file anywhere means built-in defaults, silently — zero-config behaviour is identical
to before config files existed.

Every setting resolves with the same precedence chain:

```
--flag  >  environment variable  >  config file  >  built-in default
```

| flag | env var | config key |
|---|---|---|
| `--config <path>` | `$DC_CONFIG` | — (selects the file itself) |
| `--json` | `DC_JSON` | `[defaults] json` |
| `--dry-run` | `DC_DRY_RUN` | `[defaults] dry_run` |
| `--fresh` | `DC_FRESH` | `[defaults] fresh` |
| `--type` | `DC_TYPE` | `[defaults] typing` |
| `--timeout <secs>` | `DC_TIMEOUT` | `[defaults] timeout_secs` |
| `-n <n>` | `DC_N` | `[defaults] n` |
| `--width <n>` | `DC_WIDTH` | `[defaults] width` |
| `--cdp <url>` | `DC_CDP` | `[defaults] cdp` |
| `--since <id>` | `DC_SINCE` | `[defaults] since` |
| `--before <id>` | `DC_BEFORE` | `[defaults] before` |
| `--author <uid>` | `DC_AUTHOR` | `[defaults] author` |
| `--listen <port>` | `DC_LISTEN` | `[daemon] port` |
| `--idle <secs>` | `DC_IDLE` | `[daemon] idle_timeout_secs` |
| — | `DC_CACHE_TTL` | `[defaults] cache_ttl_secs` |
| — | `DC_AUTO_SPAWN` | `[daemon] auto_spawn` |
| `--token <t>` | `$DISCORD_TOKEN` | `token_env` / `token_cmd` / `token_envfile` (references only, see below) |

Boolean env vars accept `1/true/yes/on` and `0/false/no/off`. `DC_BROWSER` /
`DC_BROWSER_PROFILE` are unchanged and not config-file keys.

`[daemon]` also owns `port` (default 8790 — the loopback port the daemon binds and the
client dials), `idle_timeout_secs` (600), and `auto_spawn` (true; when false, commands
run in-process instead of spawning a daemon). The daemon binds 127.0.0.1 only, always.

`[defaults] account` and the `[accounts.*]` / `[mcp]` sections are reserved for later
phases: they parse without error, are ignored by the CLI, and stay reachable through
the same loader.

Token references in the config file (top level), resolved at runtime and held in memory
only — first set wins:

```toml
token_env = "DISCORD_TOKEN"        # read this env var
token_envfile = "/run/dc-token"    # file: raw token line, or KEY=value (DISCORD_TOKEN wins)
token_cmd = "pass show discord"    # run this command, take stdout
```

A token literal in the file is refused: a `token = "..."` key, or any string value
matching the Discord token shape, makes `dc` warn on stderr and exit with code 2. The
offending value is never printed. Effective token order: `--token` → `$DISCORD_TOKEN` →
`.env` → config reference → CDP.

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

token_env = "DISCORD_TOKEN"
```

## Architecture

```
dc <cmd> ── loopback 127.0.0.1:8790 ──► dc serve (warm)
                                         ├─ token in memory
                                         ├─ ureq agent, keep-alive TLS
                                         └─ message cache, 30s TTL
```

The client is a thin proxy: it forwards argv as one JSON line and prints the reply. If
nothing is listening it spawns `dc serve` detached and retries for 600ms. The daemon
idles out after 10 minutes (`--idle`) and `--fresh` bypasses the cache.

Measured on a Sydney connection (Discord's API is in the US):

| path | time |
|---|---|
| cold, first call (spawn + token + fetch) | 947ms, once |
| `read`, cached | 29-34ms |
| `read --fresh` (REST) | 360-390ms |
| any single REST call (`me`) | 275-350ms |
| `send` (REST POST) | ~535ms |

The REST floor is distance, not code: `curl` TTFB to `/api/v9/users/@me` is 340-390ms
cold from Sydney, and a warm connection only saves 50-70ms. Sub-100ms is only reachable
for cached reads.

## MCP server (`dc mcp`)

`dc mcp` runs a stdio MCP server (official Rust SDK `rmcp`) for agent hosts. It is a
thin client of the same loopback daemon: each tool call is mapped to the argv the CLI
would send, forwarded as one JSON line to 127.0.0.1:8790, and the daemon's reply text
becomes the tool result. If no daemon is listening, `dc mcp` spawns one and retries,
exactly like the CLI. The token never crosses the MCP surface — tools never take or
return it, and the daemon holds it.

```toml
# dc.toml — v0 honours only this switch (the full policy matrix is Phase 6)
[mcp]
enabled = true   # default; false makes `dc mcp` exit non-zero
```

Tool surface v0 (`serve`, `stop`, `watch` internals and `attach` are never exposed —
local file paths stay off the MCP surface):

| tool | maps to | hints |
|---|---|---|
| `discord_me` | `dc me` | read-only |
| `discord_dms` | `dc dms [-n limit]` | read-only |
| `discord_channels` | `dc channels <guild> [needle]` | read-only |
| `discord_read` | `dc read <ch> [-n] [--fresh] [--before id]` | read-only |
| `discord_find` | `dc find <ch> <needle>` | read-only |
| `discord_poll` | `dc poll <ch> --since <id>` | read-only |
| `discord_send` | `dc send <ch> <text>` | write, **dry_run defaults to true** |
| `discord_reply` | `dc reply <ch> <msg_id> <text>` | write, **dry_run defaults to true** |
| `discord_del` | `dc del <ch> <msg_id>` | write, **destructive** |
| `discord_typing` | `dc typing <ch>` | write (typing indicator only) |

`dry_run` defaults to `true` on `discord_send`/`discord_reply`: the tool returns the
payload and posts nothing unless the caller explicitly passes `"dry_run": false`.
Read-only tools carry `readOnlyHint: true`; `discord_del` carries `destructiveHint:
true`, so hosts can pre-authorize reads and gate writes. Read tools default to
`"json": true` output.

Consumers: rig-side agent profiles connect over stdio (`dc mcp` as the server command
in the host's MCP config). Cloud agents cannot reach a loopback daemon — that is
accepted, not worked around.

## Agent skill

`skill/SKILL.md` is the operating manual for an agent driving this CLI: one call per
reply cycle, `watch` for idle presence vs `sleep`+`read` when a person is waiting on
you, `--since` discipline so you never answer yourself, embed/sticker rendering,
absolute paths for `dc attach`, and the DOM fallback for when no token can be
resolved. Copy the directory into your agent's skills folder to load it.

- `skill/references/cli.md` — daemon internals, token resolution, failure modes
- `skill/references/api-reply.md` — REST reply recipe and token rules
- `skill/references/timing.md` — latency budget and polling loop

## Warning

This drives the Discord REST API with a **user token**, which is self-botting under
Discord's Terms of Service and can get an account terminated. Use it on an account you
can afford to lose, or not at all.
