// phase 2 — MCP support (v0): `dc mcp` runs a stdio MCP server (rmcp, the official
// Rust SDK) that is a THIN CLIENT of the same loopback daemon the CLI uses. A tool
// call is mapped to the exact argv the CLI would send, forwarded with
// daemon_roundtrip, and the daemon's reply text becomes the tool result.
//
// Token rule: no tool path can reach the token. Tools never take or return it,
// daemon_roundtrip is always called with token=None here, and the daemon resolves
// and holds the token itself. serve / stop / watch internals / attach are never
// exposed (attach would put local file paths on the MCP surface).

use std::sync::Arc;
use std::time::{Duration, Instant};

use rmcp::model::{
    CallToolRequestMethod, CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock,
    Implementation, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig,
    Tool as RmcpTool, ToolAnnotations,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData, ServerHandler, ServiceExt};
use serde_json::{json, Map, Value};

use crate::config::Config;
use crate::mcp_policy::McpPolicy;
use crate::{daemon_roundtrip, profile, spawn_daemon, Reach};

// ---------------------------------------------------------------- registry
/// Tool groups. Phase 6 maps these onto the `[mcp]` group toggles
/// (read / write / customisation / admin) of the policy matrix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolGroup {
    Read,
    Write,
    /// Phase 4 `discord_profile_*` tools (registered by Phase 6).
    Customisation,
    /// Phase 6 admin surface (read-only `discord_accounts`).
    Admin,
}

/// A pure tool-argument -> CLI-argv mapping (shared, clonable).
pub type ArgvMapper = Arc<dyn Fn(&Value) -> Result<Vec<String>, String> + Send + Sync>;

/// One MCP tool definition. `to_argv` is a PURE mapping from the tool's JSON
/// arguments to the argv the CLI would send the daemon — unit-testable with no
/// server and no network. Phase 6 filters and re-annotates the registry
/// through the `[mcp]` policy matrix (see `mcp_policy::McpPolicy`).
#[derive(Clone)]
pub struct ToolDef {
    /// MCP tool name, e.g. "discord_read".
    pub name: &'static str,
    pub group: ToolGroup,
    pub description: &'static str,
    /// readOnlyHint — the tool does not modify its environment.
    pub read_only: bool,
    /// destructiveHint — the tool may perform destructive updates.
    pub destructive: bool,
    /// Phase 6: `Some(default)` on tools with a `dry_run` input — the default
    /// applied when the caller omits `dry_run` (write-side tools: `true`).
    /// `None` on tools where dry_run is not meaningful.
    pub dry_run_default: Option<bool>,
    /// JSON Schema object for the tool's arguments. Every tool also accepts an
    /// optional `account` string (injected at registration; stripped before
    /// `to_argv` runs — see `call_tool`).
    pub input_schema: Value,
    pub to_argv: ArgvMapper,
}

impl ToolDef {
    /// Map a tool call to argv, applying this tool's `dry_run` default: the
    /// effective value (explicit arg, else `dry_run_default`) is injected into
    /// the args so mappers that consume `dry_run` see it, and for mappers that
    /// do not (the `ToolSpec`-based customisation tools) `--dry-run` is appended
    /// to the argv directly when the effective value is true.
    pub fn argv_for(&self, args: &Value) -> Result<Vec<String>, String> {
        let Some(default) = self.dry_run_default else {
            return (self.to_argv)(args);
        };
        // a non-boolean dry_run is an error, not a silent default
        let eff = match args.get("dry_run") {
            None | Some(Value::Null) => default,
            Some(v) => v
                .as_bool()
                .ok_or_else(|| "field 'dry_run' must be a boolean".to_string())?,
        };
        let mut patched = args.clone();
        if let Some(o) = patched.as_object_mut() {
            o.insert("dry_run".to_string(), json!(eff));
        }
        let mut argv = (self.to_argv)(&patched)?;
        if eff && !argv.iter().any(|a| a == "--dry-run") {
            argv.push("--dry-run".to_string());
        }
        Ok(argv)
    }
}

