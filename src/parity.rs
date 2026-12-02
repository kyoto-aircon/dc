//! Phase 5 — Discord feature parity (REST-scoped) + rate-limit hardening.
//!
//! All new command logic lives here; main.rs only dispatches from the
//! `// phase 5` arm at the end of `execute()`. The rate-limit decision logic
//! is factored into pure functions (header maps / status codes in, decision
//! out) so it is unit-testable without network, and the stateful part is the
//! `Limiter`, which lives inside `Ctx` in main.rs — a later multi-account
//! phase gives each account its own `Ctx` and gets per-account buckets for
//! free.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::{
    author, body_of, chan_label, expand_mentions, id_of, need, person_label, resolve_channel,
    resolve_guild, resolve_person, show_typing, typing_pause, urlenc, Args, State,
};

// ------------------------------------------------------------- pure: cursor

/// A Discord snowflake cursor: 15-20 ascii digits, non-zero.
pub fn parse_cursor(s: &str) -> Option<u128> {
    let t = s.trim();
    if !(15..=20).contains(&t.len()) || !t.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    t.parse::<u128>().ok().filter(|&v| v > 0)
}

/// Milliseconds since the Unix epoch encoded in a snowflake (Discord epoch).
pub fn snowflake_ts(id: u128) -> Option<u64> {
    if id == 0 {
        return None;
    }
    Some((id >> 22) as u64 + 1_420_070_400_000)
}

// ------------------------------------------------------------- pure: buckets

/// Local rate-limit route key: `METHOD /path/without/query`. Ids are kept on
/// purpose: Discord buckets by major parameters (channel/message id), so a
/// per-channel local key matches the server's bucketing.
pub fn bucket_key(method: &str, path: &str) -> String {
    let base = path.split('?').next().unwrap_or(path);
    format!("{} {}", method.to_ascii_uppercase(), base)
}

/// Case-insensitive header lookup over a collected `(name, value)` list.
pub fn header_get<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// Rate-limit facts extracted from response headers.
pub struct RateInfo {
    pub bucket: Option<String>,
    pub remaining: Option<u32>,
    pub reset_after: Option<Duration>,
    pub reset_epoch: Option<f64>,
    pub global: bool,
}

pub fn rate_headers(headers: &[(String, String)]) -> RateInfo {
    RateInfo {
        bucket: header_get(headers, "x-ratelimit-bucket").map(str::to_string),
        remaining: header_get(headers, "x-ratelimit-remaining")
            .and_then(|v| v.parse().ok()),
        reset_after: header_get(headers, "x-ratelimit-reset-after")
            .and_then(|v| v.parse::<f64>().ok())
            .map(|s| Duration::from_secs_f64(s.max(0.0))),
        reset_epoch: header_get(headers, "x-ratelimit-reset")
            .and_then(|v| v.parse::<f64>().ok()),
        global: header_get(headers, "x-ratelimit-global")
            .map(|v| v.eq_ignore_ascii_case("true"))
            .unwrap_or(false),
    }
}

/// How long a 429 says to wait. The `Retry-After` header is seconds; the JSON
/// body carries `retry_after` (seconds, float) and sometimes `retry_after_ms`
/// (milliseconds). A `retry_after` larger than a day cannot be seconds, so it
/// is read as milliseconds. All present candidates are honored via the max.
pub fn retry_after_duration(header: Option<&str>, body: &str) -> Option<Duration> {
    let mut best: Option<Duration> = None;
    if let Some(h) = header.and_then(|h| h.trim().parse::<f64>().ok()) {
        let d = Duration::from_secs_f64(h.max(0.0));
        if d > best.unwrap_or(Duration::ZERO) {
            best = Some(d);
        }
    }
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        if let Some(ra) = v.get("retry_after").and_then(Value::as_f64) {
            let d = if ra > 86_400.0 {
                Duration::from_millis(ra.max(0.0) as u64)
            } else {
                Duration::from_secs_f64(ra.max(0.0))
            };
            if d > best.unwrap_or(Duration::ZERO) {
                best = Some(d);
            }
        }
        if let Some(ms) = v.get("retry_after_ms").and_then(Value::as_f64) {
            let d = Duration::from_millis(ms.max(0.0) as u64);
            if d > best.unwrap_or(Duration::ZERO) {
                best = Some(d);
            }
        }
    }
    best
}

/// True when a 429 is account-global (`X-RateLimit-Global` or body `global`).
pub fn is_global_ratelimit(headers: &[(String, String)], body: &str) -> bool {
    if rate_headers(headers).global {
        return true;
    }
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("global").and_then(Value::as_bool))
        .unwrap_or(false)
}

/// Upper bound on a single Retry-After wait, so a misbehaving server cannot
/// park the daemon forever.
pub const MAX_RETRY_WAIT: Duration = Duration::from_secs(60);

pub enum RetryAction {
    Wait(Duration),
    Fail,
}

/// Pure retry decision for an HTTP error response: 429 waits out the parsed
/// Retry-After (capped at `MAX_RETRY_WAIT`), 5xx waits a fixed backoff, and
/// every other status fails immediately.
pub fn decide(
    status: u16,
    headers: &[(String, String)],
    body: &str,
    attempt: u8,
    max_attempts: u8,
) -> RetryAction {
    match status {
        429 => {
            if attempt >= max_attempts {
                RetryAction::Fail
            } else {
                let d = retry_after_duration(header_get(headers, "retry-after"), body)
                    .unwrap_or(Duration::from_secs(1));
                RetryAction::Wait(d.min(MAX_RETRY_WAIT))
            }
        }
        500..=599 => {
            if attempt >= max_attempts {
                RetryAction::Fail
            } else {
                RetryAction::Wait(Duration::from_millis(700))
            }
        }
        _ => RetryAction::Fail,
    }
}

/// Pure: given a bucket window, how long must a call wait before sending?
/// `remaining <= 0` blocks until `reset_in` (None = the window already lapsed).
pub fn bucket_blocked(remaining: i64, reset_in: Option<Duration>) -> Option<Duration> {
    if remaining <= 0 {
        Some(reset_in.unwrap_or(Duration::ZERO))
    } else {
        None
    }
}

