---
name: discord-dom-driving
description: "Use when driving Discord chat: dc CLI, DOM fallback."
version: 1.0.0
author: Hermes Agent
license: MIT
platforms: [linux, macos, windows]
metadata:
  hermes:
    tags: [discord, browser, dom, cdp, chat, automation]
    related_skills: [browser-craft, inspecting-hermes-desktop-dom]
---

# Driving Discord from the browser DOM

## Overview

Discord's web client is fully drivable without screenshots: navigation, message
reading, sending and replying all come from aria-labels, stable ids and CDP input
events. The trap is that a naive loop costs 3-4 `browser_exec` calls and ~90s per
reply; a human takes ~5s. **Speed is the feature**: do one whole reply inside a
single call.

| Shape | Calls | Wall time per reply |
|---|---|---|
| discover row → hover → click → type → send → verify | 4-6 | 60-90s |
| one call doing locate→hover→reply→type→send→verify | 1 | 12-18s |

## When to Use

- Posting or replying in a Discord channel/DM through `browser_exec`
- Reading a channel's recent messages as text rather than pixels
- Verifying an agent-authored message actually landed

**Don't use for:** voice, the native client, or a login you don't hold. Auth is in
localStorage, not a `token` cookie — a persistent browser profile carries a login,
a cookie copy does not.

## Reach for the CLI first

`dc` (`~/tools/dc-rs`) talks to Discord over REST through a warm daemon: cached reads
**29-34ms**, 10 concurrent clients **74ms median**, plain send ~535ms. No puppeteering,
exact reply targets, no mouse. Use it for every read/send/reply; the DOM path below
exists only for when no token can be resolved. Daemon internals, token resolution and
failure modes: `references/cli.md`.

Install it as a native binary, not a shell wrapper: `~/tools/dc-rs/install.sh` builds and
copies `dc.exe` into `~/.local/bin`, so it resolves from PowerShell, cmd and git-bash
with no wrapper and no `cd` (re-run the script after every rebuild — a stale copy in
`~/.local/bin` shadows the new build).

Unfamiliar server: `dc guilds` lists servers, `dc channels <guild_id> <needle>` lists
that server's channels. A server channel name alone is NOT resolvable by `dc read` —
name matching only covers DMs and group chats, so resolve the id first.

**Search the index instead of paging it.** `dc search <ch> "text"` hits
`/channels/{id}/messages/search`; `dc search guild:<guild_id> "text"` searches a whole
server, and `--author <user_id>` narrows it to one person. One request returns up to 25
matches from anywhere in history, versus one request per 100 messages for a `--before`
walk — use it for any "find everything X ever said" question. The index only matches the
substrings you ask it for, so an "every single one" request needs both passes: search for
the shapes you know, then walk the channel once with `--before`, cache the person's
messages to disk and run the rules over the whole set offline. Rows come back
`id channel_id author: body`, so a correction can be replied to in the channel it
actually lives in. `dc read --json` carries `author_id`, which is the value `--author`
wants. `dc mutual <user_id>` lists the servers you share with someone; with a user token
`dc members <guild>` comes back empty, so shared-guild detection has to probe
`/guilds/{id}/members/{uid}` guild by guild.

Correction loops that reply `word*` to someone else's typos — detection rules, pacing,
allowlists, backfill: `references/typo-correction.md`.

## Driving a live conversation

A cycle is **one `dc watch` call, then one `dc send`/`dc reply`**. Never `sleep` between
polls: `dc watch <ch> --since <last id> --timeout N` blocks until a newer message exists,
prints it, exits — the call *is* the wait, and it costs nothing while idle.

- `--since` must be the newest message id you have seen, **yours included** — otherwise
  your own send wakes the watch and you answer yourself.
- After sending, the next watch returns your own message first; advance `--since` to it
  and watch again.
- `--timeout` is a real wall-clock cap (`--timeout 5` returns at ~5.2s) and bounds how
  long one call can block. Don't exceed the client socket budget (see cli.md).
- The owner may walk away and say to act as if they're absent: keep the loop running,
  never address them in the channel, and don't wait for per-message approval. They stop
  it from the UI when they want it stopped.