/// The v0 tool surface, built from existing CLI commands. Never add serve, stop,
/// watch internals, or attach here. Phase 6 serves `full_registry()` (this surface plus
/// the customisation and admin groups) filtered through the `[mcp]` policy matrix.
pub fn tool_registry() -> Vec<ToolDef> {
    let mut tools = vec![
        ToolDef {
            name: "discord_me",
            group: ToolGroup::Read,
            description: "Who the token belongs to: id, username, global_name. Maps to `dc me`.",
            read_only: true,
            destructive: false,
            dry_run_default: None,
            input_schema: obj(json!({ "json": bool_prop("return one JSON object instead of text (default true)") }), &[]),
            to_argv: Arc::new(map_me),
        },
        ToolDef {
            name: "discord_dms",
            group: ToolGroup::Read,
            description: "DM / group channels with ids. Maps to `dc dms`.",
            read_only: true,
            destructive: false,
            dry_run_default: None,
            input_schema: obj(
                json!({
                    "limit": int_prop(1, 1000, "max channels to list (default 10)"),
                    "json": bool_prop("return a JSON array (default true)"),
                }),
                &[],
            ),
            to_argv: Arc::new(map_dms),
        },
        ToolDef {
            name: "discord_channels",
            group: ToolGroup::Read,
            description: "Channels of one guild (server). Maps to `dc channels <guild> [needle]`.",
            read_only: true,
            destructive: false,
            dry_run_default: None,
            input_schema: obj(
                json!({
                    "guild": str_prop("guild (server) id, or a name substring `dc guilds` resolves"),
                    "needle": str_prop("optional channel-name filter"),
                }),
                &["guild"],
            ),
            to_argv: Arc::new(map_channels),
        },
        ToolDef {
            name: "discord_read",
            group: ToolGroup::Read,
            description: "Recent messages of a channel, oldest first: `id author: text`. Maps to `dc read`.",
            read_only: true,
            destructive: false,
            dry_run_default: None,
            input_schema: obj(
                json!({
                    "channel": channel_prop(),
                    "limit": int_prop(1, 100, "messages to return (default 10; omit for the cached default read)"),
                    "fresh": bool_prop("bypass the daemon's 30 s cache (default false)"),
                    "before": str_prop("page backwards from this message id"),
                    "json": bool_prop("return a JSON array of message rows (default true)"),
                }),
                &["channel"],
            ),
            to_argv: Arc::new(map_read),
        },
        ToolDef {
            name: "discord_find",
            group: ToolGroup::Read,
            description: "Id of the newest message containing a substring, within the last 100. Maps to `dc find`.",
            read_only: true,
            destructive: false,
            dry_run_default: None,
            input_schema: obj(
                json!({
                    "channel": channel_prop(),
                    "needle": str_prop("case-insensitive substring to find"),
                    "json": bool_prop("return a JSON object (default true)"),
                }),
                &["channel", "needle"],
            ),
            to_argv: Arc::new(map_find),
        },
        ToolDef {
            name: "discord_poll",
            group: ToolGroup::Read,
            description: "Messages newer than `since`, returned immediately (non-blocking). Maps to `dc poll`.",
            read_only: true,
            destructive: false,
            dry_run_default: None,
            input_schema: obj(
                json!({
                    "channel": channel_prop(),
                    "since": str_prop("numeric message id; only newer messages are returned"),
                    "json": bool_prop("return a JSON array (default true)"),
                }),
                &["channel", "since"],
            ),
            to_argv: Arc::new(map_poll),
        },
        ToolDef {
            name: "discord_watch",
            group: ToolGroup::Read,
            description: "Block up to `timeout` seconds (default 60) until new messages arrive, then return them (empty on timeout). Optional `since` message id. Maps to `dc watch`.",
            read_only: true,
            destructive: false,
            dry_run_default: None,
            input_schema: obj(
                json!({
                    "channel": channel_prop(),
                    "timeout": int_prop(1, 300, "max seconds to wait (default 60)"),
                    "since": str_prop("numeric message id; only newer messages are returned. Omit and any recent cached messages return at once; pass the newest id you have to truly wait"),
                    "json": bool_prop("return a JSON array (default true; false gives `<id> <author>: <text>` lines)"),
                }),
                &["channel"],
            ),
            to_argv: Arc::new(map_watch),
        },
        ToolDef {
            name: "discord_send",
            group: ToolGroup::Write,
            description: "Post a plain message. Maps to `dc send`. dry_run defaults to TRUE: the payload is returned, nothing is posted, unless dry_run is explicitly false.",
            read_only: false,
            destructive: false,
            dry_run_default: Some(true), // phase 6: write tools default to dry_run
            input_schema: obj(
                json!({
                    "channel": channel_prop(),
                    "text": str_prop("message text; @alias/@friend mentions are expanded"),
                    "dry_run": bool_prop("print the payload instead of posting (default TRUE)"),
                    "typing": bool_prop("show a typing indicator first (default false)"),
                    "json": bool_prop("return a JSON object (default true)"),
                }),
                &["channel", "text"],
            ),
            to_argv: Arc::new(map_send),
        },
        ToolDef {
            name: "discord_reply",
            group: ToolGroup::Write,
            description: "Post a message quoting an exact message id. Maps to `dc reply`. dry_run defaults to TRUE unless dry_run is explicitly false.",
            read_only: false,
            destructive: false,
            dry_run_default: Some(true), // phase 6: write tools default to dry_run
            input_schema: obj(
                json!({
                    "channel": channel_prop(),
                    "message_id": str_prop("numeric id of the message to quote"),
                    "text": str_prop("message text; @alias/@friend mentions are expanded"),
                    "dry_run": bool_prop("print the payload instead of posting (default TRUE)"),
                    "typing": bool_prop("show a typing indicator first (default false)"),
                    "json": bool_prop("return a JSON object (default true)"),
                }),
                &["channel", "message_id", "text"],
            ),
            to_argv: Arc::new(map_reply),
        },
        ToolDef {
            name: "discord_del",
            group: ToolGroup::Write,
            description: "Delete one of your own messages. Maps to `dc del`. Destructive: hosts should gate this tool.",
            read_only: false,
            destructive: true,
            dry_run_default: None,
            input_schema: obj(
                json!({
                    "channel": channel_prop(),
                    "message_id": str_prop("numeric id of your own message to delete"),
                    "json": bool_prop("return a JSON object (default true)"),
                }),
                &["channel", "message_id"],
            ),
            to_argv: Arc::new(map_del),
        },
        ToolDef {
            name: "discord_typing",
            group: ToolGroup::Write,
            description: "Show a typing indicator in a channel for ~10 s; posts nothing. Maps to `dc typing`.",
            read_only: false,
            destructive: false,
            dry_run_default: None,
            input_schema: obj(json!({ "channel": channel_prop() }), &["channel"]),
            to_argv: Arc::new(map_typing),
        },
    ];
    // phase 6: every tool takes an optional `account` string (routed via the v2
    // envelope, gated by [mcp] allowed_accounts). call_tool strips it before
    // to_argv runs, so mappers never see it.
    for t in &mut tools {
        inject_account_prop(&mut t.input_schema);
    }
    tools
}

// ------------------------------------------- phase 6: extended registry
/// The full served surface: the v0 tools plus the Phase 4 customisation group
/// (`profile::mcp_tool_defs()` mapped to `ToolGroup::Customisation`) and a
/// read-only admin tool (`discord_accounts` -> `dc accounts`). `McpServer`
/// serves this through `McpPolicy::filter_tools`, so a disabled tool is absent
/// from tools/list and uncallable, not merely discouraged.
pub fn full_registry() -> Vec<ToolDef> {
    let mut tools = tool_registry();
    tools.extend(customisation_tools());
    tools.push(accounts_tool_def());
    tools
}

