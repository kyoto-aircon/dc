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
dc accounts                            list configured accounts + live identity

dc profile show                        display name, pronouns, about, avatar/banner, colours, status
dc profile set display-name|pronouns|about <text>
dc profile set avatar|banner <path|url>   decoded, resized, sent as a data URI
dc profile set colors <#rrggbb> <dark|light>
dc profile status <text> [--emoji e] [--expire 30m|1h|1d]
dc profile status clear
dc stop                                stop the daemon
dc serve                               run the daemon (auto-spawned)
dc mcp                                 stdio MCP server for agent hosts (Phase 2)
```

`--json` on any command returns one compact JSON line. `--dry-run` on `send`/`reply`
prints the payload instead of posting; on every `dc profile` write it prints the exact
request (method, route, redacted auth header, payload with data URIs shrunk to a length)
and sends nothing. `<ch>` accepts a numeric channel id, `me`, or a
case-insensitive substring of a DM/group name.

## Profile commands (Phase 4)

Profile writes map to API v9 like this: display name and avatar are user-object fields
(`PATCH /users/@me`), pronouns, about, banner and accent colour are profile fields
(`PATCH /users/@me/profile`), theme and custom status are settings
(`PATCH /users/@me/settings`). `dc profile show` reads all three GETs. Images are
decoded with the `image` crate, capped on the longest side (1024 px avatar, 1920 px
banner), re-encoded as PNG and sent as a base64 data URI. Profile-local flags
`--emoji`/`--expire` are parsed after `dc profile` (the global arg parser forwards
unknown dash-flags into `rest`, so they work end-to-end). Image sources: a local path
or an `https://` URL only — plain `http://` is refused — and both remote and local
input are capped at 25 MB with a clean error on excess (no silent truncation). Decoding
runs under `image::Limits` (8192 px per side, 64 MiB of allocations), so a decompression
bomb fails at decode instead of OOMing. `--dry-run` on an image write prints the request
with a placeholder payload and never fetches or decodes the source. `--expire` is
checked arithmetic capped at one year.

## Parity commands (Phase 5)

```
dc edit <ch> <msg-id> <text...>                 edit your message (PATCH)
dc react <ch> <msg-id> add <emoji>              add a reaction
dc react <ch> <msg-id> remove <emoji>           remove your reaction
dc react <ch> <msg-id> list                     reactions on a message
dc pin <ch> add <msg-id> | remove <msg-id>      pin / unpin
dc pin <ch> list                                pinned messages
dc thread <ch> <msg-id|new> <name> [text...]    start a thread (optionally post in it)
dc treply <ch> <msg-id> <text...>               reply in a thread
dc esend <ch> [text...] [embed opts...]          send with a structured embed
dc ereply <ch> <msg-id> [text...] [embed opts]  reply with a structured embed
dc after <ch> <after-id> [-n N]                 page forward through history
dc ack <ch> [msg-id]                            mark channel (up to msg) read
dc unread [guild]                               last_message_id per channel
dc user <id|name>                               user profile lookup
dc requests [in|out|all]                        pending friend requests
dc blocks                                       blocked users
dc friend-add|friend-accept <id|name>           send / accept friend request
dc friend-deny <id|name>                        deny / remove relationship
dc block|unblock <id|name>                      block / unblock
```

Embed options on `esend`/`ereply` are positional `key=value` tokens: `title=`,
`desc=`, `color=#rrggbb`, `url=`, `footer=`, `image=`, `thumb=`, `field=Name:Value`,
`fieldi=Name:Value` (inline); remaining tokens are the message content.
All write-side commands honor `--dry-run`. `dc after` validates `--before` as a
snowflake cursor and percent-encodes it into the query string. The rate limiter
treats `X-RateLimit-Reset-After` as authoritative; the epoch `X-RateLimit-Reset`
may only extend the wait, clamped to 60 s, so a skewed server clock cannot park
a bucket. See PARITY.md for the full
feature → command → endpoint table and non-goals.

## Install

Via Scoop (Windows), using the personal bucket on GitLab:

