---
name: dc-cli
description: "Use when driving Discord with the dc CLI binary. CLI only; the dc mcp server is a separate surface and is not covered here."
version: 1.2.0
author: Hermes
license: MIT
platforms: [linux, macos, windows]
metadata:
  hermes:
    tags: [discord, cli, rest, chat, automation, daemon]
    related_skills: [discord-dom-driving, talk-like-me, browser-craft]
---

# dc — the Discord CLI

## Overview

`dc` is a single Rust binary that talks to Discord over REST through a warm local
daemon. No browser automation, no screenshots, no mouse: reads come back as text,
sends take a channel id and print the created message id, replies quote an exact
message. It is the fast path for anything that reads or writes Discord; the DOM path
in `discord-dom-driving` is the fallback for when no token can be resolved.

Scope: this manual is CLI-only. It documents the `dc` binary and its loopback
daemon and nothing else. The MCP server (`dc mcp`, ROADMAP.md Phase 2) is a
separate surface that will get its own documentation; if you are reaching Discord
through MCP tool calls instead of shell commands, this file does not apply.

Measured on this machine (Sydney, API in the US): cached read **29-34 ms**, 10
concurrent cached reads **74 ms median**, `send` **~535 ms**, `--fresh` read
**360-390 ms**. The REST floor is the transpacific round trip, not the code.

| Path | Cost | Use |
|---|---|---|
| cached `read` | 30 ms | catching up, dedupe checks, tail of a conversation |
| `read --fresh` | ~380 ms | anything that must be current |
| `watch --since <id>` | 0 while idle | the wait *and* the trigger in a live channel |
| `send` / `reply` | ~535 ms | every write |

## Procedure

### Install and rebuild

```
cd ~/tools/dc-rs && ./install.sh          # cargo build --release + copy to ~/.local/bin
```

The copy fails with *Access is denied (os error 5)* or *device or resource busy* while
any `dc.exe` runs — the daemon holds the binary open. `taskkill /F /IM dc.exe`, build,
kill again, then copy. A `cp` that silently keeps the old binary leaves you testing code
you did not write; check the timestamp. For a change nobody is waiting on, build in a
`git worktree` so in-flight watches and long `--before` walks survive.

### Token

First hit wins: `--token` → `$DISCORD_TOKEN` → `.env` (`./`, `%USERPROFILE%`, next to
the exe) → CDP `localStorage['token']` on `127.0.0.1:9222`. The browser matters only for
the last step: `dc` launches its own debug browser when nothing else answers. A 401 on
an env or `.env` token fails immediately and does *not* fall back to CDP; only a
CDP-sourced token is re-read from CDP. Never pass `--token` — argv is logged.

### Surface

```
dc me                                      who the token is
dc friends [needle]                        friend list: id @username display name
dc friend <name|id>                        nickname/@username/display name -> id + mention
dc nick [alias [name|id]]                  local aliases; bare `dc nick` lists them
dc guilds                                  servers: id + name
dc channels <guild_id> [needle]            that server's channels
dc guildsfull <guild_id>                   every channel, unfiltered, with type
dc dms                                     DM and group channels
dc who <ch>                                group name + every recipient (id @username name)
dc mutual <user_id>                        servers you share with someone
dc members <guild_id>                      empty on a user token — don't rely on it
dc read <ch> [-n N] [--before <id>]        recent messages, `id author: text`
dc find <ch> <needle>                      id of the newest hit in the last 100
dc search <ch|guild:GID> "text" [--author <uid>]   server-side index search
dc send <ch> <text> [--type] [--dry-run]
dc reply <ch> <msg_id> <text> [--type] [--dry-run]
dc attach <ch> <abs_path> [caption]        multipart upload
dc del <ch> <msg_id>                       delete one of your own
dc typing <ch>                             typing indicator, posts nothing
dc watch <ch> --since <id> [--timeout N] [--width N]   block until a newer message
dc poll <ch> --since <id>                  same idea, returns immediately
dc serve | dc stop                         daemon control (127.0.0.1:8790, idle 600 s)
```