/// Phase 4's `profile::mcp_tool_defs()` as `ToolDef`s in the customisation
/// group, keeping their `ToolSpec::to_argv` mapping. Write tools (everything
/// except `discord_profile_show`) get `dry_run_default: Some(true)` — profile
/// writes are the most human-visible automation signal, so they dry-run by
/// default — plus a `dry_run` input property so a host can post explicitly.
fn customisation_tools() -> Vec<ToolDef> {
    profile::mcp_tool_defs()
        .into_iter()
        .map(|spec| {
            // 'static so the Arc'd closure can hold it for the process lifetime;
            // the registry is built once at server start (9 small structs)
            let spec: &'static profile::ToolSpec = Box::leak(Box::new(spec));
            let write = spec.name != "discord_profile_show";
            let mut input_schema = spec.input_schema.clone();
            let description = spec.description;
            if write {
                if let Some(props) = input_schema.get_mut("properties").and_then(Value::as_object_mut) {
                    props.insert(
                        "dry_run".to_string(),
                        bool_prop("print the exact request instead of sending (default TRUE)"),
                    );
                }
            }
            inject_account_prop(&mut input_schema);
            ToolDef {
                name: spec.name,
                group: ToolGroup::Customisation,
                description,
                read_only: !write,
                destructive: false,
                dry_run_default: if write { Some(true) } else { None },
                input_schema,
                to_argv: Arc::new(move |input| spec.to_argv(input)),
            }
        })
        .collect()
}

/// The admin group: one read-only tool over the existing `dc accounts` command
/// (ids, notes, live identity — never tokens).
fn accounts_tool_def() -> ToolDef {
    let mut input_schema = obj(
        json!({ "json": bool_prop("return a JSON array (default true)") }),
        &[],
    );
    inject_account_prop(&mut input_schema);
    ToolDef {
        name: "discord_accounts",
        group: ToolGroup::Admin,
        description: "Configured accounts with notes and live identity (username, id) — never tokens. Maps to `dc accounts`.",
        read_only: true,
        destructive: false,
        dry_run_default: None,
        input_schema,
        to_argv: Arc::new(|args: &Value| {
            check_keys(args, &["json"])?;
            let mut argv = vec!["accounts".to_string()];
            if json_flag(args)? {
                argv.push("--json".to_string());
            }
            Ok(argv)
        }),
    }
}

/// Phase 6: add the optional `account` input property to a tool schema.
fn inject_account_prop(schema: &mut Value) {
    if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        props.insert(
            "account".to_string(),
            str_prop(
                "optional account id to route this call to (envelope v2); must be in [mcp] allowed_accounts when that is set — omit for default routing",
            ),
        );
    }
}

fn to_rmcp_tool(def: &ToolDef) -> RmcpTool {
    let schema = def.input_schema.as_object().cloned().unwrap_or_default();
    RmcpTool::new(def.name, def.description, Arc::new(schema)).with_annotations(
        ToolAnnotations::from_raw(
            None,
            Some(def.read_only),
            Some(def.destructive),
            None,
            None,
        ),
    )
}

// ------------------------------------------------------- list_tools paging
/// Page size for tools/list. The served list is small (20 tools), so one page
/// covers the zero-config case; the cursor is the decimal offset of the next
/// page (opaque to clients, per the MCP spec).
const LIST_PAGE_SIZE: usize = 50;

/// Pure offset-cursor pagination over the filtered tool list: returns the page
/// and the next cursor (`None` on the last page). An unparseable cursor is an
/// error, not a silent restart.
fn paginate<T: Clone>(
    items: &[T],
    cursor: Option<&str>,
    page_size: usize,
) -> Result<(Vec<T>, Option<String>), String> {
    let start = match cursor {
        None => 0,
        Some(c) => c
            .parse::<usize>()
            .map_err(|_| format!("invalid pagination cursor {c:?}"))?,
    };
    if start >= items.len() {
        return Ok((Vec::new(), None));
    }
    let end = start.saturating_add(page_size).min(items.len());
    let next = if end < items.len() {
        Some(end.to_string())
    } else {
        None
    };
    Ok((items[start..end].to_vec(), next))
}

// ------------------------------------------------------------- argv mapping
// All mappers are pure: JSON arguments in, the CLI argv out, or a validation
// error. They never touch the network, the daemon, or the token.

fn as_object(args: &Value) -> Result<&Map<String, Value>, String> {
    args.as_object()
        .ok_or_else(|| "arguments must be a JSON object".to_string())
}

fn check_keys(args: &Value, allowed: &[&str]) -> Result<(), String> {
    let o = as_object(args)?;
    for k in o.keys() {
        if !allowed.contains(&k.as_str()) {
            return Err(format!(
                "unknown field '{k}' (allowed: {})",
                allowed.join(", ")
            ));
        }
    }
    Ok(())
}

/// Every caller-provided string that lands in argv goes through
/// `profile::safe_argv_value`: values starting with `--` are rejected, so a
/// tool argument can never inject a CLI flag (e.g. `--account=work`).
fn req_str(args: &Value, key: &str) -> Result<String, String> {
    let s = args
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("field '{key}' is required and must be a non-empty string"))?;
    profile::safe_argv_value(key, s)
}

fn opt_str(args: &Value, key: &str) -> Result<Option<String>, String> {
    match args.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(s) => profile::safe_argv_value(key, s).map(Some),
    }
}

fn opt_bool(args: &Value, key: &str) -> Result<Option<bool>, String> {
    match args.get(key) {
        None => Ok(None),
        Some(v) => v
            .as_bool()
            .map(Some)
            .ok_or_else(|| format!("field '{key}' must be a boolean")),
    }
}

fn opt_int(args: &Value, key: &str, min: u64, max: u64) -> Result<Option<u64>, String> {
    match args.get(key) {
        None => Ok(None),
        Some(v) => v
            .as_u64()
            .filter(|n| *n >= min && *n <= max)
            .map(Some)
            .ok_or_else(|| format!("field '{key}' must be an integer in {min}..={max}")),
    }
}

/// `json` output flag, default true (MCP consumers want machine-readable text).
fn json_flag(args: &Value) -> Result<bool, String> {
    Ok(opt_bool(args, "json")?.unwrap_or(true))
}