```powershell
scoop bucket add npid https://gitlab.com/npid-ultimate/scoop-bucket.git
scoop update
scoop install dc   # installs dc.exe from the latest v-tag GitHub release
```

From source:

```bash
cargo build --release
# binary at target/release/dc (dc.exe on Windows)
```

Dependencies: `ureq` (rustls TLS), `serde_json`, `toml` (config files, Phase 1),
`rmcp` + `tokio` (stdio MCP server, Phase 2), and `image` (decode/resize for profile
avatar/banner data URIs — the first heavyweight dep, added in Phase 4). The CDP
websocket used for the optional browser-token path is hand-rolled on `TcpStream`, so no
websocket crate.

## Releases / CI

CI runs `cargo build`, `cargo test`, and `cargo clippy --all-targets -- -D warnings`
on every push to master and every PR (`.github/workflows/ci.yml`).

Important versions are semver tags `vX.Y.Z`. Pushing a tag publishes a GitHub
Release (`.github/workflows/release.yml`): tests + clippy must pass, the tag must
match `version` in `Cargo.toml`, and release binaries for Windows and Linux are
attached with auto-generated notes. To cut one:

```bash
# bump version in Cargo.toml, commit, then:
git tag v0.2.0 && git push origin v0.2.0
```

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
| `--account <id>` | `DC_ACCOUNT` | `[defaults] account` |

Boolean env vars accept `1/true/yes/on` and `0/false/no/off`. `DC_BROWSER` /
`DC_BROWSER_PROFILE` are unchanged and not config-file keys.

`[daemon]` also owns `port` (default 8790 — the loopback port the daemon binds and the
client dials), `idle_timeout_secs` (600), and `auto_spawn` (true; when false, commands
run in-process instead of spawning a daemon). The daemon binds 127.0.0.1 only, always.

`[mcp]` is reserved for the MCP phases: it parses without error, is ignored by the
CLI, and stays reachable through the same loader.

## Multiple accounts (Phase 3)

The daemon keeps one session per account — its own token, rate-limiter buckets,
message cache and HTTP agent — so a send routed to account A never touches
account B's state. Accounts come from `[accounts.<id>]`, each with a token
REFERENCE (never a literal) and an optional note:

```toml
[defaults]
account = "work"                  # default account (optional)

[accounts.work]
token_env = "WORK_DISCORD_TOKEN"  # or token_envfile = "/run/work-token",
note = "job account"              # or token_cmd = "pass show discord/work"

[accounts.home]
token_envfile = "/run/home-token"
note = "personal"
```

Each account's reference resolves in memory only, at first use, reusing the
top-level resolution order (`token_env` → `token_envfile` → `token_cmd`). A
token literal inside `[accounts.*]` is refused exactly like a top-level one.
The built-in `"default"` account always exists and keeps the classic token path
(`--token` → `$DISCORD_TOKEN` → `.env` → top-level config reference → CDP).

Selecting an account, precedence `--flag` > env > config > built-in default:

```
dc --account work read 123 -n 5        # flag
DC_ACCOUNT=work dc read 123 -n 5       # env
[defaults] account = "work"            # config
```

`dc accounts` lists every account id, its note, whether it is the default, and
the masked live identity (`username (id)` via `GET /users/@me`). Tokens are
never printed.

### Daemon protocol v2 and the routing rule

The loopback protocol is one JSON line in, one JSON line out. v2 adds an
optional `account` field and a version marker:

```
v1 (old clients): {"argv": ["read", "123"], "token": "..."}
v2:               {"argv": ["read", "123"], "token": "...", "account": "work", "v": 2}
reply:            {"ok": true, "out": "..."}   or   {"ok": false, "err": "..."}
```

Routing rule (enforced daemon-side for every envelope that does not name an
account, v1 or v2 alike):

- a requested account must be `"default"` or a configured `[accounts.<id>]`;
  anything else is a clean error, never a silent fallback;
