# dc rewrite | proposed for approval

An agent should be able to use Discord with only the connector and a task. A small model is the acceptance test, not a reason to hide operations or impose a tutorial. The agent owns memory. dc stores explicit preferences.

## Approaches

A patch series preserves compatibility but leaves separate interfaces to maintain. A new CLI/MCP over old internals improves discovery but keeps the old account assumptions. The user chose C, a full rewrite, accepting migration work for a consistent contract throughout.

## Scope and identity

Target all documented Discord application operations. Pin a dated inventory from https://docs.discord.com/developers/ including REST, Gateway events, interactions and voice protocols. Each entry links to its source, actor, install context, intents, permissions, approval requirements, CLI/MCP mapping and test. Record SDK-only or restricted operations with prerequisites; never count unavailable or untested features as working. Audit changes at release. No arbitrary HTTP tool.

Authenticate as the user's own Discord account with a personal account access token (user token), not a bot token. `dc setup` stores the token in the OS credential store; `dc doctor` reports build, effective identity and missing permissions without secrets; `dc logout` removes local credentials. Token resolution stays `--token` → `$DISCORD_TOKEN` → `.env` → CDP fallback, and the token is never written, logged or echoed. CAPTCHA challenges on writes open a one-shot local browser page for the human to solve, then retry with the captcha headers; `DC_CAPTCHA=off` fails fast. No silent switch of actor. Note: user-token automation is self-botting under Discord's ToS.

## Proposed implementation

Keep Rust and Windows support. Build a separate versioned binary and config tree alongside the installed dc. No automatic replacement, migration of credentials or changes to connected agents. Publish old-to-new command mappings including unsupported cases. Rollback by selecting the old executable. Library choices and module layout belong to the builder.

One typed operation catalogue drives CLI help, JSON, MCP stdio tools and examples. CLI and MCP call the same handlers. Setup and local policy remain operator-only. Compare packaged tools/list and CLI against the catalogue in CI, including watch. Expose build and catalogue version. Each operation names inputs, defaults, limits, side effects and recovery steps. No prerequisite skill or fixed tool-count budget.

Resolve string IDs, links, scoped names and explicit local aliases. Store alias CRUD by profile, entity type and optional server, pointing to stable IDs. Never guess on collisions or silently rebind stale aliases. Separate local aliases from Discord nickname changes. No inferred relationships or persistent chat index.

Return actor, resolved target, compact data, freshness, coverage, continuation and actionable errors. Reads include timestamps, stable author IDs and display names, bounded reply context, thread, reactions and attachments where visible. Distinguish restricted, deleted, truncated and empty results. Expose expansion by ID. Treat all Discord content as untrusted data.

Example: two #general matches return `ambiguous_target` and both server/channel pairs. Selecting one lets the agent page through messages and preview a reply with the resolved recipient and mention effects.

Default mutations to preview; require explicit execution. Bind destructive confirmations to actor, target and payload, expire them and recheck permissions. Local policy caps allowed actions, servers, file roots and mentions. Respect retry delays, never blindly repeat uncertain writes, return receipts or unknown outcome. Keep bounded in-memory event buffers per profile with cursors, cancellation, reconnect and explicit gap reporting. Active watches and voice require a running process. No background recording.

Operator-only approval setting per profile: `destructive` (default) requires separate human approval outside MCP for deletion, bans, privilege changes and mass mentions; deny on timeout. `off` removes all dc human prompts, including for every supported destructive operation. Both modes require explicit execution, unambiguous targets and valid Discord permissions. Test both modes in the sandbox, including denial after a permission change. CLI and MCP share one on-demand local daemon per profile, with a shared Gateway connection and independent subscriber cursors.

## Delivery and acceptance

Stages are internal milestones. Start sandbox tests in stage 1 and run relevant cases at every milestone. Gate the first stable release on the full benchmark and inventory review.

1. Prove setup, capability checks, aliases, discovery, read, reply, attachments, reactions and watch in both interfaces.
2. Cover remaining messaging, bot DMs, threads, forums, polls, events, members, roles, permissions, channels, moderation, audit, expressions, onboarding and server management.
3. Complete application commands, interactions, webhooks, app management, entitlements, voice connection/audio transport, stages and remaining inventory. Each stage needs contract tests, permission failures and opt-in live checks in an isolated test server. No live writes without permission.

Run a pinned tool-capable 7–9B model against a deterministic sandbox through actual MCP, with fresh context, no dc instructions and only natural tasks. Test duplicate names, reply ancestry, pagination, aliases after rename, attachment selection, watch gaps, forum posting, denied actions, role preview and ambiguous writes. Run each three times, require at least 27/30 correct final states and zero unintended writes or false success claims. Record model, prompts, calls, token usage, failures and recovery. Separate these results from live verification. Completion requires inventory reconciliation and explicit reporting of any outstanding access gates.
