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
