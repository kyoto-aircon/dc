//! Single source of truth for every dc operation. CLI help, JSON schemas and
//! MCP tools are all generated from this table.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    Core,
    Messages,
    Channels,
    Guilds,
    Members,
    Moderation,
    Expressions,
    Events,
    Local,
}

impl Group {
    pub fn as_str(self) -> &'static str {
        match self {
            Group::Core => "core",
            Group::Messages => "messages",
            Group::Channels => "channels",
            Group::Guilds => "guilds",
            Group::Members => "members",
            Group::Moderation => "moderation",
            Group::Expressions => "expressions",
            Group::Events => "events",
            Group::Local => "local",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    Read,
    Write,
    Destructive,
}

impl Effect {
    pub fn as_str(self) -> &'static str {
        match self {
            Effect::Read => "read",
            Effect::Write => "write",
            Effect::Destructive => "destructive",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Str,
    Int,
    Bool,
}

#[derive(Debug, Clone, Copy)]
pub struct Param {
    pub name: &'static str,
    pub kind: Kind,
    pub required: bool,
    pub desc: &'static str,
}

#[derive(Debug, Clone, Copy)]
pub struct Operation {
    pub name: &'static str,
    pub group: Group,
    pub summary: &'static str,
    pub params: &'static [Param],
    pub effect: Effect,
}

const fn p(name: &'static str, kind: Kind, required: bool, desc: &'static str) -> Param {
    Param { name, kind, required, desc }
}

use Kind::{Bool, Int, Str};

const EXECUTE: Param = p("execute", Bool, false, "perform the write instead of previewing it");
const CONFIRM: Param = p("confirm", Str, false, "token returned by the preview");

pub static OPS: &[Operation] = &[
    Operation { name: "me", group: Group::Core, summary: "Identity of the account behind the token", params: &[], effect: Effect::Read },
    Operation { name: "guilds", group: Group::Core, summary: "List servers the account is in", params: &[p("limit", Int, false, "max servers (default 100)")], effect: Effect::Read },
    Operation { name: "guild", group: Group::Guilds, summary: "Get one server", params: &[p("guild", Str, true, "server id, name or alias")], effect: Effect::Read },
    Operation { name: "guild_edit", group: Group::Guilds, summary: "Edit server name or description", params: &[p("guild", Str, true, "server"), p("name", Str, false, "new name"), p("description", Str, false, "new description"), EXECUTE, CONFIRM], effect: Effect::Write },
    Operation { name: "guild_leave", group: Group::Guilds, summary: "Leave a server", params: &[p("guild", Str, true, "server"), EXECUTE, CONFIRM], effect: Effect::Destructive },
    Operation { name: "channels", group: Group::Channels, summary: "List channels in a server", params: &[p("guild", Str, true, "server")], effect: Effect::Read },
    Operation { name: "channel", group: Group::Channels, summary: "Get one channel", params: &[p("channel", Str, true, "channel id, name, link or alias")], effect: Effect::Read },
    Operation { name: "channel_create", group: Group::Channels, summary: "Create a channel", params: &[p("guild", Str, true, "server"), p("name", Str, true, "channel name"), p("type", Int, false, "0 text, 2 voice, 4 category, 5 announcement, 15 forum"), p("parent", Str, false, "category id"), p("topic", Str, false, "topic"), EXECUTE, CONFIRM], effect: Effect::Write },
    Operation { name: "channel_edit", group: Group::Channels, summary: "Edit a channel", params: &[p("channel", Str, true, "channel"), p("name", Str, false, "new name"), p("topic", Str, false, "new topic"), p("parent", Str, false, "category id"), p("nsfw", Bool, false, "age restricted"), EXECUTE, CONFIRM], effect: Effect::Write },
    Operation { name: "channel_delete", group: Group::Channels, summary: "Delete a channel", params: &[p("channel", Str, true, "channel"), EXECUTE, CONFIRM], effect: Effect::Destructive },
    Operation { name: "dms", group: Group::Core, summary: "List DM and group channels", params: &[p("limit", Int, false, "max channels (default 50)")], effect: Effect::Read },
    Operation { name: "dm_open", group: Group::Core, summary: "Open or reuse a DM channel with a user", params: &[p("user", Str, true, "user id, name or alias"), EXECUTE, CONFIRM], effect: Effect::Write },
    Operation { name: "resolve", group: Group::Core, summary: "Resolve a name, id, link or alias without guessing", params: &[p("query", Str, true, "what to resolve"), p("kind", Str, false, "channel, guild, user or message")], effect: Effect::Read },
    Operation { name: "read", group: Group::Messages, summary: "Read recent messages in a channel", params: &[p("channel", Str, true, "channel"), p("limit", Int, false, "1-100 (default 20)"), p("before", Str, false, "message id"), p("after", Str, false, "message id"), p("around", Str, false, "message id"), p("fresh", Bool, false, "bypass cache")], effect: Effect::Read },
    Operation { name: "message", group: Group::Messages, summary: "Get one message", params: &[p("channel", Str, true, "channel"), p("message", Str, true, "message id")], effect: Effect::Read },
    Operation { name: "search", group: Group::Messages, summary: "Search messages in a server", params: &[p("guild", Str, true, "server"), p("query", Str, true, "search text"), p("limit", Int, false, "max results (default 25)")], effect: Effect::Read },
    Operation { name: "send", group: Group::Messages, summary: "Send a message", params: &[p("channel", Str, true, "channel"), p("text", Str, true, "message text"), p("reply_to", Str, false, "message id to reply to"), p("attachment", Str, false, "local file path to attach"), EXECUTE, CONFIRM], effect: Effect::Write },
    Operation { name: "reply", group: Group::Messages, summary: "Reply to a message", params: &[p("channel", Str, true, "channel"), p("message", Str, true, "message id"), p("text", Str, true, "reply text"), EXECUTE, CONFIRM], effect: Effect::Write },
    Operation { name: "edit", group: Group::Messages, summary: "Edit a message", params: &[p("channel", Str, true, "channel"), p("message", Str, true, "message id"), p("text", Str, true, "new text"), EXECUTE, CONFIRM], effect: Effect::Write },
    Operation { name: "delete", group: Group::Messages, summary: "Delete a message", params: &[p("channel", Str, true, "channel"), p("message", Str, true, "message id"), EXECUTE, CONFIRM], effect: Effect::Destructive },
    Operation { name: "bulk_delete", group: Group::Messages, summary: "Delete many messages in one call", params: &[p("channel", Str, true, "channel"), p("messages", Str, true, "comma-separated message ids"), EXECUTE, CONFIRM], effect: Effect::Destructive },
    Operation { name: "react", group: Group::Messages, summary: "Add a reaction", params: &[p("channel", Str, true, "channel"), p("message", Str, true, "message id"), p("emoji", Str, true, "unicode emoji or name:id"), EXECUTE, CONFIRM], effect: Effect::Write },
    Operation { name: "unreact", group: Group::Messages, summary: "Remove your reaction", params: &[p("channel", Str, true, "channel"), p("message", Str, true, "message id"), p("emoji", Str, true, "emoji"), EXECUTE, CONFIRM], effect: Effect::Write },
    Operation { name: "reactions", group: Group::Messages, summary: "List reactions on a message", params: &[p("channel", Str, true, "channel"), p("message", Str, true, "message id")], effect: Effect::Read },
    Operation { name: "pins", group: Group::Messages, summary: "List pinned messages", params: &[p("channel", Str, true, "channel")], effect: Effect::Read },
    Operation { name: "pin", group: Group::Messages, summary: "Pin a message", params: &[p("channel", Str, true, "channel"), p("message", Str, true, "message id"), EXECUTE, CONFIRM], effect: Effect::Write },
    Operation { name: "unpin", group: Group::Messages, summary: "Unpin a message", params: &[p("channel", Str, true, "channel"), p("message", Str, true, "message id"), EXECUTE, CONFIRM], effect: Effect::Write },
    Operation { name: "typing", group: Group::Messages, summary: "Show typing indicator", params: &[p("channel", Str, true, "channel")], effect: Effect::Write },
    Operation { name: "threads", group: Group::Messages, summary: "List active threads in a channel", params: &[p("channel", Str, true, "channel")], effect: Effect::Read },
    Operation { name: "thread_create", group: Group::Messages, summary: "Start a thread from a message or channel", params: &[p("channel", Str, true, "channel"), p("name", Str, true, "thread name"), p("message", Str, false, "message id to start from"), EXECUTE, CONFIRM], effect: Effect::Write },
    Operation { name: "thread_join", group: Group::Messages, summary: "Join a thread", params: &[p("thread", Str, true, "thread id"), EXECUTE, CONFIRM], effect: Effect::Write },
    Operation { name: "thread_leave", group: Group::Messages, summary: "Leave a thread", params: &[p("thread", Str, true, "thread id"), EXECUTE, CONFIRM], effect: Effect::Write },
    Operation { name: "forum_posts", group: Group::Messages, summary: "List forum posts", params: &[p("channel", Str, true, "forum channel"), p("limit", Int, false, "max posts (default 25)")], effect: Effect::Read },
    Operation { name: "forum_post", group: Group::Messages, summary: "Create a forum post", params: &[p("channel", Str, true, "forum channel"), p("title", Str, true, "post title"), p("body", Str, true, "post body"), p("tags", Str, false, "comma-separated tag ids"), EXECUTE, CONFIRM], effect: Effect::Write },
    Operation { name: "members", group: Group::Members, summary: "List or search server members", params: &[p("guild", Str, true, "server"), p("limit", Int, false, "max members (default 50)"), p("query", Str, false, "name prefix")], effect: Effect::Read },
    Operation { name: "member", group: Group::Members, summary: "Get one server member", params: &[p("guild", Str, true, "server"), p("user", Str, true, "user id, name or alias")], effect: Effect::Read },
    Operation { name: "member_edit", group: Group::Members, summary: "Edit a member nickname", params: &[p("guild", Str, true, "server"), p("user", Str, true, "user"), p("nick", Str, true, "new nickname"), EXECUTE, CONFIRM], effect: Effect::Write },
    Operation { name: "nick", group: Group::Members, summary: "Change your own nickname in a server", params: &[p("guild", Str, true, "server"), p("nick", Str, true, "new nickname"), EXECUTE, CONFIRM], effect: Effect::Write },
    Operation { name: "roles", group: Group::Members, summary: "List server roles", params: &[p("guild", Str, true, "server")], effect: Effect::Read },
    Operation { name: "role_add", group: Group::Members, summary: "Give a role to a member", params: &[p("guild", Str, true, "server"), p("user", Str, true, "user"), p("role", Str, true, "role id or name"), EXECUTE, CONFIRM], effect: Effect::Write },
    Operation { name: "role_remove", group: Group::Members, summary: "Remove a role from a member", params: &[p("guild", Str, true, "server"), p("user", Str, true, "user"), p("role", Str, true, "role"), EXECUTE, CONFIRM], effect: Effect::Write },
    Operation { name: "role_create", group: Group::Members, summary: "Create a role", params: &[p("guild", Str, true, "server"), p("name", Str, true, "role name"), p("color", Int, false, "decimal color"), p("permissions", Str, false, "permission bitfield"), EXECUTE, CONFIRM], effect: Effect::Write },
    Operation { name: "role_edit", group: Group::Members, summary: "Edit a role", params: &[p("guild", Str, true, "server"), p("role", Str, true, "role"), p("name", Str, false, "new name"), p("color", Int, false, "decimal color"), p("permissions", Str, false, "permission bitfield"), EXECUTE, CONFIRM], effect: Effect::Write },
    Operation { name: "role_delete", group: Group::Members, summary: "Delete a role", params: &[p("guild", Str, true, "server"), p("role", Str, true, "role"), EXECUTE, CONFIRM], effect: Effect::Destructive },
    Operation { name: "kick", group: Group::Moderation, summary: "Kick a member", params: &[p("guild", Str, true, "server"), p("user", Str, true, "user"), p("reason", Str, false, "audit reason"), EXECUTE, CONFIRM], effect: Effect::Destructive },
    Operation { name: "ban", group: Group::Moderation, summary: "Ban a member", params: &[p("guild", Str, true, "server"), p("user", Str, true, "user"), p("reason", Str, false, "audit reason"), p("delete_message_seconds", Int, false, "delete recent messages"), EXECUTE, CONFIRM], effect: Effect::Destructive },
    Operation { name: "unban", group: Group::Moderation, summary: "Unban a user", params: &[p("guild", Str, true, "server"), p("user", Str, true, "user id"), EXECUTE, CONFIRM], effect: Effect::Write },
    Operation { name: "bans", group: Group::Moderation, summary: "List bans", params: &[p("guild", Str, true, "server")], effect: Effect::Read },
    Operation { name: "audit", group: Group::Moderation, summary: "Read the audit log", params: &[p("guild", Str, true, "server"), p("limit", Int, false, "max entries (default 25)")], effect: Effect::Read },
    Operation { name: "emojis", group: Group::Expressions, summary: "List server emojis", params: &[p("guild", Str, true, "server")], effect: Effect::Read },
    Operation { name: "emoji_create", group: Group::Expressions, summary: "Create an emoji from a local image", params: &[p("guild", Str, true, "server"), p("name", Str, true, "emoji name"), p("image", Str, true, "local image path"), EXECUTE, CONFIRM], effect: Effect::Write },
    Operation { name: "emoji_delete", group: Group::Expressions, summary: "Delete an emoji", params: &[p("guild", Str, true, "server"), p("emoji", Str, true, "emoji id or name"), EXECUTE, CONFIRM], effect: Effect::Destructive },
    Operation { name: "stickers", group: Group::Expressions, summary: "List server stickers", params: &[p("guild", Str, true, "server")], effect: Effect::Read },
    Operation { name: "invites", group: Group::Guilds, summary: "List invites for a channel", params: &[p("channel", Str, true, "channel")], effect: Effect::Read },
    Operation { name: "invite_create", group: Group::Guilds, summary: "Create an invite", params: &[p("channel", Str, true, "channel"), p("max_age", Int, false, "seconds (default 86400)"), p("max_uses", Int, false, "uses (default 0)"), EXECUTE, CONFIRM], effect: Effect::Write },
    Operation { name: "invite_delete", group: Group::Guilds, summary: "Delete an invite", params: &[p("invite", Str, true, "invite code"), EXECUTE, CONFIRM], effect: Effect::Destructive },
    Operation { name: "events", group: Group::Events, summary: "List scheduled events", params: &[p("guild", Str, true, "server")], effect: Effect::Read },
    Operation { name: "event_create", group: Group::Events, summary: "Create a scheduled event", params: &[p("guild", Str, true, "server"), p("name", Str, true, "event name"), p("start", Str, true, "ISO8601 start"), p("end", Str, false, "ISO8601 end"), p("description", Str, false, "description"), p("channel", Str, false, "channel"), EXECUTE, CONFIRM], effect: Effect::Write },
    Operation { name: "event_delete", group: Group::Events, summary: "Delete a scheduled event", params: &[p("guild", Str, true, "server"), p("event", Str, true, "event id"), EXECUTE, CONFIRM], effect: Effect::Destructive },
    Operation { name: "voice_states", group: Group::Guilds, summary: "List members in voice", params: &[p("guild", Str, true, "server")], effect: Effect::Read },
    Operation { name: "webhooks", group: Group::Channels, summary: "List channel webhooks", params: &[p("channel", Str, true, "channel")], effect: Effect::Read },
    Operation { name: "webhook_create", group: Group::Channels, summary: "Create a webhook", params: &[p("channel", Str, true, "channel"), p("name", Str, true, "webhook name"), EXECUTE, CONFIRM], effect: Effect::Write },
    Operation { name: "webhook_delete", group: Group::Channels, summary: "Delete a webhook", params: &[p("webhook", Str, true, "webhook id"), EXECUTE, CONFIRM], effect: Effect::Destructive },
    Operation { name: "watch", group: Group::Messages, summary: "Wait for new messages in a channel", params: &[p("channel", Str, true, "channel"), p("since", Str, false, "last seen message id"), p("timeout", Int, false, "seconds (default 25)")], effect: Effect::Read },
    Operation { name: "gateway", group: Group::Local, summary: "Gateway connection status", params: &[], effect: Effect::Read },
    Operation { name: "aliases", group: Group::Local, summary: "List local aliases", params: &[], effect: Effect::Read },
    Operation { name: "alias_set", group: Group::Local, summary: "Save a local alias", params: &[p("kind", Str, true, "channel, guild, user or role"), p("name", Str, true, "alias"), p("id", Str, true, "target id"), p("guild", Str, false, "scope alias to a server")], effect: Effect::Write },
    Operation { name: "alias_remove", group: Group::Local, summary: "Remove a local alias", params: &[p("kind", Str, true, "kind"), p("name", Str, true, "alias"), p("guild", Str, false, "server scope")], effect: Effect::Write },
    Operation { name: "doctor", group: Group::Local, summary: "Check token, identity and configuration", params: &[], effect: Effect::Read },
];

pub fn all() -> &'static [Operation] {
    OPS
}

pub fn find(name: &str) -> Option<&'static Operation> {
    OPS.iter().find(|o| o.name == name)
}

