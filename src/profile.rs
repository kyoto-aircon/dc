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
/// Cap on a fetched remote image, so a hostile URL cannot OOM the daemon.
const MAX_IMAGE_BYTES: u64 = 25 * 1024 * 1024;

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
/// NOTE (integration): parse_args() in main.rs currently exits on unknown
/// dash-flags, so --emoji/--expire only reach this function once parse_args
/// forwards unrecognized flags into rest (Phase 1 owns parse_args).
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

/// Decode any supported image, shrink it to fit `max_side` on the longest side
/// (aspect preserved), re-encode as PNG. Returns (width, height, png bytes).
fn process_image(bytes: &[u8], max_side: u32) -> Result<(u32, u32, Vec<u8>), String> {
    use image::GenericImageView;
    let img = image::load_from_memory(bytes).map_err(|e| format!("decode image: {e}"))?;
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

/// Local path, or http(s) URL fetched with a size cap.
fn read_source(src: &str) -> Result<Vec<u8>, String> {
    if src.starts_with("http://") || src.starts_with("https://") {
        let resp = ureq::get(src)
            .set("User-Agent", crate::UA)
            .timeout(Duration::from_secs(20))
            .call()
            .map_err(|e| format!("fetch {src}: {e}"))?;
        let mut bytes = Vec::new();
        resp.into_reader()
            .take(MAX_IMAGE_BYTES)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("read {src}: {e}"))?;
        Ok(bytes)
    } else {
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
    Ok(n * mult)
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
        ctx.call(m, r, Some(p.clone()))?;
        if a.json {
            out.push(
                json!({"ok": true, "method": m, "route": r, "payload": sanitize_payload(p)})
                    .to_string(),
            );
        } else {
            out.push(format!("ok {m} {r}"));
        }
    }
    if let Some(n) = note {
        out.push(n);
    }
    Ok(out.join("\n"))
}

fn show(ctx: &mut Ctx, as_json: bool) -> Result<String, String> {
    let me = ctx.call("GET", "/users/@me", None)?;
    // profile/settings are best-effort reads: tolerate a missing section
    let prof = ctx.call("GET", "/users/@me/profile", None).unwrap_or(Value::Null);
    let settings = ctx.call("GET", "/users/@me/settings", None).unwrap_or(Value::Null);
    let up = prof.get("user_profile").cloned().unwrap_or(Value::Null);

    let id = me.get("id").and_then(Value::as_str).unwrap_or("");
    let username = me.get("username").and_then(Value::as_str).unwrap_or("?");
    let display = me
        .get("global_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let pronouns = up
        .get("pronouns")
        .or_else(|| me.get("pronouns"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let bio = up
        .get("bio")
        .or_else(|| me.get("bio"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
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
        return Ok(json!({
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
        .to_string());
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
    Ok([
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
    .join("\n"))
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
                cs["expires_at"] = json!(iso8601_utc(now + secs));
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
    pub fn to_argv(&self, input: &Value) -> Result<Vec<String>, String> {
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
                    argv.push(v.to_string());
                }
                ArgSpec::Flag(field, flag) => {
                    if let Some(v) = input.get(*field).and_then(Value::as_str) {
                        argv.push(flag.to_string());
                        argv.push(v.to_string());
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
                "properties": {"source": {"type": "string", "description": "Local file path or http(s) URL of the image"}},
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
                "properties": {"source": {"type": "string", "description": "Local file path or http(s) URL of the image"}},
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
}