/// Pure: merge the two reset hints into one wait until the window lapses.
/// `X-RateLimit-Reset-After` is authoritative (relative, immune to clock
/// skew). The epoch `X-RateLimit-Reset` may only EXTEND the wait — a skewed
/// server clock (epoch in the past) must never shorten the window — and the
/// extension is clamped to `MAX_RETRY_WAIT`, so a bogus far-future epoch
/// cannot park the bucket. Returns None when neither hint is present.
pub fn merge_reset_wait(
    reset_after: Option<Duration>,
    reset_epoch: Option<f64>,
    now_secs: f64,
) -> Option<Duration> {
    let mut wait = reset_after;
    if let Some(ep) = reset_epoch {
        if ep > now_secs {
            let ext = Duration::from_secs_f64(ep - now_secs).min(MAX_RETRY_WAIT);
            wait = Some(match wait {
                Some(w) if w >= ext => w,
                _ => ext,
            });
        }
    }
    wait
}

// ------------------------------------------------------------------ limiter

/// Per-account rate limiter. Lives in `Ctx`, so a later multi-account phase
/// gets per-account buckets by giving each account its own `Ctx`.
///
/// Two structures: a `state` mutex holding the windows, the route→bucket map
/// (learned from `X-RateLimit-Bucket`) and the global window; and a map of
/// per-key serialization mutexes that callers hold across the HTTP call, so
/// same-bucket calls never run in parallel. Lock order: `state` is only ever
/// taken alone or after a serialization lock, never the other way round.
pub struct Limiter {
    state: Mutex<LimiterState>,
    locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    global_cvar: Condvar,
}

struct LimiterState {
    windows: HashMap<String, Window>,
    route_key: HashMap<String, String>,
    global_until: Option<Instant>,
}

#[derive(Clone, Copy)]
pub struct Window {
    pub remaining: i64,
    pub reset_at: Option<Instant>,
}

impl Default for Limiter {
    fn default() -> Self {
        Self::new()
    }
}

impl Limiter {
    pub fn new() -> Limiter {
        Limiter {
            state: Mutex::new(LimiterState {
                windows: HashMap::new(),
                route_key: HashMap::new(),
                global_until: None,
            }),
            locks: Mutex::new(HashMap::new()),
            global_cvar: Condvar::new(),
        }
    }

    fn key_for(&self, route: &str) -> String {
        self.state
            .lock()
            .map(|st| st.route_key.get(route).cloned().unwrap_or_else(|| route.to_string()))
            .unwrap_or_else(|_| route.to_string())
    }

    /// The serialization mutex for this route's current bucket. Hold the
    /// returned lock across the HTTP call to serialize same-bucket calls.
    pub fn serialization_lock(&self, route: &str) -> Arc<Mutex<()>> {
        let key = self.key_for(route);
        self.locks
            .lock()
            .map(|mut m| m.entry(key).or_default().clone())
            .unwrap_or_else(|_| Arc::new(Mutex::new(())))
    }

    /// Block until any global (X-RateLimit-Global) window has lapsed.
    pub fn wait_global(&self) {
        let mut st = match self.state.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        while let Some(t) = st.global_until {
            let now = Instant::now();
            if t <= now {
                st.global_until = None;
                break;
            }
            let (g, _) = match self.global_cvar.wait_timeout(st, t - now) {
                Ok(x) => x,
                Err(e) => e.into_inner(),
            };
            st = g;
        }
    }

    /// Check (and consume) the route's window. Returns Some(wait) when the
    /// window is exhausted; the window is re-armed optimistically here and
    /// the real response headers correct it in `observe`.
    pub fn check_window(&self, route: &str) -> Option<Duration> {
        let mut st = self.state.lock().ok()?;
        let key = st
            .route_key
            .get(route)
            .cloned()
            .unwrap_or_else(|| route.to_string());
        let now = Instant::now();
        let w = st
            .windows
            .entry(key)
            .or_insert(Window { remaining: 1, reset_at: None });
        let reset_in = w.reset_at.map(|t| t.saturating_duration_since(now));
        match bucket_blocked(w.remaining, reset_in) {
            Some(d) => {
                w.remaining = 1;
                Some(d)
            }
            None => {
                w.remaining -= 1;
                None
            }
        }
    }

    /// Record a response. `headers` are lowercased (name, value) pairs.
    pub fn observe(&self, route: &str, headers: &[(String, String)], status: u16, body: &str) {
        let info = rate_headers(headers);
        let wait_429 = if status == 429 {
            retry_after_duration(header_get(headers, "retry-after"), body)
                .map(|d| d.min(MAX_RETRY_WAIT))
        } else {
            None
        };
        let global = status == 429 && is_global_ratelimit(headers, body);
        let mut st = match self.state.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        let mut key = st
            .route_key
            .get(route)
            .cloned()
            .unwrap_or_else(|| route.to_string());
        if let Some(b) = &info.bucket {
            if &key != b {
                st.route_key.insert(route.to_string(), b.clone());
                key = b.clone();
            }
        }
        let now = Instant::now();
        let w = st
            .windows
            .entry(key)
            .or_insert(Window { remaining: 1, reset_at: None });
        if let Some(rem) = info.remaining {
            w.remaining = rem as i64;
        }
        // reset-after is authoritative; the epoch hint may only extend the
        // wait, clamped to MAX_RETRY_WAIT (clock-skew hardening)
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        if let Some(wait) = merge_reset_wait(info.reset_after, info.reset_epoch, now_secs) {
            w.reset_at = Some(now + wait);
        }
        if let Some(d) = wait_429 {
            w.remaining = 0;
            w.reset_at = Some(now + d);
        }
        if global {
            st.global_until = Some(now + wait_429.unwrap_or(Duration::from_secs(1)));
        }
        drop(st);
        if global {
            self.global_cvar.notify_all();
        }
    }
}

// ------------------------------------------------------- pure: embeds/args

/// `#rrggbb`, `0xrrggbb`, or decimal, clamped to 24-bit color.
pub fn parse_color(s: &str) -> Option<u32> {
    let t = s.trim();
    if let Some(h) = t.strip_prefix('#') {
        let c = u32::from_str_radix(h, 16).ok()?;
        (c <= 0xFF_FFFF).then_some(c)
    } else if let Some(h) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        u32::from_str_radix(h, 16).ok()
    } else {
        t.parse::<u32>().ok()
    }
}

/// Fields of one structured embed; empty/None parts are omitted from the JSON.
pub struct EmbedSpec<'a> {
    pub title: Option<&'a str>,
    pub desc: Option<&'a str>,
    pub color: Option<u32>,
    pub url: Option<&'a str>,
    pub footer: Option<&'a str>,
    pub image: Option<&'a str>,
    pub thumb: Option<&'a str>,
    pub fields: Vec<(String, String, bool)>,
}

impl<'a> EmbedSpec<'a> {
    fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.desc.is_none()
            && self.color.is_none()
            && self.url.is_none()
            && self.footer.is_none()
            && self.image.is_none()
            && self.thumb.is_none()
            && self.fields.is_empty()
    }
}

