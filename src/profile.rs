// dc — phase 4: profile customisation (`dc profile ...`).
//
// All logic for the `profile` command lives here; main.rs only adds
// `pub mod profile;` and one match arm in execute().
//
// Endpoint mapping, verified against what Discord API v9 actually serves:
//
//   GET   /users/@me            user object: id, username, global_name, avatar,
//                               banner, accent_color
//   PATCH /users/@me            { global_name?, avatar? } — display name and avatar
//                               are fields of the user object, not the profile
//   GET   /users/@me/profile    { user_profile: { bio, pronouns, accent_color,
//                               banner, theme_colors }, ... }
//   PATCH /users/@me/profile    { bio?, pronouns?, accent_color?, banner? } —
//                               bio/pronouns/accent/banner live on the profile
//   GET   /users/{id}/profile   same shape, id from /users/@me; the official
//                               client reads pronouns here first
//   GET   /users/@me/settings   { theme, custom_status, ... }
//   PATCH /users/@me/settings   { theme?, custom_status? } — custom status is a
//                               user setting, not a profile field
//
// So: display-name and avatar go to PATCH /users/@me; pronouns, about (bio),
// banner and accent colour go to PATCH /users/@me/profile; theme and custom
// status go to PATCH /users/@me/settings.
//
// Every write honours --dry-run (prints method, route and a sanitized payload,
// then stops) and rate discipline (writes are sent one at a time with a gap;
// there are deliberately no bulk/batch subcommands — profile changes are the
// most human-visible automation signal this client can produce).

use crate::{Args, Ctx};
use serde_json::{json, Value};
use std::io::Read as _;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Longest side for a re-encoded avatar. Discord re-encodes server-side; the
/// cap just keeps the base64 data URI small.
const AVATAR_MAX_SIDE: u32 = 1024;
/// Longest side for a re-encoded profile banner.
const BANNER_MAX_SIDE: u32 = 1920;
/// Gap between two live write requests (rate discipline; at most 2 per command).
const WRITE_GAP: Duration = Duration::from_millis(1200);
/// Cap on a fetched remote image (and on a local file), so a hostile URL or
/// an oversize local file cannot OOM the daemon. Excess is a clean error,
/// never a silent truncation.
const MAX_IMAGE_BYTES: u64 = 25 * 1024 * 1024;
/// Decode-time dimension cap: an image wider or taller than this is rejected
/// while decoding, before its pixel buffer is allocated (decompression bomb).
const MAX_IMAGE_DIM: u32 = 8192;
/// Decode-time allocation cap for the decoder (64 MiB).
const MAX_IMAGE_ALLOC: u64 = 64 * 1024 * 1024;
/// Longest accepted custom-status expiry (`--expire`): one year.
const MAX_EXPIRE_SECS: u64 = 365 * 24 * 3600;

// ------------------------------------------------------------------ parsing

enum TextField {
    DisplayName,
    Pronouns,
    About,
}

enum ImageField {
    Avatar,
    Banner,
}

enum ProfileCmd {
    Show,
    SetText(TextField, String),
    SetImage(ImageField, String),
    SetColors(String, String),
    Status {
        text: String,
        emoji: Option<String>,
        expire: Option<String>,
    },
    StatusClear,
}

fn usage() -> String {
    "usage: dc profile show\n\
     \x20       dc profile set display-name|pronouns|about <text>\n\
     \x20       dc profile set avatar|banner <path|url>\n\
     \x20       dc profile set colors <#rrggbb> <dark|light>\n\
     \x20       dc profile status <text> [--emoji <e>] [--expire <30m|1h|1d>]\n\
     \x20       dc profile status clear"
        .to_string()
}

/// Parse `a.rest` (everything after `dc profile`) into a command. Profile-local
/// flags --emoji/--expire are pulled out of the token stream here, anywhere in
/// the list, so positional text may contain spaces.
///
/// NOTE (integration): parse_args() in main.rs forwards unknown dash-flags
/// into `rest` (order preserved, since Phase 3), so --emoji/--expire reach
/// this function anywhere in the token stream.
fn parse_profile_args(rest: &[String]) -> Result<ProfileCmd, String> {
    let mut pos: Vec<String> = Vec::new();
    let mut emoji: Option<String> = None;
    let mut expire: Option<String> = None;
    let mut it = rest.iter();
    while let Some(tok) = it.next() {
        match tok.as_str() {
            "--emoji" => {
                emoji = Some(
                    it.next()
                        .cloned()
                        .ok_or_else(|| "--emoji needs a value".to_string())?,
                )
            }
            "--expire" => {
                expire = Some(
                    it.next()
                        .cloned()
                        .ok_or_else(|| "--expire needs a value".to_string())?,
                )
            }
            _ => pos.push(tok.clone()),
        }
    }
    let Some(sub) = pos.first() else {
        return Err(usage());
    };
    match sub.as_str() {
        "show" if pos.len() == 1 => Ok(ProfileCmd::Show),
        "set" => {
            let field = pos
                .get(1)
                .ok_or_else(|| "set what? display-name|pronouns|about|avatar|banner|colors".to_string())?;
            match field.as_str() {
                "display-name" => Ok(ProfileCmd::SetText(
                    TextField::DisplayName,
                    text_arg(&pos, 2, field)?,
                )),
                "pronouns" => Ok(ProfileCmd::SetText(TextField::Pronouns, text_arg(&pos, 2, field)?)),
                "about" => Ok(ProfileCmd::SetText(TextField::About, text_arg(&pos, 2, field)?)),
                "avatar" => Ok(ProfileCmd::SetImage(
                    ImageField::Avatar,
                    src_arg(&pos, 2, field)?,
                )),
                "banner" => Ok(ProfileCmd::SetImage(
                    ImageField::Banner,
                    src_arg(&pos, 2, field)?,
                )),
                "colors" => {
                    let accent = src_arg(&pos, 2, field)?;
                    let theme = src_arg(&pos, 3, field)?;
                    Ok(ProfileCmd::SetColors(accent, theme))
                }
                other => Err(format!("unknown profile field {other:?}\n{}", usage())),
            }
        }
        "status" => {
            if pos.len() == 2 && pos[1] == "clear" {
                return Ok(ProfileCmd::StatusClear);
            }
            let text = text_arg(&pos, 1, "status")?;
            Ok(ProfileCmd::Status { text, emoji, expire })
        }
        _ => Err(usage()),
    }
}

/// Positional tokens from `i` on, joined with single spaces (multi-word text).
/// An explicitly passed empty string is honoured, so `set about ""` clears,
/// but the token itself must be present.
fn text_arg(pos: &[String], i: usize, what: &str) -> Result<String, String> {
    if pos.len() <= i {
        return Err(format!("missing text for {what}"));
    }
    Ok(pos[i..].join(" "))
}

fn src_arg(pos: &[String], i: usize, what: &str) -> Result<String, String> {
    pos.get(i)
        .cloned()
        .ok_or_else(|| format!("missing argument for {what}"))
}

// ------------------------------------------------------------- pure helpers

/// Guard for argv mapping (MCP surface): a caller-provided string that lands
/// in argv must not start with `--` — that would inject a flag into the CLI
/// argv the daemon executes. A single leading `-` is fine. Every mapper that
/// copies a caller string into argv runs it through here.
pub(crate) fn safe_argv_value(field: &str, v: &str) -> Result<String, String> {
    if v.starts_with("--") {
        return Err(format!(
            "field '{field}' must not start with '--' (refusing to inject a flag)"
        ));
    }
    Ok(v.to_string())
}

