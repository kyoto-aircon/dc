# dc — roadmap

**Status: all six phases are implemented, reviewed, hardened, and merged.** This file
keeps the binding rules and where each phase is documented; the details live in
README.md and `skill/references/`.

| phase | feature | documented in |
|---|---|---|
| 1 | `dc.toml` config, precedence, token references | README "Configuration", `skill/references/config.md` |
| 2 | `dc mcp` stdio MCP server (v0 tools) | README "MCP server", `skill/references/mcp.md` |
| 3 | multi-account, daemon envelope v2 | `skill/references/accounts.md` |
| 4 | `dc profile` customisation | `skill/references/profile.md` |
| 5 | REST parity + per-bucket rate limiter | `PARITY.md`, `skill/references/parity.md` |
| 6 | `[mcp]` policy matrix, server-side enforcement | `skill/references/mcp.md` |

## Standing constraints (binding, all future work)

- Token stays out of config files. Config stores references only (`token_env`,
  `token_cmd`, `token_envfile`); the daemon resolves at spawn and holds the value in
  memory. Never written, logged, or echoed — including in parse-error messages.
- Precedence is explicit and stable: `--flag` > environment > config > built-in default.
- The daemon binds loopback only. No LAN bind, no remote bind. Permanent.
- Config files are dotfiles/chezmoi-safe: defaults and policy live there, secrets never do.
- User-token REST is a self-botting surface under Discord ToS. Write-side features keep
  `--dry-run` and rate discipline.

## Non-goals (permanent unless a route appears)

- Voice/video/streaming — not reachable via user-token REST.
- Gateway websocket (realtime events) — separate project if ever; poll and watch cover
  agent needs.
- Slash commands / interaction components — user tokens cannot exercise them meaningfully.
- Bot accounts — this is a user-token client by design.
- Remote or LAN daemon bind — loopback only, permanent.
- Streamable HTTP + bearer auth for MCP (per-connection identity) — deferred; stdio
  consumers are identified by config.
