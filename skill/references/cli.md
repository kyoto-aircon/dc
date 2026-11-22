## dc — Discord CLI for agents

One binary: `~/.local/bin/dc.exe` (5.7 MB, no runtime needed), built from `~/tools/dc-rs`
and installed by `install.sh`. It resolves from PowerShell, cmd and git-bash with no
wrapper and no `cd` — re-run the script after every rebuild, because a stale copy in
`~/.local/bin` shadows the new build. `~/tools/dc.py` is the older stdlib fallback.

## Architecture (warm daemon)

```
dc <cmd>  ── loopback TCP 127.0.0.1:8790 ──►  dc serve (warm)
                                              ├─ token in memory (CDP, read once)
                                              ├─ ureq agent, keep-alive TLS
                                              └─ message cache, 30s TTL
```

The client forwards argv as one JSON line and prints the reply; if nothing listens it
spawns `dc serve` detached and retries for 600ms. Daemon idles out after 600s
(`--idle`). `--fresh` bypasses the cache.

Measured on this machine (Sydney, Discord API in the US):

| path | time |
|---|---|
| cold, first call (spawn + fetch) | 970ms, once |
| `read`, cached | **29-34ms median** |
| 10 concurrent cached reads | **74ms median, 79ms wall** |
| `read --fresh` (n=3, REST) | 360-390ms |
| `me` / any single REST call | 275-350ms |
| `send` (REST POST) | ~535ms |

The REST floor is network, not code: `curl` TTFB to `/api/v9/users/@me` is 340-390ms
cold from Sydney, and a warm connection only saves ~50-70ms. **Sub-100ms is only
reachable for cached reads**; writes cannot beat the trans-Pacific round trip without
a gateway/proxy POP. If always-fresh reads are needed, hold a Gateway (wss) connection
and update the cache from `MESSAGE_CREATE` — sends still go over REST.

Staleness: a cached read can be up to 30s old (`--fresh` when accuracy matters, e.g.
before replying to a specific message).

## Daemon internals and the four failure modes that cost hours

One thread per connection, one `Mutex<State>` around cache + HTTP agent, so *execution*
is serialised while connections accept concurrently. Four rules follow from that:

1. **Long-polls must not hold the lock.** A `watch` that locks for its whole timeout
   starves every other client: reads measured 19-52s behind a 20s watch. The watch loop
   locks per poll, releases, sleeps 200ms, re-checks. Keep it that way.
2. **`--timeout` must be a wall-clock cap.** Check the deadline outside the locked
   section; a deadline evaluated inside the poll loop produced 5s watches that ran 48s.
3. **The client socket timeout must track `--timeout`.** A hardcoded 180s read timeout
   kills any longer watch with `daemon read: connection timed out`; size it as
   `--timeout + 30`.
4. **Bind and accept before acquiring a token.** Token acquisition can launch a browser
   and take seconds; doing it before the accept loop makes the first client hang (300s
   observed). Fetch the token lazily inside the first request that needs it.

Also: `handle_conn` writes the reply after releasing the lock — writing while locked
reintroduces the same starvation through a slow socket.

## Commands

| command | what |
|---|---|
| `dc me` | who the token belongs to |
| `dc guilds` | servers the account is in: id + name |
| `dc channels <guild_id> [needle]` | that server's channels: id, `#name`, numeric type |
| `dc dms` | DM / group channels: id + name |
| `dc read <ch> -n 10` | recent messages, `id author: text` |
| `dc find <ch> <needle>` | id of the newest message containing needle (last 100) |
| `dc send <ch> <text>` | plain message |
| `dc reply <ch> <msg_id> <text>` | message with an exact quote |
| `dc attach <ch> <abs_path> [caption]` | upload a file (multipart) with an optional caption |
| `dc del <ch> <msg_id>` | delete own message |
| `dc poll <ch> --since <id>` | messages after id, for agent loops |
| `dc who <ch>` | group chat name + every recipient (`id @username global_name`) |
| `dc members <guild_id>` | server members: `id nick @username global_name` (see caveat below) |
| `dc mutual <user_id>` | servers you share with that user — only the shared ones come back |
| `dc friends [needle]` | accepted friends: `id @username display_name` |
| `dc friend <name\|id>` | nickname / @username / display name / id → `id <@id>` |
| `dc nick [alias [name\|id]]` | local alias map in `~/.dc_nicks.json`; bare lists them |
| `dc guildsfull <guild_id>` | every channel in the server, unfiltered, with numeric type |
| `dc search <ch> "text"` | server-side index search: up to 25 matches from anywhere in history |
| `dc search guild:<gid> "text" --author <uid>` | same, whole server, narrowed to one person |
| `dc typing <ch>` | fire one typing indicator without posting anything |

`--json` returns one compact JSON line. On `read` the rows carry `id`, `author`,
`author_id`, `content`, `body` (rendered, embeds/attachments folded in), `ts`,
`attachments` (full objects: `filename`, `url`, `size`, `content_type`) and `quoted`.
That is the handle for anything that needs to download what someone posted, and
`author_id` is exactly what `--author` wants. `--dry-run` on `send`/`reply` prints the
payload instead of posting.

`<ch>` accepts a numeric id, `me` (first DM), or a case-insensitive substring of a
DM/group name - so `dc read molls -n 5` works. **Server channels need the id
first**: `dc guilds` → `dc channels <guild_id> die-nacht` → `dc read <channel_id>`.