/// Standard base64 (RFC 4648, with padding). Hand-rolled so no extra dep.
fn base64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[(n >> 18 & 63) as usize] as char);
        out.push(T[(n >> 12 & 63) as usize] as char);
        out.push(if chunk.len() > 1 { T[(n >> 6 & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    out
}

/// `data:<mime>;base64,<...>` payload Discord expects for avatar/banner.
fn data_uri(mime: &str, bytes: &[u8]) -> String {
    format!("data:{mime};base64,{}", base64_encode(bytes))
}

/// Replace every data URI in a payload with a length-only placeholder, so
/// dry-run output never echoes megabytes of base64 (and never a token).
fn sanitize_payload(v: &Value) -> Value {
    match v {
        Value::String(s) if s.starts_with("data:") => {
            Value::String(format!("<data uri, {} chars>", s.len()))
        }
        Value::Array(a) => Value::Array(a.iter().map(sanitize_payload).collect()),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, v)| (k.clone(), sanitize_payload(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Placeholder payload for an image write under --dry-run: the source is NOT
/// fetched or decoded, so the payload only names it.
fn image_dry_run_payload(key: &str, src: &str) -> Value {
    let mut m = serde_json::Map::new();
    m.insert(
        key.to_string(),
        json!(format!("<image from {src}: not fetched under --dry-run>")),
    );
    Value::Object(m)
}

/// The exact line a dry run prints for one would-be request.
fn dry_run_line(method: &str, route: &str, payload: &Value) -> String {
    json!({
        "dry_run": true,
        "method": method,
        "route": route,
        "headers": {"Authorization": "<redacted>", "Content-Type": "application/json"},
        "payload": sanitize_payload(payload),
    })
    .to_string()
}

/// Decode limits applied to every image: 8192 px per side (strict) and 64 MiB
/// of decoder allocations. `image::Limits` is `#[non_exhaustive]`, so start
/// from `Default` and set the fields.
fn decode_limits() -> image::Limits {
    let mut l = image::Limits::default();
    l.max_image_width = Some(MAX_IMAGE_DIM);
    l.max_image_height = Some(MAX_IMAGE_DIM);
    l.max_alloc = Some(MAX_IMAGE_ALLOC);
    l
}

/// Decode any supported image within the decode limits, shrink it to fit
/// `max_side` on the longest side (aspect preserved), re-encode as PNG.
/// Returns (width, height, png bytes).
fn process_image(bytes: &[u8], max_side: u32) -> Result<(u32, u32, Vec<u8>), String> {
    use image::GenericImageView;
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes));
    reader.limits(decode_limits());
    let img = reader
        .with_guessed_format()
        .map_err(|e| format!("sniff image format: {e}"))?
        .decode()
        .map_err(|e| format!("decode image: {e}"))?;
    let (w, h) = img.dimensions();
    let img = if w.max(h) > max_side {
        img.resize(max_side, max_side, image::imageops::FilterType::Lanczos3)
    } else {
        img
    };
    let mut png = std::io::Cursor::new(Vec::new());
    img.write_to(&mut png, image::ImageFormat::Png)
        .map_err(|e| format!("encode png: {e}"))?;
    let (w, h) = img.dimensions();
    Ok((w, h, png.into_inner()))
}

/// Read at most `max` bytes from `r`; more than `max` is a clean error, never
/// a silent `.take()` truncation.
fn read_capped<R: std::io::Read>(r: R, max: u64, what: &str) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    r.take(max.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| format!("read {what}: {e}"))?;
    if buf.len() as u64 > max {
        return Err(format!("{what} exceeds the {max}-byte cap"));
    }
    Ok(buf)
}

/// Local path, or an https:// URL fetched with a size cap. Plain http:// is
/// refused outright (no downgrade); the 25 MB cap errors on excess.
fn read_source(src: &str) -> Result<Vec<u8>, String> {
    if src.starts_with("https://") {
        let resp = ureq::get(src)
            .set("User-Agent", crate::UA)
            .timeout(Duration::from_secs(20))
            .call()
            .map_err(|e| format!("fetch {src}: {e}"))?;
        read_capped(resp.into_reader(), MAX_IMAGE_BYTES, src)
    } else if src.starts_with("http://") {
        Err(format!(
            "refusing plain-http URL {src:?} (https only)"
        ))
    } else {
        // local file: check the size up front, so an oversize file errors
        // cleanly instead of being read into memory
        let meta = std::fs::metadata(src).map_err(|e| format!("read {src}: {e}"))?;
        if meta.len() > MAX_IMAGE_BYTES {
            return Err(format!(
                "local image {src} is {} bytes, over the {MAX_IMAGE_BYTES}-byte cap",
                meta.len()
            ));
        }
        std::fs::read(src).map_err(|e| format!("read {src}: {e}"))
    }
}

/// `#rrggbb` / `rrggbb` / `0xrrggbb` -> u32 RGB int (Discord's accent_color).
fn parse_hex_color(s: &str) -> Result<u32, String> {
    let t = s
        .trim()
        .trim_start_matches('#')
        .trim_start_matches("0x")
        .trim_start_matches("0X");
    if t.len() != 6 || !t.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!("bad colour {s:?} (want #rrggbb)"));
    }
    u32::from_str_radix(t, 16).map_err(|e| format!("bad colour {s:?}: {e}"))
}

/// `30m` / `1h` / `1d` / `90s` -> seconds. A bare number is minutes.
fn parse_duration(s: &str) -> Result<u64, String> {
    let t = s.trim().to_lowercase();
    let digits: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return Err(format!("bad duration {s:?} (use e.g. 30m, 1h, 1d)"));
    }
    let n: u64 = digits
        .parse()
        .map_err(|_| format!("bad duration {s:?}"))?;
    let mult = match &t[digits.len()..] {
        "" | "m" => 60,
        "s" => 1,
        "h" => 3600,
        "d" => 86400,
        _ => return Err(format!("bad duration {s:?} (use e.g. 30m, 1h, 1d)")),
    };
    let secs = n
        .checked_mul(mult)
        .ok_or_else(|| format!("bad duration {s:?} (overflow)"))?;
    if secs > MAX_EXPIRE_SECS {
        return Err(format!(
            "bad duration {s:?} (over the 1-year cap of {MAX_EXPIRE_SECS}s)"
        ));
    }
    Ok(secs)
}

/// `expires_at` for a custom status: `now_secs + secs` with checked math,
/// rendered ISO 8601 UTC.
fn expires_at(now_secs: u64, secs: u64) -> Result<String, String> {
    let at = now_secs
        .checked_add(secs)
        .ok_or_else(|| "expires_at overflows unix time".to_string())?;
    Ok(iso8601_utc(at))
}

/// Unix seconds -> `YYYY-MM-DDTHH:MM:SSZ` (ISO 8601 UTC, what expires_at wants).
fn iso8601_utc(secs: u64) -> String {
    let days = (secs / 86400) as i64;
    let sod = secs % 86400;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        y,
        m,
        d,
        sod / 3600,
        (sod % 3600) / 60,
        sod % 60
    )
}