- Stand down when a third party gets genuinely annoyed (all-caps complaints, "stop it")
  and let the owner resume; re-enter when the channel cools.
- One short reply per cycle. Two plain sends beat one quoted paragraph.
- **Never `sleep` as a polling mechanism.** `sleep 20` then `dc read` is indistinguishable
  from a hang from the outside, burns wall clock for nothing, and draws an explicit
  correction ("stop sleeping, use the skill"). `dc watch --since <last> --timeout 120`
  returns the instant a message lands, so it is simultaneously the idle wait and the
  reply trigger, including when someone is actively waiting on an answer. The only time
  to read instead of watch is catching up on backlog you already missed: one `dc read
  -n 20 --fresh`, then straight back to watching.
- **Keep the turn alive while the room is live.** Chain the calls inside one turn —
  `watch` → reply → `watch` — and do not finish with a summary every cycle. Prose that
  closes the turn is how a live conversation stalls; between messages the owner wants
  the next message, not a status line.
- **Don't narrate the loop to the owner.** Watch results, sends, re-arms and "armed"
  confirmations are operational noise they never read. Report a failure, a decision you
  need them for, or nothing at all.
- **Use `background=true` only when you must hand control back** — the owner has moved on,
  or the channel will be quiet for hours. A foreground watch inside the turn is cheaper:
  one process, no notification round-trip per cycle.
- **A ping is a request to appear, not to wait.** "they want you in the gc" means start
  talking there within the current turn; do not answer it with a plan or a question.
- **Opening a conversation with someone new: read the backlog first.** A stranger
  pitching something in a group chat has usually already said what it is (product, game,
  platform, price) a few dozen messages earlier. Reading only the last few lines and then
  asking "what are you making" spends the one opening you get on a question the channel
  already answered, and the owner will say so.
- **"What is X on about" is a request for evidence, not interpretation.** Page the channel
  backwards with `--before` (see `references/cli.md`) until you find what X is *referring*
  to — the message they keep re-posting, or the tag on their own messages. Quote those
  lines in the explanation. A plain summary of the visible tail gets "go deeper".
- **A wrong post is retracted, not corrected underneath.** When an explanation lands and
  the owner says it's wrong, `dc del <ch> <id>` the wrong messages and post the corrected
  version clean in the same breath. Leaving "actually, no:" underneath keeps the wrong
  read at the top of the thread, which is the copy everyone quotes.

## DOM paths (fallback)

**Plain send via DOM — 1.15s, always correct, no mouse.** Use this for anything that
doesn't need a quote.

**Quoted reply via DOM — impossible to target.** The hover toolbar belongs to the row
under the user's physical cursor, so the quote lands wherever they were hovering.
Never rely on hover + Reply; use `dc reply` instead.

## Fast path: one call per plain send

**Measured floors** (round-trip is only 15ms, so almost all cost is deliberate
waits): plain send **1.15s**; hover-and-reply **2.0s when the hover lands, 10.4s
when it times out twice**. Start from the plain-send path; add Reply only when the
quote matters, and accept that its target is the user's cursor row, not yours.

Copy this whole block into a single `browser_exec` call. Every wait is one Discord
actually needs.