/// Message ids are snowflakes: numeric.
fn req_id(args: &Value, key: &str) -> Result<String, String> {
    let s = req_str(args, key)?;
    if s.parse::<u128>().is_err() {
        return Err(format!("field '{key}' must be a numeric message id"));
    }
    Ok(s)
}

fn map_me(args: &Value) -> Result<Vec<String>, String> {
    check_keys(args, &["json"])?;
    let mut argv = vec!["me".to_string()];
    if json_flag(args)? {
        argv.push("--json".to_string());
    }
    Ok(argv)
}

fn map_dms(args: &Value) -> Result<Vec<String>, String> {
    check_keys(args, &["limit", "json"])?;
    let mut argv = vec!["dms".to_string()];
    if let Some(n) = opt_int(args, "limit", 1, 1000)? {
        argv.push("-n".to_string());
        argv.push(n.to_string());
    }
    if json_flag(args)? {
        argv.push("--json".to_string());
    }
    Ok(argv)
}

fn map_channels(args: &Value) -> Result<Vec<String>, String> {
    check_keys(args, &["guild", "needle"])?;
    let mut argv = vec!["channels".to_string(), req_str(args, "guild")?];
    if let Some(needle) = opt_str(args, "needle")? {
        argv.push(needle);
    }
    Ok(argv)
}

fn map_read(args: &Value) -> Result<Vec<String>, String> {
    check_keys(args, &["channel", "limit", "fresh", "before", "json"])?;
    let mut argv = vec!["read".to_string(), req_str(args, "channel")?];
    if let Some(n) = opt_int(args, "limit", 1, 100)? {
        argv.push("-n".to_string());
        argv.push(n.to_string());
    }
    if opt_bool(args, "fresh")?.unwrap_or(false) {
        argv.push("--fresh".to_string());
    }
    if args.get("before").is_some() {
        argv.push("--before".to_string());
        argv.push(req_id(args, "before")?);
    }
    if json_flag(args)? {
        argv.push("--json".to_string());
    }
    Ok(argv)
}

fn map_find(args: &Value) -> Result<Vec<String>, String> {
    check_keys(args, &["channel", "needle", "json"])?;
    let mut argv = vec![
        "find".to_string(),
        req_str(args, "channel")?,
        req_str(args, "needle")?,
    ];
    if json_flag(args)? {
        argv.push("--json".to_string());
    }
    Ok(argv)
}

fn map_poll(args: &Value) -> Result<Vec<String>, String> {
    check_keys(args, &["channel", "since", "json"])?;
    let mut argv = vec![
        "poll".to_string(),
        req_str(args, "channel")?,
        "--since".to_string(),
        req_id(args, "since")?,
    ];
    if json_flag(args)? {
        argv.push("--json".to_string());
    }
    Ok(argv)
}

fn map_watch(args: &Value) -> Result<Vec<String>, String> {
    check_keys(args, &["channel", "timeout", "since", "json"])?;
    let mut argv = vec!["watch".to_string(), req_str(args, "channel")?];
    if let Some(t) = opt_int(args, "timeout", 1, 300)? {
        argv.push("--timeout".to_string());
        argv.push(t.to_string());
    }
    if args.get("since").map_or(false, |v| !v.is_null()) {
        argv.push("--since".to_string());
        argv.push(req_id(args, "since")?);
    }
    if json_flag(args)? {
        argv.push("--json".to_string());
    }
    Ok(argv)
}

fn map_send(args: &Value) -> Result<Vec<String>, String> {
    check_keys(args, &["channel", "text", "dry_run", "typing", "json"])?;
    let mut argv = vec![
        "send".to_string(),
        req_str(args, "channel")?,
        req_str(args, "text")?,
    ];
    // v0: writes default to dry_run — only an explicit dry_run=false posts
    if opt_bool(args, "dry_run")?.unwrap_or(true) {
        argv.push("--dry-run".to_string());
    }
    if opt_bool(args, "typing")?.unwrap_or(false) {
        argv.push("--type".to_string());
    }
    if json_flag(args)? {
        argv.push("--json".to_string());
    }
    Ok(argv)
}

fn map_reply(args: &Value) -> Result<Vec<String>, String> {
    check_keys(args, &["channel", "message_id", "text", "dry_run", "typing", "json"])?;
    let mut argv = vec![
        "reply".to_string(),
        req_str(args, "channel")?,
        req_id(args, "message_id")?,
        req_str(args, "text")?,
    ];
    // v0: writes default to dry_run — only an explicit dry_run=false posts
    if opt_bool(args, "dry_run")?.unwrap_or(true) {
        argv.push("--dry-run".to_string());
    }
    if opt_bool(args, "typing")?.unwrap_or(false) {
        argv.push("--type".to_string());
    }
    if json_flag(args)? {
        argv.push("--json".to_string());
    }
    Ok(argv)
}

fn map_del(args: &Value) -> Result<Vec<String>, String> {
    check_keys(args, &["channel", "message_id", "json"])?;
    let mut argv = vec![
        "del".to_string(),
        req_str(args, "channel")?,
        req_id(args, "message_id")?,
    ];
    if json_flag(args)? {
        argv.push("--json".to_string());
    }
    Ok(argv)
}

fn map_typing(args: &Value) -> Result<Vec<String>, String> {
    check_keys(args, &["channel"])?;
    Ok(vec!["typing".to_string(), req_str(args, "channel")?])
}

// ------------------------------------------------------------ schema helpers
fn obj(props: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": props,
        "required": required,
        "additionalProperties": false,
    })
}

fn str_prop(desc: &str) -> Value {
    json!({ "type": "string", "description": desc })
}

fn bool_prop(desc: &str) -> Value {
    json!({ "type": "boolean", "description": desc })
}

fn int_prop(min: u64, max: u64, desc: &str) -> Value {
    json!({ "type": "integer", "minimum": min, "maximum": max, "description": desc })
}

fn channel_prop() -> Value {
    str_prop("channel id, `me`, or a case-insensitive substring of a DM/group name")
}