/// Build one structured embed object.
pub fn embed_json(s: &EmbedSpec) -> Value {
    let mut e = serde_json::Map::new();
    if let Some(v) = s.title.filter(|x| !x.is_empty()) {
        e.insert("title".into(), json!(v));
    }
    if let Some(v) = s.desc.filter(|x| !x.is_empty()) {
        e.insert("description".into(), json!(v));
    }
    if let Some(c) = s.color {
        e.insert("color".into(), json!(c));
    }
    if let Some(v) = s.url.filter(|x| !x.is_empty()) {
        e.insert("url".into(), json!(v));
    }
    if let Some(v) = s.footer.filter(|x| !x.is_empty()) {
        e.insert("footer".into(), json!({ "text": v }));
    }
    if let Some(v) = s.image.filter(|x| !x.is_empty()) {
        e.insert("image".into(), json!({ "url": v }));
    }
    if let Some(v) = s.thumb.filter(|x| !x.is_empty()) {
        e.insert("thumbnail".into(), json!({ "url": v }));
    }
    if !s.fields.is_empty() {
        e.insert(
            "fields".into(),
            json!(s
                .fields
                .iter()
                .map(|(n, v, inline)| json!({ "name": n, "value": v, "inline": inline }))
                .collect::<Vec<Value>>()),
        );
    }
    Value::Object(e)
}

pub struct SendSpec {
    pub content: String,
    pub embed: Option<Value>,
}

/// Parse positional send tokens. `title=`, `desc=`, `color=`, `url=`,
/// `footer=`, `image=`, `thumb=`, `field=Name:Value`, `fieldi=Name:Value`
/// (inline) build an embed; every other token is message content.
pub fn parse_send_args(tokens: &[String]) -> Result<SendSpec, String> {
    let mut content: Vec<&str> = Vec::new();
    let mut title: Option<&str> = None;
    let mut desc: Option<&str> = None;
    let mut color_raw: Option<&str> = None;
    let mut url: Option<&str> = None;
    let mut footer: Option<&str> = None;
    let mut image: Option<&str> = None;
    let mut thumb: Option<&str> = None;
    let mut fields: Vec<(String, String, bool)> = Vec::new();
    for t in tokens {
        if let Some(v) = t.strip_prefix("title=") {
            title = Some(v);
        } else if let Some(v) = t.strip_prefix("desc=") {
            desc = Some(v);
        } else if let Some(v) = t.strip_prefix("color=") {
            color_raw = Some(v);
        } else if let Some(v) = t.strip_prefix("url=") {
            url = Some(v);
        } else if let Some(v) = t.strip_prefix("footer=") {
            footer = Some(v);
        } else if let Some(v) = t.strip_prefix("image=") {
            image = Some(v);
        } else if let Some(v) = t.strip_prefix("thumb=") {
            thumb = Some(v);
        } else if let Some(v) = t.strip_prefix("fieldi=") {
            let (n, val) = v
                .split_once(':')
                .ok_or_else(|| format!("fieldi= needs Name:Value, got {v:?}"))?;
            fields.push((n.to_string(), val.to_string(), true));
        } else if let Some(v) = t.strip_prefix("field=") {
            let (n, val) = v
                .split_once(':')
                .ok_or_else(|| format!("field= needs Name:Value, got {v:?}"))?;
            fields.push((n.to_string(), val.to_string(), false));
        } else {
            content.push(t);
        }
    }
    let color = match color_raw {
        Some(c) => Some(
            parse_color(c).ok_or_else(|| format!("bad color {c:?} (use #rrggbb, 0xrrggbb, or decimal)"))?,
        ),
        None => None,
    };
    let spec = EmbedSpec {
        title,
        desc,
        color,
        url,
        footer,
        image,
        thumb,
        fields,
    };
    let embed = (!spec.is_empty()).then(|| embed_json(&spec));
    Ok(SendSpec {
        content: content.join(" "),
        embed,
    })
}

/// Split a `@token` into (bare word, trailing punctuation). Pure core of
/// main.rs's `expand_mentions`.
pub fn split_mention(tok: &str) -> (String, &str) {
    let n = tok
        .char_indices()
        .take_while(|(_, c)| c.is_alphanumeric() || *c == '_' || *c == '.' || *c == '-')
        .map(|(i, c)| i + c.len_utf8())
        .last()
        .unwrap_or(0);
    (tok[..n].to_string(), &tok[n..])
}

// ----------------------------------------------------------------- commands

pub(crate) fn dispatch(a: &Args, st: &mut State) -> Result<String, String> {
    let mut out: Vec<String> = Vec::new();
    match a.cmd.as_str() {
        "edit" => cmd_edit(a, st, &mut out)?,
        "react" => cmd_react(a, st, &mut out)?,
        "pin" => cmd_pin(a, st, &mut out)?,
        "thread" => cmd_thread(a, st, &mut out)?,
        "treply" => cmd_treply(a, st, &mut out)?,
        "esend" | "ereply" => cmd_esend(a, st, &mut out)?,
        "after" => cmd_after(a, st, &mut out)?,
        "ack" => cmd_ack(a, st, &mut out)?,
        "unread" => cmd_unread(a, st, &mut out)?,
        "user" => cmd_user(a, st, &mut out)?,
        "requests" => cmd_requests(a, st, &mut out)?,
        "blocks" => cmd_blocks(a, st, &mut out)?,
        "friend-add" | "friend-accept" | "friend-deny" | "block" | "unblock" => {
            cmd_relationship(a, st, &mut out)?
        }
        other => return Err(format!("unknown command {other}")),
    }
    Ok(out.join("\n"))
}

fn check_mid(mid: &str) -> Result<(), String> {
    if parse_cursor(mid).is_none() {
        return Err(format!("bad message id {mid:?}"));
    }
    Ok(())
}

/// POST a message payload; honors --dry-run and --type like send/reply.
fn post_message(
    a: &Args,
    st: &mut State,
    ch: &str,
    payload: Value,
    out: &mut Vec<String>,
) -> Result<(), String> {
    if a.dry_run {
        out.push(json!({"dry_run": true, "channel": ch, "payload": payload}).to_string());
        return Ok(());
    }
    if a.typing {
        if let Some(c) = payload.get("content").and_then(Value::as_str) {
            show_typing(&mut st.ctx, ch);
            typing_pause(c);
        }
    }
    let m = st
        .ctx
        .call("POST", &format!("/channels/{ch}/messages"), Some(payload))?;
    st.cache.remove(ch);
    if a.json {
        out.push(json!({"id": id_of(&m), "channel": ch}).to_string());
    } else {
        out.push(format!("sent {}", id_of(&m)));
    }
    Ok(())
}