/// Howard Hinnant's civil-from-days, so no chrono dep for one timestamp.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Custom status emoji: `<:name:id>` / `<a:name:id>` -> (emoji_id, emoji_name);
/// anything else is treated as a unicode emoji -> (None, text).
fn parse_emoji(s: &str) -> Result<(Option<String>, Option<String>), String> {
    let t = s.trim();
    if t.starts_with('<') && t.ends_with('>') && t.len() > 2 {
        let body = &t[1..t.len() - 1];
        let body = body
            .strip_prefix("a:")
            .or_else(|| body.strip_prefix(':'))
            .unwrap_or(body);
        if let Some((name, id)) = body.split_once(':') {
            if !name.is_empty() && !id.is_empty() && id.chars().all(|c| c.is_ascii_digit()) {
                return Ok((Some(id.to_string()), Some(name.to_string())));
            }
        }
        return Err(format!("bad custom emoji {s:?} (want <:name:id> or <a:name:id>)"));
    }
    if t.is_empty() {
        return Err("empty emoji".to_string());
    }
    Ok((None, Some(t.to_string())))
}

// --------------------------------------------------------------- requests

/// The single write a text field maps to (API v9, see the header comment).
fn text_request(f: &TextField, text: &str) -> (&'static str, &'static str, Value) {
    match f {
        TextField::DisplayName => ("PATCH", "/users/@me", json!({"global_name": text})),
        TextField::Pronouns => ("PATCH", "/users/@me/profile", json!({"pronouns": text})),
        TextField::About => ("PATCH", "/users/@me/profile", json!({"bio": text})),
    }
}

/// Discord accepted a profile write: compare the field we set against the object it
/// returned. A key the response omits is not a mismatch — the route may not echo it.
///
/// Only a single-key string payload is checked (`custom_status: null` and the
/// numeric accent colour are not), and an image write is skipped outright: it
/// sends a base64 data URI that no route echoes back.
fn applied_mismatch(payload: &Value, resp: &Value) -> Option<(String, String, String)> {
    let obj = payload.as_object()?;
    if obj.len() != 1 {
        return None;
    }
    let (key, wanted) = obj.iter().next()?;
    let wanted = wanted.as_str()?;
    if wanted.starts_with("data:") {
        return None;
    }
    // top level, else the profile object; any other nesting is no claim at all
    let got = resp
        .get(key)
        .or_else(|| resp.get("user_profile").and_then(|p| p.get(key)))
        .and_then(Value::as_str)?;
    // the blind route echoes an empty string even when the write landed (issue #2),
    // so an empty echo is no claim at all
    if got.is_empty() {
        return None;
    }
    if got == wanted {
        return None;
    }
    Some((key.clone(), wanted.to_string(), got.to_string()))
}

/// The one warning line text a contradicted write prints (text and json share it).
fn unchanged_warning(key: &str, wanted: &str, got: &str) -> String {
    format!("{key} unchanged after write (sent {wanted:?}, read back {got:?})")
}

/// Send the queued writes, or — under --dry-run — print exactly what would be
/// sent and stop. `note` is extra human output appended after live writes
/// (e.g. the re-encoded image dimensions).
fn write(
    ctx: &mut Ctx,
    a: &Args,
    reqs: &[(&'static str, &'static str, Value)],
    note: Option<String>,
) -> Result<String, String> {
    let mut out: Vec<String> = Vec::new();
    if a.dry_run {
        for (m, r, p) in reqs {
            out.push(dry_run_line(m, r, p));
        }
        return Ok(out.join("\n"));
    }
    for (i, (m, r, p)) in reqs.iter().enumerate() {
        if i > 0 {
            std::thread::sleep(WRITE_GAP);
        }
        let resp = ctx.call(m, r, Some(p.clone()))?;
        // the route did answer; a contradicted payload is a warning, not an error
        let mismatch = applied_mismatch(p, &resp);
        if a.json {
            let mut obj = json!({
                "ok": true,
                "method": m,
                "route": r,
                "payload": sanitize_payload(p),
            });
            if let Some((key, wanted, got)) = &mismatch {
                obj["verified"] = json!(false);
                obj["warn"] = json!(unchanged_warning(key, wanted, got));
            }
            out.push(obj.to_string());
        } else {
            match &mismatch {
                Some((key, wanted, got)) => out.push(format!(
                    "warn {m} {r}: {}",
                    unchanged_warning(key, wanted, got)
                )),
                None => out.push(format!("ok {m} {r}")),
            }
        }
    }
    if let Some(n) = note {
        out.push(n);
    }
    Ok(out.join("\n"))
}

/// Pronouns: the id-scoped profile first (the route the official client reads,
/// and the only one that carries them for some accounts), then
/// /users/@me/profile, then the user object. Only strings count as a hit, so a
/// null in a higher-precedence object does not blank the field.
fn pick_pronouns(id_scoped: &Value, at_me: &Value, me: &Value) -> String {
    let scoped = id_scoped
        .get("user_profile")
        .and_then(|p| p.get("pronouns"))
        .and_then(Value::as_str);
    let on_me = at_me
        .get("user_profile")
        .and_then(|p| p.get("pronouns"))
        .and_then(Value::as_str);
    scoped
        .or(on_me)
        .or_else(|| me.get("pronouns").and_then(Value::as_str))
        .unwrap_or("")
        .to_string()
}

/// Bio keeps /users/@me/profile first (unchanged), then the id-scoped profile,
/// then the user object.
fn pick_bio(at_me: &Value, id_scoped: &Value, me: &Value) -> String {
    let on_me = at_me
        .get("user_profile")
        .and_then(|p| p.get("bio"))
        .and_then(Value::as_str);
    let scoped = id_scoped
        .get("user_profile")
        .and_then(|p| p.get("bio"))
        .and_then(Value::as_str);
    on_me
        .or(scoped)
        .or_else(|| me.get("bio").and_then(Value::as_str))
        .unwrap_or("")
        .to_string()
}