- no account requested: an explicit `[defaults] account` wins; otherwise exactly
  one configured account is unambiguous and wins; zero configured accounts means
  `"default"`; **multiple configured accounts with no default is a clean error**
  listing the ids — a v1 envelope never gets a silent wrong-account reply;
- a `v` other than `2` is rejected as an unsupported envelope version.

Inside the daemon, `handle_conn` routes on the envelope's `account` (falling
back to a `--account` flag inside `argv`) to a per-account `State`; `watch`
polls the same account's state.

### Unknown flags are forwarded, not fatal

`parse_args` no longer exits with code 2 on an unrecognized dash-flag: the
token is pushed into the positional `rest` list in order, so subcommand-local
flags (e.g. Phase 4's `dc profile status hi --emoji x`) reach the subcommand
parser, which consumes them from `rest`.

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
                                         ├─ one session per account (Phase 3):
                                         │   token, rate buckets, cache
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
# dc.toml — [mcp] enabled is the v0 kill switch; the full policy matrix is below
[mcp]
enabled = true   # default; false makes `dc mcp` exit non-zero
```

A non-table `[mcp]` (`mcp = false`, `mcp = "off"`) is a config error, not a silent
enable, and unknown keys in `[mcp]` / `[mcp.tools.<name>]` are strict config errors
that name the offender (a typo like `enabeld = true` fails loudly).

Tool surface v0, plus the Phase 4 customisation group (`discord_profile_show`,
`discord_profile_set_display_name` / `_pronouns` / `_about` / `_avatar` / `_banner` /
`_colors`, `discord_profile_status`, `discord_profile_status_clear` — all writes
**dry_run default true**) and one admin tool (`discord_accounts` -> `dc accounts`,
read-only; lists ids/notes/live identity, never tokens). Every tool takes an optional
`"account": "<id>"` input routed via the v2 envelope (see `allowed_accounts` below).
(`serve`, `stop`, `watch` internals and `attach` are never exposed — local file paths
stay off the MCP surface). On the MCP surface the image tools
`discord_profile_set_avatar` / `discord_profile_set_banner` accept **https:// URLs
only** — local paths and `http://` are CLI-only. No tool argument may start with
`--`: every mapper rejects a `--`-prefixed value with a tool error, so a tool call
like `discord_send {"text": "--account=work"}` cannot inject a flag into the daemon
argv (a single leading `-` is fine). A non-boolean `dry_run` is a tool error too.
`tools/list` is offset-cursor paginated (page size 50; the cursor is opaque to
clients).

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

### The `[mcp]` policy matrix (Phase 6)

Enforcement is server-side: a disabled tool is **absent from `tools/list` and
uncallable**, not merely discouraged. Zero-config (no `[mcp]` at all) enables
everything, identical to v0.

```toml
[mcp]
enabled = true                 # v0 kill switch (default true)
read = true                    # group toggles, all default true:
write = true                   #   read / write / customisation / admin
customisation = true
admin = true
allowed_accounts = ["work"]    # optional; absent = all accounts allowed.
                               # When set, EVERY call must name an account: a call
                               # naming an account outside this list fails with a
                               # tool error, and a call with NO account fails with
                               # "account required when [mcp] allowed_accounts is
                               # set" (no silent implicit default).

# per-tool overrides; a per-tool `enabled` beats its group toggle (both ways)
[mcp.tools.discord_send]
dry_run_default = true         # default for the tool's dry_run input
read_only = false              # annotation overrides:
destructive = false            #   read_only / destructive (hints)
enabled = true                 # remove exactly this tool with enabled = false
```

Examples:

```toml
# customisation off entirely
[mcp]
customisation = false

# profile.status on while profile.avatar stays off
[mcp]
customisation = false
[mcp.tools.discord_profile_status]
enabled = true
```

With `customisation = false`, `tools/list` contains no `discord_profile_*` tool; with
the second example it contains exactly `discord_profile_status`. `dry_run_default`
applies only to the named tool — e.g. `[mcp.tools.discord_send] dry_run_default =
false` makes `discord_send` post by default while `discord_reply` still dry-runs.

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