`<ch>` accepts a numeric id, `me`, or a case-insensitive substring of a DM/group name.
**Server channels need the id**: `dc guilds` → `dc channels <gid> die-nacht` → `dc read
<cid>`. Name matching never covers guild channels.

Flags: `--json` (one compact JSON line), `--fresh` (bypass the 30 s cache), `--dry-run`
(print the payload instead of posting), `--type` (typing indicator before a send:
~260 ms + 34 ms/char + jitter, capped 6 s), `--before <id>` (page backwards),
`--author <uid>` (search only), `--width N` (line truncation, default 80).

`--json` rows on `read` carry `id`, `author`, `author_id`, `content`, `body`
(embeds/attachments folded in), `ts`, `attachments[]` (`filename`, `url`, `size`,
`content_type`) and `quoted`. That is the whole intake for any file-driven task.

### People: names, nicknames, mentions

`dc friends` lists every accepted friend as `id @username display-name`; pass a needle to
filter (`dc friends levi`). `dc friend <name>` resolves a nickname, `@username`, display
name or raw id to a user id and prints the ready-made `<@id>` mention — exact match beats
prefix beats substring, and an ambiguous needle errors with the candidates instead of
picking one. Aliases you invent live in `~/.dc_nicks.json`: `dc nick levi <id>` sets one,
`dc nick` lists them.

`send` and `reply` expand `@alias` and `@displayname` into real mentions before posting,
so `dc send <ch> "yo @levi check this"` arrives as `yo <@114842…> check this`. Only exact
hits expand — `@everyone`/`@here` are left alone, and an unknown `@word` passes through as
plain text rather than being dropped. `--dry-run` shows the expanded content, which is the
cheap way to confirm before posting.

### Live conversation loop

A cycle is **one `dc watch`, then one `dc send`/`dc reply`**, chained inside a single
turn. `watch --timeout N` blocks until a message newer than `--since` exists, prints it,
exits — it is simultaneously the idle wait and the reply trigger.

- `--since` must be the newest id you have seen, **including your own** — otherwise your
  send wakes the watch and you answer yourself. After sending, re-arm on the id you just
  created.
- Never `sleep` then `read` as a poll: indistinguishable from a hang, and it burns wall
  clock for nothing.
- Keep `--timeout` inside the client socket budget (the client timeout is
  `--timeout + 30`). A wrapper-imposed subprocess cap shorter than `--timeout` produces
  `Command timed out` while the daemon is perfectly healthy.
- One short reply per cycle; two plain sends beat one quoted paragraph. Quote only when
  the thread has moved on or the target is ambiguous.

### Finding things in history

The index only returns the substrings you ask it for, so an "everything this person ever
wrote" request needs both passes: `dc search` for the shapes you know, then one
`--before` walk that caches the person's messages to disk and runs rules offline.

```
dc search guild:<guild_id> "their" --author <user_id>
dc read <ch> -n 100 --json --before <oldest_id_from_last_page>
```

`dc read -n 100` is a window, not an archive. Each `--before` page is one REST call
(~0.4 s) and paginated reads skip the cache; page two or three at a time rather than
looping ten. Long walks must be restartable — retry each page with backoff and
checkpoint to disk, so a killed daemon costs one page instead of the run.

## Pitfalls

- **The cache is up to 30 s old and it will make you look wrong.** An explicit `-n N`
  read is served from the per-channel cache; pass `--fresh` before claiming a message is
  missing, before a dedupe check, and before replying to a specific row.
- **`--width` defaults to 80** and truncates `read`/`watch` output. Long messages look
  cut off at the source; raise `--width` before concluding a message ended there.
- **`dc attach` needs an absolute path.** The daemon resolves relative paths against its
  own cwd, so `dc attach <ch> answers.png` fails with *cannot find the file specified*
  even while the shell sits in that directory.
- **A read-back only proves the caption.** `body` appends `[file: name]` when
  `attachments` is non-empty; a bare caption means the file never went.
- **Bot messages look empty.** They carry `content: ""` and put everything in `embeds`;
  render `embeds[0]` author/title/description/fields, and fall back to `[attachment]` /
  `[sticker]` so nothing silently disappears.
- **A call that dies mid-rebuild may already have posted.** Swapping the binary under a
  running client produces `127` / `connection forcibly closed` *after* the POST landed.
  Read the channel before retrying, then `dc del` the duplicate.