/// MCP tool name for an operation.
pub fn tool_name(op: &str) -> String {
    format!("discord_{op}")
}

/// JSON schema for an operation's arguments, including write-policy fields.
pub fn schema(op: &Operation) -> serde_json::Value {
    use serde_json::{json, Map};
    let mut props = Map::new();
    for p in op.params {
        let ty = match p.kind {
            Kind::Str => "string",
            Kind::Int => "integer",
            Kind::Bool => "boolean",
        };
        props.insert(
            p.name.to_string(),
            json!({ "type": ty, "description": p.desc }),
        );
    }
    if op.effect != Effect::Read {
        props.insert("execute".into(), json!({ "type": "boolean", "description": "perform the write instead of previewing it" }));
        props.insert("confirm".into(), json!({ "type": "string", "description": "token returned by the preview" }));
    }
    let required: Vec<&str> = op.params.iter().filter(|p| p.required).map(|p| p.name).collect();
    json!({ "type": "object", "properties": props, "required": required })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn names_are_unique() {
        let mut seen = HashSet::new();
        for op in all() {
            assert!(seen.insert(op.name), "duplicate op {}", op.name);
        }
    }

    #[test]
    fn write_ops_expose_policy_params() {
        for op in all() {
            let s = schema(op);
            if op.effect != Effect::Read {
                assert!(s["properties"].get("execute").is_some(), "{} missing execute", op.name);
                assert!(s["properties"].get("confirm").is_some(), "{} missing confirm", op.name);
            }
        }
    }

    #[test]
    fn find_works() {
        assert_eq!(find("send").unwrap().effect, Effect::Write);
        assert!(find("nope").is_none());
    }
}