```python
import time, json

TARGET_SNIPPET = "dont scare me into waking"   # text inside the message to reply to
TEXT           = "yours sound way more coherent than mine"

found = js("""(() => {
  const rows = [...document.querySelectorAll('[id^="chat-messages-"]')];
  for (const r of rows.reverse()) {
    const m = r.querySelector('[id^="message-content-"]');
    if (m && m.innerText.includes(TARGET_SNIPPET)) { r.setAttribute('data-target','1'); return 'found'; }
  }
  return 'NOT_FOUND';
})()""")
print(found)

if found == 'found':
    pt = json.loads(js("""(() => { const r = document.querySelector('[data-target="1"]');
      const b = r.getBoundingClientRect(); return JSON.stringify({x: Math.round(b.x+120), y: Math.round(b.y+18)}); })()"""))
    cdp("Input.dispatchMouseEvent", type="mouseMoved", x=pt["x"], y=pt["y"], button="none")
    time.sleep(0.7)

    print(js("""(() => { const b = [...document.querySelector('[data-target="1"]')
        .querySelectorAll('[class*="hoverBarButton"]')].find(e => e.getAttribute('aria-label') === 'Reply');
      if (!b) return 'NO_TOOLBAR'; b.click(); return 'reply-open'; })()"""))
    time.sleep(0.8)

    js("""(() => { const b = [...document.querySelectorAll('[role=textbox][contenteditable=true],[data-slate-editor=true]')]
        .filter(x => !/^Search/i.test(x.getAttribute('aria-label') || ''));
      const x = b[b.length-1]; x.setAttribute('data-editor','1'); x.focus(); })()""")
    cdp("Input.insertText", text=TEXT)
    time.sleep(0.5)

    draft = js("""document.querySelector('[data-editor="1"]').innerText.trim()""")
    if draft != TEXT:
        print('DRAFT MISMATCH %d/%d - not sending' % (len(draft), len(TEXT)))
    else:
        for t in ("rawKeyDown", "keyUp"):
            cdp("Input.dispatchKeyEvent", type=t, key="Enter", code="Enter",
                windowsVirtualKeyCode=13, nativeVirtualKeyCode=13)
        time.sleep(2)
        print(js("""(() => { const m = [...document.querySelectorAll('[id^="message-content-"]')]
            .filter(e => e.innerText.includes(TEXT.slice(0, 40)));
          const q = m.length ? m[m.length-1].closest('[id^="chat-messages-"]').querySelector('[class*="repliedTextContent"]') : null;
          return JSON.stringify({sent: m.length, quoted: q ? q.innerText.slice(0, 45) : 'none'}); })()"""))
```

`sent: 0` means Enter never fired — re-focus the editor and retry once instead of
retyping. `quoted: none` is correct for a plain message.

## Selectors that carry the structure

| Need | Selector |
|---|---|
| channel / DM list | `[data-list-item-id]` (`private-channels-uid_11___<id>`, `guildsnav___<id>`); name + unread count in `aria-label` |
| message rows | `[id^="chat-messages-"]`, message id = `row.id.split('-').pop()` |
| author | `row.querySelector('[class*="username_"]')` |
| body | `[id^="message-content-"]` |
| reply quote | `[class*="repliedTextContent"]` |
| actions | `[class*="hoverBarButton"]` **divs**, `aria-label` = `Reply` / `Add Reaction` / `Forward` / `More` |
| composer | last `[role=textbox][contenteditable=true]` **excluding** `/^Search/i` |

Navigation is a plain click: `document.querySelector('[data-list-item-id="..."]').click()`.

## Pitfalls

- **Two contenteditables in the pane.** Filter `/^Search/i` and take the last. Typing
  into the search box eats the draft silently and Enter then sends nothing — the
  most common failure by far.
- **The action toolbar follows the OS cursor, not your CDP mouse.** On this
  Windows Chromium build `Input.dispatchMouseEvent` does **not** move the visible
  pointer (it usually raises `_IPCResponseTimeout` after 5s), so the row carrying
  the Reply button is whatever row the *user's physical cursor* is over — not the
  row you aimed at. **Read `[class*="replyBar"]` before sending**: it prints the
  author it will quote, and a mismatch means abort. Synthetic `mouseover` / `pointerover`
  do mount a toolbar on a row you dispatch to, but the click still replies to the
  cursor's row — do not trust it.
- **`localStorage` is undefined in the harness JS world**, and `document.cookie` throws
  `Access is denied`. Injected `<script>` tags are blocked by CSP, so there is no in-page
  bridge to the real profile state. Use `DOMStorage.getDOMStorageItems` via CDP for
  storage, and `Runtime.evaluate` is equally cut off — both run in the content-script
  world.
- **Plain sends are the reliable fast path: 1.15s measured**, focus → insertText →
  Enter → read-back, no hover, no toolbar. Prefer them; only use Reply when the
  quote itself matters.
- **`Input.dispatchMouseEvent` intermittently raises `_IPCResponseTimeout`**
  (harness daemon, 5s per failed attempt). Two failures in a row cost 10s — more
  than the reply is worth. Attempt once, then fall back to a plain send.
- **`hoverBarButton` are `div`s with `role="button"`, not `<button>`.** A
  `button[aria-label=Reply]` query returns nothing and looks like a missing
  feature.