**Flags:** `--fresh` bypasses the cache, `--json` returns the row objects, `--dry-run`
prints the payload, `--type` shows a typing indicator before `send`/`reply` (pauses
~260ms + 34ms/char + jitter, capped 6s, so the indicator outlives short posts),
`--before <message_id>` pages backwards past the newest 100 messages, `--author <uid>`
narrows `search`, and `--width <n>` sets truncation on `read`/`watch` output (default
80 — long messages look cut off at the source until you raise it). `watch` takes
`--since <id>` plus `--timeout <secs>` as a hard wall-clock cap; the client socket
timeout is sized `--timeout + 30`, so a wrapper cap shorter than `--timeout` reports a
timeout while the daemon is still healthy.

## Paging back, and finding people

`dc read -n 100` is a window, not an archive. `dc search` reaches further — one request
returns up to 25 matches from anywhere in history — but it only matches the substrings
you ask for, so "find every typo" style questions still need a walk. `--before` is how
you look further back when search cannot express the question:

```
dc read <ch> -n 100 --json --before <oldest_id_you_have>   # oldest id is in the output
```

Each page is one REST call (~0.4s) and paginated reads skip the cache, so page two or
three at a time rather than in a loop of ten; a bash loop of six pages overran a 400s
tool budget.

**Who is in this chat:** `dc who <ch>` prints the group name plus every recipient with
id, username and display name — this is the reliable way to resolve a nickname like
`obeymybabay` to an id for `@mentions`. `dc members <guild>` exists but comes back empty
on a user token without the guild-members intent; for servers, harvest author ids from
`read` output instead.

## Uploads

`dc attach` posts `multipart/form-data` with `payload_json` plus `files[0]`, hand-built
on a `Vec<u8>` (ureq's `send_bytes` takes `&[u8]`). Two rules: pass an **absolute
path** (the daemon's cwd is not yours), and treat the read-back `[file: name]` marker as
the proof of attachment — a bare caption means the file never went.

## Pulling attachments someone posted

Discord CDN URLs reject a bare `urllib` request with **403**: send a desktop
`User-Agent` and it downloads fine. Signed URLs expire, so re-fetch the message list
(`--fresh`) if a download has been sitting for a while.

## Token

Resolution order, first hit wins:

1. `--token <t>` (argv is logged — avoid)
2. `$DISCORD_TOKEN`
3. a `.env` file, searched in this order: `./.env`, `%USERPROFILE%\.env`, next to the
exe (`KEY=value`, optional `export ` prefix and quotes)
4. CDP — `localStorage['token']` from a Discord page on `127.0.0.1:9222`

**The browser is only needed for step 4.** With a token in the environment or `.env`, no
browser, no CDP, no login — the CLI works headless. A 401 on an env/`.env` token fails
immediately with "check DISCORD_TOKEN" and does *not* fall back to CDP; only a
token that came from CDP is re-read from CDP.

When there is no token **and** no CDP listener, `dc` launches the debug browser itself
(`--remote-debugging-port=9222`, dedicated profile, opens the Discord channel) and reads
the token from it — so no desktop shortcut or manual launch is needed. `DC_BROWSER` and
`DC_BROWSER_PROFILE` override the binary and profile dir.

The daemon holds whichever token it last saw in memory (requests can carry one), so a
warm daemon keeps working after the browser closes. `dc stop` ends it (`--listen` for a
non-default port).

Tested while the debug browser was down: `.env` with a bogus token → clean `auth rejected
(401)`, no CDP attempt; real token via env → `me` 309ms, `read` 422ms.

Cost of that fetch is inside the measured **0.49s median** per invocation (python
startup included). Exporting `DISCORD_TOKEN` once per shell trims roughly 0.1-0.2s; do
it only if the shell itself is trusted.

Set `DISCORD_TOKEN` in the environment instead of `--token`: argv is logged.

## Behaviour worth knowing

- **A call that dies while the binary is being replaced may still have sent.** Rebuilding
  swaps `~/.local/bin/dc.exe` under running clients; a send can exit `127` or
  `connection forcibly closed` *after* the POST landed. Read the channel before retrying,
  and `dc del <ch> <id>` the duplicate if you already retried.
- 429 is retried in-process using `retry_after`, capped at 10s, 3 attempts.
- The desktop Chrome `User-Agent` is mandatory - omitting it returns `403` from Cloudflare.
- `reply` sends `message_reference: {message_id, channel_id}`, so the quote is exact;
the CLI prints the quoted text from the API response as its own verification.
- Channel ids are authoritative from `/channels/{ch}/messages`, never from DOM row ids:
a row can nest another message's id and that is how mis-quoted replies happen.
- A user token used this way is self-botting under Discord's ToS. Keep the account risk
in mind and prefer `--dry-run` before anything new.
- Building the Rust port: `cd ~/tools/dc-rs && cargo build --release`, and keep
`cargo fmt` + `cargo clippy` clean before shipping a change. Two deps only: `ureq`
(rustls TLS) and `serde_json`; the CDP websocket is hand-rolled on `TcpStream` because
the debug endpoint is plain `ws://`, so no ws crate is needed.
- Ship with `~/tools/dc-rs/install.sh` (build + copy `dc.exe` to `~/.local/bin`). Killing
the daemon first avoids `Access is denied (os error 5)` when the running exe locks the
build output: `powershell -NoProfile -Command "Get-Process -Name dc -ErrorAction
SilentlyContinue | Stop-Process -Force"`.
- Keep `DISCORD_TOKEN` unset when developing: with no env/`.env` token the CLI exercises
its CDP path, which is what a fresh install does.