// ------------------------------------------------------------- config gate
/// v0 gate: `[mcp] enabled` (default true). The full policy matrix (group
/// toggles, per-tool overrides, allowed_accounts) lives in `mcp_policy`.
/// A non-table `[mcp]` (e.g. `mcp = false` or `mcp = "off"`) is a config
/// error — never silently enabled.
pub fn mcp_enabled(mcp: &toml::Value) -> Result<bool, String> {
    let Some(t) = mcp.as_table() else {
        return Err(
            "dc: [mcp] must be a table (e.g. [mcp] enabled = false), not a scalar".to_string(),
        );
    };
    match t.get("enabled") {
        None => Ok(true),
        Some(toml::Value::Boolean(b)) => Ok(*b),
        Some(_) => Err("dc: config key 'mcp.enabled' must be a boolean".to_string()),
    }
}

// ---------------------------------------------------------- daemon client
/// Same dance as main(): try the warm daemon; when nothing listens, spawn one and
/// retry for 600 ms. The token never crosses this path — daemon_roundtrip is
/// always called with token=None; the daemon resolves and holds it.
/// `account` (phase 6) is the tool call's optional `account` param; it rides in
/// the v2 envelope via `accounts::build_envelope` inside daemon_roundtrip.
fn roundtrip_with_spawn(
    argv: &[String],
    port: u16,
    auto_spawn: bool,
    account: Option<&str>,
) -> Result<String, String> {
    match daemon_roundtrip(argv, port, None, account) {
        Ok(out) => Ok(out),
        Err(Reach::Error(e)) => Err(e),
        Err(Reach::Unreachable) => {
            if auto_spawn {
                spawn_daemon(port);
            }
            let deadline = Instant::now() + Duration::from_millis(600);
            loop {
                std::thread::sleep(Duration::from_millis(25));
                match daemon_roundtrip(argv, port, None, account) {
                    Ok(out) => return Ok(out),
                    Err(Reach::Error(e)) => return Err(e),
                    Err(Reach::Unreachable) => {
                        if Instant::now() >= deadline {
                            return Err(format!(
                                "no daemon on 127.0.0.1:{port} (auto_spawn={auto_spawn})"
                            ));
                        }
                    }
                }
            }
        }
    }
}

// ------------------------------------------------------------------- server
struct McpServer {
    port: u16,
    auto_spawn: bool,
    /// the FULL registry (all groups); every read of the served list goes
    /// through `policy.filter_tools`, so policy is enforced server-side
    tools: Vec<ToolDef>,
    /// phase 6: the `[mcp]` policy matrix
    policy: McpPolicy,
}

impl ServerHandler for McpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("dc", env!("CARGO_PKG_VERSION")))
            .with_instructions(
                "Discord tools backed by the local dc daemon on 127.0.0.1. \
                 send/reply default to dry_run=true; del is destructive. \
                 The token never leaves the daemon.",
            )
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        // phase 6: apply mcp_policy to the tool list here — filter self.tools against
        // the [mcp] matrix (group toggles read/write/customisation/admin plus
        // [mcp.tools.<name>] enabled / dry_run_default / annotation overrides), so a
        // disabled tool is ABSENT from tools/list, not merely discouraged.
        let tools: Vec<RmcpTool> = self
            .policy
            .filter_tools(self.tools.clone())
            .iter()
            .map(to_rmcp_tool)
            .collect();
        // offset-cursor pagination over the filtered list
        let cursor = request.and_then(|r| r.cursor);
        let (page, next_cursor) = paginate(&tools, cursor.as_deref(), LIST_PAGE_SIZE)
            .map_err(|e| ErrorData::invalid_params(e, None))?;
        let mut out = ListToolsResult::with_all_items(page);
        out.next_cursor = next_cursor;
        Ok(out)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let name = request.name.as_ref();
        let args = request
            .arguments
            .map(Value::Object)
            .unwrap_or_else(|| Value::Object(Map::new()));
        // phase 6: optional `account` on every tool — gated by [mcp] allowed_accounts
        let account = match args.get("account") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
            Some(Value::String(_)) => None,
            Some(_) => {
                return Ok(CallToolResult::error(vec![ContentBlock::text(
                    "invalid arguments: field 'account' must be a string".to_string(),
                )])
                .into());
            }
        };
        if let Err(e) = self.policy.check_account(account.as_deref()) {
            return Ok(CallToolResult::error(vec![ContentBlock::text(e)]).into());
        }
        // `account` is routing metadata, not a tool input: strip it before mapping
        let mut call_args = args.clone();
        if let Some(o) = call_args.as_object_mut() {
            o.remove("account");
        }
        // phase 6: the served list is the policy-filtered one — a disabled tool
        // is not callable either, enforcement is server-side
        let tools = self.policy.filter_tools(self.tools.clone());
        let Some(def) = tools.iter().find(|t| t.name == name) else {
            return Err(ErrorData::method_not_found::<CallToolRequestMethod>());
        };
        let argv = match def.argv_for(&call_args) {
            Ok(argv) => argv,
            Err(e) => {
                return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                    "invalid arguments for {name}: {e}"
                ))])
                .into());
            }
        };
        // the loopback round trip is blocking; keep it off the async executor
        let port = self.port;
        let auto_spawn = self.auto_spawn;
        let joined = tokio::task::spawn_blocking(move || {
            roundtrip_with_spawn(&argv, port, auto_spawn, account.as_deref())
        })
        .await;
        let result = match joined {
            Ok(r) => r,
            Err(e) => Err(format!("tool dispatch failed: {e}")),
        };
        match result {
            // daemon replied {"ok":true,"out":...}: the text is the tool result
            Ok(out) => Ok(CallToolResult::success(vec![ContentBlock::text(out)]).into()),
            // daemon replied {"ok":false,"err":...} (or is unreachable): MCP tool error
            Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(e)]).into()),
        }
    }
}