/// Everything `show()` does once the reads are done: pull the fields out of the
/// four GET bodies and render text or json. Pure, so the read path is testable
/// without a network — handing it the id-scoped and @me profiles in the wrong
/// order changes the pronouns it prints.
fn render(me: &Value, prof: &Value, id_prof: &Value, settings: &Value, as_json: bool) -> String {
    let id = me.get("id").and_then(Value::as_str).unwrap_or("");
    let up = prof.get("user_profile").cloned().unwrap_or(Value::Null);

    let username = me.get("username").and_then(Value::as_str).unwrap_or("?");
    let display = me
        .get("global_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let pronouns = pick_pronouns(id_prof, prof, me);
    let bio = pick_bio(prof, id_prof, me);
    let accent = me
        .get("accent_color")
        .or_else(|| up.get("accent_color"))
        .and_then(Value::as_u64)
        .map(|n| format!("#{n:06x}"))
        .unwrap_or_else(|| "(none)".to_string());
    let avatar = match me.get("avatar").and_then(Value::as_str) {
        Some(h) => format!("https://cdn.discordapp.com/avatars/{id}/{h}.png?size=256"),
        None => "(default)".to_string(),
    };
    let banner = match me.get("banner").or_else(|| up.get("banner")).and_then(Value::as_str) {
        Some(h) => format!("https://cdn.discordapp.com/banners/{id}/{h}.png"),
        None => "(none)".to_string(),
    };
    let theme = settings
        .get("theme")
        .and_then(Value::as_str)
        .unwrap_or("?")
        .to_string();
    let cs = settings.get("custom_status").cloned().unwrap_or(Value::Null);

    if as_json {
        return json!({
            "display_name": display,
            "username": username,
            "pronouns": pronouns,
            "about": bio,
            "avatar": avatar,
            "banner": banner,
            "accent_color": accent,
            "theme": theme,
            "custom_status": cs,
        })
        .to_string();
    }
    let status_line = match &cs {
        Value::Null => "(none)".to_string(),
        c => {
            let text = c.get("text").and_then(Value::as_str).unwrap_or("");
            let emoji = c
                .get("emoji_name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let until = c.get("expires_at").and_then(Value::as_str).unwrap_or("");
            let mut s = format!("{text:?} {emoji}");
            if !until.is_empty() {
                s.push_str(&format!(" until {until}"));
            }
            s.trim().to_string()
        }
    };
    [
        format!("display-name: {display}"),
        format!("username: @{username}"),
        format!("pronouns: {pronouns}"),
        format!("about: {bio}"),
        format!("avatar: {avatar}"),
        format!("banner: {banner}"),
        format!("accent-color: {accent}"),
        format!("theme: {theme}"),
        format!("custom-status: {status_line}"),
    ]
    .join("\n")
}

fn show(ctx: &mut Ctx, as_json: bool) -> Result<String, String> {
    let me = ctx.call("GET", "/users/@me", None)?;
    // profile/settings are best-effort reads: tolerate a missing section
    let prof = ctx.call("GET", "/users/@me/profile", None).unwrap_or(Value::Null);
    let settings = ctx.call("GET", "/users/@me/settings", None).unwrap_or(Value::Null);
    // the id-scoped profile is best-effort too; without an id there is no route
    // to call (never request /users//profile)
    let id = me.get("id").and_then(Value::as_str).unwrap_or("");
    let id_prof = if id.is_empty() {
        Value::Null
    } else {
        ctx.call("GET", &format!("/users/{id}/profile"), None)
            .unwrap_or(Value::Null)
    };
    Ok(render(&me, &prof, &id_prof, &settings, as_json))
}

// ------------------------------------------------------------------- entry

/// Entry point from the `"profile"` arm in execute().
pub(crate) fn run(a: &Args, ctx: &mut Ctx) -> Result<String, String> {
    match parse_profile_args(&a.rest)? {
        ProfileCmd::Show => show(ctx, a.json),
        ProfileCmd::SetText(f, text) => {
            let (m, r, p) = text_request(&f, &text);
            write(ctx, a, &[(m, r, p)], None)
        }
        ProfileCmd::SetImage(f, src) => {
            let (max_side, route, key) = match f {
                // avatar is a user-object field; banner is a profile field
                ImageField::Avatar => (AVATAR_MAX_SIDE, "/users/@me", "avatar"),
                ImageField::Banner => (BANNER_MAX_SIDE, "/users/@me/profile", "banner"),
            };
            if a.dry_run {
                // dry-run never fetches or decodes: print the request with a
                // placeholder payload instead of reading the source
                return write(
                    ctx,
                    a,
                    &[("PATCH", route, image_dry_run_payload(key, &src))],
                    None,
                );
            }
            let bytes = read_source(&src)?;
            let (w, h, png) = process_image(&bytes, max_side)?;
            let uri = data_uri("image/png", &png);
            write(
                ctx,
                a,
                &[("PATCH", route, json!({key: uri}))],
                Some(format!("re-encoded {src} to {w}x{h} png")),
            )
        }
        ProfileCmd::SetColors(accent, theme) => {
            let n = parse_hex_color(&accent)?;
            let theme = theme.to_lowercase();
            if theme != "dark" && theme != "light" {
                return Err(format!("bad theme {theme:?} (want dark|light)"));
            }
            write(
                ctx,
                a,
                &[
                    ("PATCH", "/users/@me/profile", json!({"accent_color": n})),
                    ("PATCH", "/users/@me/settings", json!({"theme": theme})),
                ],
                None,
            )
        }
        ProfileCmd::Status { text, emoji, expire } => {
            let mut cs = json!({"text": text});
            if let Some(e) = &emoji {
                let (id, name) = parse_emoji(e)?;
                if let Some(id) = id {
                    cs["emoji_id"] = json!(id);
                }
                cs["emoji_name"] = json!(name.unwrap_or_default());
            }
            if let Some(d) = &expire {
                let secs = parse_duration(d)?;
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|x| x.as_secs())
                    .unwrap_or(0);
                cs["expires_at"] = json!(expires_at(now, secs)?);
            }
            write(ctx, a, &[("PATCH", "/users/@me/settings", json!({"custom_status": cs}))], None)
        }
        ProfileCmd::StatusClear => write(
            ctx,
            a,
            &[("PATCH", "/users/@me/settings", json!({"custom_status": Value::Null}))],
            None,
        ),
    }
}

// ------------------------------------------------------- MCP hook (phase 2/6)

/// Where one JSON input field of a tool call lands in the CLI argv.
#[derive(Clone, Copy)]
pub enum ArgSpec {
    /// positional argument, appended after base_argv in slot order
    Pos(&'static str),
    /// `--flag value` pair (field, flag)
    Flag(&'static str, &'static str),
}

/// Pure data describing one `discord_profile_*` MCP tool. Phase 2/6 register
/// these; nothing here touches the network or the daemon.
pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
    pub base_argv: &'static [&'static str],
    pub args: &'static [ArgSpec],
}

impl ToolSpec {
    /// Map a tool-call JSON input to the argv that implements it. Pure.
    /// Strict like the v0 mappers: unknown keys are an error, and every copied
    /// value goes through `safe_argv_value` (no `--` flag injection).
    pub fn to_argv(&self, input: &Value) -> Result<Vec<String>, String> {
        let obj = input
            .as_object()
            .ok_or_else(|| format!("{}: arguments must be a JSON object", self.name))?;
        // allowed keys: the schema's properties plus `dry_run`, which
        // ToolDef::argv_for injects with the effective value before calling us
        let mut allowed: Vec<&str> = self
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
            .map(|p| p.keys().map(|k| k.as_str()).collect())
            .unwrap_or_default();
        allowed.push("dry_run");
        for k in obj.keys() {
            if !allowed.contains(&k.as_str()) {
                return Err(format!(
                    "{}: unknown field '{k}' (allowed: {})",
                    self.name,
                    allowed.join(", ")
                ));
            }
        }
        let mut argv: Vec<String> = self.base_argv.iter().map(|s| s.to_string()).collect();
        let required: Vec<&str> = self
            .input_schema
            .get("required")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        for field in &required {
            if input.get(*field).is_none() {
                return Err(format!("{}: missing required input '{field}'", self.name));
            }
        }
        for arg in self.args {
            match arg {
                ArgSpec::Pos(field) => {
                    let v = input
                        .get(*field)
                        .and_then(Value::as_str)
                        .ok_or_else(|| format!("{}: input '{field}' must be a string", self.name))?;
                    argv.push(safe_argv_value(field, v)?);
                }
                ArgSpec::Flag(field, flag) => {
                    if let Some(v) = input.get(*field).and_then(Value::as_str) {
                        argv.push(flag.to_string());
                        argv.push(safe_argv_value(field, v)?);
                    }
                }
            }
        }
        Ok(argv)
    }
}

fn text_schema(desc: &str) -> Value {
    json!({
        "type": "object",
        "properties": {"text": {"type": "string", "description": desc}},
        "required": ["text"],
        "additionalProperties": false,
    })
}

