# dc v2 — Discord toolkit for agents

A single Rust binary that gives an agent the user's own Discord account: one typed operation catalogue drives both the CLI and the MCP server, backed by a per-profile loopback daemon that owns the token, rate limiter, captcha relay and shared Gateway connection.

- **Personal account token** (user token), never a bot token. Resolution: `--token` → `$DISCORD_TOKEN` → config `token_env` → `.env` → stored credential → CDP fallback. The token is never logged or echoed.
- **One catalogue** (`src/catalogue.rs`) generates CLI help, JSON schemas and MCP tools. `cargo test` checks every operation has a tool.
- **Writes preview by default.** Call once to get a `confirm` token, then call again with `execute=true` and `confirm`. Destructive writes need a separate operator approval (`dc approve <token>`) unless `approval = "off"`.
- **Never guesses.** Duplicate names return `ambiguous_target` with candidates; stale aliases return `stale_alias`.
- **Separate config tree** (`dc-v2`, default port 8791) so the installed v1 dc is untouched.

## Quick start

```bash
cargo build --release
dc setup --token <user-token>     # stores it under the dc-v2 profile dir and verifies identity
dc doctor                         # token, identity, config
dc help                           # every operation, grouped
dc help send                      # arguments for one operation
dc dm_open bob                    # open or reuse a DM channel (preview → execute)
dc read random                    # resolve by name, id, link or alias
dc send random "hello"            # preview → returns confirm token
dc send random "hello" --execute --confirm <token>
dc delete random 123 --execute --confirm <token>   # may return approval_required
dc approve <token>                # operator runs this in a terminal
dc mcp                            # stdio MCP server (tools named discord_<op>)
```

`--profile <name>` selects a profile; `--port <n>` overrides the daemon port.

## Configuration

`%APPDATA%/dc-v2/profiles/<profile>/config.toml` (or `$XDG_CONFIG_HOME/dc-v2`, or `DC_V2_CONFIG_DIR`):

```toml
profile = "default"
port = 8791
approval = "destructive"   # or "off"
token_env = "DISCORD_TOKEN"
[[aliases]]
kind = "channel"
name = "chat"
id = "123456789"
```

A literal `token` key in config is refused; use `token_env` or `dc setup`.

## Captcha

Challenged writes open a one-shot local browser page for the human to tick, then retry with the captcha headers. `DC_CAPTCHA=off` fails fast with `captcha_required`.

## Architecture

```
dc <op> ── loopback JSON line ──► dc serve (per profile)
dc mcp  ── stdio MCP ───────────► same daemon
                                   ├─ REST client + rate limiter
                                   ├─ captcha relay
                                   ├─ pending previews / approvals
                                   └─ shared Gateway + event buffers
```

`watch` long-polls the Gateway buffer and reports `gap: true` after a reconnect or buffer overflow. Active watches and voice need a running process; no background recording.

## Verification

```bash
cargo test
cargo clippy --all-targets -- -D warnings
python bench/mock_discord.py 18080 18081 &   # deterministic mock REST + Gateway
python bench/run_benchmark.py                # 10 cold-start tasks × 3 runs through real MCP
```

See `docs/inventory.md` for implemented vs planned Discord surface, and `docs/superpowers/specs/2026-12-12-dc-rewrite-design.md` for the design.

## Warning

This drives Discord with a **user token** — self-botting under Discord's Terms of Service; an account can be terminated. Use an account you can afford to lose.

## License

MIT — see [LICENSE](LICENSE). Copyright (c) 2026 kyoto-aircon.
