//! Operation handlers. Every write is planned first, previewed by default, and
//! executed only with the matching confirm token.

use crate::catalogue::{self, Effect};
use crate::config::{Approval, Config};
use crate::discord::{DcError, Discord};
use crate::resolve::{urlenc, Resolver};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

pub trait Watcher {
    fn wait(&self, channel: &str, since: Option<&str>, timeout: u64) -> Result<Value, DcError>;
    fn status(&self) -> Value;
}

#[derive(Debug, Clone)]
pub struct Pending {
    pub op: String,
    pub method: String,
    pub path: String,
    pub body: Option<Value>,
    pub raw_hash: String,
    pub actor_id: String,
    pub expires: u64,
    pub approved: bool,
    pub destructive: bool,
}

pub struct Ctx<'a> {
    pub discord: &'a Discord,
    pub config: &'a mut Config,
    pub pending: &'a mut HashMap<String, Pending>,
    pub watcher: Option<&'a dyn Watcher>,
    pub actor: Option<Value>,
}

struct Plan {
    method: String,
    path: String,
    body: Option<Value>,
    target: Value,
    raw: Option<(String, Vec<u8>)>,
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn hash_bytes(bytes: &[u8]) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    format!("{:016x}", h.finish())
}

fn needs_approval(op: &str, def: &catalogue::Operation, args: &Value) -> bool {
    if def.effect == Effect::Destructive {
        return true;
    }
    if matches!(op, "role_add" | "role_remove" | "role_create" | "role_edit" | "member_edit" | "nick") {
        return true;
    }
    if matches!(op, "send" | "reply" | "edit" | "forum_post") {
        let text = s(args, "text").or_else(|| s(args, "body")).unwrap_or_default();
        if text.contains("@everyone") || text.contains("@here") || text.matches("<@").count() > 5 {
            return true;
        }
    }
    false
}

fn hash_token(parts: &[&str]) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for p in parts {
        p.hash(&mut h);
    }
    format!("{:016x}", h.finish())
}

fn s(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(str::to_string).filter(|x| !x.is_empty())
}
fn req_s(args: &Value, key: &str) -> Result<String, DcError> {
    s(args, key).ok_or_else(|| DcError::new("bad_args", format!("missing required argument `{key}`")))
}
fn i(args: &Value, key: &str) -> Option<i64> {
    args.get(key).and_then(Value::as_i64)
}
fn b(args: &Value, key: &str) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn compact_message(m: &Value) -> Value {
    let author = m.get("author").cloned().unwrap_or(Value::Null);
    let mut out = json!({
        "id": m.get("id"),
        "author": {
            "id": author.get("id"),
            "name": author.get("global_name").and_then(Value::as_str)
                .or_else(|| author.get("username").and_then(Value::as_str)),
        },
        "content": m.get("content"),
        "timestamp": m.get("timestamp"),
    });
    if let Some(r) = m.get("message_reference") {
        out["reply_to"] = json!({"message_id": r.get("message_id"), "channel_id": r.get("channel_id")});
    }
    if let Some(t) = m.get("thread") {
        out["thread"] = json!({"id": t.get("id")});
    }
    if let Some(r) = m.get("reactions") {
        out["reactions"] = r.clone();
    }
    if let Some(a) = m.get("attachments").and_then(Value::as_array) {
        if !a.is_empty() {
            out["attachments"] = Value::Array(
                a.iter()
                    .map(|x| json!({"id": x.get("id"), "filename": x.get("filename"), "url": x.get("url")}))
                    .collect(),
            );
        }
    }
    out
}

fn compact_channel(c: &Value) -> Value {
    json!({
        "id": c.get("id"),
        "name": c.get("name"),
        "type": c.get("type"),
        "parent_id": c.get("parent_id"),
        "topic": c.get("topic"),
    })
}