- **401 means the token, 429 means pacing.** 429 is retried in-process from
  `retry_after` (3 attempts, 10 s cap). A 401 on an env token is terminal until
  `DISCORD_TOKEN` is fixed or the debug browser is re-logged-in.
- **`dc members <guild>` returns empty** on a user token; resolve people with `dc who`
  for group chats, and harvest `author_id` from `read --json` for servers.
- **Slash commands cannot be invoked.** `dc send "/fm x"` posts literal text; running an
  app command needs `POST /interactions` with application and command ids.
- **Discord rate-limits writes** (~5 messages / 5 s / channel, stricter for repeated
  replies to one message). One reply per call with a real gap is safe; back-to-back
  sends get the account muted.
- **Two operators, one account.** If the owner is typing too, stand down rather than
  interleave — two voices in one seat read as glitching. Posts that appear under the
  account and that you did not write are deleted, not argued with: `dc del`, then read
  back to confirm, because the account is what gets banned.
- **This is self-botting under Discord's ToS.** Use `--dry-run` on anything new and keep
  the account-risk in mind instead of treating automation as free.

## Verification

A write is not confirmed until it is read back: `dc send` prints the new id, then
`dc read <ch> -n 2 --fresh` shows the row with your string (or `[file: name]` for an
upload). A delete is not confirmed until the id is absent from a fresh read. A zero exit
code on its own is not evidence.

Deeper detail: `references/cli.md` (daemon internals, token path, failure modes),
`references/timing.md` (latency budget), `references/typo-correction.md` (a
search-then-walk correction loop built on `dc`).

## Phase 2 — MCP (v0)

`dc mcp` runs a stdio MCP server (rmcp) that is a thin client of the loopback daemon:
each tool call becomes the same argv the CLI would send, and the daemon's reply text
is the tool result. If no daemon is listening, `dc mcp` spawns one and retries, like
the CLI. The token never crosses the MCP surface — tools never take or return it.

Tool surface v0: `discord_me`, `discord_dms`, `discord_channels`, `discord_read`,
`discord_find`, `discord_poll`, `discord_send`, `discord_reply`, `discord_del`,
`discord_typing`. `serve`, `stop`, `watch` internals and `attach` are never exposed.
Read tools carry `readOnlyHint`; `discord_del` carries `destructiveHint`.
`discord_send`/`discord_reply` default to `dry_run: true` — pass `"dry_run": false`
explicitly to post. `[mcp] enabled = false` in dc.toml disables the server (exit
non-zero); the full `[mcp]` policy matrix is Phase 6.

Consumers are rig-side agent profiles over stdio. Cloud agents cannot reach a
loopback daemon; accepted, not worked around. Details: README.md "MCP server" and
ROADMAP.md Phase 2.

## Phase 1 — config files

`dc` reads an optional `dc.toml`. Search order, first hit wins: `--config <path>` >
`$DC_CONFIG` > `%APPDATA%/dc/dc.toml` (Windows) or `$XDG_CONFIG_HOME/dc/dc.toml` /
`~/.config/dc/dc.toml`. No file anywhere: built-in defaults, silently — zero-config
runs exactly as before.

Every setting resolves as `--flag` > environment > config file > built-in default:

| flag | env | config key |
|---|---|---|
| `--json` / `--dry-run` / `--fresh` / `--type` | `DC_JSON` / `DC_DRY_RUN` / `DC_FRESH` / `DC_TYPE` | `[defaults] json` / `dry_run` / `fresh` / `typing` |
| `--timeout N` | `DC_TIMEOUT` | `[defaults] timeout_secs` |
| `-n N` | `DC_N` | `[defaults] n` |
| `--width N` | `DC_WIDTH` | `[defaults] width` |
| `--cdp URL` | `DC_CDP` | `[defaults] cdp` |
| `--since/--before/--author X` | `DC_SINCE` / `DC_BEFORE` / `DC_AUTHOR` | `[defaults] since` / `before` / `author` |
| `--listen PORT` | `DC_LISTEN` | `[daemon] port` |
| `--idle SECS` | `DC_IDLE` | `[daemon] idle_timeout_secs` |
| — | `DC_CACHE_TTL` | `[defaults] cache_ttl_secs` |
| — | `DC_AUTO_SPAWN` | `[daemon] auto_spawn` |