// --------------------------------------------------------------------- run
/// Entry point for `dc mcp` (special-cased in main() next to serve/stop).
pub fn run(argv: Vec<String>) {
    // argv[0] is "mcp"; parse_args applies the usual precedence
    // (--flag > env > dc.toml > built-in default) for --listen / --config / auto_spawn.
    let a = crate::parse_args(argv);
    if a.token.is_some() {
        eprintln!("dc mcp: --token is ignored on the MCP surface — the daemon holds the token");
    }
    let cfg = Config::load(a.config_path.as_deref());
    match mcp_enabled(&cfg.mcp) {
        Ok(true) => {}
        Ok(false) => {
            eprintln!("dc: [mcp] enabled = false — the MCP server is disabled by config");
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    }
    // phase 6: the full [mcp] policy matrix (group toggles, per-tool overrides,
    // allowed_accounts), parsed from the same Config passthrough
    let policy = match McpPolicy::from_config(&cfg) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };
    serve_stdio(a.listen, a.auto_spawn, policy);
}

#[tokio::main]
async fn serve_stdio(port: u16, auto_spawn: bool, policy: McpPolicy) {
    let server = McpServer {
        port,
        auto_spawn,
        tools: full_registry(),
        policy,
    };
    match server.serve(rmcp::transport::stdio()).await {
        Ok(running) => {
            if let Err(e) = running.waiting().await {
                eprintln!("dc mcp: server task failed: {e}");
                std::process::exit(1);
            }
        }
        Err(e) => {
            eprintln!("dc mcp: {e}");
            std::process::exit(1);
        }
    }
}

// ------------------------------------------------------------------- tests
#[cfg(test)]
mod tests {
    use super::*;

    fn map(name: &str, args: Value) -> Result<Vec<String>, String> {
        let def = tool_registry()
            .into_iter()
            .find(|t| t.name == name)
            .unwrap_or_else(|| panic!("no tool {name}"));
        (def.to_argv)(&args)
    }

    fn valid_args(name: &str) -> Value {
        match name {
            "discord_me" => json!({}),
            "discord_dms" => json!({}),
            "discord_channels" => json!({"guild": "123"}),
            "discord_read" => json!({"channel": "me"}),
            "discord_find" => json!({"channel": "c", "needle": "hi"}),
            "discord_poll" => json!({"channel": "c", "since": "42"}),
            "discord_watch" => json!({"channel": "c", "timeout": 5}),
            "discord_send" => json!({"channel": "c", "text": "yo"}),
            "discord_reply" => json!({"channel": "c", "message_id": "123", "text": "yo"}),
            "discord_del" => json!({"channel": "c", "message_id": "123"}),
            "discord_typing" => json!({"channel": "c"}),
            other => panic!("no fixture for {other}"),
        }
    }

    #[test]
    fn registry_is_exactly_the_v0_surface() {
        let reg = tool_registry();
        let names: Vec<&str> = reg.iter().map(|t| t.name).collect();
        assert_eq!(
            names,
            vec![
                "discord_me",
                "discord_dms",
                "discord_channels",
                "discord_read",
                "discord_find",
                "discord_poll",
                "discord_watch",
                "discord_send",
                "discord_reply",
                "discord_del",
                "discord_typing",
            ]
        );
        let mut uniq = names.clone();
        uniq.sort_unstable();
        uniq.dedup();
        assert_eq!(uniq.len(), names.len(), "tool names must be unique");
    }

    #[test]
    fn internal_commands_are_never_exposed() {
        const EXCLUDED: [&str; 3] = ["serve", "stop", "attach"];
        for def in tool_registry() {
            assert!(
                !EXCLUDED.contains(&def.name),
                "{} must never be a tool",
                def.name
            );
            let argv = (def.to_argv)(&valid_args(def.name)).unwrap();
            assert!(
                !EXCLUDED.contains(&argv[0].as_str()),
                "{} maps to excluded command {}",
                def.name,
                argv[0]
            );
            assert!(
                !argv.iter().any(|a| a == "--token"),
                "{} must never produce a token flag",
                def.name
            );
        }
    }

    #[test]
    fn maps_me() {
        assert_eq!(map("discord_me", json!({})).unwrap(), vec!["me", "--json"]);
        assert_eq!(map("discord_me", json!({"json": false})).unwrap(), vec!["me"]);
    }

    #[test]
    fn maps_dms() {
        assert_eq!(map("discord_dms", json!({})).unwrap(), vec!["dms", "--json"]);
        assert_eq!(
            map("discord_dms", json!({"limit": 5})).unwrap(),
            vec!["dms", "-n", "5", "--json"]
        );
    }

    #[test]
    fn maps_channels() {
        assert_eq!(
            map("discord_channels", json!({"guild": "123"})).unwrap(),
            vec!["channels", "123"]
        );
        assert_eq!(
            map("discord_channels", json!({"guild": "123", "needle": "night"})).unwrap(),
            vec!["channels", "123", "night"]
        );
    }

    #[test]
    fn maps_read() {
        assert_eq!(
            map("discord_read", json!({"channel": "me"})).unwrap(),
            vec!["read", "me", "--json"]
        );
        assert_eq!(
            map(
                "discord_read",
                json!({"channel": "c", "limit": 50, "fresh": true, "before": "999", "json": false})
            )
            .unwrap(),
            vec!["read", "c", "-n", "50", "--fresh", "--before", "999"]
        );
    }

    #[test]
    fn maps_find() {
        assert_eq!(
            map("discord_find", json!({"channel": "c", "needle": "hi"})).unwrap(),
            vec!["find", "c", "hi", "--json"]
        );
    }

    #[test]
    fn maps_poll() {
        assert_eq!(
            map("discord_poll", json!({"channel": "c", "since": "42"})).unwrap(),
            vec!["poll", "c", "--since", "42", "--json"]
        );
    }