/// The `discord_profile_*` customisation group as pure data, for Phase 2/6 to
/// register. Names, schemas and argv mappings only — no mcp.rs here.
pub fn mcp_tool_defs() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "discord_profile_show",
            description: "Show the current profile: display name, pronouns, about, avatar, banner, accent colour, theme, custom status.",
            input_schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            base_argv: &["profile", "show"],
            args: &[],
        },
        ToolSpec {
            name: "discord_profile_set_display_name",
            description: "Set the global display name (PATCH /users/@me global_name). Empty string clears it.",
            input_schema: text_schema("New display name; empty string clears it"),
            base_argv: &["profile", "set", "display-name"],
            args: &[ArgSpec::Pos("text")],
        },
        ToolSpec {
            name: "discord_profile_set_pronouns",
            description: "Set profile pronouns (PATCH /users/@me/profile pronouns).",
            input_schema: text_schema("Pronouns text; empty string clears it"),
            base_argv: &["profile", "set", "pronouns"],
            args: &[ArgSpec::Pos("text")],
        },
        ToolSpec {
            name: "discord_profile_set_about",
            description: "Set the profile about/bio (PATCH /users/@me/profile bio).",
            input_schema: text_schema("About/bio text; empty string clears it"),
            base_argv: &["profile", "set", "about"],
            args: &[ArgSpec::Pos("text")],
        },
        ToolSpec {
            name: "discord_profile_set_avatar",
            description: "Set the avatar from a local path or URL; decoded, resized and sent as a base64 data URI (PATCH /users/@me avatar).",
            input_schema: json!({
                "type": "object",
                "properties": {"source": {"type": "string", "description": "Local file path or https:// URL of the image"}},
                "required": ["source"],
                "additionalProperties": false,
            }),
            base_argv: &["profile", "set", "avatar"],
            args: &[ArgSpec::Pos("source")],
        },
        ToolSpec {
            name: "discord_profile_set_banner",
            description: "Set the profile banner from a local path or URL; decoded, resized and sent as a base64 data URI (PATCH /users/@me/profile banner).",
            input_schema: json!({
                "type": "object",
                "properties": {"source": {"type": "string", "description": "Local file path or https:// URL of the image"}},
                "required": ["source"],
                "additionalProperties": false,
            }),
            base_argv: &["profile", "set", "banner"],
            args: &[ArgSpec::Pos("source")],
        },
        ToolSpec {
            name: "discord_profile_set_colors",
            description: "Set profile accent colour and client theme (PATCH /users/@me/profile accent_color + PATCH /users/@me/settings theme).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "accent_hex": {"type": "string", "description": "Accent colour as #rrggbb"},
                    "theme": {"type": "string", "enum": ["dark", "light"]},
                },
                "required": ["accent_hex", "theme"],
                "additionalProperties": false,
            }),
            base_argv: &["profile", "set", "colors"],
            args: &[ArgSpec::Pos("accent_hex"), ArgSpec::Pos("theme")],
        },
        ToolSpec {
            name: "discord_profile_status",
            description: "Set a custom status (PATCH /users/@me/settings custom_status), optionally with an emoji and an expiry.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "text": {"type": "string", "description": "Status text"},
                    "emoji": {"type": "string", "description": "Unicode emoji, or custom <:name:id> / <a:name:id>"},
                    "expire": {"type": "string", "description": "Expiry from now, e.g. 30m, 1h, 1d"},
                },
                "required": ["text"],
                "additionalProperties": false,
            }),
            base_argv: &["profile", "status"],
            args: &[
                ArgSpec::Pos("text"),
                ArgSpec::Flag("emoji", "--emoji"),
                ArgSpec::Flag("expire", "--expire"),
            ],
        },
        ToolSpec {
            name: "discord_profile_status_clear",
            description: "Clear the custom status (PATCH /users/@me/settings custom_status: null).",
            input_schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            base_argv: &["profile", "status", "clear"],
            args: &[],
        },
    ]
}

