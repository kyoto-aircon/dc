# Replying `word*` to someone's typos

For the "correct his spelling automatically" class of request. The target is one
person in one chat; every reply is a quoted one-word correction in the form
`there*`, `have*`, `your*` — the same shape the owner already uses by hand.

## When NOT to build this

An always-on corrector is a demo, not a feature. It replies to a person's every slip
under the owner's name, floods a quiet channel, and reads as a machine faster than
any other behaviour in this skill. The owner has asked for it, watched it run, and
called it a bad idea within the hour — so treat it as opt-in and disposable: build
it when asked, keep the kill switch one line away, and when told to stop, stop the
process and leave the corrections already posted alone unless asked to clean them up.
Hand corrections inside a conversation you are already reading are the move that
actually sounds like him.

## Detection: rules first, LanguageTool never in a hot loop

LanguageTool's free endpoint (`POST https://api.languagetool.org/v2/check`,
`language=en-US`) is accurate but rate-limited to roughly 20 req/min per IP and
adds 300-800ms per message. Two consequences:

- **Live watching must be regex-only.** Twenty rule families catch essentially
everything in casual chat and cost nothing: there/their, to/too, your/you're,
its/it's, could/should/would of, than/then, lose/loose, plus plain misspellings.
- **Backfill over thousands of messages cannot call it at all.** A 2,357-message
essential sweep at 20 req/min is two hours of wall clock.

When LanguageTool *is* used (single messages, offline analysis), filter by rule id
(`TO_TOO`, `YOUR_YOU_2`, `MODAL_OF`, `THERE_THEIR`, `ITS_IT_S`, `THEN_THAN`,
`LOOSE_LOSE`) or category (`CONFUSION`, `TYPOS`) and ignore everything else.

Rules must cover the constructions LanguageTool misses entirely:
`there going` → their, `their is are was` → there, `back too` → to,
`to much many late` → too, `your an`/`your welcome` → you're.

## The replacement allowlist is mandatory

LanguageTool proposes replacements that are real English words but nonsense in
context: it turned a username `spheraz` into `spheral`, and a comma-separated word
list into `allier`. Posted as `spheral*`, that is a visible wrong correction under
the owner's name.

**Only accept a replacement from a fixed allowlist** — `there their they're to too
have than then your you're its it's affect effect lose loose believe separate
receive which the probably definitely a lot`. Anything else: skip the message.
Drop a rule that only ever fires as a false positive rather than narrowing it until
it fires nothing (`to real` matched "go to real madrid").

## Never correct dialect

A stop-list of the chat's own slang runs before any rule: `lowk lowkey ngl fr tbh
idk rn tho bc cuz u ur im dont cant isnt thats lets kinda sorta hella finna tryna
gonna wanna ya yea bruh bro`. `lowk` was offered as `low*` — the correction mocked
him for a word he meant to type.

## Reply mechanics

- Quoted reply to the exact message id, body is the word plus `*`.
- One correction per message, even when a message has several errors.
- Pace ~3s between sends; the daemon sleeps on `retry_after` and 400+ replies at
  full speed will trip the write limit.
- Do not repost the same correction for the same person inside ~15 minutes.
- Skip code fences, lines starting `>` and your own messages.
- If a wrong correction does land, `dc del <ch> <id>` it and verify with a read
  rather than apologising in channel.

## Finding history: index first, paging second

`dc search <ch> "text"` / `dc search guild:<gid> "text" --author <user_id>` reads
Discord's own index and answers "every time he wrote X" in one request. Use it for
the first pass — it is the ctrl+F the owner expects, and hand-picked query strings
(one per error type) cover the ground cheaply.

It is not complete: the API matches substrings you asked for, so error shapes you
did not query never appear. When the ask is literally "ALL of them", page the
channel once with `--before`, cache the target's messages to a JSON file, and run
the regex rules over the whole set offline. Walk once, analyse many times.

## Live watcher shape

One thread per channel, rules only, a cursor per channel in the state file
(`{"since": {"s_<ch>": "<msg id>"}}`), seeding from `dc read -n 40 --fresh`.
Seed the cursor even for channels you do not care about, or the first poll replays
the backlog.

- Give the `dc` subprocess timeout MORE than `watch --timeout` (300 vs 240). A
  wrapper that kills `watch` at 90s while it was asked for 240s churns forever and
  logs a failure per cycle.
- Watchers must tolerate a 401: the daemon re-reads the token from the browser on
  demand, so log the error and keep looping.
- Persist state with a merge-on-save (see the state-clobbering pitfall in SKILL.md)
  whenever a backfill script and the watcher share one file.

## Backfill output

Report counts, not narration: how many messages scanned, how many from the target,
how many corrections queued, then the sends with ids. A list of every correction
posted is useful; a running commentary of the tool calls is not.