fn multipart(fields: &[(&str, &str)], file: Option<(&str, &str, &[u8])>) -> (String, Vec<u8>) {
    let boundary = format!("----dcv2{}", now_secs());
    let mut body = Vec::new();
    for (k, v) in fields {
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n").as_bytes());
    }
    if let Some((name, filename, bytes)) = file {
        let ct = if filename.ends_with(".png") {
            "image/png"
        } else if filename.ends_with(".gif") {
            "image/gif"
        } else if filename.ends_with(".webp") {
            "image/webp"
        } else {
            "application/octet-stream"
        };
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\nContent-Type: {ct}\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

fn read_file(path: &str) -> Result<(String, Vec<u8>), DcError> {
    let bytes = std::fs::read(path).map_err(|e| DcError::new("bad_args", format!("cannot read {path}: {e}")))?;
    let name = std::path::Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file")
        .to_string();
    Ok((name, bytes))
}

fn data_uri(path: &str) -> Result<String, DcError> {
    let (name, bytes) = read_file(path)?;
    let mime = if name.ends_with(".png") {
        "image/png"
    } else if name.ends_with(".gif") {
        "image/gif"
    } else if name.ends_with(".webp") {
        "image/webp"
    } else {
        "image/jpeg"
    };
    Ok(format!("data:{mime};base64,{}", base64(&bytes)))
}

fn base64(bytes: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        out.push(T[(b[0] >> 2) as usize] as char);
        out.push(T[(((b[0] & 3) << 4) | (b[1] >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 { T[(((b[1] & 15) << 2) | (b[2] >> 6)) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[(b[2] & 63) as usize] as char } else { '=' });
    }
    out
}

impl<'a> Ctx<'a> {
    fn resolver(&self) -> Resolver<'_> {
        Resolver::new(self.discord, self.config)
    }

    fn actor(&mut self) -> Result<Value, DcError> {
        if let Some(a) = &self.actor {
            return Ok(a.clone());
        }
        let me = self.discord.request("GET", "/users/@me", None)?;
        self.actor = Some(me.clone());
        Ok(me)
    }

    fn plan(&mut self, op: &str, args: &Value) -> Result<Plan, DcError> {
        let r = self.resolver();
        let p = match op {
            "me" => Plan { method: "GET".into(), path: "/users/@me".into(), body: None, target: json!({"kind": "user", "id": "me"}), raw: None },
            "guilds" => {
                let limit = i(args, "limit").unwrap_or(100).clamp(1, 200);
                Plan { method: "GET".into(), path: format!("/users/@me/guilds?limit={limit}"), body: None, target: json!({"kind": "guilds"}), raw: None }
            }
            "guild" => {
                let g = r.resolve_guild(&req_s(args, "guild")?)?;
                Plan { method: "GET".into(), path: format!("/guilds/{}", g.id), body: None, target: json!({"kind": "guild", "id": g.id, "label": g.label}), raw: None }
            }
            "guild_edit" => {
                let g = r.resolve_guild(&req_s(args, "guild")?)?;
                let mut body = Map::new();
                if let Some(n) = s(args, "name") { body.insert("name".into(), json!(n)); }
                if let Some(d) = s(args, "description") { body.insert("description".into(), json!(d)); }
                Plan { method: "PATCH".into(), path: format!("/guilds/{}", g.id), body: Some(Value::Object(body)), target: json!({"kind": "guild", "id": g.id, "label": g.label}), raw: None }
            }
            "guild_leave" => {
                let g = r.resolve_guild(&req_s(args, "guild")?)?;
                Plan { method: "DELETE".into(), path: format!("/users/@me/guilds/{}", g.id), body: None, target: json!({"kind": "guild", "id": g.id, "label": g.label}), raw: None }
            }
            "channels" => {
                let g = r.resolve_guild(&req_s(args, "guild")?)?;
                Plan { method: "GET".into(), path: format!("/guilds/{}/channels", g.id), body: None, target: json!({"kind": "guild", "id": g.id, "label": g.label}), raw: None }
            }
            "channel" => {
                let c = r.resolve_channel(&req_s(args, "channel")?, None)?;
                Plan { method: "GET".into(), path: format!("/channels/{}", c.id), body: None, target: json!({"kind": "channel", "id": c.id, "label": c.label}), raw: None }
            }
            "channel_create" => {
                let g = r.resolve_guild(&req_s(args, "guild")?)?;
                let mut body = Map::new();
                body.insert("name".into(), json!(req_s(args, "name")?));
                body.insert("type".into(), json!(i(args, "type").unwrap_or(0)));
                if let Some(parent) = s(args, "parent") { body.insert("parent_id".into(), json!(parent)); }
                if let Some(topic) = s(args, "topic") { body.insert("topic".into(), json!(topic)); }
                Plan { method: "POST".into(), path: format!("/guilds/{}/channels", g.id), body: Some(Value::Object(body)), target: json!({"kind": "guild", "id": g.id, "label": g.label}), raw: None }
            }
            "channel_edit" => {
                let c = r.resolve_channel(&req_s(args, "channel")?, None)?;
                let mut body = Map::new();
                if let Some(n) = s(args, "name") { body.insert("name".into(), json!(n)); }
                if let Some(t) = s(args, "topic") { body.insert("topic".into(), json!(t)); }
                if let Some(p) = s(args, "parent") { body.insert("parent_id".into(), json!(p)); }
                if let Some(n) = args.get("nsfw").and_then(Value::as_bool) { body.insert("nsfw".into(), json!(n)); }
                Plan { method: "PATCH".into(), path: format!("/channels/{}", c.id), body: Some(Value::Object(body)), target: json!({"kind": "channel", "id": c.id, "label": c.label}), raw: None }
            }
            "channel_delete" => {
                let c = r.resolve_channel(&req_s(args, "channel")?, None)?;
                Plan { method: "DELETE".into(), path: format!("/channels/{}", c.id), body: None, target: json!({"kind": "channel", "id": c.id, "label": c.label}), raw: None }
            }
            "dms" => {
                let limit = i(args, "limit").unwrap_or(50).clamp(1, 200);
                Plan { method: "GET".into(), path: format!("/users/@me/channels?limit={limit}"), body: None, target: json!({"kind": "dms"}), raw: None }
            }
            "dm_open" => {
                let u = r.resolve_user(&req_s(args, "user")?, None)?;
                Plan {
                    method: "POST".into(),
                    path: "/users/@me/channels".into(),
                    body: Some(json!({"recipient_id": u.id})),
                    target: json!({"kind": "user", "id": u.id, "label": u.label}),
                    raw: None,
                }
            }
            "read" => {
                let c = r.resolve_channel(&req_s(args, "channel")?, None)?;
                let limit = i(args, "limit").unwrap_or(20).clamp(1, 100);
                let mut q = format!("?limit={limit}");
                for k in ["before", "after", "around"] {
                    if let Some(v) = s(args, k) { q.push_str(&format!("&{k}={v}")); }
                }
                Plan { method: "GET".into(), path: format!("/channels/{}/messages{q}", c.id), body: None, target: json!({"kind": "channel", "id": c.id, "label": c.label}), raw: None }
            }
            "message" => {
                let c = r.resolve_channel(&req_s(args, "channel")?, None)?;
                let m = r.resolve_message(&req_s(args, "message")?)?;
                Plan { method: "GET".into(), path: format!("/channels/{}/messages/{}", c.id, m.id), body: None, target: json!({"kind": "message", "id": m.id, "channel": c.id}), raw: None }
            }
            "search" => {
                let g = r.resolve_guild(&req_s(args, "guild")?)?;
                let q = req_s(args, "query")?;
                let limit = i(args, "limit").unwrap_or(25).clamp(1, 100);
                Plan { method: "GET".into(), path: format!("/guilds/{}/messages/search?content={}&limit={limit}", g.id, urlenc(&q)), body: None, target: json!({"kind": "guild", "id": g.id, "label": g.label}), raw: None }
            }
            "send" => {
                let c = r.resolve_channel(&req_s(args, "channel")?, None)?;
                let text = req_s(args, "text")?;
                let target = json!({"kind": "channel", "id": c.id, "label": c.label});
                if let Some(path) = s(args, "attachment") {
                    let (name, bytes) = read_file(&path)?;
                    let mut payload = Map::new();
                    payload.insert("content".into(), json!(text));
                    if let Some(mid) = s(args, "reply_to") {
                        payload.insert("message_reference".into(), json!({"message_id": mid, "channel_id": c.id}));
                    }
                    let (ct, body) = multipart(&[("payload_json", &Value::Object(payload).to_string())], Some(("files[0]", &name, &bytes)));
                    Plan { method: "POST".into(), path: format!("/channels/{}/messages", c.id), body: None, target, raw: Some((ct, body)) }
                } else {
                    let mut body = Map::new();
                    body.insert("content".into(), json!(text));
                    if let Some(mid) = s(args, "reply_to") {
                        body.insert("message_reference".into(), json!({"message_id": mid, "channel_id": c.id}));
                    }
                    Plan { method: "POST".into(), path: format!("/channels/{}/messages", c.id), body: Some(Value::Object(body)), target, raw: None }
                }
            }
            "reply" => {
                let c = r.resolve_channel(&req_s(args, "channel")?, None)?;
                let m = r.resolve_message(&req_s(args, "message")?)?;
                let body = json!({"content": req_s(args, "text")?, "message_reference": {"message_id": m.id, "channel_id": c.id}});
                Plan { method: "POST".into(), path: format!("/channels/{}/messages", c.id), body: Some(body), target: json!({"kind": "message", "id": m.id, "channel": c.id}), raw: None }
            }
            "edit" => {
                let c = r.resolve_channel(&req_s(args, "channel")?, None)?;
                let m = r.resolve_message(&req_s(args, "message")?)?;
                Plan { method: "PATCH".into(), path: format!("/channels/{}/messages/{}", c.id, m.id), body: Some(json!({"content": req_s(args, "text")?})), target: json!({"kind": "message", "id": m.id, "channel": c.id}), raw: None }
            }
            "delete" => {
                let c = r.resolve_channel(&req_s(args, "channel")?, None)?;
                let m = r.resolve_message(&req_s(args, "message")?)?;
                Plan { method: "DELETE".into(), path: format!("/channels/{}/messages/{}", c.id, m.id), body: None, target: json!({"kind": "message", "id": m.id, "channel": c.id}), raw: None }
            }
            "bulk_delete" => {
                let c = r.resolve_channel(&req_s(args, "channel")?, None)?;
                let ids: Vec<Value> = req_s(args, "messages")?.split(',').map(|x| json!(x.trim())).filter(|x| x.as_str().map(|s| !s.is_empty()).unwrap_or(false)).collect();
                Plan { method: "POST".into(), path: format!("/channels/{}/messages/bulk-delete", c.id), body: Some(json!({"messages": ids})), target: json!({"kind": "channel", "id": c.id, "label": c.label}), raw: None }
            }
            "react" | "unreact" => {
                let c = r.resolve_channel(&req_s(args, "channel")?, None)?;
                let m = r.resolve_message(&req_s(args, "message")?)?;
                let emoji = urlenc(&req_s(args, "emoji")?);
                let method = if op == "react" { "PUT" } else { "DELETE" };
                Plan { method: method.into(), path: format!("/channels/{}/messages/{}/reactions/{emoji}/@me", c.id, m.id), body: None, target: json!({"kind": "message", "id": m.id, "channel": c.id}), raw: None }
            }
            "reactions" => {
                let c = r.resolve_channel(&req_s(args, "channel")?, None)?;
                let m = r.resolve_message(&req_s(args, "message")?)?;
                Plan { method: "GET".into(), path: format!("/channels/{}/messages/{}/reactions", c.id, m.id), body: None, target: json!({"kind": "message", "id": m.id, "channel": c.id}), raw: None }
            }
            "pins" => {
                let c = r.resolve_channel(&req_s(args, "channel")?, None)?;
                Plan { method: "GET".into(), path: format!("/channels/{}/pins", c.id), body: None, target: json!({"kind": "channel", "id": c.id, "label": c.label}), raw: None }
            }
            "pin" | "unpin" => {
                let c = r.resolve_channel(&req_s(args, "channel")?, None)?;
                let m = r.resolve_message(&req_s(args, "message")?)?;
                let method = if op == "pin" { "PUT" } else { "DELETE" };
                Plan { method: method.into(), path: format!("/channels/{}/pins/{}", c.id, m.id), body: None, target: json!({"kind": "message", "id": m.id, "channel": c.id}), raw: None }
            }
            "typing" => {
                let c = r.resolve_channel(&req_s(args, "channel")?, None)?;
                Plan { method: "POST".into(), path: format!("/channels/{}/typing", c.id), body: None, target: json!({"kind": "channel", "id": c.id, "label": c.label}), raw: None }
            }
            "threads" => {
                let c = r.resolve_channel(&req_s(args, "channel")?, None)?;
                Plan { method: "GET".into(), path: format!("/channels/{}/threads/active", c.id), body: None, target: json!({"kind": "channel", "id": c.id, "label": c.label}), raw: None }
            }
            "thread_create" => {
                let c = r.resolve_channel(&req_s(args, "channel")?, None)?;
                let name = req_s(args, "name")?;
                if let Some(mid) = s(args, "message") {
                    Plan { method: "POST".into(), path: format!("/channels/{}/messages/{mid}/threads", c.id), body: Some(json!({"name": name})), target: json!({"kind": "channel", "id": c.id, "label": c.label}), raw: None }
                } else {
                    Plan { method: "POST".into(), path: format!("/channels/{}/threads", c.id), body: Some(json!({"name": name, "type": 11})), target: json!({"kind": "channel", "id": c.id, "label": c.label}), raw: None }
                }
            }
            "thread_join" | "thread_leave" => {
                let t = r.resolve_channel(&req_s(args, "thread")?, None)?;
                let method = if op == "thread_join" { "PUT" } else { "DELETE" };
                Plan { method: method.into(), path: format!("/channels/{}/thread-members/@me", t.id), body: None, target: json!({"kind": "thread", "id": t.id, "label": t.label}), raw: None }
            }
            "forum_posts" => {
                let c = r.resolve_channel(&req_s(args, "channel")?, None)?;
                let limit = i(args, "limit").unwrap_or(25).clamp(1, 100);
                Plan { method: "GET".into(), path: format!("/channels/{}/threads/active?limit={limit}", c.id), body: None, target: json!({"kind": "channel", "id": c.id, "label": c.label}), raw: None }
            }
            "forum_post" => {
                let c = r.resolve_channel(&req_s(args, "channel")?, None)?;
                let mut body = Map::new();
                body.insert("name".into(), json!(req_s(args, "title")?));
                body.insert("message".into(), json!({"content": req_s(args, "body")?}));
                if let Some(tags) = s(args, "tags") {
                    let ids: Vec<Value> = tags.split(',').map(|x| json!(x.trim())).collect();
                    body.insert("applied_tags".into(), Value::Array(ids));
                }
                Plan { method: "POST".into(), path: format!("/channels/{}/threads", c.id), body: Some(Value::Object(body)), target: json!({"kind": "channel", "id": c.id, "label": c.label}), raw: None }
            }
            "members" => {
                let g = r.resolve_guild(&req_s(args, "guild")?)?;
                let limit = i(args, "limit").unwrap_or(50).clamp(1, 1000);
                let mut path = format!("/guilds/{}/members?limit={limit}", g.id);
                if let Some(q) = s(args, "query") { path.push_str(&format!("&query={}", urlenc(&q))); }
                Plan { method: "GET".into(), path, body: None, target: json!({"kind": "guild", "id": g.id, "label": g.label}), raw: None }
            }
            "member" => {
                let g = r.resolve_guild(&req_s(args, "guild")?)?;
                let u = r.resolve_user(&req_s(args, "user")?, Some(&g.id))?;
                Plan { method: "GET".into(), path: format!("/guilds/{}/members/{}", g.id, u.id), body: None, target: json!({"kind": "user", "id": u.id, "label": u.label, "guild": g.id}), raw: None }
            }
            "member_edit" => {
                let g = r.resolve_guild(&req_s(args, "guild")?)?;
                let u = r.resolve_user(&req_s(args, "user")?, Some(&g.id))?;
                Plan { method: "PATCH".into(), path: format!("/guilds/{}/members/{}", g.id, u.id), body: Some(json!({"nick": req_s(args, "nick")?})), target: json!({"kind": "user", "id": u.id, "label": u.label, "guild": g.id}), raw: None }
            }
            "nick" => {
                let g = r.resolve_guild(&req_s(args, "guild")?)?;
                Plan { method: "PATCH".into(), path: format!("/guilds/{}/members/@me", g.id), body: Some(json!({"nick": req_s(args, "nick")?})), target: json!({"kind": "guild", "id": g.id, "label": g.label}), raw: None }
            }
            "roles" => {
                let g = r.resolve_guild(&req_s(args, "guild")?)?;
                Plan { method: "GET".into(), path: format!("/guilds/{}/roles", g.id), body: None, target: json!({"kind": "guild", "id": g.id, "label": g.label}), raw: None }
            }
            "role_add" | "role_remove" => {
                let g = r.resolve_guild(&req_s(args, "guild")?)?;
                let u = r.resolve_user(&req_s(args, "user")?, Some(&g.id))?;
                let role = r.resolve_role(&req_s(args, "role")?, &g.id)?;
                let method = if op == "role_add" { "PUT" } else { "DELETE" };
                Plan { method: method.into(), path: format!("/guilds/{}/members/{}/roles/{}", g.id, u.id, role.id), body: None, target: json!({"kind": "user", "id": u.id, "label": u.label, "role": role.id}), raw: None }
            }
            "role_create" => {
                let g = r.resolve_guild(&req_s(args, "guild")?)?;
                let mut body = Map::new();
                body.insert("name".into(), json!(req_s(args, "name")?));
                if let Some(c) = i(args, "color") { body.insert("color".into(), json!(c)); }
                if let Some(p) = s(args, "permissions") { body.insert("permissions".into(), json!(p)); }
                Plan { method: "POST".into(), path: format!("/guilds/{}/roles", g.id), body: Some(Value::Object(body)), target: json!({"kind": "guild", "id": g.id, "label": g.label}), raw: None }
            }
            "role_edit" => {
                let g = r.resolve_guild(&req_s(args, "guild")?)?;
                let role = r.resolve_role(&req_s(args, "role")?, &g.id)?;
                let mut body = Map::new();
                if let Some(n) = s(args, "name") { body.insert("name".into(), json!(n)); }
                if let Some(c) = i(args, "color") { body.insert("color".into(), json!(c)); }
                if let Some(p) = s(args, "permissions") { body.insert("permissions".into(), json!(p)); }
                Plan { method: "PATCH".into(), path: format!("/guilds/{}/roles/{}", g.id, role.id), body: Some(Value::Object(body)), target: json!({"kind": "role", "id": role.id, "label": role.label}), raw: None }
            }
            "role_delete" => {
                let g = r.resolve_guild(&req_s(args, "guild")?)?;
                let role = r.resolve_role(&req_s(args, "role")?, &g.id)?;
                Plan { method: "DELETE".into(), path: format!("/guilds/{}/roles/{}", g.id, role.id), body: None, target: json!({"kind": "role", "id": role.id, "label": role.label}), raw: None }
            }
            "kick" => {
                let g = r.resolve_guild(&req_s(args, "guild")?)?;
                let u = r.resolve_user(&req_s(args, "user")?, Some(&g.id))?;
                let mut path = format!("/guilds/{}/members/{}", g.id, u.id);
                if let Some(reason) = s(args, "reason") { path.push_str(&format!("?reason={}", urlenc(&reason))); }
                Plan { method: "DELETE".into(), path, body: None, target: json!({"kind": "user", "id": u.id, "label": u.label, "guild": g.id}), raw: None }
            }
            "ban" => {
                let g = r.resolve_guild(&req_s(args, "guild")?)?;
                let u = r.resolve_user(&req_s(args, "user")?, Some(&g.id))?;
                let mut path = format!("/guilds/{}/bans/{}", g.id, u.id);
                if let Some(reason) = s(args, "reason") { path.push_str(&format!("?reason={}", urlenc(&reason))); }
                let body = json!({"delete_message_seconds": i(args, "delete_message_seconds").unwrap_or(0)});
                Plan { method: "PUT".into(), path, body: Some(body), target: json!({"kind": "user", "id": u.id, "label": u.label, "guild": g.id}), raw: None }
            }
            "unban" => {
                let g = r.resolve_guild(&req_s(args, "guild")?)?;
                let q = req_s(args, "user")?;
                let uid = if q.chars().all(|c| c.is_ascii_digit()) && !q.is_empty() {
                    q
                } else {
                    let bans = self.discord.request("GET", &format!("/guilds/{}/bans", g.id), None)?;
                    let cands: Vec<(String, String)> = bans
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(|b| {
                                    let u = b.get("user")?;
                                    Some((
                                        u.get("id")?.as_str()?.to_string(),
                                        u.get("username")?.as_str()?.to_string(),
                                    ))
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    crate::resolve::pick(&cands, &q, "user")?.id
                };
                Plan { method: "DELETE".into(), path: format!("/guilds/{}/bans/{uid}", g.id), body: None, target: json!({"kind": "user", "id": uid, "guild": g.id}), raw: None }
            }
            "bans" => {
                let g = r.resolve_guild(&req_s(args, "guild")?)?;
                Plan { method: "GET".into(), path: format!("/guilds/{}/bans", g.id), body: None, target: json!({"kind": "guild", "id": g.id, "label": g.label}), raw: None }
            }
            "audit" => {
                let g = r.resolve_guild(&req_s(args, "guild")?)?;
                let limit = i(args, "limit").unwrap_or(25).clamp(1, 100);
                Plan { method: "GET".into(), path: format!("/guilds/{}/audit-logs?limit={limit}", g.id), body: None, target: json!({"kind": "guild", "id": g.id, "label": g.label}), raw: None }
            }
            "emojis" => {
                let g = r.resolve_guild(&req_s(args, "guild")?)?;
                Plan { method: "GET".into(), path: format!("/guilds/{}/emojis", g.id), body: None, target: json!({"kind": "guild", "id": g.id, "label": g.label}), raw: None }
            }
            "emoji_create" => {
                let g = r.resolve_guild(&req_s(args, "guild")?)?;
                let body = json!({"name": req_s(args, "name")?, "image": data_uri(&req_s(args, "image")?)?});
                Plan { method: "POST".into(), path: format!("/guilds/{}/emojis", g.id), body: Some(body), target: json!({"kind": "guild", "id": g.id, "label": g.label}), raw: None }
            }
            "emoji_delete" => {
                let g = r.resolve_guild(&req_s(args, "guild")?)?;
                let e = req_s(args, "emoji")?;
                Plan { method: "DELETE".into(), path: format!("/guilds/{}/emojis/{e}", g.id), body: None, target: json!({"kind": "emoji", "id": e, "guild": g.id}), raw: None }
            }
            "stickers" => {
                let g = r.resolve_guild(&req_s(args, "guild")?)?;
                Plan { method: "GET".into(), path: format!("/guilds/{}/stickers", g.id), body: None, target: json!({"kind": "guild", "id": g.id, "label": g.label}), raw: None }
            }
            "invites" => {
                let c = r.resolve_channel(&req_s(args, "channel")?, None)?;
                Plan { method: "GET".into(), path: format!("/channels/{}/invites", c.id), body: None, target: json!({"kind": "channel", "id": c.id, "label": c.label}), raw: None }
            }
            "invite_create" => {
                let c = r.resolve_channel(&req_s(args, "channel")?, None)?;
                let body = json!({"max_age": i(args, "max_age").unwrap_or(86400), "max_uses": i(args, "max_uses").unwrap_or(0)});
                Plan { method: "POST".into(), path: format!("/channels/{}/invites", c.id), body: Some(body), target: json!({"kind": "channel", "id": c.id, "label": c.label}), raw: None }
            }
            "invite_delete" => {
                let code = req_s(args, "invite")?;
                Plan { method: "DELETE".into(), path: format!("/invites/{code}"), body: None, target: json!({"kind": "invite", "id": code}), raw: None }
            }
            "events" => {
                let g = r.resolve_guild(&req_s(args, "guild")?)?;
                Plan { method: "GET".into(), path: format!("/guilds/{}/scheduled-events", g.id), body: None, target: json!({"kind": "guild", "id": g.id, "label": g.label}), raw: None }
            }
            "event_create" => {
                let g = r.resolve_guild(&req_s(args, "guild")?)?;
                let mut body = Map::new();
                body.insert("name".into(), json!(req_s(args, "name")?));
                body.insert("scheduled_start_time".into(), json!(req_s(args, "start")?));
                if let Some(e) = s(args, "end") { body.insert("scheduled_end_time".into(), json!(e)); }
                if let Some(d) = s(args, "description") { body.insert("description".into(), json!(d)); }
                if let Some(ch) = s(args, "channel") {
                    let c = r.resolve_channel(&ch, Some(&g.id))?;
                    body.insert("channel_id".into(), json!(c.id));
                    body.insert("entity_type".into(), json!(2));
                } else {
                    body.insert("entity_type".into(), json!(3));
                }
                Plan { method: "POST".into(), path: format!("/guilds/{}/scheduled-events", g.id), body: Some(Value::Object(body)), target: json!({"kind": "guild", "id": g.id, "label": g.label}), raw: None }
            }
            "event_delete" => {
                let g = r.resolve_guild(&req_s(args, "guild")?)?;
                let e = req_s(args, "event")?;
                Plan { method: "DELETE".into(), path: format!("/guilds/{}/scheduled-events/{e}", g.id), body: None, target: json!({"kind": "event", "id": e, "guild": g.id}), raw: None }
            }
            "voice_states" => {
                let g = r.resolve_guild(&req_s(args, "guild")?)?;
                Plan { method: "GET".into(), path: format!("/guilds/{}/voice-states/@me", g.id), body: None, target: json!({"kind": "guild", "id": g.id, "label": g.label}), raw: None }
            }
            "webhooks" => {
                let c = r.resolve_channel(&req_s(args, "channel")?, None)?;
                Plan { method: "GET".into(), path: format!("/channels/{}/webhooks", c.id), body: None, target: json!({"kind": "channel", "id": c.id, "label": c.label}), raw: None }
            }
            "webhook_create" => {
                let c = r.resolve_channel(&req_s(args, "channel")?, None)?;
                Plan { method: "POST".into(), path: format!("/channels/{}/webhooks", c.id), body: Some(json!({"name": req_s(args, "name")?})), target: json!({"kind": "channel", "id": c.id, "label": c.label}), raw: None }
            }
            "webhook_delete" => {
                let w = req_s(args, "webhook")?;
                Plan { method: "DELETE".into(), path: format!("/webhooks/{w}"), body: None, target: json!({"kind": "webhook", "id": w}), raw: None }
            }
            other => return Err(DcError::new("unknown_op", format!("no handler for `{other}`"))),
        };
        Ok(p)
    }

    fn read_result(&mut self, op: &str, plan: Plan) -> Result<Value, DcError> {
        let data = self.discord.request(&plan.method, &plan.path, plan.body)?;
        let data = match op {
            "read" | "pins" => match data {
                Value::Array(a) => Value::Array(a.iter().map(compact_message).collect()),
                other => other,
            },
            "message" => compact_message(&data),
            "channels" => match data {
                Value::Array(a) => Value::Array(a.iter().map(compact_channel).collect()),
                other => other,
            },
            "search" => {
                let msgs = data
                    .get("messages")
                    .and_then(Value::as_array)
                    .map(|rows| {
                        rows.iter()
                            .filter_map(|r| r.as_array().and_then(|a| a.first()).map(compact_message))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                json!({"total_results": data.get("total_results"), "messages": msgs})
            }
            _ => data,
        };
        Ok(json!({"ok": true, "actor": self.actor()?, "target": plan.target, "data": data}))
    }

    pub fn dispatch(&mut self, op: &str, args: &Value) -> Result<Value, DcError> {
        let Some(def) = catalogue::find(op) else {
            return Err(DcError::new("unknown_op", format!("unknown operation `{op}`; run `dc help`")));
        };
        // local operations
        match op {
            "aliases" => {
                return Ok(json!({"ok": true, "actor": self.actor()?, "data": self.config.aliases}));
            }
            "alias_set" => {
                let kind = req_s(args, "kind")?;
                if !["channel", "guild", "user", "role"].contains(&kind.as_str()) {
                    return Err(DcError::new("bad_args", "kind must be channel, guild, user or role"));
                }
                let alias = crate::config::Alias {
                    kind,
                    name: req_s(args, "name")?,
                    id: req_s(args, "id")?,
                    guild: s(args, "guild"),
                };
                self.config.set_alias(alias.clone());
                self.config.save().map_err(|e| DcError::new("internal", e))?;
                return Ok(json!({"ok": true, "actor": self.actor()?, "data": alias}));
            }
            "alias_remove" => {
                let removed = self.config.remove_alias(&req_s(args, "kind")?, &req_s(args, "name")?, s(args, "guild").as_deref());
                self.config.save().map_err(|e| DcError::new("internal", e))?;
                return Ok(json!({"ok": true, "actor": self.actor()?, "data": {"removed": removed}}));
            }
            "doctor" => {
                let me = self.discord.request("GET", "/users/@me", None)?;
                return Ok(json!({
                    "ok": true,
                    "actor": me,
                    "data": {
                        "profile": self.config.profile,
                        "approval": self.config.approval,
                        "port": self.config.port,
                        "aliases": self.config.aliases.len(),
                        "token_source": "resolved",
                    }
                }));
            }
            "gateway" => {
                let st = self.watcher.map(|w| w.status()).unwrap_or(json!({"connected": false}));
                return Ok(json!({"ok": true, "actor": self.actor()?, "data": st}));
            }
            "watch" => {
                let c = self.resolver().resolve_channel(&req_s(args, "channel")?, None)?;
                let since = s(args, "since");
                let timeout = i(args, "timeout").unwrap_or(25).clamp(1, 120) as u64;
                let data = match self.watcher {
                    Some(w) => w.wait(&c.id, since.as_deref(), timeout)?,
                    None => return Err(DcError::new("internal", "no gateway watcher in this process")),
                };
                return Ok(json!({"ok": true, "actor": self.actor()?, "target": {"kind": "channel", "id": c.id, "label": c.label}, "data": data}));
            }
            "resolve" => {
                let q = req_s(args, "query")?;
                let kind = s(args, "kind").unwrap_or_else(|| "channel".into());
                let r = self.resolver();
                let res = match kind.as_str() {
                    "channel" => r.resolve_channel(&q, None)?,
                    "guild" => r.resolve_guild(&q)?,
                    "user" => r.resolve_user(&q, None)?,
                    "message" => r.resolve_message(&q)?,
                    other => return Err(DcError::new("bad_args", format!("unknown kind `{other}`"))),
                };
                return Ok(json!({"ok": true, "actor": self.actor()?, "data": {"id": res.id, "kind": res.kind, "label": res.label}}));
            }
            _ => {}
        }

        let plan = self.plan(op, args)?;
        if def.effect == Effect::Read {
            return self.read_result(op, plan);
        }

        // write policy
        let actor_id = self.actor()?.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        let body_str = plan.body.as_ref().map(|b| b.to_string()).unwrap_or_default();
        let raw_hash = plan
            .raw
            .as_ref()
            .map(|(_, bytes)| hash_token(&[&format!("{}:{}", bytes.len(), hash_bytes(bytes))]))
            .unwrap_or_default();
        let execute = b(args, "execute");
        if !execute {
            let expires = now_secs() + 300;
            let token = hash_token(&[&actor_id, op, &plan.method, &plan.path, &body_str, &raw_hash, &expires.to_string()]);
            self.pending.insert(
                token.clone(),
                Pending {
                    op: op.into(),
                    method: plan.method.clone(),
                    path: plan.path.clone(),
                    body: plan.body.clone(),
                    raw_hash: raw_hash.clone(),
                    actor_id: actor_id.clone(),
                    expires,
                    approved: false,
                    destructive: needs_approval(op, def, args),
                },
            );
            return Ok(json!({
                "ok": true,
                "preview": true,
                "actor": self.actor()?,
                "target": plan.target,
                "request": {"method": plan.method, "path": plan.path, "body": plan.body},
                "confirm": token,
                "expires_in": 300,
                "next": format!("call again with execute=true and confirm={token}")
            }));
        }
        let confirm = req_s(args, "confirm")?;
        let Some(p) = self.pending.get(&confirm).cloned() else {
            return Err(DcError::new("confirm_mismatch", "unknown or expired confirm token; preview again"));
        };
        if p.expires < now_secs() {
            self.pending.remove(&confirm);
            return Err(DcError::new("confirm_mismatch", "confirm token expired; preview again"));
        }
        if p.op != op || p.path != plan.path || p.method != plan.method || p.body != plan.body || p.raw_hash != raw_hash {
            return Err(DcError::new("confirm_mismatch", "confirm token was issued for a different request"));
        }
        if p.actor_id != actor_id {
            return Err(DcError::new("confirm_mismatch", "confirm token was issued for a different actor"));
        }
        if p.destructive && self.config.approval == Approval::Destructive && !p.approved {
            return Ok(json!({
                "ok": true,
                "approval_required": confirm,
                "actor": self.actor()?,
                "target": plan.target,
                "next": format!("operator runs `dc approve {confirm}` then retry with execute=true and confirm={confirm}")
            }));
        }
        let data = match plan.raw {
            Some((ct, bytes)) => self.discord.request_bytes(&plan.method, &plan.path, &ct, &bytes)?,
            None => self.discord.request(&plan.method, &plan.path, plan.body)?,
        };
        self.pending.remove(&confirm);
        let data = if op == "send" || op == "reply" || op == "edit" || op == "forum_post" {
            compact_message(&data)
        } else {
            data
        };
        Ok(json!({"ok": true, "executed": true, "actor": self.actor()?, "target": plan.target, "data": data}))
    }

    pub fn approve(&mut self, token: &str) -> Result<Value, DcError> {
        match self.pending.get_mut(token) {
            Some(p) if p.expires >= now_secs() => {
                p.approved = true;
                Ok(json!({"ok": true, "approved": token}))
            }
            _ => Err(DcError::new("confirm_mismatch", "unknown or expired approval token")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_encodes() {
        assert_eq!(base64(b"Man"), "TWFu");
        assert_eq!(base64(b"Ma"), "TWE=");
        assert_eq!(base64(b"M"), "TQ==");
    }

    #[test]
    fn compact_message_keeps_reply_and_attachments() {
        let m = json!({
            "id": "1",
            "author": {"id": "u1", "username": "bob"},
            "content": "hi",
            "timestamp": "t",
            "message_reference": {"message_id": "0", "channel_id": "c"},
            "attachments": [{"id": "a", "filename": "x.png", "url": "u"}]
        });
        let c = compact_message(&m);
        assert_eq!(c["reply_to"]["message_id"], "0");
        assert_eq!(c["attachments"][0]["filename"], "x.png");
        assert_eq!(c["author"]["name"], "bob");
    }

    #[test]
    fn multipart_has_boundary_and_file() {
        let (ct, body) = multipart(&[("payload_json", "{}")], Some(("files[0]", "a.png", b"PNG")));
        assert!(ct.starts_with("multipart/form-data; boundary="));
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("filename=\"a.png\""));
        assert!(text.contains("payload_json"));
    }
}
