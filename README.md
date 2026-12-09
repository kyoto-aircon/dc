# dc — low-profile Discord CLI for agents

A single-binary Discord client built for scripted/agent use: short commands, compact
output, no TUI, and a warm loopback daemon so cached reads come back in tens of
milliseconds.

- **Agent-first CLI** — `--json` on any command, `--dry-run` on every write.
- **MCP server** — `dc mcp` speaks stdio MCP for agent hosts, with a server-enforced
  `[mcp]` policy matrix (20 tools; details in `skill/references/mcp.md`).
- **Multi-account** — one daemon session per account; routed by a versioned protocol
  that never guesses (`skill/references/accounts.md`).
- **Profile & parity** — `dc profile ...` plus edit/reactions/pins/threads/embeds/
  cursors/friends (`skill/references/profile.md`, `skill/references/parity.md`,
  `PARITY.md`).
- **Config file** — `dc.toml`, precedence `flag > env > config > default`; secrets only
  as references (`skill/references/config.md`).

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
dc profile show                        profile summary
dc stop                                stop the daemon
dc serve                               run the daemon (auto-spawned)
dc mcp                                 stdio MCP server for agent hosts
```

`<ch>` accepts a numeric channel id, `me`, or a case-insensitive substring of a DM/group
name. `--dry-run` prints the payload instead of posting. Full command list and flags:
`skill/SKILL.md`.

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

Deps: `ureq` (rustls), `serde_json`, `toml`, `rmcp` + `tokio` (MCP), `image` (profile
images). Core builds on Linux/macOS too — CI tests on Ubuntu and releases ship a Linux
binary; Windows is the primary target (Scoop ships `dc.exe`).

## Token & security

First hit wins: `--token` (argv is visible in the process list — avoid) →
`$DISCORD_TOKEN` → `.env` (`./`, `$HOME`, or next to the binary) → CDP
`localStorage['token']` from a debug Chromium on `127.0.0.1:9222` (dc launches one
itself if none is running; override with `DC_BROWSER` / `DC_BROWSER_PROFILE`).
Env/.env works headless — the browser is only the fallback.

The token is held in daemon memory and never written, logged, or echoed. Config files
accept **references only** (`token_env` / `token_envfile` / `token_cmd`); any token
literal in `dc.toml` — even embedded in a longer string — is refused with exit 2 and the
value is never printed.

### Captchas

When Discord challenges a write with hCaptcha (common on avatar and display-name
changes), dc opens a one-shot page on `127.0.0.1` in your default browser. Tick the
box and dc retries the request with `X-Captcha-Key` / `X-Captcha-Rqtoken` /
`X-Captcha-Session-Id`. A human always solves it; dc never solves captchas itself.
The page waits 120 s, then the call fails with `captcha required`. Set
`DC_CAPTCHA=off` to skip the page and fail straight away.

## Configuration

Optional `dc.toml`; search order `--config` > `$DC_CONFIG` > platform config dir
(`%APPDATA%/dc/` on Windows, `$XDG_CONFIG_HOME/dc/` or `~/.config/dc/` elsewhere). No
file = built-in defaults, silently. Every setting resolves `--flag` > env > config >
default. `[daemon]` owns port (8790, loopback-only, permanent), idle timeout, auto_spawn.

Full flag/env/config-key table, token references, examples: `skill/references/config.md`.

## MCP server (`dc mcp`)

`dc mcp` runs a stdio MCP server (official `rmcp` SDK) that forwards each tool call to
the loopback daemon as one JSON line. 20 tools: 10 core (`discord_me` …
`discord_send` / `discord_reply` with dry-run default true, `discord_del` destructive,
`discord_typing`, read tools), 9 `discord_profile_*` customisation tools, and
`discord_accounts`. `serve`/`stop`/`watch`/`attach` are never exposed, and no tool path
can reach the token. `[mcp]` in `dc.toml` is a strict, server-enforced policy matrix
(group toggles, per-tool overrides, `allowed_accounts`); disabled tools are absent from
`tools/list` and uncallable.

Full tool table, policy examples, hardening rules: `skill/references/mcp.md`.

## Multiple accounts

`[accounts.<id>]` in `dc.toml`, each with a token reference and optional note; select
per call with `--account <id>` / `DC_ACCOUNT` / `[defaults] account`. The daemon keeps
one session per account (token, rate buckets, cache) and the v2 envelope routes
unambiguously — multiple accounts with no default is a clean error, never a silent
wrong-account reply. `dc accounts` lists ids and live identity, never tokens.

Details: `skill/references/accounts.md`.

## Architecture

```
dc <cmd> ── loopback 127.0.0.1:8790 ──► dc serve (warm)
                                         ├─ one session per account
                                         ├─ ureq agent, keep-alive TLS
                                         └─ message cache, 30s TTL
dc mcp ── stdio MCP ──► same daemon (tool call = one JSON line)
```

The client forwards argv as one JSON line and prints the reply; if nothing is listening
it spawns `dc serve` and retries for 600ms. The daemon idles out after 10 minutes; a
panicking request answers `{"ok":false,"err":"internal panic"}` without poisoning it.

Measured from Sydney (API in the US): cached `read` 29-34ms, `--fresh` read ~380ms,
`send` ~535ms, cold first call 947ms once. The REST floor is distance, not code.

## Development: CI & releases

CI runs `cargo build` + `cargo test` + `cargo clippy --all-targets -- -D warnings` on
push/PR (`.github/workflows/ci.yml`). Releases are semver tags `vX.Y.Z` matching
`Cargo.toml`: pushing one publishes a GitHub Release with Windows + Linux binaries
(`.github/workflows/release.yml`).

```bash
git tag v0.2.0 && git push origin v0.2.0   # after bumping version in Cargo.toml
```

## Agent skill

`skill/SKILL.md` is the operating manual for an agent driving this CLI (one
watch→send cycle per reply, `--since` discipline, verification-by-read-back, pitfalls).
Feature deep-dives live in `skill/references/`.

## License

MIT — see [LICENSE](LICENSE). Copyright (c) 2026 kyoto-aircon.

## Warning

This drives the Discord REST API with a **user token** — self-botting under Discord's
Terms of Service; an account can be terminated. Use an account you can afford to lose.