- **Sending needs `rawKeyDown` + `keyUp` with `windowsVirtualKeyCode=13`.** A
  `char` event or an inserted newline leaves the draft unsent.
- **Discord rate-limits writes** (roughly 5 messages / 5s / channel, stricter for
  repeated replies to one message). One reply per call with a real gap is safe;
  back-to-back sends get the account muted.
- **Read the room, not the buffer.** In an active group, answer what you can
  actually advance. Replying to every row reads as spam.
- **`dc attach` needs an absolute path.** The daemon resolves relative paths against
  its own cwd, so `dc attach <ch> answers.png` fails with `read answers.png: The system
  cannot find the file specified` even while the shell sits in that directory. Pass
  `C:/Users/.../answers.png`.
- **A CDP port that answers 404 is not your browser.** If `GET /json/version` returns
  404, something else owns the port: `netstat -ano | grep :9222` and
  `Get-Process -Id <pid>` identify it, and a relaunch on a taken port silently does
  nothing. Move the automation port rather than killing whatever holds it, and keep
  `browser.cdp_url` in sync.
- **Read-back of an upload only proves the caption.** `body_of` appends `[file: name]`
  when `attachments` is non-empty; a sent file that reads back as bare text never
  attached.
- **Bot output looks empty unless you render embeds.** Bot replies carry `content: ""`
  and put everything in `embeds`; a blank line is not a message with no content. Render
  `embeds[0]` author/title/description/fields, and fall back to `[attachment]` /
  `[sticker]` / `[buttons only]` so nothing silently disappears.
- **Slash-command output is readable; invocation is not.** Other people's `/fm …`
  results arrive as ordinary channel messages. `dc send "/fm x"` posts literal text —
  running the command needs `POST /interactions` with application and command ids.
- **Two operators, one account.** When the real owner is also typing in the channel,
  stand down — no interjections, no long commentary — and resume when they go quiet. Two
  voices taking the same seat mid-thread reads as glitching to everyone watching. If the
  other writer starts posting canned bot impressions (`🔥 Hey! ✍️ Saw you were writing a
  discord message 🤖`, `AI 🤖`) to make the account look automated, that is bait aimed at
  whatever is driving it: do not answer it, do not defend the account in channel, and
  treat a run of it as the signal that this seat is not worth holding tonight.
- **Register is per-server and the owner sets it.** In one server you write in his voice;
  in another he may want the agent openly as itself (name it — see `talk-like-me`). Take
  it from the last instruction and never mix the two inside one channel.
- **Refuse slur-adjacent bits once, in one line, then carry on.** New accounts in group
  chats get tested by making the bot's name part of a racial joke. Decline in a single
  short sentence with no lecture and no repeating of the word, then answer the next real
  message normally — a second refusal reads as scolding, and echoing it is worse.
- **Pulling attachments needs a desktop `User-Agent`** — the CDN answers 403 to a bare
  urllib request. `dc read --json` carries `ts` and `attachments[]` (`filename`, `url`) per
  message, which is the whole intake for any file-driven channel task.
- **Resolve people with `dc who <ch>`, not by name-matching the message list.** A
  nickname in the conversation (`obeymybabay`) has no id until you list recipients;
  `dc who` prints every member of a group chat with id, `@username` and display name, and
  that id is what a mention needs. `dc members <guild>` comes back empty on a user token.
- **A `dc` call that dies mid-rebuild may already have posted.** Swapping the binary under
  a running client produces `127` / `connection forcibly closed` *after* the POST landed;
  read the channel before retrying, and delete the duplicate if you already did.
