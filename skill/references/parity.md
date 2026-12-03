# Reference: extended commands (REST parity)

Full feature → command → endpoint table and non-goals: [PARITY.md](../../PARITY.md).
All write-side commands honor `--dry-run`.

```
dc edit <ch> <msg-id> <text...>              PATCH your own message
dc react <ch> <msg-id> add|remove <emoji>    reactions
dc react <ch> <msg-id> list
dc pin <ch> add|remove <msg-id> | list       pins
dc thread <ch> <msg-id|new> <name> [text...] start a thread, optional first message
dc treply <ch> <msg-id> <text...>            reply inside a thread
dc esend <ch> [text...] [embed opts...]       send with an embed
dc ereply <ch> <msg-id> [text...] [opts...]  reply with an embed
dc after <ch> <after-id> [-n N]              messages newer than id (forward cursor)
dc ack <ch> [msg-id]                         mark read
dc unread [guild]                            last_message_id per channel
dc user <id|name>                            profile lookup
dc requests [in|out|all]                     pending friend requests
dc blocks                                    blocked users
dc friend-add|friend-accept <id|name>        PUT relationship
dc friend-deny <id|name>                     DELETE relationship
dc block|unblock <id|name>
```

Embed options on `esend`/`ereply` are positional tokens: `title=`, `desc=`,
`color=#rrggbb` (or `0x…`/decimal), `url=`, `footer=`, `image=`, `thumb=`,
`field=Name:Value`, `fieldi=Name:Value` (inline field). Everything else is the message
content, and `@mentions` still expand. `--dry-run` prints the exact payload JSON.

Notes:

- `dc after <ch> <id>` is the forward history cursor; `read --before <id>` pages back.
  Cursors are validated as snowflake ids and percent-encoded into the query string —
  no query injection.
- `unread` cannot give true unread badges: read state is gateway-only over REST, so it
  lists `last_message_id` per channel — diff that against your own last-seen id. `ack`
  is the write side.
- Reactions take the raw emoji (`dc react <ch> <mid> add 😀`), percent-encoded into the
  path. `list` reads the message's `reactions[]`.
- Threads: `dc thread <ch> <mid> <name>` starts from a message, `dc thread <ch> new
  <name>` starts a fresh one in a text channel; the reply prints the new thread channel
  id — `dc send <thread-id> ...` / `dc treply <thread-id> ...` to talk in it.
- Relationships: `requests` splits incoming (type 3) vs outgoing (type 4);
  `friend-add` and `friend-accept` are the same PUT; `block` writes `{"type": 2}`.
  Names resolve through friends/nicks only — pass a raw user id for strangers.
- Presence (who is online) is gateway-only and stays a non-goal; custom status belongs
  to `dc profile status` (see profile.md).

## Rate limiting

Per-bucket, inside the daemon, inside each account's session: 429s wait out the parsed
`Retry-After` (header seconds, body `retry_after` s/ms, capped 60 s, 5 attempts),
`X-RateLimit-Global` parks all routes, and same-bucket calls serialize so parallel
commands cannot stampede. `X-RateLimit-Reset-After` is authoritative for pre-emptive
waits; the epoch `X-RateLimit-Reset` may only extend the wait, clamped to 60 s, so a
skewed clock cannot park a bucket. Expect a write to occasionally take the Retry-After
wait — that is the limiter working, not a hang.
