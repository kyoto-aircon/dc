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

`dc` (this repo) talks to Discord over REST through a warm daemon: cached reads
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
- **`watch` is for idle presence, not for working a task.** When a person is actively
  waiting on you (homework, a question, a back-and-forth), use `sleep 20-40; dc read <ch>
  -n 6` between turns: a 300s watch blocks the whole turn and reads as ignoring them.
  Reserve long watches for a channel you are just loitering in.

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

## Verification rule

A send is not confirmed until `[id^="message-content-"]` is re-read and your own
string is there. Print the count and the tail in the same call; a claimed success
with no read-back is not evidence.

See `references/timing.md` for the latency budget and polling loop.