    #[test]
    fn maps_send_and_reply_with_dry_run_default_true() {
        // default: dry_run is ON
        assert_eq!(
            map("discord_send", json!({"channel": "c", "text": "yo"})).unwrap(),
            vec!["send", "c", "yo", "--dry-run", "--json"]
        );
        assert_eq!(
            map("discord_reply", json!({"channel": "c", "message_id": "123", "text": "yo"})).unwrap(),
            vec!["reply", "c", "123", "yo", "--dry-run", "--json"]
        );
        // explicit dry_run=false is the only way a write leaves the host
        let argv = map("discord_send", json!({"channel": "c", "text": "yo", "dry_run": false})).unwrap();
        assert_eq!(argv, vec!["send", "c", "yo", "--json"]);
        assert!(!argv.iter().any(|a| a == "--dry-run"));
        // explicit dry_run=true and typing
        let argv = map(
            "discord_reply",
            json!({"channel": "c", "message_id": "123", "text": "yo", "dry_run": true, "typing": true}),
        )
        .unwrap();
        assert_eq!(argv, vec!["reply", "c", "123", "yo", "--dry-run", "--type", "--json"]);
    }

    #[test]
    fn maps_del_and_typing() {
        assert_eq!(
            map("discord_del", json!({"channel": "c", "message_id": "123"})).unwrap(),
            vec!["del", "c", "123", "--json"]
        );
        assert_eq!(
            map("discord_typing", json!({"channel": "c"})).unwrap(),
            vec!["typing", "c"]
        );
    }

    #[test]
    fn validation_errors() {
        // non-object arguments
        assert!(map("discord_me", json!([1, 2])).is_err());
        // missing required field
        assert!(map("discord_read", json!({})).is_err());
        assert!(map("discord_send", json!({"channel": "c"})).is_err());
        // wrong type
        assert!(map("discord_read", json!({"channel": 5})).is_err());
        assert!(map("discord_send", json!({"channel": "c", "text": "x", "dry_run": "yes"})).is_err());
        // unknown field
        assert!(map("discord_read", json!({"channel": "c", "bogus": 1})).is_err());
        // out-of-range / wrong-shape numbers
        assert!(map("discord_read", json!({"channel": "c", "limit": 0})).is_err());
        assert!(map("discord_read", json!({"channel": "c", "limit": 101})).is_err());
        assert!(map("discord_read", json!({"channel": "c", "limit": "10"})).is_err());
        // ids must be numeric snowflakes
        assert!(map("discord_poll", json!({"channel": "c", "since": "abc"})).is_err());
        assert!(map("discord_del", json!({"channel": "c", "message_id": "x"})).is_err());
        assert!(map("discord_read", json!({"channel": "c", "before": "nope"})).is_err());
    }

    #[test]
    fn mcp_enabled_gate() {
        fn mcp_table(text: &str) -> toml::Value {
            toml::from_str::<toml::Value>(text)
                .unwrap()
                .get("mcp")
                .unwrap()
                .clone()
        }
        assert_eq!(mcp_enabled(&toml::Value::Table(Default::default())), Ok(true));
        assert_eq!(mcp_enabled(&mcp_table("[mcp]\nenabled = false")), Ok(false));
        assert_eq!(mcp_enabled(&mcp_table("[mcp]\nenabled = true")), Ok(true));
        assert!(mcp_enabled(&mcp_table("[mcp]\nenabled = \"no\"")).is_err());
        // non-table [mcp] is a config error, never silently enabled
        assert!(mcp_enabled(&toml::Value::String("off".into())).is_err());
        assert!(mcp_enabled(&toml::Value::Boolean(false)).is_err());
        assert!(mcp_enabled(&toml::Value::Integer(0)).is_err());
    }

    // fix: no caller string may inject a `--flag` into the daemon argv
    #[test]
    fn flag_injection_is_rejected_in_every_mapper() {
        // discord_send {text:"--account=work"} -> tool error
        let err = map("discord_send", json!({"channel": "c", "text": "--account=work"})).unwrap_err();
        assert!(err.contains("--"), "{err}");
        // a single leading dash stays allowed
        let argv = map("discord_send", json!({"channel": "c", "text": "- item"})).unwrap();
        assert!(argv.contains(&"- item".to_string()), "{argv:?}");
        // every other string field is guarded the same way
        assert!(map("discord_read", json!({"channel": "--fresh"})).is_err());
        assert!(map("discord_channels", json!({"guild": "g", "needle": "--json"})).is_err());
        assert!(map("discord_find", json!({"channel": "c", "needle": "--x"})).is_err());
        assert!(map("discord_typing", json!({"channel": "--dry-run"})).is_err());
        // ids are numeric anyway, but the guard fires first and cleanly
        assert!(map("discord_poll", json!({"channel": "c", "since": "--1"})).is_err());
        // through argv_for (the served path) too
        let tools = full_registry();
        let send = tools.iter().find(|t| t.name == "discord_send").unwrap();
        assert!(send
            .argv_for(&json!({"channel": "c", "text": "--dry-run"}))
            .is_err());
        let about = tools
            .iter()
            .find(|t| t.name == "discord_profile_set_about")
            .unwrap();
        assert!(about.argv_for(&json!({"text": "--account=work"})).is_err());
        let argv = about.argv_for(&json!({"text": "- ok"})).unwrap();
        assert_eq!(argv, vec!["profile", "set", "about", "- ok", "--dry-run"]);
    }

    // fix: avatar/banner take local paths and https:// URLs on the MCP surface
    #[test]
    fn image_tools_accept_local_paths_and_urls() {
        let tools = full_registry();
        for name in ["discord_profile_set_avatar", "discord_profile_set_banner"] {
            let t = tools.iter().find(|t| t.name == name).unwrap();
            let base = if name.ends_with("avatar") { "avatar" } else { "banner" };
            // a path already on disk maps straight through; plain http:// stays
            // refused by profile::read_source, not here
            let local = r"C:\Users\me\a.png";
            let argv = t.argv_for(&json!({"source": local})).unwrap();
            assert_eq!(
                argv,
                vec!["profile", "set", base, local, "--dry-run"],
                "{name}"
            );
            let url = "https://x/a.png";
            let argv = t.argv_for(&json!({"source": url})).unwrap();
            assert_eq!(
                argv,
                vec!["profile", "set", base, url, "--dry-run"],
                "{name}"
            );
            // the schema on the wire promises a local path, not https-only
            let src = t
                .input_schema
                .get("properties")
                .and_then(|p| p.get("source"))
                .and_then(|s| s.get("description"))
                .and_then(Value::as_str)
                .unwrap()
                .to_lowercase();
            assert!(src.contains("local"), "{name}: {src}");
            assert!(!src.contains("https only"), "{name}: {src}");
            assert!(!src.contains("https:// only"), "{name}: {src}");
            assert!(!t.description.contains("https URLs only"), "{name}");
        }
    }