- **Rebuilding needs the daemon dead twice.** `cargo build --release` cannot replace
  `target/release/dc.exe` while any client runs, and the copy into `~/.local/bin` fails
  with *device or resource busy* while that copy's own daemon runs. `taskkill /F /IM
  dc.exe` before the build, then again before the copy; a `cp` that silently keeps the
  old binary leaves you testing code you did not just write.
- **`taskkill` is a shared-resource operation — prefer a worktree.** Killing every
  `dc.exe` takes down other work in flight: long `--before` walks die with `10054
  connection forcibly closed` and live watchers lose their place. For a change that is
  not blocking anyone, `git worktree add ../dc-rs-<topic> -b <branch>` and build there —
  its own `target/` needs no lock on the installed binary — verify from that worktree's
  binary against the live channel, and leave the commit on the branch for review. If the
  rebuild has to happen in place, make every in-flight sweep restartable: retry each
  page fetch with backoff and checkpoint the partial result to disk, so a killed daemon
  costs one page instead of the run. Merging that branch back is its own step: run
  `git status --porcelain` in the main checkout first — a dirty `src/main.rs` aborts the
  merge, and that diff may be a whole feature nobody committed (new flags, new
  subcommands), so commit it as its own change before merging, then resolve the real
  conflicts (flag parser, function signatures) by keeping both sides rather than picking.
- **Never pipe a long job through `tail`.** `python script.py | tail -20` prints nothing
  until exit, so a two-minute walk looks like a hang and the owner says "wtf, why is this
  taking so long". Print progress incrementally (`flush=True`) and let the log stream —
  for anything over ~30s, send it to `background=true` and report as it lands.
- **Two processes over one JSON state file clobber each other.** A watcher holding state
  in memory rewrites the whole file on every save and erases ids another process just
  recorded, so already-handled items get re-done (duplicate posts). Save by merging with
  what is on disk first — union of handled ids, max numeric cursor per channel — then
  write.
- **An explicit `-n N` read can be older than the channel.** The read path is served
  from the daemon's ~30s per-channel cache, so `dc read <ch> -n 50 --json` may return a
  window whose newest id predates messages you know exist. Before concluding a message
  is missing (or that someone is lying about what they sent), re-read with `--fresh` or
  the plain default read and compare the newest id. Anything that must be current — the
  tail of a live conversation, a dedupe check before posting — should pass `--fresh`.
- **A slur or abuse post under the owner's name is deleted, not argued with.** More than
  one agent can drive the same account, so messages you did not write can appear in a
  thread you are working. Do not repost or apologise in channel: `dc del <ch> <id>`, then
  read the channel back and confirm the id is gone before reporting. Assume the fastest
  path is verifiable removal — the account is what gets banned. A post that dares you to
  delete it (`if i delete my message im a …`) is still deleted: the taunt is the point,
  and the ban risk does not care who won the bit.
- **Subagents in one channel need non-overlap spelled out.** When fanning work out into
  a live chat, give each child an exclusive job (one answers a person, one holds the
  thread, one fixes code) and tell each explicitly not to correct spelling or reply to
  rows another child is handling. Otherwise two children answer the same message and the
  interleaved voice reads as a glitch. Collect the ids each one sent so the owner can
  tell your messages from everyone else's.
- **A child cannot ask you a question, so resolve identities before briefing it.**
  Usernames and display names diverge in Discord — "help log" meant `@log.flac` posting
  as `spongebob𝕕𝕚𝕕𝕪chain` — and a child handed the wrong string reads the whole backlog
  looking for a person who is not there. Run `dc who <ch>` first, then put in the brief:
  user id, `@username`, the exact display name it will see on the messages, the channel
  id, and the voice rules inline rather than as a pointer to a skill it may not load.
- **A corpus auto-replier is not a clone, and saying which it is is part of the job.**
  Keeping a channel warm unattended means a daemon that does `dc watch` → pick a reply →
  `dc send --type`. If the picker is retrieval over real replies (`voice near`, character
  trigram cosine) plus a list of the owner's most common short tokens, that is all it is —
  there is no model in it. Retrieval scores on short chat lines cluster at 0.2-0.6, so a
  low similarity floor posts non-sequiturs (`what even is it` → `a yter`); set the floor
  around 0.70 and let the fallback list carry the rest, answer direct questions and
  `@mentions` every time but ordinary chatter only ~half, and cap the rate. Say plainly
  that it is retrieval plus a lookup table when it is installed: the next question will
  otherwise be "what model is this", and a retrieval bot dressed up as a clone is the
  thing that gets called out as mid in-channel.

## Verification rule

A send is not confirmed until `[id^="message-content-"]` is re-read and your own
string is there. Print the count and the tail in the same call; a claimed success
with no read-back is not evidence.

See `references/timing.md` for the latency budget and polling loop.