/// `dc edit <ch> <msg-id> <text...>` — PATCH own message content.
fn cmd_edit(a: &Args, st: &mut State, out: &mut Vec<String>) -> Result<(), String> {
    let ch = resolve_channel(&mut st.ctx, need(a, 0)?)?;
    let mid = need(a, 1)?;
    check_mid(mid)?;
    let text = expand_mentions(&mut st.ctx, &a.rest[2..].join(" "));
    if text.trim().is_empty() {
        return Err("nothing to edit to (empty text)".into());
    }
    if a.dry_run {
        out.push(
            json!({"dry_run": true, "channel": ch, "message": mid, "content": text}).to_string(),
        );
        return Ok(());
    }
    if a.typing {
        show_typing(&mut st.ctx, &ch);
        typing_pause(&text);
    }
    let m = st.ctx.call(
        "PATCH",
        &format!("/channels/{ch}/messages/{mid}"),
        Some(json!({"content": text})),
    )?;
    st.cache.remove(&ch);
    if a.json {
        out.push(json!({"id": id_of(&m), "channel": ch, "edited": mid}).to_string());
    } else {
        out.push(format!("edited {mid} in {ch}"));
    }
    Ok(())
}

/// `dc react <ch> <msg-id> <add|remove|list> [emoji]`
fn cmd_react(a: &Args, st: &mut State, out: &mut Vec<String>) -> Result<(), String> {
    let ch = resolve_channel(&mut st.ctx, need(a, 0)?)?;
    let mid = need(a, 1)?;
    check_mid(mid)?;
    let op = need(a, 2)?;
    match op {
        "list" => {
            let m = st
                .ctx
                .call("GET", &format!("/channels/{ch}/messages/{mid}"), None)?;
            let rs = m
                .get("reactions")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if rs.is_empty() {
                out.push("no reactions".to_string());
                return Ok(());
            }
            for r in &rs {
                let emoji = r
                    .get("emoji")
                    .and_then(|e| e.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("?");
                let count = r.get("count").and_then(Value::as_u64).unwrap_or(0);
                let me = r.get("me").and_then(Value::as_bool).unwrap_or(false);
                if a.json {
                    out.push(
                        json!({"emoji": emoji, "emoji_id": r.get("emoji").and_then(|e| e.get("id")),
                               "count": count, "me": me})
                            .to_string(),
                    );
                } else {
                    out.push(format!("{emoji} x{count}{}", if me { " (you)" } else { "" }));
                }
            }
        }
        "add" | "remove" => {
            let emoji = need(a, 3)?;
            let path = format!(
                "/channels/{ch}/messages/{mid}/reactions/{}/@me",
                urlenc(emoji)
            );
            if a.dry_run {
                out.push(
                    json!({"dry_run": true, "op": op, "channel": ch, "message": mid, "emoji": emoji})
                        .to_string(),
                );
                return Ok(());
            }
            if op == "add" {
                st.ctx.call("PUT", &path, Some(json!({})))?;
            } else {
                st.ctx.call("DELETE", &path, None)?;
            }
            st.cache.remove(&ch);
            if a.json {
                out.push(json!({"op": op, "message": mid, "emoji": emoji}).to_string());
            } else {
                out.push(format!("{op} {emoji} on {mid}"));
            }
        }
        other => return Err(format!("react op must be add|remove|list, got {other:?}")),
    }
    Ok(())
}

/// `dc pin <ch> <list>` / `dc pin <ch> <add|remove> <msg-id>`
fn cmd_pin(a: &Args, st: &mut State, out: &mut Vec<String>) -> Result<(), String> {
    let ch = resolve_channel(&mut st.ctx, need(a, 0)?)?;
    let op = need(a, 1)?;
    match op {
        "list" => {
            let pins = st.ctx.call("GET", &format!("/channels/{ch}/pins"), None)?;
            let list = pins.as_array().cloned().unwrap_or_default();
            if list.is_empty() {
                out.push("no pins".to_string());
                return Ok(());
            }
            for m in &list {
                if a.json {
                    out.push(
                        json!({"id": id_of(m), "author": author(m), "content": m.get("content"),
                               "body": body_of(m, 200), "ts": m.get("timestamp")})
                            .to_string(),
                    );
                } else {
                    out.push(format!("{} {}: {}", id_of(m), author(m), body_of(m, a.width)));
                }
            }
        }
        "add" | "remove" => {
            let mid = need(a, 2)?;
            check_mid(mid)?;
            if a.dry_run {
                out.push(
                    json!({"dry_run": true, "op": op, "channel": ch, "message": mid}).to_string(),
                );
                return Ok(());
            }
            if op == "add" {
                st.ctx.call("PUT", &format!("/channels/{ch}/pins/{mid}"), Some(json!({})))?;
            } else {
                st.ctx.call("DELETE", &format!("/channels/{ch}/pins/{mid}"), None)?;
            }
            st.cache.remove(&ch);
            let verb = if op == "add" { "pinned" } else { "unpinned" };
            if a.json {
                out.push(json!({"op": op, "message": mid}).to_string());
            } else {
                out.push(format!("{verb} {mid}"));
            }
        }
        other => return Err(format!("pin op must be add|remove|list, got {other:?}")),
    }
    Ok(())
}

/// `dc thread <ch> <msg-id|new> <name> [text...]` — start a thread, optionally
/// with a first message in it.
fn cmd_thread(a: &Args, st: &mut State, out: &mut Vec<String>) -> Result<(), String> {
    let ch = resolve_channel(&mut st.ctx, need(a, 0)?)?;
    let second = need(a, 1)?;
    let from_msg = if second == "new" {
        None
    } else {
        check_mid(second)?;
        Some(second)
    };
    let name = need(a, 2)?;
    if name.is_empty() || name.chars().count() > 100 {
        return Err("thread name must be 1-100 chars".into());
    }
    let raw = a.rest.get(3..).map(|r| r.join(" ")).unwrap_or_default();
    let text = if raw.is_empty() {
        raw
    } else {
        expand_mentions(&mut st.ctx, &raw)
    };
    let (path, payload) = match from_msg {
        Some(mid) => (
            format!("/channels/{ch}/messages/{mid}/threads"),
            json!({"name": name}),
        ),
        None => (
            format!("/channels/{ch}/threads"),
            json!({"name": name, "type": 11, "auto_archive_duration": 1440}),
        ),
    };
    if a.dry_run {
        let mut p = json!({"dry_run": true, "channel": ch, "name": name, "payload": payload});
        if !text.is_empty() {
            p["first_message"] = json!({"content": text});
        }
        out.push(p.to_string());
        return Ok(());
    }
    let t = st.ctx.call("POST", &path, Some(payload))?;
    st.cache.remove(&ch);
    let tid = id_of(&t);
    if a.json {
        out.push(
            json!({"thread": tid, "name": t.get("name"), "parent": ch, "type": t.get("type")})
                .to_string(),
        );
    } else {
        out.push(format!("thread {tid} ({name}) in {ch}"));
    }
    if !text.is_empty() {
        let m = st
            .ctx
            .call("POST", &format!("/channels/{tid}/messages"), Some(json!({"content": text})))?;
        if a.json {
            out.push(json!({"id": id_of(&m), "channel": tid}).to_string());
        } else {
            out.push(format!("sent {} in {tid}", id_of(&m)));
        }
    }
    Ok(())
}

/// `dc treply <ch> <msg-id> <text...>` — reply inside a thread (same payload
/// shape as `reply`; named for parity with thread start).
fn cmd_treply(a: &Args, st: &mut State, out: &mut Vec<String>) -> Result<(), String> {
    let ch = resolve_channel(&mut st.ctx, need(a, 0)?)?;
    let mid = need(a, 1)?;
    check_mid(mid)?;
    let text = expand_mentions(&mut st.ctx, &a.rest[2..].join(" "));
    post_message(
        a,
        st,
        &ch,
        json!({"content": text, "message_reference": {"message_id": mid, "channel_id": ch}}),
        out,
    )
}

/// `dc esend <ch> [text...] [title=.. desc=.. color=.. field=Name:Value ...]`
/// `dc ereply <ch> <msg-id> [text...] [embed options...]` — structured embeds.
fn cmd_esend(a: &Args, st: &mut State, out: &mut Vec<String>) -> Result<(), String> {
    let ch = resolve_channel(&mut st.ctx, need(a, 0)?)?;
    let (mid, tokens): (Option<&str>, &[String]) = if a.cmd == "ereply" {
        let mid = need(a, 1)?;
        check_mid(mid)?;
        (Some(mid), &a.rest[2..])
    } else {
        (None, &a.rest[1..])
    };
    let spec = parse_send_args(tokens)?;
    if spec.content.trim().is_empty() && spec.embed.is_none() {
        return Err(
            "nothing to send: give text and/or embed options (title= desc= color= field=Name:Value ...)"
                .into(),
        );
    }
    let content = expand_mentions(&mut st.ctx, &spec.content);
    let mut payload = serde_json::Map::new();
    if !content.is_empty() {
        payload.insert("content".into(), json!(content));
    }
    if let Some(e) = &spec.embed {
        payload.insert("embeds".into(), json!([e]));
    }
    if let Some(mid) = mid {
        payload.insert(
            "message_reference".into(),
            json!({"message_id": mid, "channel_id": ch}),
        );
    }
    post_message(a, st, &ch, Value::Object(payload), out)
}

/// Pure: the `dc after` query URL. The `--before` value is validated as a
/// snowflake cursor and url-encoded before it lands in the query string.
fn after_url(ch: &str, after: u128, want: usize, before: Option<&str>) -> Result<String, String> {
    let mut url = format!("/channels/{ch}/messages?limit={want}&after={after}");
    if let Some(b) = before {
        let cur = parse_cursor(b)
            .ok_or_else(|| format!("bad --before cursor {b:?} (want a message id)"))?;
        url.push_str(&format!("&before={}", urlenc(&cur.to_string())));
    }
    Ok(url)
}

/// `dc after <ch> <after-id> [-n N] [--before id]` — page forward through
/// history (the positional-cursor counterpart of `read --before`; a global
/// `--after` flag on `read` is requested from the Phase 1 worker).
fn cmd_after(a: &Args, st: &mut State, out: &mut Vec<String>) -> Result<(), String> {
    let ch = resolve_channel(&mut st.ctx, need(a, 0)?)?;
    let after = need(a, 1)?;
    let cur = parse_cursor(after)
        .ok_or_else(|| format!("bad after cursor {after:?} (want a message id)"))?;
    let want = a.n.clamp(1, 100);
    let url = after_url(&ch, cur, want, a.before.as_deref())?;
    let msgs = st.ctx.call("GET", &url, None)?;
    let mut list = msgs.as_array().cloned().unwrap_or_default();
    list.reverse();
    format_message_rows(a, &list, out);
    Ok(())
}

fn format_message_rows(a: &Args, list: &[Value], out: &mut Vec<String>) {
    if a.json {
        let rows: Vec<Value> = list
            .iter()
            .map(|m| {
                json!({"id": id_of(m), "author": author(m), "author_id": m.get("author").and_then(|x| x.get("id")),
                       "content": m.get("content"), "body": body_of(m, 200), "ts": m.get("timestamp"),
                       "attachments": m.get("attachments"),
                       "quoted": m.get("referenced_message").and_then(|q| q.get("id"))})
            })
            .collect();
        out.push(Value::Array(rows).to_string());
    } else {
        for m in list {
            let q = if m.get("referenced_message").is_some() {
                " (quoted)"
            } else {
                ""
            };
            out.push(format!(
                "{} {}: {}{}",
                id_of(m),
                author(m),
                body_of(m, a.width),
                q
            ));
        }
    }
}

/// `dc ack <ch> [msg-id]` — mark a channel (or up to a message) as read.
fn cmd_ack(a: &Args, st: &mut State, out: &mut Vec<String>) -> Result<(), String> {
    let ch = resolve_channel(&mut st.ctx, need(a, 0)?)?;
    let mid = a.rest.get(1);
    if let Some(m) = mid {
        check_mid(m)?;
    }
    let (path, payload) = match mid {
        Some(m) => (
            format!("/channels/{ch}/messages/{m}/ack"),
            json!({"token": m}),
        ),
        None => (format!("/channels/{ch}/ack"), json!({})),
    };
    if a.dry_run {
        out.push(
            json!({"dry_run": true, "channel": ch, "message": mid, "payload": payload}).to_string(),
        );
        return Ok(());
    }
    st.ctx.call("POST", &path, Some(payload))?;
    if a.json {
        out.push(json!({"acked": ch, "up_to": mid}).to_string());
    } else {
        let up = mid.map(|m| format!(" up to {m}")).unwrap_or_default();
        out.push(format!("acked {ch}{up}"));
    }
    Ok(())
}

/// `dc unread [guild]` — REST exposes no read state (that is gateway-only),
/// so this lists each channel's `last_message_id`; diff it against your own
/// last-seen cursor to approximate unread.
fn cmd_unread(a: &Args, st: &mut State, out: &mut Vec<String>) -> Result<(), String> {
    if let Some(g) = a.rest.first() {
        let gid = resolve_guild(&mut st.ctx, g)?;
        let cs = st.ctx.call("GET", &format!("/guilds/{gid}/channels"), None)?;
        for c in cs.as_array().cloned().unwrap_or_default() {
            let last = c
                .get("last_message_id")
                .and_then(Value::as_str)
                .unwrap_or("-");
            if a.json {
                out.push(
                    json!({"id": id_of(&c), "name": c.get("name"), "last_message_id": c.get("last_message_id")})
                        .to_string(),
                );
            } else {
                out.push(format!(
                    "{}  #{}  last: {}",
                    id_of(&c),
                    c.get("name").and_then(Value::as_str).unwrap_or("?"),
                    last
                ));
            }
        }
    } else {
        let cs = st.ctx.call("GET", "/users/@me/channels", None)?;
        for c in cs.as_array().cloned().unwrap_or_default() {
            let last = c
                .get("last_message_id")
                .and_then(Value::as_str)
                .unwrap_or("-");
            if a.json {
                out.push(
                    json!({"id": id_of(&c), "name": chan_label(&c), "last_message_id": c.get("last_message_id")})
                        .to_string(),
                );
            } else {
                out.push(format!("{}  {}  last: {}", id_of(&c), chan_label(&c), last));
            }
        }
    }
    Ok(())
}

/// `dc user <id|name>` — profile lookup for any visible user.
fn cmd_user(a: &Args, st: &mut State, out: &mut Vec<String>) -> Result<(), String> {
    let needle = need(a, 0)?;
    let id = resolve_person(&mut st.ctx, needle)?;
    let u = st.ctx.call("GET", &format!("/users/{id}"), None)?;
    if a.json {
        out.push(
            json!({"id": id_of(&u), "username": u.get("username"), "global_name": u.get("global_name"),
                   "bot": u.get("bot"),
                   "created_ms": id_of(&u).parse::<u128>().ok().and_then(snowflake_ts)})
                .to_string(),
        );
    } else {
        let mut line = person_label(&u);
        if u.get("bot").and_then(Value::as_bool).unwrap_or(false) {
            line.push_str(" (bot)");
        }
        if let Some(ms) = id_of(&u).parse::<u128>().ok().and_then(snowflake_ts) {
            line.push_str(&format!(" created_ms {ms}"));
        }
        out.push(line);
    }
    Ok(())
}

/// `dc requests [in|out|all]` — pending friend requests (type 3 incoming,
/// type 4 outgoing).
fn cmd_requests(a: &Args, st: &mut State, out: &mut Vec<String>) -> Result<(), String> {
    let filter = a.rest.first().map(|s| s.to_lowercase());
    let rel = st.ctx.call("GET", "/users/@me/relationships", None)?;
    let list = rel.as_array().cloned().unwrap_or_default();
    let mut n = 0;
    for r in &list {
        let ty = r.get("type").and_then(Value::as_i64).unwrap_or(0);
        let dir = match ty {
            3 => "in",
            4 => "out",
            _ => continue,
        };
        if let Some(f) = &filter {
            if f != "all" && f != dir {
                continue;
            }
        }
        let u = r.get("user").cloned().unwrap_or(Value::Null);
        n += 1;
        if a.json {
            out.push(
                json!({"id": id_of(&u), "username": u.get("username"), "global_name": u.get("global_name"), "direction": dir})
                    .to_string(),
            );
        } else {
            out.push(format!("{dir}  {}", person_label(&u)));
        }
    }
    if n == 0 {
        out.push("no pending requests".to_string());
    }
    Ok(())
}

/// `dc blocks` — blocked users (relationship type 2).
fn cmd_blocks(a: &Args, st: &mut State, out: &mut Vec<String>) -> Result<(), String> {
    let rel = st.ctx.call("GET", "/users/@me/relationships", None)?;
    let list = rel.as_array().cloned().unwrap_or_default();
    let mut n = 0;
    for r in &list {
        if r.get("type").and_then(Value::as_i64) != Some(2) {
            continue;
        }
        let u = r.get("user").cloned().unwrap_or(Value::Null);
        n += 1;
        if a.json {
            out.push(
                json!({"id": id_of(&u), "username": u.get("username"), "global_name": u.get("global_name")})
                    .to_string(),
            );
        } else {
            out.push(person_label(&u));
        }
    }
    if n == 0 {
        out.push("no blocks".to_string());
    }
    Ok(())
}

/// `dc friend-add|friend-accept|friend-deny|block|unblock <id|name>`
fn cmd_relationship(a: &Args, st: &mut State, out: &mut Vec<String>) -> Result<(), String> {
    let needle = need(a, 0)?;
    let id = resolve_person(&mut st.ctx, needle)?;
    let (method, body) = match a.cmd.as_str() {
        "friend-add" | "friend-accept" => ("PUT", Some(json!({}))),
        "friend-deny" | "unblock" => ("DELETE", None),
        "block" => ("PUT", Some(json!({"type": 2}))),
        _ => return Err(format!("unknown relationship op {}", a.cmd)),
    };
    let path = format!("/users/@me/relationships/{id}");
    if a.dry_run {
        out.push(
            json!({"dry_run": true, "op": a.cmd, "user": id, "method": method, "payload": body})
                .to_string(),
        );
        return Ok(());
    }
    st.ctx.call(method, &path, body)?;
    let verb = match a.cmd.as_str() {
        "friend-add" => "request sent to",
        "friend-accept" => "accepted",
        "friend-deny" => "denied/removed",
        "block" => "blocked",
        "unblock" => "unblocked",
        _ => "",
    };
    if a.json {
        out.push(json!({"ok": true, "op": a.cmd, "user": id}).to_string());
    } else {
        out.push(format!("{verb} {id}"));
    }
    Ok(())
}

// -------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    fn h(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn cursor_validation() {
        assert_eq!(
            parse_cursor("123456789012345678"),
            Some(123456789012345678u128)
        );
        assert!(parse_cursor("123").is_none(), "too short");
        assert!(parse_cursor("12345678901234567890123").is_none(), "too long");
        assert!(parse_cursor("abcdefghijklmnopq").is_none(), "not digits");
        assert!(parse_cursor("000000000000000000").is_none(), "zero");
        assert!(parse_cursor("").is_none());
    }

    #[test]
    fn snowflake_timestamp_decodes() {
        assert_eq!(snowflake_ts(0), None);
        let id: u128 = 175_928_847_299_117_063;
        assert_eq!(snowflake_ts(id), Some((id >> 22) as u64 + 1_420_070_400_000));
    }

    #[test]
    fn bucket_key_strips_query_and_uppercases() {
        assert_eq!(
            bucket_key("get", "/channels/123/messages?limit=20&before=5"),
            "GET /channels/123/messages"
        );
        assert_eq!(
            bucket_key("POST", "/channels/123/messages"),
            "POST /channels/123/messages"
        );
    }

    #[test]
    fn retry_after_header_is_seconds() {
        assert_eq!(retry_after_duration(Some("3"), ""), Some(Duration::from_secs(3)));
        assert_eq!(
            retry_after_duration(Some("2.5"), ""),
            Some(Duration::from_millis(2500))
        );
        assert_eq!(retry_after_duration(Some("soon"), ""), None, "non-numeric header falls through");
    }

    #[test]
    fn retry_after_body_seconds_and_ms() {
        assert_eq!(
            retry_after_duration(None, r#"{"retry_after": 1.5, "global": false}"#),
            Some(Duration::from_millis(1500))
        );
        assert_eq!(
            retry_after_duration(None, r#"{"retry_after_ms": 2500}"#),
            Some(Duration::from_millis(2500))
        );
        // a "seconds" value larger than a day is really milliseconds
        assert_eq!(
            retry_after_duration(None, r#"{"retry_after": 90000}"#),
            Some(Duration::from_secs(90))
        );
        // when header and body disagree, the larger wait wins
        assert_eq!(
            retry_after_duration(Some("1"), r#"{"retry_after": 4}"#),
            Some(Duration::from_secs(4))
        );
        assert_eq!(retry_after_duration(None, "not json"), None);
        assert_eq!(retry_after_duration(None, ""), None);
    }

    #[test]
    fn global_ratelimit_detection() {
        assert!(is_global_ratelimit(&h(&[("x-ratelimit-global", "true")]), ""));
        assert!(is_global_ratelimit(&[], r#"{"global": true, "retry_after": 1}"#));
        assert!(!is_global_ratelimit(
            &h(&[("x-ratelimit-global", "false")]),
            r#"{"global": false}"#
        ));
        assert!(!is_global_ratelimit(&[], "garbage"));
    }

    #[test]
    fn rate_header_parsing() {
        let info = rate_headers(&h(&[
            ("X-RateLimit-Bucket", "abc123"),
            ("x-ratelimit-remaining", "4"),
            ("X-RateLimit-Reset-After", "0.5"),
            ("x-ratelimit-global", "true"),
        ]));
        assert_eq!(info.bucket.as_deref(), Some("abc123"));
        assert_eq!(info.remaining, Some(4));
        assert_eq!(info.reset_after, Some(Duration::from_millis(500)));
        assert!(info.global);
        let empty = rate_headers(&[]);
        assert!(empty.bucket.is_none() && empty.remaining.is_none() && !empty.global);
    }

    #[test]
    fn decide_429_waits_out_retry_after_then_fails() {
        let hs = h(&[("retry-after", "2")]);
        match decide(429, &hs, "", 1, 5) {
            RetryAction::Wait(d) => assert_eq!(d, Duration::from_secs(2)),
            _ => panic!("expected Wait"),
        }
        assert!(matches!(decide(429, &hs, "", 5, 5), RetryAction::Fail));
        // body retry_after used when the header is missing
        match decide(429, &[], r#"{"retry_after": 0.25}"#, 1, 5) {
            RetryAction::Wait(d) => assert_eq!(d, Duration::from_millis(250)),
            _ => panic!("expected Wait"),
        }
        // wait is capped
        match decide(429, &h(&[("retry-after", "500")]), "", 1, 5) {
            RetryAction::Wait(d) => assert_eq!(d, MAX_RETRY_WAIT),
            _ => panic!("expected Wait"),
        }
        // missing Retry-After entirely: 1s default
        match decide(429, &[], "", 1, 5) {
            RetryAction::Wait(d) => assert_eq!(d, Duration::from_secs(1)),
            _ => panic!("expected Wait"),
        }
    }

    #[test]
    fn decide_other_statuses() {
        assert!(matches!(decide(500, &[], "", 1, 5), RetryAction::Wait(_)));
        assert!(matches!(decide(502, &[], "", 5, 5), RetryAction::Fail));
        assert!(matches!(decide(400, &[], "", 1, 5), RetryAction::Fail));
        assert!(matches!(decide(403, &[], "", 1, 5), RetryAction::Fail));
        assert!(matches!(decide(404, &[], "", 1, 5), RetryAction::Fail));
    }

    #[test]
    fn bucket_blocked_logic() {
        assert_eq!(bucket_blocked(3, Some(Duration::from_secs(2))), None);
        assert_eq!(
            bucket_blocked(0, Some(Duration::from_secs(2))),
            Some(Duration::from_secs(2))
        );
        assert_eq!(bucket_blocked(0, None), Some(Duration::ZERO));
        assert_eq!(bucket_blocked(-1, None), Some(Duration::ZERO));
    }

    // fix: clock-skew hardening — reset-after wins; the epoch may only extend,
    // clamped to MAX_RETRY_WAIT
    #[test]
    fn merge_reset_wait_prefers_reset_after_and_clamps_epoch() {
        // reset-after alone
        assert_eq!(
            merge_reset_wait(Some(Duration::from_secs(5)), None, 100.0),
            Some(Duration::from_secs(5))
        );
        // epoch alone (server ahead): wait = epoch delta
        assert_eq!(
            merge_reset_wait(None, Some(150.0), 100.0),
            Some(Duration::from_secs(50))
        );
        // epoch far in the future (skewed/bogus): extension clamped to 60 s
        assert_eq!(
            merge_reset_wait(Some(Duration::from_secs(5)), Some(100_000.0), 100.0),
            Some(MAX_RETRY_WAIT)
        );
        // a large reset-after is NOT shortened by a clamped epoch
        assert_eq!(
            merge_reset_wait(Some(Duration::from_secs(90)), Some(100_000.0), 100.0),
            Some(Duration::from_secs(90))
        );
        // epoch in the past (local clock ahead of server) never shortens
        assert_eq!(
            merge_reset_wait(Some(Duration::from_secs(5)), Some(40.0), 100.0),
            Some(Duration::from_secs(5))
        );
        // epoch in the past, no reset-after -> no wait
        assert_eq!(merge_reset_wait(None, Some(40.0), 100.0), None);
        // neither hint
        assert_eq!(merge_reset_wait(None, None, 100.0), None);
    }

    #[test]
    fn limiter_observe_merges_reset_hints_without_parking_on_skew() {
        let lim = Limiter::new();
        let route = "GET /channels/2/messages";
        // server clock 1 h ahead: epoch says +3600s, reset-after says 2s.
        // Old code parked the window for an hour; the merged wait must be 60s max.
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        lim.observe(
            route,
            &h(&[
                ("x-ratelimit-remaining", "0"),
                ("x-ratelimit-reset-after", "2"),
                ("x-ratelimit-reset", &(now_secs + 3600.0).to_string()),
            ]),
            200,
            "",
        );
        let w = lim.check_window(route).unwrap();
        assert!(
            w <= MAX_RETRY_WAIT,
            "skewed epoch parked the bucket for {w:?}"
        );
        assert!(w > Duration::from_secs(1), "reset-after must still apply: {w:?}");
    }

    // fix: --before is validated as a cursor and url-encoded in `dc after`
    #[test]
    fn after_url_validates_and_encodes_before() {
        assert_eq!(
            after_url("123", 456, 10, None).unwrap(),
            "/channels/123/messages?limit=10&after=456"
        );
        assert_eq!(
            after_url("123", 456, 10, Some("999888777666555444")).unwrap(),
            "/channels/123/messages?limit=10&after=456&before=999888777666555444"
        );
        // a non-cursor --before is a clean error, never spliced raw into the URL
        let err = after_url("123", 456, 10, Some("999&limit=100")).unwrap_err();
        assert!(err.contains("--before"), "{err}");
        assert!(after_url("123", 456, 10, Some("abc")).is_err());
        assert!(after_url("123", 456, 10, Some("12")).is_err(), "too short");
    }

    #[test]
    fn color_parsing() {
        assert_eq!(parse_color("#ff0000"), Some(0xff0000));
        assert_eq!(parse_color("0x00FF00"), Some(0x00FF00));
        assert_eq!(parse_color("16711680"), Some(16711680));
        assert_eq!(parse_color("#fffffff"), None, "over 24-bit");
        assert_eq!(parse_color("nope"), None);
        assert_eq!(parse_color("#zzz"), None);
    }

    #[test]
    fn embed_building_omits_empty_parts() {
        let spec = EmbedSpec {
            title: Some("T"),
            desc: Some("D"),
            color: Some(0xff0000),
            url: Some("https://x"),
            footer: Some("foot"),
            image: Some("https://i"),
            thumb: Some("https://t"),
            fields: vec![("a".into(), "b".into(), true)],
        };
        let e = embed_json(&spec);
        assert_eq!(e["title"], "T");
        assert_eq!(e["description"], "D");
        assert_eq!(e["color"], json!(0xff0000));
        assert_eq!(e["url"], "https://x");
        assert_eq!(e["footer"]["text"], "foot");
        assert_eq!(e["image"]["url"], "https://i");
        assert_eq!(e["thumbnail"]["url"], "https://t");
        assert_eq!(e["fields"][0]["name"], "a");
        assert_eq!(e["fields"][0]["value"], "b");
        assert_eq!(e["fields"][0]["inline"], true);
        let empty = embed_json(&EmbedSpec {
            title: None,
            desc: Some(""),
            color: None,
            url: None,
            footer: None,
            image: None,
            thumb: None,
            fields: vec![],
        });
        assert_eq!(empty.as_object().map(|o| o.len()), Some(0));
    }

    #[test]
    fn send_args_split_content_and_embed_options() {
        let toks: Vec<String> = vec![
            "hello".into(),
            "world".into(),
            "title=Hi".into(),
            "field=K:V".into(),
            "fieldi=K2:V2".into(),
            "color=#10".into(),
        ];
        let spec = parse_send_args(&toks).unwrap();
        assert_eq!(spec.content, "hello world");
        let e = spec.embed.unwrap();
        assert_eq!(e["title"], "Hi");
        assert_eq!(e["color"], json!(0x10));
        assert_eq!(e["fields"][0]["inline"], false);
        assert_eq!(e["fields"][1]["inline"], true);
        assert_eq!(e["fields"][1]["name"], "K2");

        let plain = parse_send_args(&["just".into(), "text".into()]).unwrap();
        assert_eq!(plain.content, "just text");
        assert!(plain.embed.is_none());

        assert!(parse_send_args(&["field=novalue".into()]).is_err());
        assert!(parse_send_args(&["color=banana".into(), "x".into()]).is_err());
    }

    #[test]
    fn mention_token_splitting() {
        assert_eq!(split_mention("levi,"), ("levi".to_string(), ","));
        assert_eq!(split_mention("everyone"), ("everyone".to_string(), ""));
        assert_eq!(split_mention(""), ("".to_string(), ""));
        assert_eq!(split_mention("a-b_c.d!"), ("a-b_c.d".to_string(), "!"));
    }

    #[test]
    fn emoji_url_encoding_for_reaction_paths() {
        assert_eq!(crate::urlenc("😀"), "%F0%9F%98%80");
        assert_eq!(crate::urlenc("a b"), "a%20b");
        assert_eq!(crate::urlenc("<3"), "%3C3");
    }

    #[test]
    fn limiter_window_blocks_after_429_and_rekeys_to_header_bucket() {
        let lim = Limiter::new();
        let route = "GET /channels/1/messages";
        assert!(lim.check_window(route).is_none(), "first call is allowed");
        lim.observe(
            route,
            &h(&[("x-ratelimit-bucket", "b1"), ("retry-after", "5")]),
            429,
            r#"{"retry_after": 5, "global": false}"#,
        );
        let w = lim.check_window(route);
        assert!(w.is_some(), "bucket must block after a 429");
        let d = w.unwrap();
        assert!(d > Duration::from_secs(3) && d <= Duration::from_secs(5));
        assert_eq!(lim.key_for(route), "b1", "route remapped to the header bucket id");
    }

    #[test]
    fn limiter_serializes_per_bucket_key() {
        let lim = Limiter::new();
        let a = lim.serialization_lock("GET /a");
        let b = lim.serialization_lock("GET /b");
        assert!(!Arc::ptr_eq(&a, &b), "different buckets get different locks");
        let a2 = lim.serialization_lock("GET /a");
        assert!(Arc::ptr_eq(&a, &a2), "same bucket shares one lock");
        // a zero-length global 429 must not park wait_global
        lim.observe(
            "GET /a",
            &h(&[("x-ratelimit-global", "true"), ("retry-after", "0")]),
            429,
            r#"{"global": true, "retry_after": 0}"#,
        );
        lim.wait_global();
    }
}
