# PARITY — Discord client feature → dc command → REST endpoint

Phase 5 (REST-scoped) parity table. `done` = implemented in this CLI;
`partial` = REST can only do part of it; `non-goal` = permanent unless a
route appears (ROADMAP.md non-goals).

## Milestone 1 — messaging

| Discord-client feature | dc command | Endpoint | Status |
|---|---|---|---|
| Send message | `send <ch> <text>` | `POST /channels/{c}/messages` | done (pre-existing) |
| Reply / quote | `reply <ch> <mid> <text>`, `treply` | `POST /channels/{c}/messages` (`message_reference`) | done |
| Edit own message | `edit <ch> <mid> <text...>` | `PATCH /channels/{c}/messages/{m}` | done |
| Delete own message | `del <ch> <mid>` | `DELETE /channels/{c}/messages/{m}` | done (pre-existing) |
| Attach file | `attach <ch> <path> [caption]` | `POST /channels/{c}/messages` (multipart) | done (pre-existing) |
| Add reaction | `react <ch> <mid> add <emoji>` | `PUT /channels/{c}/messages/{m}/reactions/{e}/@me` | done |
| Remove own reaction | `react <ch> <mid> remove <emoji>` | `DELETE .../reactions/{e}/@me` | done |
| List reactions on a message | `react <ch> <mid> list` | `GET /channels/{c}/messages/{m}` (`reactions[]`) | done |
| Remove others' reactions (mod action) | — | `DELETE .../reactions/{e}/{uid}` | non-goal (needs mod perms; user token) |
| Pin message | `pin <ch> add <mid>` | `PUT /channels/{c}/pins/{m}` | done |
| Unpin message | `pin <ch> remove <mid>` | `DELETE /channels/{c}/pins/{m}` | done |
| List pins | `pin <ch> list` | `GET /channels/{c}/pins` | done |
| Start thread from message | `thread <ch> <mid> <name> [text...]` | `POST /channels/{c}/messages/{m}/threads` | done |
| Start thread (no message) | `thread <ch> new <name> [text...]` | `POST /channels/{c}/threads` | done |
| Reply inside a thread | `treply <thread> <mid> <text...>` (or `reply` with the thread id) | `POST /channels/{t}/messages` | done |
| List/archived threads | — | `GET /channels/{c}/threads/...` | non-goal for this phase (not in milestone) |
| Structured embed on send | `esend <ch> [text...] title=.. desc=.. color=.. url=.. footer=.. image=.. thumb=.. field=Name:Value fieldi=Name:Value` | `POST /channels/{c}/messages` (`embeds[]`) | done |
| Structured embed on reply | `ereply <ch> <mid> [text...] [embed opts...]` | same + `message_reference` | done |
| Typing indicator | `typing <ch>`, `--type` on sends | `POST /channels/{c}/typing` | done (pre-existing) |
| TTS / stickers / message components | — | — | non-goal for this phase |

## Milestone 2 — navigation / read

| Feature | dc command | Endpoint | Status |
|---|---|---|---|
| List guilds | `guilds` | `GET /users/@me/guilds` | done (pre-existing) |
| Channels per guild | `channels <guild> [needle]` | `GET /guilds/{g}/channels` | done (pre-existing) |
| DM / group list | `dms` | `GET /users/@me/channels` | done (pre-existing) |
| Recent messages | `read <ch> [-n N]` | `GET /channels/{c}/messages?limit=` | done (pre-existing) |
| History cursor backwards | `read <ch> --before <id>` | `?before=` | done (pre-existing) |
| History cursor forwards | `after <ch> <id> [-n N] [--before id]` | `?after=` | done (positional cursor; a global `--after` flag on `read` is requested from the Phase 1 worker — `parse_args` currently rejects unknown flags) |
| Around a message | — | `?around=` | non-goal for this phase |
| Server-side search | `search <ch|guild:G> "q" [--author uid]` | `GET .../messages/search` | done (pre-existing) |
| Unread counts | `unread [guild]` | read_state is gateway-only; REST gives `last_message_id` per channel, listed for diffing against your own cursor | partial |
| Mark channel/message read | `ack <ch> [msg-id]` | `POST /channels/{c}/ack`, `POST /channels/{c}/messages/{m}/ack` | done |
| User lookup | `user <id|name>` | `GET /users/{id}` | done (only users visible to the account: mutual guilds/DMs/friends) |
| Guild member list | `members <guild>` | `GET /guilds/{g}/members?limit=1000` | partial (returns empty on a user token) |
| Mutual guilds with a user | `mutual <uid>` | probe `GET /guilds/{g}/members/{u}` | done (pre-existing) |

