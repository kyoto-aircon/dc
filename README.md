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
```

`--json` on any command returns one compact JSON line. `--dry-run` on `send`/`reply`
prints the payload instead of posting. `<ch>` accepts a numeric channel id, `me`, or a
case-insensitive substring of a DM/group name.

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
All write-side commands honor `--dry-run`. See PARITY.md for the full
feature → command → endpoint table and non-goals.

## Install

```bash
cargo build --release
# binary at target/release/dc (dc.exe on Windows)
```

Two dependencies only: `ureq` (rustls TLS) and `serde_json`. The CDP websocket used for
the optional browser-token path is hand-rolled on `TcpStream`, so no websocket crate.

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