`[daemon]` (port 8790, idle_timeout_secs 600, auto_spawn true) is loopback-only, always.
`auto_spawn = false` runs commands in-process instead of spawning the daemon.
`[defaults] account`, `[accounts.*]` and `[mcp]` are reserved for later phases — they
parse fine and are ignored by the CLI.

Tokens in config are references only, top level: `token_env = "VAR"`,
`token_envfile = "/path"` (raw token line, or KEY=value with DISCORD_TOKEN winning),
`token_cmd = "pass show discord"` (stdout, first set wins in that order). Effective token
order: `--token` → `$DISCORD_TOKEN` → `.env` → config reference → CDP. A `token = "..."`
key or any token-shaped string anywhere in the file makes `dc` warn and exit 2; the
value is never printed. Prefer env/.env over `--token` (argv is logged) as before.

## Phase 5 — feature parity

New commands (all in `PARITY.md` with endpoints; all write-side ones honor
`--dry-run`):

```
dc edit <ch> <msg-id> <text...>              PATCH your own message
dc react <ch> <msg-id> add|remove <emoji>    reactions (list: no emoji)
dc react <ch> <msg-id> list
dc pin <ch> add|remove <msg-id> | list       pins
dc thread <ch> <msg-id|new> <name> [text...] start a thread, optional first message
dc treply <ch> <msg-id> <text...>            reply inside a thread
dc esend <ch> [text...] [embed opts...]       send with an embed
dc ereply <ch> <msg-id> [text...] [opts...]  reply with an embed
dc after <ch> <after-id> [-n N]              messages newer than id (forward cursor)
dc ack <ch> [msg-id]                         mark read
dc unread [guild]                            last_message_id per channel
dc user <id|name>                            profile lookup
dc requests [in|out|all]                     pending friend requests
dc blocks                                    blocked users
dc friend-add|friend-accept <id|name>        PUT relationship
dc friend-deny <id|name>                     DELETE relationship
dc block|unblock <id|name>
```

Embed options on `esend`/`ereply` are positional tokens: `title=`, `desc=`,
`color=#rrggbb` (or `0x…`/decimal), `url=`, `footer=`, `image=`, `thumb=`,
`field=Name:Value`, `fieldi=Name:Value` (inline field). Everything else is the
message content, and `@mentions` still expand. `--dry-run` prints the exact
payload JSON — use it before posting embeds.

Notes:

- `dc after <ch> <id>` is the forward history cursor. `read --before <id>` pages
  back. A global `--after` flag on `read` itself needs a one-line `parse_args`
  addition (Phase 1 owns that file); until then use `after`.
- `unread` cannot give true unread badges: read state is gateway-only over
  REST, so it lists `last_message_id` per channel — diff that against your own
  last-seen id. `ack` is the write side (marks read).
- Reactions take the raw emoji (`dc react <ch> <mid> add 😀`); it is
  percent-encoded into the path. `list` reads the message's `reactions[]`.
- Threads: `dc thread <ch> <mid> <name>` starts from a message, `dc thread <ch>
  new <name>` starts a fresh one in a text channel; the reply prints the new
  thread channel id — `dc send <thread-id> ...` / `dc treply <thread-id> ...`
  to talk in it.
- Relationships: `requests` splits incoming (type 3) vs outgoing (type 4);
  `friend-add` and `friend-accept` are the same PUT (Discord accepts an
  incoming request through it); `block` writes `{"type": 2}`. Names resolve
  through friends/nicks only — pass a raw user id for strangers.
- Presence (who is online) is gateway-only and stays a non-goal; custom status
  belongs to Phase 4 (`dc profile status`).
- Rate limiting is now per-bucket inside the daemon: 429s wait out the parsed
  Retry-After (header seconds, body `retry_after` s/ms, capped 60 s), global
  429s park all routes, and same-bucket calls serialize so parallel commands
  cannot stampede. Expect a write to occasionally take the Retry-After wait —
  that is the limiter working, not a hang.