## Milestone 3 — relationships / presence

| Feature | dc command | Endpoint | Status |
|---|---|---|---|
| Friend list | `friends [needle]` | `GET /users/@me/relationships` (type 1) | done (pre-existing) |
| Incoming/outgoing friend requests | `requests [in|out|all]` | same (type 3 / 4) | done |
| Send / accept friend request | `friend-add <id|name>`, `friend-accept <id|name>` | `PUT /users/@me/relationships/{u}` | done |
| Deny / remove relationship | `friend-deny <id|name>` | `DELETE /users/@me/relationships/{u}` | done |
| Block list | `blocks` | same (type 2) | done |
| Block / unblock | `block <id|name>`, `unblock <id|name>` | `PUT /users/@me/relationships/{u} {"type":2}` / `DELETE` | done |
| Presence (online/offline/activities) read | — | gateway Presence Update only | non-goal (gateway) |
| Custom status set/clear | — | `PATCH /users/@me/settings` | deferred to Phase 4 (`dc profile status`) |

## Milestone 4 — rate-limit hardening (in `Ctx`, per-account ready)

- Local route key per request: `METHOD /path/without/query`, ids kept so the
  key matches Discord's major-parameter bucketing (`parity::bucket_key`).
- `X-RateLimit-Bucket` from each response re-keys the route, so routes the
  server groups into one bucket share one local window
  (`Limiter::observe`).
- Per-bucket serialization: a mutex per bucket key is held across the HTTP
  call and across any 429 backoff, so parallel same-bucket calls queue
  instead of stampeding (`Limiter::serialization_lock`).
- Pre-emptive pacing: `remaining == 0` waits out the known reset before
  sending (`Limiter::check_window` + pure `bucket_blocked`).
- 429: waits the parsed Retry-After — `Retry-After` header (seconds) and
  body `retry_after` (seconds float, or ms when implausibly large) /
  `retry_after_ms`, max of all present, capped at 60 s, plus jitter; up to 5
  attempts (`parity::decide`, `retry_after_duration`).
- `X-RateLimit-Global` / body `global: true` parks every route on a condvar
  until the global window lapses (`Limiter::wait_global`).
- The limiter lives in `Ctx`; Phase 3 gives each account its own `Ctx`, which
  yields per-account buckets with no restructuring.
- All decision logic is pure functions in `src/parity.rs`, unit-tested
  without network (bucket keys, Retry-After s/ms, 429 decisions, cursor
  parsing, embed JSON, mention token splitting).

## Permanent non-goals (unless a route appears)

- Voice / video / streaming — not reachable via user-token REST.
- Gateway websocket (real-time events) — separate project; `poll`/`watch` cover agent needs.
- Slash commands / interactions — user tokens cannot exercise them meaningfully.
- Bot accounts — this is a user-token client by design.
- Remote/LAN daemon bind — loopback only, permanent.

## Write-side discipline

Every write-side command (`edit`, `react add|remove`, `pin add|remove`,
`thread`, `treply`, `esend`/`ereply`, `ack`, `friend-add`/`accept`/`deny`,
`block`/`unblock`, and pre-existing `send`/`reply`/`attach`/`del`) honors
`--dry-run` and goes through the same rate-limited `api_core`.
