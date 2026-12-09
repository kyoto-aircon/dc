# Reference: the MCP server (`dc mcp`)

`dc mcp` runs a stdio MCP server (official Rust SDK `rmcp`) for agent hosts — point the
host's MCP config at the `dc mcp` command. It is a thin client of the same loopback
daemon: each tool call is mapped to the argv the CLI would send, forwarded as one JSON
line to 127.0.0.1:8790, and the daemon's reply text becomes the tool result. If no
daemon is listening, `dc mcp` spawns one and retries, exactly like the CLI. The token
never crosses the MCP surface — tools never take or return it, and the daemon holds it.

Consumers are rig-side agent profiles over stdio. Cloud agents cannot reach a loopback
daemon; that is accepted, not worked around.

## Tools

20 tools: 10 core, 9 customisation, 1 admin.

| tool | maps to | hints |
|---|---|---|
| `discord_me` | `dc me` | read-only |
| `discord_dms` | `dc dms [-n limit]` | read-only |
| `discord_channels` | `dc channels <guild> [needle]` | read-only |
| `discord_read` | `dc read <ch> [-n] [--fresh] [--before id]` | read-only |
| `discord_find` | `dc find <ch> <needle>` | read-only |
| `discord_poll` | `dc poll <ch> --since <id>` | read-only |
| `discord_watch` | `dc watch <ch> [--timeout N] [--since <id>]` | read-only, blocks up to N s |
| `discord_send` | `dc send <ch> <text>` | write, **dry_run defaults to true** |
| `discord_reply` | `dc reply <ch> <msg_id> <text>` | write, **dry_run defaults to true** |
| `discord_del` | `dc del <ch> <msg_id>` | write, **destructive** |
| `discord_typing` | `dc typing <ch>` | write (typing indicator only) |
| `discord_accounts` | `dc accounts` | admin, read-only (ids/notes/identity, never tokens) |
| `discord_profile_show` | `dc profile show` | customisation, read-only |
| `discord_profile_set_display_name` / `_pronouns` / `_about` / `_colors` | `dc profile set ...` | customisation, writes dry-run by default |
| `discord_profile_set_avatar` / `_banner` | `dc profile set avatar\|banner <path\|https-url>` | customisation, writes dry-run by default, **local paths and https URLs** |
| `discord_profile_status` / `discord_profile_status_clear` | `dc profile status ...` | customisation, writes dry-run by default |

`serve`, `stop`, `watch` internals and `attach` are never exposed. The image tools take
a local path or an `https://` URL on the MCP surface too; plain `http://` is refused by
`read_source`, and either form is capped at 25 MB. Read tools default to `"json": true`
output and carry `readOnlyHint`; `discord_del` carries `destructiveHint`, so hosts can
pre-authorize reads and gate writes. Every tool takes an optional `"account": "<id>"`
input routed via the daemon's v2 envelope (see accounts.md). `tools/list` is
offset-cursor paginated (page size 50, opaque cursor).

## The `[mcp]` policy matrix

Enforcement is server-side: a disabled tool is **absent from `tools/list` and
uncallable**, not merely discouraged. Zero-config (no `[mcp]` at all) enables
everything. Config is strict: a non-table `[mcp]` (`mcp = false`, `mcp = "off"`) is a
config error, not a silent enable, and unknown keys in `[mcp]` / `[mcp.tools.<name>]`
are config errors naming the offender (a typo like `enabeld = true` fails loudly).

```toml
[mcp]
enabled = true                 # kill switch (default true); false makes `dc mcp` exit non-zero
read = true                    # group toggles, all default true:
write = true                   #   read / write / customisation / admin
customisation = true
admin = true
allowed_accounts = ["work"]    # optional; absent = all accounts allowed.
                               # When set, EVERY call must name an account: an
                               # unlisted account fails with a tool error, and a
                               # call with NO account fails with "account required
                               # when [mcp] allowed_accounts is set".

# per-tool overrides; a per-tool `enabled` beats its group toggle (both ways)
[mcp.tools.discord_send]
enabled = true                 # remove exactly this tool with enabled = false
dry_run_default = true         # default for the tool's dry_run input
read_only = false              # annotation overrides:
destructive = false            #   readOnlyHint / destructiveHint
```

Examples:

```toml
# customisation off entirely
[mcp]
customisation = false

# profile.status on while profile.avatar stays off
[mcp]
customisation = false
[mcp.tools.discord_profile_status]
enabled = true
```

With `customisation = false`, `tools/list` contains no `discord_profile_*` tool; with
the second example it contains exactly `discord_profile_status`. `dry_run_default`
applies only to the named tool — e.g. `[mcp.tools.discord_send] dry_run_default =
false` makes that one tool post by default while `discord_reply` still dry-runs.
Write-side tools (send/reply and all profile writes) default to dry-run ON.

## Hardening rules on the MCP surface

- No tool argument may start with `--`: every mapper rejects `--`-prefixed values with
  a tool error (a single leading `-` is fine), so
  `discord_send {"text": "--account=work"}` cannot smuggle a flag into the daemon argv.
- Unknown fields on `discord_profile_*` tools are rejected; a non-boolean `dry_run`
  is a tool error instead of a silent default.
- The image tools take a local path or an `https://` URL; `read_source` refuses plain
  `http://` with `refusing plain-http URL` and refuses anything over 25 MB. A local
  path must be absolute, since the daemon resolves relative paths against its own
  working directory.
- The daemon strips `--token` / `--account` from envelope argv; routing uses only the
  envelope `account` field, tokens only the envelope `token` field.
