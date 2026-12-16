//! Target resolution: ids, links, names and local aliases. Never guesses.

use crate::config::Config;
use crate::discord::{DcError, Discord};
use serde_json::{json, Value};

#[derive(Debug, Clone, PartialEq)]
pub struct Resolved {
    pub id: String,
    pub kind: &'static str,
    pub label: String,
    pub guild: Option<String>,
}

pub struct Resolver<'a> {
    pub discord: &'a Discord,
    pub config: &'a Config,
}

fn is_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 21 && s.chars().all(|c| c.is_ascii_digit())
}

/// Extract ids from a Discord link: /channels/<guild>/<channel>[/<message>].
pub fn parse_link(s: &str) -> Option<(Option<String>, Option<String>, Option<String>)> {
    let idx = s.find("/channels/")?;
    let rest = &s[idx + "/channels/".len()..];
    let mut parts = rest.split(['/', '?', '#']);
    let guild = parts.next().filter(|p| is_id(p)).map(str::to_string);
    let channel = parts.next().filter(|p| is_id(p)).map(str::to_string);
    let message = parts.next().filter(|p| is_id(p)).map(str::to_string);
    if guild.is_none() && channel.is_none() {
        return None;
    }
    Some((guild, channel, message))
}

/// Pick exactly one candidate by exact name, then substring. Ambiguity is an error.
pub fn pick(
    candidates: &[(String, String)],
    query: &str,
    kind: &'static str,
) -> Result<Resolved, DcError> {
    let q = query.trim().to_ascii_lowercase();
    let exact: Vec<&(String, String)> = candidates
        .iter()
        .filter(|(_, label)| label.eq_ignore_ascii_case(query.trim()))
        .collect();
    let hits: Vec<&(String, String)> = if !exact.is_empty() {
        exact
    } else {
        candidates
            .iter()
            .filter(|(_, label)| label.to_ascii_lowercase().contains(&q))
            .collect()
    };
    match hits.len() {
        0 => Err(DcError::new(
            "not_found",
            format!("no {kind} matches `{query}`"),
        )),
        1 => Ok(Resolved {
            id: hits[0].0.clone(),
            kind,
            label: hits[0].1.clone(),
            guild: None,
        }),
        _ => {
            let list: Vec<Value> = hits
                .iter()
                .take(10)
                .map(|(id, label)| json!({"id": id, "label": label}))
                .collect();
            Err(DcError::new(
                "ambiguous_target",
                format!(
                    "`{query}` matches {} {kind}s; choose one: {}",
                    hits.len(),
                    serde_json::to_string(&list).unwrap_or_default()
                ),
            ))
        }
    }
}

impl<'a> Resolver<'a> {
    pub fn new(discord: &'a Discord, config: &'a Config) -> Self {
        Resolver { discord, config }
    }

    fn alias_id(&self, kind: &str, query: &str, guild: Option<&str>) -> Option<String> {
        if let Some(a) = self.config.alias(kind, query, guild) {
            return Some(a.id.clone());
        }
        if guild.is_some() {
            if let Some(a) = self.config.alias(kind, query, None) {
                return Some(a.id.clone());
            }
        }
        None
    }

