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
dc profile show                        display name, pronouns, about, avatar/banner, colours, status
dc profile set display-name|pronouns|about <text>
dc profile set avatar|banner <path|url>   decoded, resized, sent as a data URI
dc profile set colors <#rrggbb> <dark|light>
dc profile status <text> [--emoji e] [--expire 30m|1h|1d]
dc profile status clear
dc stop                                stop the daemon
dc serve                               run the daemon (auto-spawned)
```

`--json` on any command returns one compact JSON line. `--dry-run` on `send`/`reply`
prints the payload instead of posting; on every `dc profile` write it prints the exact
request (method, route, redacted auth header, payload with data URIs shrunk to a length)
and sends nothing. `<ch>` accepts a numeric channel id, `me`, or a
case-insensitive substring of a DM/group name.

Profile writes map to API v9 like this: display name and avatar are user-object fields
(`PATCH /users/@me`), pronouns, about, banner and accent colour are profile fields
(`PATCH /users/@me/profile`), theme and custom status are settings
(`PATCH /users/@me/settings`). `dc profile show` reads all three GETs. Images are
decoded with the `image` crate, capped on the longest side (1024 px avatar, 1920 px
banner), re-encoded as PNG and sent as a base64 data URI. Profile-local flags
`--emoji`/`--expire` are parsed after `dc profile`; they need the global arg parser to
forward unknown flags through (see ROADMAP Phase 1).

## Install

```bash
cargo build --release
# binary at target/release/dc (dc.exe on Windows)
```

Three dependencies: `ureq` (rustls TLS), `serde_json`, and `image` (decode/resize for
profile avatar/banner data URIs — the first heavyweight dep, added in Phase 4). The CDP
websocket used for the optional browser-token path is hand-rolled on `TcpStream`, so
no websocket crate.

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