    // fix: a non-boolean dry_run is a tool error, not a silent default
    #[test]
    fn non_boolean_dry_run_is_an_error() {
        let tools = full_registry();
        let send = tools.iter().find(|t| t.name == "discord_send").unwrap();
        assert!(send
            .argv_for(&json!({"channel": "c", "text": "x", "dry_run": "yes"}))
            .is_err());
        assert!(send
            .argv_for(&json!({"channel": "c", "text": "x", "dry_run": 1}))
            .is_err());
        // null counts as absent -> default
        let argv = send
            .argv_for(&json!({"channel": "c", "text": "x", "dry_run": Value::Null}))
            .unwrap();
        assert!(argv.iter().any(|a| a == "--dry-run"));
        // customisation (ToolSpec) tools too
        let status = tools
            .iter()
            .find(|t| t.name == "discord_profile_status")
            .unwrap();
        assert!(status.argv_for(&json!({"text": "hi", "dry_run": "no"})).is_err());
    }

    // fix: customisation tools reject unknown keys (strict, like v0)
    #[test]
    fn customisation_tools_reject_unknown_keys() {
        let tools = full_registry();
        let about = tools
            .iter()
            .find(|t| t.name == "discord_profile_set_about")
            .unwrap();
        let err = about.argv_for(&json!({"text": "hi", "bogus": 1})).unwrap_err();
        assert!(err.contains("bogus"), "{err}");
        let colors = tools
            .iter()
            .find(|t| t.name == "discord_profile_set_colors")
            .unwrap();
        assert!(colors
            .argv_for(&json!({"accent_hex": "#ff0000", "theme": "dark", "extra": 1}))
            .is_err());
    }

    // fix: tools/list offset-cursor pagination
    #[test]
    fn paginate_offset_cursor() {
        let items: Vec<usize> = (0..120).collect();
        let (p0, n0) = paginate(&items, None, 50).unwrap();
        assert_eq!(p0.len(), 50);
        assert_eq!(n0.as_deref(), Some("50"));
        let (p1, n1) = paginate(&items, n0.as_deref(), 50).unwrap();
        assert_eq!(p1[0], 50);
        assert_eq!(n1.as_deref(), Some("100"));
        let (p2, n2) = paginate(&items, n1.as_deref(), 50).unwrap();
        assert_eq!(p2.len(), 20);
        assert_eq!(n2, None);
        // past the end: empty page, no cursor
        let (p3, n3) = paginate(&items, Some("120"), 50).unwrap();
        assert!(p3.is_empty() && n3.is_none());
        // garbage cursor is an error
        assert!(paginate(&items, Some("abc"), 50).is_err());
        // the real registry fits in one page, cursor None (v0 behavior)
        let reg: Vec<usize> = full_registry().iter().map(|_| 0).collect();
        let (page, next) = paginate(&reg, None, LIST_PAGE_SIZE).unwrap();
        assert_eq!(page.len(), reg.len());
        assert_eq!(next, None);
    }

    // phase 6: the list_tools integration point — policy filter removes tools
    // and re-annotates survivors before they become rmcp Tool objects
    #[test]
    fn phase6_policy_filters_and_reannotates_the_served_list() {
        let cfg = crate::config::parse_str(
            "[mcp]\ncustomisation = false\n\
             [mcp.tools.discord_del]\nenabled = false\n\
             [mcp.tools.discord_read]\nread_only = false\n",
        )
        .unwrap();
        let policy = crate::mcp_policy::McpPolicy::from_config(&cfg).unwrap();
        // exactly what list_tools serves: filter, then to_rmcp_tool
        let served: Vec<RmcpTool> = policy
            .filter_tools(full_registry())
            .iter()
            .map(to_rmcp_tool)
            .collect();
        let served_names: Vec<&str> = served.iter().map(|t| t.name.as_ref()).collect();
        assert!(served_names.iter().all(|n| !n.starts_with("discord_profile_")));
        assert!(!served_names.contains(&"discord_del"));
        assert!(served_names.contains(&"discord_read"));
        let read = served.iter().find(|t| t.name == "discord_read").unwrap();
        assert_eq!(read.annotations.as_ref().unwrap().read_only_hint, Some(false));
    }

    #[test]
    fn annotations_match_the_hints() {
        let reg = tool_registry();
        let read = reg.iter().find(|t| t.name == "discord_read").unwrap();
        let rt = to_rmcp_tool(read);
        let ann = rt.annotations.unwrap();
        assert_eq!(ann.read_only_hint, Some(true));
        assert_eq!(ann.destructive_hint, Some(false));

        let del = reg.iter().find(|t| t.name == "discord_del").unwrap();
        let ann = to_rmcp_tool(del).annotations.unwrap();
        assert_eq!(ann.read_only_hint, Some(false));
        assert_eq!(ann.destructive_hint, Some(true));

        let send = reg.iter().find(|t| t.name == "discord_send").unwrap();
        let ann = to_rmcp_tool(send).annotations.unwrap();
        assert_eq!(ann.read_only_hint, Some(false));
        assert_eq!(ann.destructive_hint, Some(false));

        // every tool advertises a schema and a description
        for def in &reg {
            let rt = to_rmcp_tool(def);
            assert!(rt.input_schema.get("type").and_then(Value::as_str) == Some("object"));
            assert!(rt.description.is_some());
        }
    }
}