## Phase 3 — multi-account

Several Discord accounts can be configured side by side; the daemon keeps one
session per account (own token, rate buckets, cache), so a command routed to
account A never touches account B.

```toml
[defaults]
account = "work"                 # optional default

[accounts.work]
token_env = "WORK_DISCORD_TOKEN"
note = "job"

[accounts.home]
token_envfile = "/run/home-token"
```

- Pick an account per call: `dc --account work read <ch> -n 5`, or `DC_ACCOUNT=work dc ...`. Precedence: `--account` > `DC_ACCOUNT` > `[defaults] account` > built-in `"default"` (the classic env/.env/CDP token path).
- `dc accounts` lists ids, notes, the default marker and each account's live identity (`username (id)` from `GET /users/@me`) — tokens are never shown.
- Token references per account (`token_env` / `token_envfile` / `token_cmd`) resolve in memory at first use; literals in the file are still refused.
- Daemon envelope is now v2: `{"argv":[...], "account":"work", "v":2}`. A v1 envelope (no `v`) with multiple accounts and no default gets a clean error, never a silent wrong-account reply; unknown account ids and `v` other than 2 are clean errors too.
- Unknown dash-flags are no longer fatal: `dc profile status hi --emoji x` forwards `--emoji x` into the subcommand's positional args instead of exiting 2.

## Phase 4 — profile customisation

`dc profile` reads and writes the account's own profile over user-token REST. It is the
most human-visible automation signal `dc` can produce: every write keeps `--dry-run`, and
there are deliberately no bulk or batch subcommands — one field per call.

```
dc profile show                                   display name, pronouns, about, avatar/banner, accent, theme, custom status
dc profile set display-name <text>                PATCH /users/@me  {global_name}
dc profile set pronouns <text>                    PATCH /users/@me/profile  {pronouns}
dc profile set about <text>                       PATCH /users/@me/profile  {bio}
dc profile set avatar <path|url>                  PATCH /users/@me  {avatar: data URI}
dc profile set banner <path|url>                  PATCH /users/@me/profile  {banner: data URI}
dc profile set colors <#rrggbb> <dark|light>      accent_color on /profile + theme on /settings
dc profile status <text> [--emoji e] [--expire 30m|1h|1d]
dc profile status clear                           custom_status: null
```

- Endpoint mapping (API v9): display name and avatar are user-object fields, so they go to
  `PATCH /users/@me`; pronouns, about (bio), banner and accent colour are profile fields, so
  they go to `PATCH /users/@me/profile`; theme and custom status are user settings, so they go
  to `PATCH /users/@me/settings`. `show` reads `GET /users/@me`, `GET /users/@me/profile` and
  `GET /users/@me/settings`.
- `--dry-run` on any write prints one JSON line per request — `dry_run`, `method`, `route`, an
  `Authorization: <redacted>` header, and the payload with data URIs shrunk to a character
  count — and sends nothing. Dry-run first on anything new.
- Images: local path or http(s) URL, decoded with the `image` crate, longest side capped
  (1024 px avatar, 1920 px banner, aspect preserved), re-encoded PNG, sent as
  `data:image/png;base64,...`. Empty text (`set about ""`) clears a text field.
- `--emoji` takes a unicode emoji or a custom `<:name:id>` / `<a:name:id>`; `--expire` takes
  `30m` / `1h` / `1d` (bare number = minutes) and becomes `expires_at` in ISO 8601 UTC.
  Both flags are parsed from the tokens after `dc profile`; note the shared arg parser in
  `main.rs` currently rejects unknown dash-flags before they reach the profile parser, so
  end-to-end use of these two flags lands with the Phase 1 parser change (unknown flags
  forwarded to `rest`).
- MCP hook for later phases: `profile::mcp_tool_defs()` in `src/profile.rs` exposes the
  `discord_profile_*` customisation group (9 tools) as pure `ToolSpec` data — name,
  description, JSON input schema, and an executable argv mapping (`ToolSpec::to_argv`).
  Phase 2/6 register these; the customisation group is gated in Phase 6.

## Phase 6 — MCP policy matrix

