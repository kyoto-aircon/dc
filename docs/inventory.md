# dc v2 operation inventory

Status: **implemented** = handler exists and is covered by unit tests or the mock benchmark; **planned** = documented Discord surface not yet exposed by the catalogue. Nothing planned is counted as working.

## Implemented operations

| Operation | Effect | Discord endpoint / source |
|---|---|---|
| me | read | `GET /users/@me` |
| guilds | read | `GET /users/@me/guilds` |
| guild | read | `GET /guilds/{id}` |
| guild_edit | write | `PATCH /guilds/{id}` |
| guild_leave | destructive | `DELETE /users/@me/guilds/{id}` |
| channels | read | `GET /guilds/{id}/channels` |
| channel | read | `GET /channels/{id}` |
| channel_create | write | `POST /guilds/{id}/channels` |
| channel_edit | write | `PATCH /channels/{id}` |
| channel_delete | destructive | `DELETE /channels/{id}` |
| dms | read | `GET /users/@me/channels` |
| dm_open | write | `POST /users/@me/channels` with `recipient_id` |
| resolve | read | local resolver over ids, links, names, aliases |
| read | read | `GET /channels/{id}/messages` |
| message | read | `GET /channels/{id}/messages/{id}` |
| search | read | `GET /guilds/{id}/messages/search` |
| send | write | `POST /channels/{id}/messages` (JSON or multipart attachment) |
| reply | write | `POST /channels/{id}/messages` with `message_reference` |
| edit | write | `PATCH /channels/{id}/messages/{id}` |
| delete | destructive | `DELETE /channels/{id}/messages/{id}` |
| bulk_delete | destructive | `POST /channels/{id}/messages/bulk-delete` |
| react / unreact | write | `PUT`/`DELETE /channels/{id}/messages/{id}/reactions/{emoji}/@me` |
| reactions | read | `GET /channels/{id}/messages/{id}/reactions` |
| pins / pin / unpin | read/write | `GET /channels/{id}/pins`, `PUT`/`DELETE /channels/{id}/pins/{id}` |
| typing | write | `POST /channels/{id}/typing` |
| threads | read | `GET /channels/{id}/threads/active` |
| thread_create | write | `POST /channels/{id}/threads` or `/messages/{id}/threads` |
| thread_join / thread_leave | write | `PUT`/`DELETE /channels/{id}/thread-members/@me` |
| forum_posts | read | `GET /channels/{id}/threads/archived/public` |
| forum_post | write | `POST /channels/{id}/threads` with message + tags |
| members / member | read | `GET /guilds/{id}/members`, `/members/{user}` |
| member_edit / nick | write | `PATCH /guilds/{id}/members/{user}` or `/@me` |
| roles / role_create / role_edit / role_delete | read/write/destructive | `GET`/`POST`/`PATCH`/`DELETE /guilds/{id}/roles` |
| role_add / role_remove | write | `PUT`/`DELETE /guilds/{id}/members/{user}/roles/{role}` |
| kick / ban / unban / bans | destructive/read | `/guilds/{id}/members/{user}`, `/bans` |
| audit | read | `GET /guilds/{id}/audit-logs` |
| emojis / emoji_create / emoji_delete | read/write/destructive | `/guilds/{id}/emojis` |
| stickers | read | `GET /guilds/{id}/stickers` |
| invites / invite_create / invite_delete | read/write/destructive | `/channels/{id}/invites`, `/invites/{code}` |
| events / event_create / event_delete | read/write/destructive | `/guilds/{id}/scheduled-events` |
| voice_states | read | `GET /guilds/{id}/voice-states/@me` (own voice state; gateway is authoritative for others) |
| webhooks / webhook_create / webhook_delete | read/write/destructive | `/channels/{id}/webhooks`, `/webhooks/{id}` |
| watch | read | Gateway `MESSAGE_CREATE`/`UPDATE`/`DELETE` buffer with gap reporting |
| gateway | read | local gateway status |
| aliases / alias_set / alias_remove | local | per-profile alias store |
| doctor | local | token + identity + config check |

## Planned (documented Discord surface, not yet in the catalogue)

- Voice connection and audio transport (gateway voice states, UDP, Opus).
- Interactions and application commands (global/guild command CRUD, responding to interactions).
- Entitlements, SKUs, subscriptions, monetization.
- Polls, stickers creation, soundboard, onboarding, welcome screens, guild templates.
- Full Gateway event coverage (members, presence, reactions, typing, threads, voice states).
- Stage instances, scheduled event users, auto-moderation, discovery, application management.
- Forum tag CRUD, channel permission overwrites, position/reorder operations.

## Verification

- `cargo test` — unit tests for catalogue, config, auth, resolver, ops helpers, limiter, gateway buffer, MCP tool generation.
- `bench/run_benchmark.py` against `bench/mock_discord.py` — 11 cold-start tasks × 3 runs through real MCP stdio; last run: 33/33.