// -------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use image::GenericImageView;

    fn rest(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    // ---- base64 / data uri

    #[test]
    fn base64_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn data_uri_format() {
        let uri = data_uri("image/png", b"foo");
        assert_eq!(uri, "data:image/png;base64,Zm9v");
        assert!(uri.starts_with("data:image/png;base64,"));
    }

    // ---- image decode/resize/encode (in-memory, no network)

    fn png_of(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba([255u8, 0, 0, 255]));
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut buf, image::ImageFormat::Png)
            .unwrap();
        buf.into_inner()
    }

    #[test]
    fn image_shrinks_to_max_side_preserving_aspect() {
        let src = png_of(200, 100);
        let (w, h, png) = process_image(&src, 64).unwrap();
        assert_eq!((w, h), (64, 32));
        let back = image::load_from_memory(&png).unwrap();
        assert_eq!(back.dimensions(), (64, 32));
    }

    #[test]
    fn image_smaller_than_cap_is_not_upscaled() {
        let src = png_of(10, 8);
        let (w, h, png) = process_image(&src, 64).unwrap();
        assert_eq!((w, h), (10, 8));
        assert!(!png.is_empty());
    }

    #[test]
    fn image_rejects_garbage() {
        assert!(process_image(b"not an image", 64).is_err());
    }

    // ---- dry-run formatting / sanitisation

    #[test]
    fn dry_run_line_shows_request_and_redacts() {
        let payload = json!({"avatar": data_uri("image/png", &[0u8; 300])});
        let line = dry_run_line("PATCH", "/users/@me", &payload);
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["dry_run"], true);
        assert_eq!(v["method"], "PATCH");
        assert_eq!(v["route"], "/users/@me");
        assert_eq!(v["headers"]["Authorization"], "<redacted>");
        let p = v["payload"]["avatar"].as_str().unwrap();
        assert!(p.starts_with("<data uri,"), "got {p}");
        assert!(!line.contains("AAAA"), "base64 leaked into dry-run output");
    }

    #[test]
    fn sanitize_keeps_normal_strings() {
        let p = json!({"global_name": "Kai", "nested": {"bio": "hi"}});
        let s = sanitize_payload(&p);
        assert_eq!(s["global_name"], "Kai");
        assert_eq!(s["nested"]["bio"], "hi");
    }

    // ---- subcommand / flag parsing

    #[test]
    fn parse_show() {
        assert!(matches!(
            parse_profile_args(&rest(&["show"])).unwrap(),
            ProfileCmd::Show
        ));
    }

    #[test]
    fn parse_set_text_joins_spaces() {
        match parse_profile_args(&rest(&["set", "display-name", "Kai", "the", "Great"])).unwrap() {
            ProfileCmd::SetText(TextField::DisplayName, t) => assert_eq!(t, "Kai the Great"),
            _ => panic!("wrong variant"),
        }
        match parse_profile_args(&rest(&["set", "about", ""])).unwrap() {
            ProfileCmd::SetText(TextField::About, t) => assert_eq!(t, ""),
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn parse_set_image_and_colors() {
        match parse_profile_args(&rest(&["set", "avatar", "/tmp/a.png"])).unwrap() {
            ProfileCmd::SetImage(ImageField::Avatar, s) => assert_eq!(s, "/tmp/a.png"),
            _ => panic!("wrong variant"),
        }
        match parse_profile_args(&rest(&["set", "colors", "#ff8800", "dark"])).unwrap() {
            ProfileCmd::SetColors(a, t) => {
                assert_eq!(a, "#ff8800");
                assert_eq!(t, "dark");
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn parse_status_with_local_flags_anywhere() {
        match parse_profile_args(&rest(&["status", "hello", "there", "--emoji", "😀", "--expire", "30m"])).unwrap() {
            ProfileCmd::Status { text, emoji, expire } => {
                assert_eq!(text, "hello there");
                assert_eq!(emoji.as_deref(), Some("😀"));
                assert_eq!(expire.as_deref(), Some("30m"));
            }
            _ => panic!("wrong variant"),
        }
        // flags before the text work too
        match parse_profile_args(&rest(&["status", "--expire", "1h", "hi"])).unwrap() {
            ProfileCmd::Status { text, expire, .. } => {
                assert_eq!(text, "hi");
                assert_eq!(expire.as_deref(), Some("1h"));
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn parse_status_clear() {
        assert!(matches!(
            parse_profile_args(&rest(&["status", "clear"])).unwrap(),
            ProfileCmd::StatusClear
        ));
    }

    #[test]
    fn parse_errors() {
        assert!(parse_profile_args(&rest(&[])).is_err());
        assert!(parse_profile_args(&rest(&["bogus"])).is_err());
        assert!(parse_profile_args(&rest(&["set"])).is_err());
        assert!(parse_profile_args(&rest(&["set", "nope", "x"])).is_err());
        assert!(parse_profile_args(&rest(&["set", "colors", "#fff"])).is_err());
        assert!(parse_profile_args(&rest(&["status"])).is_err());
        assert!(parse_profile_args(&rest(&["status", "hi", "--emoji"])).is_err());
    }

    // ---- small parsers

    #[test]
    fn duration_parsing() {
        assert_eq!(parse_duration("30m").unwrap(), 1800);
        assert_eq!(parse_duration("1h").unwrap(), 3600);
        assert_eq!(parse_duration("1d").unwrap(), 86400);
        assert_eq!(parse_duration("90s").unwrap(), 90);
        assert_eq!(parse_duration("45").unwrap(), 2700); // bare = minutes
        assert!(parse_duration("10x").is_err());
        assert!(parse_duration("").is_err());
        assert!(parse_duration("m").is_err());
    }

    #[test]
    fn hex_color_parsing() {
        assert_eq!(parse_hex_color("#ff8800").unwrap(), 0xff8800);
        assert_eq!(parse_hex_color("00ff00").unwrap(), 0x00ff00);
        assert_eq!(parse_hex_color("0xABCDEF").unwrap(), 0xabcdef);
        assert!(parse_hex_color("#fff").is_err());
        assert!(parse_hex_color("gggggg").is_err());
    }

    #[test]
    fn emoji_parsing() {
        assert_eq!(parse_emoji("😀").unwrap(), (None, Some("😀".to_string())));
        assert_eq!(
            parse_emoji("<:blob:123>").unwrap(),
            (Some("123".to_string()), Some("blob".to_string()))
        );
        assert_eq!(
            parse_emoji("<a:party:456>").unwrap(),
            (Some("456".to_string()), Some("party".to_string()))
        );
        assert!(parse_emoji("<:bad>").is_err());
        assert!(parse_emoji("").is_err());
    }

    #[test]
    fn iso8601_vectors() {
        assert_eq!(iso8601_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso8601_utc(951782400), "2000-02-29T00:00:00Z"); // leap day
        assert_eq!(iso8601_utc(1720000000), "2024-07-03T09:46:40Z");
    }

    // ---- ToolSpec argv mapping

    #[test]
    fn mcp_defs_are_the_profile_group() {
        let defs = mcp_tool_defs();
        assert_eq!(defs.len(), 9);
        for d in &defs {
            assert!(d.name.starts_with("discord_profile_"), "bad name {}", d.name);
            assert!(d.base_argv[0] == "profile");
            assert_eq!(d.input_schema["type"], "object");
        }
    }

    #[test]
    fn toolspec_to_argv_positional() {
        let defs = mcp_tool_defs();
        let set_colors = defs.iter().find(|d| d.name == "discord_profile_set_colors").unwrap();
        let argv = set_colors
            .to_argv(&json!({"accent_hex": "#ff0000", "theme": "dark"}))
            .unwrap();
        assert_eq!(argv, vec!["profile", "set", "colors", "#ff0000", "dark"]);
        // missing required field errors
        assert!(set_colors.to_argv(&json!({"accent_hex": "#ff0000"})).is_err());
    }

    #[test]
    fn toolspec_to_argv_flags() {
        let defs = mcp_tool_defs();
        let status = defs.iter().find(|d| d.name == "discord_profile_status").unwrap();
        let argv = status
            .to_argv(&json!({"text": "hi there", "emoji": "😀", "expire": "1h"}))
            .unwrap();
        assert_eq!(
            argv,
            vec!["profile", "status", "hi there", "--emoji", "😀", "--expire", "1h"]
        );
        // optional flags omitted when absent
        let argv = status.to_argv(&json!({"text": "hi"})).unwrap();
        assert_eq!(argv, vec!["profile", "status", "hi"]);
        // required text missing
        assert!(status.to_argv(&json!({})).is_err());
    }

    #[test]
    fn toolspec_show_and_clear_have_no_args() {
        let defs = mcp_tool_defs();
        let show = defs.iter().find(|d| d.name == "discord_profile_show").unwrap();
        assert_eq!(show.to_argv(&json!({})).unwrap(), vec!["profile", "show"]);
        let clear = defs
            .iter()
            .find(|d| d.name == "discord_profile_status_clear")
            .unwrap();
        assert_eq!(clear.to_argv(&json!({})).unwrap(), vec!["profile", "status", "clear"]);
    }

    // ---- request mapping

    #[test]
    fn text_fields_map_to_v9_routes() {
        let (m, r, p) = text_request(&TextField::DisplayName, "Kai");
        assert_eq!((m, r), ("PATCH", "/users/@me"));
        assert_eq!(p, json!({"global_name": "Kai"}));
        let (m, r, p) = text_request(&TextField::Pronouns, "she/her");
        assert_eq!((m, r), ("PATCH", "/users/@me/profile"));
        assert_eq!(p, json!({"pronouns": "she/her"}));
        let (m, r, p) = text_request(&TextField::About, "hi");
        assert_eq!((m, r), ("PATCH", "/users/@me/profile"));
        assert_eq!(p, json!({"bio": "hi"}));
    }

    // ---- fix: argv flag injection guard

    #[test]
    fn safe_argv_value_rejects_double_dash_only() {
        assert!(safe_argv_value("text", "--account=work").is_err());
        assert!(safe_argv_value("text", "--dry-run").is_err());
        assert_eq!(safe_argv_value("text", "- item").unwrap(), "- item");
        assert_eq!(safe_argv_value("text", "-").unwrap(), "-");
        assert_eq!(safe_argv_value("text", "plain").unwrap(), "plain");
    }

    #[test]
    fn toolspec_to_argv_rejects_flag_injection_and_unknown_keys() {
        let defs = mcp_tool_defs();
        let about = defs
            .iter()
            .find(|d| d.name == "discord_profile_set_about")
            .unwrap();
        // a `--`-prefixed value must not land in argv as a flag
        let err = about.to_argv(&json!({"text": "--dry-run"})).unwrap_err();
        assert!(err.contains("--"), "{err}");
        // single leading dash is fine
        let argv = about.to_argv(&json!({"text": "- item"})).unwrap();
        assert_eq!(argv, vec!["profile", "set", "about", "- item"]);
        // unknown keys are rejected (strict, like the v0 check_keys)
        assert!(about.to_argv(&json!({"text": "hi", "bogus": 1})).is_err());
        // `dry_run` is allowed (ToolDef::argv_for injects the effective value)
        let argv = about.to_argv(&json!({"text": "hi", "dry_run": true})).unwrap();
        assert_eq!(argv, vec!["profile", "set", "about", "hi"]);
        // flag values are guarded too
        let status = defs
            .iter()
            .find(|d| d.name == "discord_profile_status")
            .unwrap();
        assert!(status.to_argv(&json!({"text": "hi", "expire": "--x"})).is_err());
        let argv = status
            .to_argv(&json!({"text": "hi", "emoji": "-x"}))
            .unwrap();
        assert_eq!(argv, vec!["profile", "status", "hi", "--emoji", "-x"]);
    }

    // ---- fix: read_source is https-only and capped without truncation

    #[test]
    fn read_source_refuses_plain_http() {
        let err = read_source("http://example.com/a.png").unwrap_err();
        assert!(err.contains("https"), "{err}");
    }

    #[test]
    fn read_capped_errors_on_excess_instead_of_truncating() {
        let data = vec![0u8; 11];
        // exactly at the cap is fine
        let out = read_capped(std::io::Cursor::new(&data), 11, "test").unwrap();
        assert_eq!(out.len(), 11);
        // one byte over is a clean error, not a silent truncation to 10
        let err = read_capped(std::io::Cursor::new(&data), 10, "test").unwrap_err();
        assert!(err.contains("cap"), "{err}");
    }

    #[test]
    fn read_source_local_file_cap_and_roundtrip() {
        let dir = std::env::temp_dir();
        // small local png reads fine
        let small = dir.join(format!("dc-test-small-{}.png", std::process::id()));
        std::fs::write(&small, png_of(10, 8)).unwrap();
        let bytes = read_source(small.to_str().unwrap()).unwrap();
        assert_eq!(bytes, png_of(10, 8));
        let (w, h, _) = process_image(&bytes, 64).unwrap();
        assert_eq!((w, h), (10, 8));
        std::fs::remove_file(&small).ok();
        // oversize local file (sparse) errors cleanly on the cap
        let big = dir.join(format!("dc-test-big-{}.bin", std::process::id()));
        let f = std::fs::File::create(&big).unwrap();
        f.set_len(MAX_IMAGE_BYTES + 1).unwrap();
        drop(f);
        let err = read_source(big.to_str().unwrap()).unwrap_err();
        assert!(err.contains("cap"), "{err}");
        std::fs::remove_file(&big).ok();
    }

    // ---- fix: decode limits

    #[test]
    fn process_image_rejects_over_dimension_limit() {
        // 8193 x 1 png: encodes small, but decode must hit the 8192 px cap
        let img = image::RgbaImage::from_pixel(MAX_IMAGE_DIM + 1, 1, image::Rgba([0u8, 0, 0, 255]));
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut buf, image::ImageFormat::Png)
            .unwrap();
        let err = process_image(&buf.into_inner(), 64).unwrap_err();
        assert!(err.contains("decode image"), "{err}");
    }

    // ---- fix: --expire overflow / cap

    #[test]
    fn duration_overflow_and_one_year_cap() {
        assert!(parse_duration("18446744073709551615m").is_err(), "u64::MAX minutes overflows");
        assert!(parse_duration("99999999999999999999d").is_err(), "over u64 parse");
        assert!(parse_duration("366d").is_err(), "over the 1-year cap");
        assert_eq!(parse_duration("365d").unwrap(), MAX_EXPIRE_SECS);
        assert_eq!(parse_duration("1h").unwrap(), 3600);
    }

    #[test]
    fn expires_at_checked_add() {
        assert!(expires_at(u64::MAX, 1).is_err());
        assert_eq!(expires_at(0, 3600).unwrap(), "1970-01-01T01:00:00Z");
    }

    // ---- fix: dry-run never fetches/decodes an image source

    #[test]
    fn dry_run_set_image_skips_fetch_and_decode() {
        let mut a = Args::defaults();
        // a path that does not exist: any fetch/read would error here
        a.rest = rest(&["set", "avatar", "/nonexistent-dc-test/nope.png"]);
        a.dry_run = true;
        let mut ctx = Ctx::new("not-a-real-token".to_string(), "http://127.0.0.1:9".to_string());
        let out = run(&a, &mut ctx).unwrap();
        assert!(out.contains("\"dry_run\":true"), "{out}");
        assert!(out.contains("not fetched under --dry-run"), "{out}");
        assert!(out.contains("/nonexistent-dc-test/nope.png"), "{out}");
        // banner arm too
        a.rest = rest(&["set", "banner", "http://127.0.0.1:9/x.png"]);
        let out = run(&a, &mut ctx).unwrap();
        assert!(out.contains("\"dry_run\":true"), "{out}");
        assert!(!out.contains("refusing plain-http"), "dry-run must not fetch: {out}");
    }

    #[test]
    fn image_dry_run_payload_names_the_source() {
        let p = image_dry_run_payload("avatar", "https://x/a.png");
        let s = p["avatar"].as_str().unwrap();
        assert!(s.contains("https://x/a.png") && s.contains("not fetched"), "{s}");
    }

    // ---- fix: a write the route contradicted is reported, not swallowed

    #[test]
    fn applied_mismatch_reports_a_contradicted_write() {
        let payload = json!({"global_name": "wanted"});
        let resp = json!({"global_name": "other"});
        assert_eq!(
            applied_mismatch(&payload, &resp),
            Some(("global_name".to_string(), "wanted".to_string(), "other".to_string()))
        );
    }

    #[test]
    fn applied_mismatch_reads_the_nested_user_profile() {
        // /users/@me/profile answers { user_profile: { ... } }
        let payload = json!({"pronouns": "they/them"});
        let resp = json!({"user_profile": {"pronouns": "she/her"}});
        assert_eq!(
            applied_mismatch(&payload, &resp),
            Some(("pronouns".to_string(), "they/them".to_string(), "she/her".to_string()))
        );
    }

    #[test]
    fn applied_mismatch_ignores_an_empty_echo() {
        // the blind route echoes "" whether or not the write landed (issue #2)
        let payload = json!({"pronouns": "they/them"});
        let resp = json!({"user_profile": {"pronouns": ""}});
        assert_eq!(applied_mismatch(&payload, &resp), None);
    }

    #[test]
    fn applied_mismatch_ignores_an_absent_key() {
        // the route need not echo the field: silence is not a contradiction
        let payload = json!({"pronouns": "she/her"});
        assert_eq!(applied_mismatch(&payload, &json!({"bio": "hi"})), None);
        assert_eq!(applied_mismatch(&payload, &Value::Null), None);
    }

    #[test]
    fn applied_mismatch_ignores_a_match() {
        let payload = json!({"pronouns": "she/her"});
        assert_eq!(
            applied_mismatch(&payload, &json!({"pronouns": "she/her"})),
            None
        );
        assert_eq!(
            applied_mismatch(&payload, &json!({"user_profile": {"pronouns": "she/her"}})),
            None
        );
    }

    #[test]
    fn applied_mismatch_skips_image_data_uris() {
        // an image write sends base64 the route never echoes back
        let payload = json!({"avatar": data_uri("image/png", b"foo")});
        assert_eq!(applied_mismatch(&payload, &json!({"avatar": "abc123"})), None);
    }

    #[test]
    fn applied_mismatch_needs_one_string_field() {
        // custom_status: null (status clear) and the numeric accent are not text
        assert_eq!(
            applied_mismatch(&json!({"custom_status": Value::Null}), &json!({"custom_status": "x"})),
            None
        );
        assert_eq!(
            applied_mismatch(&json!({"accent_color": 0xff8800}), &json!({"accent_color": 0})),
            None
        );
        assert_eq!(applied_mismatch(&json!({"a": "x", "b": "y"}), &json!({"a": "z"})), None);
    }

    // ---- fix: pronouns come from the id-scoped profile first

    #[test]
    fn pronouns_prefer_the_id_scoped_profile() {
        let idp = json!({"user_profile": {"pronouns": "she/her"}});
        let at_me = json!({"user_profile": {"pronouns": "they/them"}});
        let me = json!({"pronouns": "he/him"});
        assert_eq!(pick_pronouns(&idp, &at_me, &me), "she/her");
        assert_eq!(pick_pronouns(&Value::Null, &at_me, &me), "they/them");
        assert_eq!(pick_pronouns(&Value::Null, &Value::Null, &me), "he/him");
        assert_eq!(pick_pronouns(&Value::Null, &Value::Null, &Value::Null), "");
        // a null higher up does not blank a real value lower down
        assert_eq!(
            pick_pronouns(&json!({"user_profile": {"pronouns": Value::Null}}), &at_me, &me),
            "they/them"
        );
        // strict precedence: an empty string up top is a value, not a miss
        assert_eq!(
            pick_pronouns(&json!({"user_profile": {"pronouns": ""}}), &at_me, &me),
            ""
        );
    }

    #[test]
    fn bio_keeps_the_at_me_profile_first() {
        let at_me = json!({"user_profile": {"bio": "hello"}});
        let idp = json!({"user_profile": {"bio": "scoped"}});
        let me = json!({"bio": "user object"});
        assert_eq!(pick_bio(&at_me, &idp, &me), "hello");
        assert_eq!(pick_bio(&Value::Null, &idp, &me), "scoped");
        assert_eq!(pick_bio(&Value::Null, &Value::Null, &me), "user object");
        assert_eq!(pick_bio(&Value::Null, &Value::Null, &Value::Null), "");
    }

    // ---- fix round: the read path end to end, through render()

    /// The three objects a render test needs with no profile fields set:
    /// (me, /users/@me/profile, /users/@me/settings).
    fn empty_bodies() -> (Value, Value, Value) {
        (json!({"id": "42", "username": "kai"}), json!({}), json!({}))
    }

    fn render_json(me: &Value, prof: &Value, id_prof: &Value, settings: &Value) -> Value {
        serde_json::from_str(&render(me, prof, id_prof, settings, true)).unwrap()
    }

    fn pronouns_line(text: &str) -> String {
        text.lines()
            .find(|l| l.starts_with("pronouns: "))
            .unwrap_or("<no pronouns line>")
            .to_string()
    }

    #[test]
    fn render_reads_pronouns_from_the_id_scoped_profile() {
        let (me, prof, settings) = empty_bodies();
        let id_prof = json!({"user_profile": {"pronouns": "they/them"}});
        let text = render(&me, &prof, &id_prof, &settings, false);
        assert_eq!(pronouns_line(&text), "pronouns: they/them", "{text}");
        assert_eq!(
            render_json(&me, &prof, &id_prof, &settings)["pronouns"],
            "they/them"
        );
    }

    #[test]
    fn render_falls_back_to_the_at_me_profile() {
        let (me, _, settings) = empty_bodies();
        let prof = json!({"user_profile": {"pronouns": "they/them"}});
        let id_prof = json!({"user_profile": {}});
        let text = render(&me, &prof, &id_prof, &settings, false);
        assert_eq!(pronouns_line(&text), "pronouns: they/them", "{text}");
        assert_eq!(
            render_json(&me, &prof, &id_prof, &settings)["pronouns"],
            "they/them"
        );
        // a profile route that is missing entirely falls back too
        assert_eq!(
            render_json(&me, &Value::Null, &Value::Null, &settings)["pronouns"],
            ""
        );
    }

    #[test]
    fn render_falls_back_to_the_user_object() {
        let (mut me, prof, settings) = empty_bodies();
        me["pronouns"] = json!("they/them");
        let text = render(&me, &prof, &Value::Null, &settings, false);
        assert_eq!(pronouns_line(&text), "pronouns: they/them", "{text}");
        assert_eq!(
            render_json(&me, &prof, &Value::Null, &settings)["pronouns"],
            "they/them"
        );
    }

    #[test]
    fn render_shows_no_pronouns_when_no_route_carries_them() {
        let (me, prof, settings) = empty_bodies();
        let id_prof = json!({"user_profile": {}});
        let text = render(&me, &prof, &id_prof, &settings, false);
        assert_eq!(pronouns_line(&text), "pronouns: ", "{text}");
        assert_eq!(render_json(&me, &prof, &id_prof, &settings)["pronouns"], "");
    }

    // render takes (me, prof, id_prof) in that order: swap the two profiles and
    // both assertions below change, which is what pins the wiring
    #[test]
    fn render_prefers_the_id_scoped_profile_over_the_at_me_one() {
        let (me, _, settings) = empty_bodies();
        let prof = json!({"user_profile": {"pronouns": "on-me/on-me", "bio": "on me bio"}});
        let id_prof = json!({"user_profile": {"pronouns": "scoped/scoped", "bio": "scoped bio"}});
        let text = render(&me, &prof, &id_prof, &settings, false);
        assert_eq!(pronouns_line(&text), "pronouns: scoped/scoped", "{text}");
        // bio keeps the @me profile first, as before
        assert!(text.lines().any(|l| l == "about: on me bio"), "{text}");
    }

    #[test]
    fn render_full_profile_keeps_both_output_formats() {
        let me = json!({
            "id": "42",
            "username": "kai",
            "global_name": "Kai",
            "avatar": "av",
            "banner": "bn",
        });
        let prof = json!({"user_profile": {"bio": "hello", "pronouns": "she/her"}});
        let id_prof = json!({"user_profile": {"pronouns": "she/her"}});
        let settings =
            json!({"theme": "dark", "custom_status": {"text": "hi", "emoji_name": "😀"}});

        let text = render(&me, &prof, &id_prof, &settings, false);
        assert_eq!(
            text,
            [
                "display-name: Kai",
                "username: @kai",
                "pronouns: she/her",
                "about: hello",
                "avatar: https://cdn.discordapp.com/avatars/42/av.png?size=256",
                "banner: https://cdn.discordapp.com/banners/42/bn.png",
                "accent-color: (none)",
                "theme: dark",
                "custom-status: \"hi\" 😀",
            ]
            .join("\n")
        );

        let js = render_json(&me, &prof, &id_prof, &settings);
        let mut keys: Vec<&str> = js
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "about",
                "accent_color",
                "avatar",
                "banner",
                "custom_status",
                "display_name",
                "pronouns",
                "theme",
                "username",
            ]
        );
        assert_eq!(js["display_name"], "Kai");
        assert_eq!(js["username"], "kai");
        assert_eq!(js["pronouns"], "she/her");
        assert_eq!(js["about"], "hello");
        assert_eq!(
            js["avatar"],
            "https://cdn.discordapp.com/avatars/42/av.png?size=256"
        );
        assert_eq!(js["banner"], "https://cdn.discordapp.com/banners/42/bn.png");
        assert_eq!(js["accent_color"], "(none)");
        assert_eq!(js["theme"], "dark");
        assert_eq!(js["custom_status"], json!({"text": "hi", "emoji_name": "😀"}));
    }
}