`[mcp]` in dc.toml is now a full policy matrix, enforced SERVER-SIDE by `dc mcp`: a
disabled tool is absent from `tools/list` and uncallable, not merely discouraged.
Zero-config (no `[mcp]`) enables everything, identical to v0.

```toml
[mcp]
enabled = true                # v0 kill switch (default true)
read = true                   # group toggles, all default true:
write = true                  #   read / write / customisation / admin
customisation = true
admin = true
allowed_accounts = ["work"]   # optional; absent = all accounts allowed

[mcp.tools.discord_profile_status]   # per-tool overrides; enabled beats the
enabled = true                       # group toggle in both directions
dry_run_default = true               # default for the tool's dry_run input
read_only = false                    # annotation overrides (readOnlyHint)
destructive = false                  # (destructiveHint)
```

- Group toggles remove every tool of that group: `customisation = false` takes out all
  nine `discord_profile_*` tools; the read/write groups cover the v0 surface, and
  `admin` covers the read-only `discord_accounts` tool (`dc accounts` — ids, notes,
  live identity, never tokens).
- Per-tool `enabled = false` removes exactly that tool. Example: customisation off
  entirely except `profile.status` — `[mcp] customisation = false` plus
  `[mcp.tools.discord_profile_status] enabled = true`.
- `dry_run_default` applies only to the named tool: `[mcp.tools.discord_send]
  dry_run_default = false` makes that one tool post by default while `discord_reply`
  still dry-runs. Write-side tools (send/reply and all profile writes) default to
  dry-run ON.
- Every tool accepts an optional `"account": "<id>"` input. When
  `[mcp] allowed_accounts` is set, a call naming any other account fails with a tool
  error; allowed calls ride the v2 daemon envelope for that account. No `account`
  passed = v0 behavior. The account param is an id, never a token — no tool path can
  reach one.

Details: README.md "MCP server" and ROADMAP.md Phase 6.

## Hardening pass — MCP surface, profile, parity (post-Phase-6 fixes)

- MCP argv mapping is injection-proof: any tool argument value starting with `--` is a
  tool error (single leading `-` is fine), so `discord_send {"text": "--account=work"}`
  cannot smuggle a flag into the daemon argv. Unknown fields on the
  `discord_profile_*` tools are rejected too, and a non-boolean `dry_run` is a tool
  error instead of a silent default.
- `discord_profile_set_avatar` / `discord_profile_set_banner` on the MCP surface take
  **https:// URLs only** — local paths and `http://` are CLI-only, so no local file
  path is ever exposed to an MCP host. The CLI keeps local paths.
- `[mcp] allowed_accounts`, when set, now requires an explicit `"account"` on every
  call: omitting it fails with `account required when [mcp] allowed_accounts is set`
  instead of silently running on the implicit default. (The note above about
  "no account passed = v0 behavior" only holds when the list is absent.)
- `[mcp]` config is strict: a non-table `[mcp]` (`mcp = false`, `mcp = "off"`) is a
  config error, and unknown keys in `[mcp]` / `[mcp.tools.<name>]` are config errors
  naming the key (e.g. `enabeld` fails loudly).
- `tools/list` supports offset-cursor pagination (page size 50, opaque cursor).
- `dc profile set avatar|banner` (CLI): the source is a local path or an `https://`
  URL; plain `http://` is refused everywhere (MCP surface: `https://` only, see above).
  Remote and local input are capped at 25 MB with a clean error on excess. Decoding
  runs under limits (8192 px/side, 64 MiB alloc) so a decompression bomb errors at
  decode. `--dry-run` on an image write never fetches or decodes — it prints the
  request with a placeholder payload. `--expire` is checked arithmetic capped at
  one year.
- `dc after <ch> <id> --before <id>` validates `--before` as a snowflake and
  percent-encodes it. The rate limiter prefers `X-RateLimit-Reset-After`; the epoch
  `X-RateLimit-Reset` may only extend the wait, clamped to 60 s (clock-skew proof).
- Note: `--emoji` / `--expire` work end-to-end today — the shared arg parser in
  `main.rs` forwards unknown dash-flags into `rest` (since Phase 3), so the earlier
  caveat in the Phase 4 section is stale.
