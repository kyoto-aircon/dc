# Reference: profile customisation (`dc profile`)

`dc profile` reads and writes the account's own profile over user-token REST. It is the
most human-visible automation signal `dc` can produce: every write keeps `--dry-run`,
and there are deliberately no bulk or batch subcommands — one field per call.

```
dc profile show                                   display name, pronouns, about, avatar/banner, accent, theme, custom status
dc profile set display-name <text>                PATCH /users/@me  {global_name}
dc profile set pronouns <text>                    PATCH /users/@me/profile  {pronouns}
dc profile set about <text>                       PATCH /users/@me/profile  {bio}
dc profile set avatar <path|url>                  PATCH /users/@me  {avatar: data URI}
dc profile set banner <path|url>                  PATCH /users/@me/profile  {banner: data URI}
dc profile set colors <#rrggbb> <dark|light>      accent_color on /profile + theme on /settings
dc profile status <text> [--emoji e] [--expire 30m|1h|1d]
dc profile status clear                           custom_status: null
```

- Endpoint mapping (API v9): display name and avatar are user-object fields
  (`PATCH /users/@me`); pronouns, about (bio), banner and accent colour are profile
  fields (`PATCH /users/@me/profile`); theme and custom status are user settings
  (`PATCH /users/@me/settings`). `show` reads `GET /users/@me`, the matching profile
  and settings GETs, and the id-scoped profile GET described next.
- Pronouns are read from `GET /users/{id}/profile` (the id comes from `/users/@me`),
  falling back to `/users/@me/profile` and then the user object; bio prefers
  `/users/@me/profile` and falls back the same way. All reads are best-effort.
- A write whose returned object carries the field we sent with a different value is
  reported as `warn ... unchanged after write (sent ..., read back ...)`, or with
  `"verified": false` on the `--json` object. The HTTP call did succeed, so the exit
  stays 0; a field the response omits or echoes empty is not flagged.
- `--dry-run` on any write prints one JSON line per request — `dry_run`, `method`,
  `route`, an `Authorization: <redacted>` header, and the payload with data URIs shrunk
  to a character count — and sends nothing. Dry-run first on anything new.
- Images: local path or `https://` URL (plain `http://` is refused; a local path must be
  absolute, as the daemon resolves relative paths against its own working directory),
  capped at 25 MB with a clean error on excess — no silent truncation. Decoding runs
  under `image::Limits` (8192 px per side, 64 MiB alloc), so a decompression bomb
  errors at decode. Longest side is capped (1024 px avatar, 1920 px banner, aspect
  preserved), re-encoded as PNG, sent as `data:image/png;base64,...`. `--dry-run` on an
  image write never fetches or decodes — it prints the request with a placeholder
  payload. Empty text (`set about ""`) clears a text field.
- `--emoji` takes a unicode emoji or a custom `<:name:id>` / `<a:name:id>`; `--expire`
  takes `30m` / `1h` / `1d` (bare number = minutes), checked arithmetic capped at one
  year, and becomes `expires_at` in ISO 8601 UTC. Both flags are parsed from the tokens
  after `dc profile` (the global parser forwards unknown dash-flags into the positional
  args, so they work end-to-end).
- MCP: `profile::mcp_tool_defs()` in `src/profile.rs` exposes the 9
  `discord_profile_*` tools; on the MCP surface the image tools take a local path or an
  `https://` URL, the same as the CLI (see mcp.md).
