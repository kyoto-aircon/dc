# Second-scale Discord replies

## Targets

A human answers a group chat in ~5s. The agent budget for one reply is **one
`browser_exec` call, ~15s, ≤3 prints**. Anything above is overhead, not work.

## Where the time goes

| Step | Real cost | Waste if split into its own call |
|---|---|---|
| locate row | ~0ms JS | +1 round-trip (~4-5s) |
| real hover | 0.7s | +1 round-trip, plus a retry after timeout |
| Reply click + bar | 0.8s | +1 round-trip |
| insertText + draft check | 0.5s | +1 round-trip |
| Enter + read-back | 2-2.5s | +1 round-trip |

Serial round-trips dominate: five calls is ~25s of protocol before Discord's own
latency counts.

## Rules that keep it at 15s

1. **One call = one reply.** Locate, hover, reply, type, send, verify in the same
   block. Do not "check the row first".
2. **Sleep only what the UI needs:** 0.7s after hover, 0.8s after Reply click,
   0.5s after insertText, 2s after Enter. Never sleep 5s "just in case".
3. **Print once, at the end.** One compact JSON line is enough; intermediate
   prints are context paid for twice.
4. **Never screenshot to confirm a message.** Text read-back is proof, in
   milliseconds.
5. **Batch ambient work.** Several channels to read = one expression, one line
   each, not one call per channel.
6. **Carry state in a file, not the conversation.** Append seen message ids to a
   workspace JSON when polling across many calls; keeps context clean and stops
   repeated tail reads.

## Polling loop that stays cheap

```python
# one call, ~0s of waiting beyond the read itself, one printed line
rows = js("""(() => { const o = [];
  for (const c of document.querySelectorAll('[id^="chat-messages-"]')) {
    const a = c.querySelector('[class*="username_"]'), m = c.querySelector('[id^="message-content-"]');
    if (m) o.push([c.id.split('-').pop(), (a ? a.innerText : '?'), m.innerText.replace(/\\s+/g,' ').slice(0,110)]); }
  return JSON.stringify(o.slice(-4)); })()""")
print(rows)
```

Decide first, act second — but when the target is already known from the
previous poll, fold the reply into the same call.