    pub fn resolve_guild(&self, query: &str) -> Result<Resolved, DcError> {
        let q = query.trim().trim_start_matches('<').trim_end_matches('>');
        if is_id(q) {
            return Ok(Resolved { id: q.into(), kind: "guild", label: q.into(), guild: None });
        }
        if let Some((Some(g), _, _)) = parse_link(q) {
            return Ok(Resolved { id: g.clone(), kind: "guild", label: g, guild: None });
        }
        if let Some(id) = self.alias_id("guild", q, None) {
            let v = self.discord.request("GET", &format!("/guilds/{id}"), None).map_err(|e| {
                if e.status == Some(404) {
                    DcError::new("stale_alias", format!("alias `{q}` points to missing guild {id}"))
                } else {
                    e
                }
            })?;
            let label = v.get("name").and_then(Value::as_str).unwrap_or(&id).to_string();
            return Ok(Resolved { id, kind: "guild", label, guild: None });
        }
        let guilds = self.discord.request("GET", "/users/@me/guilds?limit=200", None)?;
        let cands: Vec<(String, String)> = guilds
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|g| {
                        Some((
                            g.get("id")?.as_str()?.to_string(),
                            g.get("name")?.as_str()?.to_string(),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        pick(&cands, q, "guild")
    }

    pub fn resolve_channel(&self, query: &str, guild_hint: Option<&str>) -> Result<Resolved, DcError> {
        let q = query.trim().trim_start_matches('<').trim_end_matches('>');
        if is_id(q) {
            return Ok(Resolved { id: q.into(), kind: "channel", label: q.into(), guild: guild_hint.map(str::to_string) });
        }
        if let Some((g, Some(c), _)) = parse_link(q) {
            return Ok(Resolved { id: c, kind: "channel", label: q.into(), guild: g });
        }
        if let Some(id) = self.alias_id("channel", q, guild_hint) {
            let v = self.discord.request("GET", &format!("/channels/{id}"), None).map_err(|e| {
                if e.status == Some(404) {
                    DcError::new("stale_alias", format!("alias `{q}` points to missing channel {id}"))
                } else {
                    e
                }
            })?;
            let label = v
                .get("name")
                .and_then(Value::as_str)
                .map(|n| format!("#{n}"))
                .unwrap_or_else(|| id.clone());
            return Ok(Resolved { id, kind: "channel", label, guild: guild_hint.map(str::to_string) });
        }
        // "guild/channel" form
        let (guild_part, name_part) = match q.split_once('/') {
            Some((g, c)) => (Some(g), c),
            None => (guild_hint, q),
        };
        if let Some(gq) = guild_part {
            let guild = self.resolve_guild(gq)?;
            let chans = self.discord.request("GET", &format!("/guilds/{}/channels", guild.id), None)?;
            let cands: Vec<(String, String)> = chans
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|c| {
                            Some((
                                c.get("id")?.as_str()?.to_string(),
                                c.get("name")?.as_str()?.to_string(),
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let mut r = pick(&cands, name_part, "channel")?;
            r.guild = Some(guild.id);
            return Ok(r);
        }
        // DM recipients
        let dms = self.discord.request("GET", "/users/@me/channels", None)?;
        let cands: Vec<(String, String)> = dms
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|c| {
                        let id = c.get("id")?.as_str()?.to_string();
                        let label = c
                            .get("recipients")
                            .and_then(Value::as_array)
                            .and_then(|r| r.first())
                            .and_then(|u| {
                                u.get("global_name")
                                    .and_then(Value::as_str)
                                    .or_else(|| u.get("username").and_then(Value::as_str))
                            })
                            .unwrap_or("DM")
                            .to_string();
                        Some((id, label))
                    })
                    .collect()
            })
            .unwrap_or_default();
        match pick(&cands, q, "channel") {
            Ok(r) => return Ok(r),
            Err(e) if e.code == "ambiguous_target" => return Err(e),
            Err(_) => {}
        }
        // Search every server's channels by name; include the server in the label
        // so ambiguity across servers is visible.
        let guilds = self.discord.request("GET", "/users/@me/guilds?limit=200", None)?;
        let mut all: Vec<(String, String)> = Vec::new();
        let mut guild_of: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        for g in guilds.as_array().into_iter().flatten() {
            let gid = g.get("id").and_then(Value::as_str).unwrap_or("");
            let gname = g.get("name").and_then(Value::as_str).unwrap_or(gid);
            if gid.is_empty() {
                continue;
            }
            let chans = self.discord.request("GET", &format!("/guilds/{gid}/channels"), None)?;
            for c in chans.as_array().into_iter().flatten() {
                if let (Some(id), Some(name)) = (
                    c.get("id").and_then(Value::as_str),
                    c.get("name").and_then(Value::as_str),
                ) {
                    all.push((id.to_string(), format!("{gname} #{name}")));
                    guild_of.insert(id.to_string(), gid.to_string());
                }
            }
        }
        let mut r = pick(&all, q, "channel")?;
        r.guild = guild_of.get(&r.id).cloned();
        Ok(r)
    }

    pub fn resolve_user(&self, query: &str, guild_hint: Option<&str>) -> Result<Resolved, DcError> {
        let q = query.trim().trim_start_matches("<@").trim_end_matches('>').trim_start_matches('!');
        if is_id(q) {
            return Ok(Resolved { id: q.into(), kind: "user", label: q.into(), guild: guild_hint.map(str::to_string) });
        }
        if let Some(id) = self.alias_id("user", q, guild_hint) {
            return Ok(Resolved { id, kind: "user", label: q.into(), guild: guild_hint.map(str::to_string) });
        }
        if let Some(gq) = guild_hint {
            let guild = self.resolve_guild(gq)?;
            let members = self
                .discord
                .request("GET", &format!("/guilds/{}/members/search?limit=100&query={}", guild.id, urlenc(q)), None)?;
            let cands: Vec<(String, String)> = members
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|m| {
                            let u = m.get("user")?;
                            let id = u.get("id")?.as_str()?.to_string();
                            let label = m
                                .get("nick")
                                .and_then(Value::as_str)
                                .or_else(|| u.get("global_name").and_then(Value::as_str))
                                .or_else(|| u.get("username").and_then(Value::as_str))
                                .unwrap_or(&id)
                                .to_string();
                            Some((id, label))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let mut r = pick(&cands, q, "user")?;
            r.guild = Some(guild.id);
            return Ok(r);
        }
        // DM recipients and self
        let me = self.discord.request("GET", "/users/@me", None)?;
        let mut cands: Vec<(String, String)> = Vec::new();
        if let (Some(id), Some(name)) = (
            me.get("id").and_then(Value::as_str),
            me.get("global_name").and_then(Value::as_str).or_else(|| me.get("username").and_then(Value::as_str)),
        ) {
            cands.push((id.to_string(), name.to_string()));
        }
        let dms = self.discord.request("GET", "/users/@me/channels", None)?;
        for c in dms.as_array().into_iter().flatten() {
            for u in c.get("recipients").and_then(Value::as_array).into_iter().flatten() {
                if let (Some(id), Some(name)) = (
                    u.get("id").and_then(Value::as_str),
                    u.get("global_name").and_then(Value::as_str).or_else(|| u.get("username").and_then(Value::as_str)),
                ) {
                    cands.push((id.to_string(), name.to_string()));
                }
            }
        }
        match pick(&cands, q, "user") {
            Ok(r) => return Ok(r),
            Err(e) if e.code == "ambiguous_target" => return Err(e),
            Err(_) => {}
        }
        // No existing DM: search members across servers.
        let guilds = self.discord.request("GET", "/users/@me/guilds?limit=200", None)?;
        let mut all: Vec<(String, String)> = Vec::new();
        let mut guild_of: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        for g in guilds.as_array().into_iter().flatten() {
            let gid = g.get("id").and_then(Value::as_str).unwrap_or("");
            let gname = g.get("name").and_then(Value::as_str).unwrap_or(gid);
            if gid.is_empty() {
                continue;
            }
            let members = self
                .discord
                .request("GET", &format!("/guilds/{gid}/members/search?limit=100&query={}", urlenc(q)), None)?;
            for m in members.as_array().into_iter().flatten() {
                if let Some(u) = m.get("user") {
                    if let (Some(id), Some(name)) = (
                        u.get("id").and_then(Value::as_str),
                        m.get("nick")
                            .and_then(Value::as_str)
                            .or_else(|| u.get("global_name").and_then(Value::as_str))
                            .or_else(|| u.get("username").and_then(Value::as_str)),
                    ) {
                        all.push((id.to_string(), format!("{gname} @{name}")));
                        guild_of.insert(id.to_string(), gid.to_string());
                    }
                }
            }
        }
        let mut r = pick(&all, q, "user")?;
        r.guild = guild_of.get(&r.id).cloned();
        Ok(r)
    }

    pub fn resolve_message(&self, query: &str) -> Result<Resolved, DcError> {
        let q = query.trim();
        if is_id(q) {
            return Ok(Resolved { id: q.into(), kind: "message", label: q.into(), guild: None });
        }
        if let Some((_, _, Some(m))) = parse_link(q) {
            return Ok(Resolved { id: m.clone(), kind: "message", label: m, guild: None });
        }
        Err(DcError::new("not_found", format!("`{query}` is not a message id or link")))
    }

    pub fn resolve_role(&self, query: &str, guild: &str) -> Result<Resolved, DcError> {
        let q = query.trim();
        if is_id(q) {
            return Ok(Resolved { id: q.into(), kind: "role", label: q.into(), guild: Some(guild.into()) });
        }
        if let Some(id) = self.alias_id("role", q, Some(guild)) {
            return Ok(Resolved { id, kind: "role", label: q.into(), guild: Some(guild.into()) });
        }
        let roles = self.discord.request("GET", &format!("/guilds/{guild}/roles"), None)?;
        let cands: Vec<(String, String)> = roles
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|r| Some((r.get("id")?.as_str()?.to_string(), r.get("name")?.as_str()?.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        let mut r = pick(&cands, q, "role")?;
        r.guild = Some(guild.into());
        Ok(r)
    }
}

pub fn urlenc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_links() {
        assert_eq!(
            parse_link("https://discord.com/channels/1/2/3"),
            Some((Some("1".into()), Some("2".into()), Some("3".into())))
        );
        assert_eq!(parse_link("https://discord.com/channels/@me"), None);
    }

    #[test]
    fn pick_unique_and_exact() {
        let c = vec![
            ("1".into(), "general".into()),
            ("2".into(), "general-chat".into()),
        ];
        assert_eq!(pick(&c, "general", "channel").unwrap().id, "1");
        assert_eq!(pick(&c, "chat", "channel").unwrap().id, "2");
    }

    #[test]
    fn pick_ambiguous_lists_candidates() {
        let c = vec![("1".into(), "general".into()), ("2".into(), "general".into())];
        let e = pick(&c, "general", "channel").unwrap_err();
        assert_eq!(e.code, "ambiguous_target");
        assert!(e.message.contains("\"id\":\"1\"") && e.message.contains("\"id\":\"2\""));
    }

    #[test]
    fn pick_missing_is_not_found() {
        let c = vec![("1".into(), "general".into())];
        assert_eq!(pick(&c, "random", "channel").unwrap_err().code, "not_found");
    }
}
