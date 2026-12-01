# dc — roadmap

Build order and design rules for the next six workstreams. Each phase lists what
changes and its acceptance gate. Gates for every phase: `cargo build`,
`cargo test`, `cargo clippy` clean; the `skill/` operating manual updates
with any command-surface change.

## Standing constraints (all phases)

- Token stays out of config files. Config stores references only (`token_env`,
  `token_cmd`, `token_envfile`); the daemon resolves at spawn and holds the
  value in memory. Never written, logged, or echoed.
- Precedence is explicit and stable: `--flag` > environment > config >
  built-in default.
- The daemon binds loopback only. No LAN bind, no remote bind. Permanent.
- Config files are dotfiles/chezmoi-safe: defaults and policy live there,
  secrets never do.
- User-token REST is a self-botting surface under Discord ToS. Write-side
  features keep `--dry-run` and rate discipline.

## Phase 1 — config files

What exists: `.env` + env vars + `--token`, `--idle`, `--fresh`,
`DC_BROWSER` / `DC_BROWSER_PROFILE`.

Changes:

- `dc.toml` (TOML). Search order: `$DC_CONFIG` path, then platform config dir
  (%APPDATA%/dc, XDG equivalent). `--config` overrides.
- `[daemon]`: `port` (8790), `idle_timeout_secs` (600), `auto_spawn` (true).
- `[defaults]`: `json`, cache TTL, `account` (reserved for Phase 3).
- `[accounts.*]` reserved (Phase 3), `[mcp]` reserved (Phases 2/6).
- Loader warns and refuses token-shaped literal values in the file; only
  reference keys are accepted.
- Adds the `toml` crate (small, serde-native). Precedence documented in README.

Acceptance: every current flag has a config equivalent; zero-config behaviour
identical to today.

## Phase 2 — MCP support (v0)

`dc mcp` subcommand: stdio MCP server on rmcp (official Rust SDK,
modelcontextprotocol/rust-sdk), a thin client of the same loopback daemon.
A tool call becomes the same JSON line the CLI already sends.

Tool surface v0, from existing commands: me, dms, channels, read, find,
send (`dry_run` default true), reply (same), del (destructive, flagged),
typing, poll. Never exposed: serve, stop, watch internals, attach (local file
paths stay out of the MCP surface until deliberately scoped).

- Tool annotations: read-only tools marked `readOnly`, del marked
  `destructive` — hosts can pre-authorise reads and gate writes.
- Reads `[mcp]` config for enable/disable defaults (full matrix is Phase 6).
- Consumers: rig-side agent profiles over stdio. Cloud agents cannot reach a
  loopback daemon; accepted, not worked around.

Acceptance: an agent host calls discord_read and discord_send end-to-end with
dry_run default; no tool path can reach the token.

## Phase 3 — multi-account

- Daemon protocol v2: request envelope gains `account`; one session per
  account, per-account rate buckets and caches. Versioned envelope so an old
  thin client gets a clean error, never a silent wrong-account reply.
- Config `[accounts.<id>]`: `token_env` / `token_cmd` reference, optional
  `note`. `default_account` in `[defaults]`.
- CLI: `--account <id>`, `DC_ACCOUNT` env. `dc accounts` lists ids and
  masked identity, never tokens.
- MCP: `account` param on every tool, constrained by
  `[mcp] allowed_accounts` — a consumer only sees deliberately exposed
  accounts.

Acceptance: two accounts used concurrently, per-account me verified; a send
on A never touches B's session.

## Phase 4 — profile customisation

`dc profile` group against PATCH /users/@me and the settings endpoints:

- `dc profile show` — current values.
- `dc profile set display-name|pronouns|about` — text fields.
- `dc profile set avatar|banner <path|url>` — decode/resize to a base64 data
  URI. Adds the `image` crate (first heavyweight dep; decode/resize only).
- `dc profile set colors` — profile accent/theme colours.
- `dc profile status <text> [--emoji e] [--expire d]` and
  `dc profile status clear` — custom status.
- All writes respect dry-run. Profile changes are the most human-visible
  automation signal: no bulk or batch subcommands.

MCP: `discord_profile_*` tools in a customisation group (gated in Phase 6).

## Phase 5 — Discord feature parity (REST-scoped)

Honest scope: user-token REST cannot reach everything the official client
does. Non-goals at the bottom are permanent unless a route appears.

Milestones:

1. Messaging: `edit`, reactions (add/remove/list), pins, thread
   start/reply, structured embeds on send/reply.
2. Navigation/read: guilds list, channels per guild, history cursors
   (before/after), unread/ack, user lookup.
3. Relationships/presence: expand `friends` (requests, accept/deny,
   blocks), whatever presence REST allows.
4. Rate-limit hardening: per-bucket tracking, 429 handling with
   Retry-After, no parallel-call stampedes.

Deliverable per milestone: a parity table mapping Discord-client feature →
dc command → endpoint → status.

## Phase 6 — granular MCP controls (v1)

`[mcp]` becomes a full policy matrix, enforced server-side: a disabled tool
is absent from `tools/list`, not merely discouraged.

- Group toggles: `read`, `write`, `customisation`, `admin`.
- Per-tool overrides: `[mcp.tools.<name>]` with `enabled`,
  `dry_run_default`, annotation overrides.
- `allowed_accounts` per consumer; per-connection identity becomes real if
  Streamable HTTP + bearer auth is added later (stdio consumers are
  identified by config).
- Example: customisation group off entirely, or profile.status on while
  profile.avatar stays off.

Acceptance: with customisation disabled, `tools/list` contains no
customisation tool; flipping one key toggles exactly one tool.

## Non-goals

- Voice/video/streaming — not reachable via user-token REST.
- Gateway websocket (realtime events) — separate project if ever; poll and
  watch cover agent needs.
- Slash commands / interaction components — user tokens cannot exercise them
  meaningfully.
- Bot accounts — this is a user-token client by design.
- Remote or LAN daemon bind — loopback only, permanent.
