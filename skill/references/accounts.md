# Reference: multiple accounts

The daemon keeps one session per account — its own token, rate-limiter buckets, message
cache and HTTP agent — so a command routed to account A never touches account B's state.

```toml
[defaults]
account = "work"                 # optional default

[accounts.work]
token_env = "WORK_DISCORD_TOKEN" # or token_envfile = "/run/work-token",
note = "job account"             # or token_cmd = "pass show discord/work"

[accounts.home]
token_envfile = "/run/home-token"
note = "personal"
```

- Pick an account per call: `dc --account work read <ch> -n 5`, or
  `DC_ACCOUNT=work dc ...`. Precedence: `--account` > `DC_ACCOUNT` > `[defaults]
  account` > built-in `"default"` (the classic env/.env/CDP token path).
- `dc accounts` lists ids, notes, the default marker, and each account's live identity
  (`username (id)` via `GET /users/@me`) — tokens are never shown.
- Per-account token references (`token_env` / `token_envfile` / `token_cmd`) resolve in
  memory only, at first use; literals in the file are refused exactly like top-level
  ones (see config.md).

## Daemon protocol v2 and the routing rule

One JSON line in, one JSON line out. v2 adds an optional `account` field and a version
marker:

```
v1 (old clients): {"argv": ["read", "123"], "token": "..."}
v2:               {"argv": ["read", "123"], "token": "...", "account": "work", "v": 2}
reply:            {"ok": true, "out": "..."}   or   {"ok": false, "err": "..."}
```

Routing rule (enforced daemon-side):

- the envelope's `account` field is the only routing source; `--account` / `--token`
  smuggled inside `argv` are stripped and ignored daemon-side (the CLI sends them as
  envelope fields anyway);
- a requested account must be `"default"` or a configured `[accounts.<id>]`; anything
  else is a clean error, never a silent fallback;
- no account requested: an explicit `[defaults] account` wins; otherwise exactly one
  configured account is unambiguous and wins; zero configured accounts means
  `"default"`; **multiple configured accounts with no default is a clean error**
  listing the ids — a v1 envelope never gets a silent wrong-account reply;
- a `v` other than `2` is rejected as an unsupported envelope version.
