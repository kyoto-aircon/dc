// phase 6 — granular MCP controls (v1): the `[mcp]` policy matrix.
//
// `[mcp]` arrives as Phase 1's raw toml::Value passthrough (`Config.mcp`) and is
// parsed here with the same manual, serde-free style as config.rs. The policy is
// ALL-DEFAULTS-ENABLED: an absent or empty `[mcp]` yields the zero-config policy,
// so zero-config behavior is identical to v0.
//
//   [mcp]
//   enabled = true              # v0 gate, owned by mcp::mcp_enabled
//   read = true                 # group toggles (write / customisation / admin too)
//   allowed_accounts = ["work"] # optional; absent = all accounts allowed
//
//   [mcp.tools.discord_send]
//   enabled = true              # per-tool override; beats the group toggle
//   dry_run_default = true      # default for the tool's dry_run input
//   read_only = false           # annotation overrides (readOnlyHint)
//   destructive = false         # annotation override (destructiveHint)
//
// Enforcement is SERVER-SIDE in the MCP server (`mcp::McpServer`): `filter_tools`
// runs on the served list, so a disabled tool is ABSENT from tools/list and
// uncallable — not merely discouraged.
//
// The optional `account` param on every tool is gated by `allowed_accounts` via
// `accounts::account_allowed`; allowed calls ride the v2 envelope built by
// `accounts::build_envelope` (daemon_roundtrip passes the account through). No
// tool path can reach a token: `account` is an id, never a secret.

use std::collections::HashMap;

use crate::accounts;
use crate::config::Config;
use crate::mcp::{ToolDef, ToolGroup};

// ------------------------------------------------------------------- types

/// One `[mcp.tools.<name>]` entry. All fields optional; absent = no override.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolOverride {
    pub enabled: Option<bool>,
    pub dry_run_default: Option<bool>,
    pub read_only: Option<bool>,
    pub destructive: Option<bool>,
}

/// The parsed `[mcp]` policy matrix. Defaults are all-enabled.
#[derive(Clone, Debug)]
pub struct McpPolicy {
    pub read: bool,
    pub write: bool,
    pub customisation: bool,
    pub admin: bool,
    /// per-tool overrides keyed by MCP tool name (e.g. "discord_send")
    pub tools: HashMap<String, ToolOverride>,
    /// `[mcp] allowed_accounts`; None = all accounts allowed
    pub allowed_accounts: Option<Vec<String>>,
}

impl Default for McpPolicy {
    fn default() -> McpPolicy {
        McpPolicy {
            read: true,
            write: true,
            customisation: true,
            admin: true,
            tools: HashMap::new(),
            allowed_accounts: None,
        }
    }
}

// ------------------------------------------------------------------ parsing

impl McpPolicy {
    pub fn from_config(cfg: &Config) -> Result<McpPolicy, String> {
        Self::from_value(&cfg.mcp)
    }

    /// Parse the `[mcp]` passthrough. A non-table `[mcp]` (e.g. `mcp = false`
    /// or `mcp = "off"`) is a config error — never silently all-enabled.
    /// Known keys with wrong types are clean errors; unknown keys are a
    /// strict config error naming them (a typo must not silently no-op).
    pub fn from_value(v: &toml::Value) -> Result<McpPolicy, String> {
        /// Known `[mcp]` keys (`enabled` is owned by `mcp::mcp_enabled`).
        const KNOWN: [&str; 7] = [
            "enabled",
            "read",
            "write",
            "customisation",
            "admin",
            "allowed_accounts",
            "tools",
        ];
        /// Known `[mcp.tools.<name>]` keys.
        const TOOL_KEYS: [&str; 4] = ["enabled", "dry_run_default", "read_only", "destructive"];
        let mut p = McpPolicy::default();
        let Some(t) = v.as_table() else {
            return Err(
                "dc: [mcp] must be a table (e.g. [mcp] enabled = true), not a scalar".to_string(),
            );
        };
        let unknown: Vec<&str> = t
            .keys()
            .map(|k| k.as_str())
            .filter(|k| !KNOWN.contains(k))
            .collect();
        if !unknown.is_empty() {
            return Err(format!(
                "dc: config [mcp] unknown key(s): {} (allowed: {})",
                unknown.join(", "),
                KNOWN.join(", ")
            ));
        }
        p.read = opt_bool(t.get("read"), "mcp.read")?.unwrap_or(true);
        p.write = opt_bool(t.get("write"), "mcp.write")?.unwrap_or(true);
        p.customisation = opt_bool(t.get("customisation"), "mcp.customisation")?.unwrap_or(true);
        p.admin = opt_bool(t.get("admin"), "mcp.admin")?.unwrap_or(true);
        if let Some(a) = t.get("allowed_accounts") {
            p.allowed_accounts = Some(str_array(a, "mcp.allowed_accounts")?);
        }
        if let Some(tools) = t.get("tools") {
            let tt = tools
                .as_table()
                .ok_or_else(|| "dc: config [mcp.tools] must be a table".to_string())?;
            for (name, tv) in tt {
                let key = format!("mcp.tools.{name}");
                let ot = tv
                    .as_table()
                    .ok_or_else(|| format!("dc: config [{key}] must be a table"))?;
                let unknown: Vec<&str> = ot
                    .keys()
                    .map(|k| k.as_str())
                    .filter(|k| !TOOL_KEYS.contains(k))
                    .collect();
                if !unknown.is_empty() {
                    return Err(format!(
                        "dc: config [{key}] unknown key(s): {} (allowed: {})",
                        unknown.join(", "),
                        TOOL_KEYS.join(", ")
                    ));
                }
                p.tools.insert(
                    name.clone(),
                    ToolOverride {
                        enabled: opt_bool(ot.get("enabled"), &format!("{key}.enabled"))?,
                        dry_run_default: opt_bool(
                            ot.get("dry_run_default"),
                            &format!("{key}.dry_run_default"),
                        )?,
                        read_only: opt_bool(ot.get("read_only"), &format!("{key}.read_only"))?,
                        destructive: opt_bool(
                            ot.get("destructive"),
                            &format!("{key}.destructive"),
                        )?,
                    },
                );
            }
        }
        Ok(p)
    }
}

fn opt_bool(v: Option<&toml::Value>, key: &str) -> Result<Option<bool>, String> {
    match v {
        None => Ok(None),
        Some(toml::Value::Boolean(b)) => Ok(Some(*b)),
        Some(_) => Err(format!("dc: config key '{key}' must be a boolean")),
    }
}

fn str_array(v: &toml::Value, key: &str) -> Result<Vec<String>, String> {
    match v {
        toml::Value::Array(arr) => arr
            .iter()
            .map(|item| match item {
                toml::Value::String(s) => Ok(s.clone()),
                _ => Err(format!(
                    "dc: config key '{key}' must be an array of strings"
                )),
            })
            .collect(),
        _ => Err(format!(
            "dc: config key '{key}' must be an array of strings"
        )),
    }
}

// --------------------------------------------------------------- enforcement

impl McpPolicy {
    pub fn group_enabled(&self, g: ToolGroup) -> bool {
        match g {
            ToolGroup::Read => self.read,
            ToolGroup::Write => self.write,
            ToolGroup::Customisation => self.customisation,
            ToolGroup::Admin => self.admin,
        }
    }

    /// Server-side filter, called on the served tool list (tools/list) and on
    /// every call (tools/call): a disabled tool is REMOVED. A per-tool
    /// `enabled` override beats the group toggle in both directions;
    /// otherwise the group toggle decides. Surviving tools get their
    /// per-tool overrides applied via `apply_tool_overrides`.
    pub fn filter_tools(&self, tools: Vec<ToolDef>) -> Vec<ToolDef> {
        let mut out = Vec::with_capacity(tools.len());
        for mut t in tools {
            let per_tool = self.tools.get(t.name).and_then(|o| o.enabled);
            let enabled = per_tool.unwrap_or_else(|| self.group_enabled(t.group));
            if !enabled {
                continue;
            }
            self.apply_tool_overrides(&mut t);
            out.push(t);
        }
        out
    }

    /// Per-tool overrides on one surviving tool: `dry_run_default` (consumed by
    /// `ToolDef::argv_for`) and the `read_only` / `destructive` annotation
    /// hints (consumed by `to_rmcp_tool`).
    pub fn apply_tool_overrides(&self, tool: &mut ToolDef) {
        let Some(ov) = self.tools.get(tool.name) else {
            return;
        };
        if let Some(d) = ov.dry_run_default {
            tool.dry_run_default = Some(d);
        }
        if let Some(r) = ov.read_only {
            tool.read_only = r;
        }
        if let Some(d) = ov.destructive {
            tool.destructive = d;
        }
    }

    /// Gate the optional `account` tool param against `[mcp] allowed_accounts`
    /// (via `accounts::account_allowed`). When the list is set, an account is
    /// REQUIRED: a call with no `account` is a tool error rather than a
    /// silent run on the implicit default. A named account outside the list
    /// is a tool error too. List absent -> Ok(None), exactly v0 behavior.
    pub fn check_account(&self, account: Option<&str>) -> Result<Option<String>, String> {
        match account {
            None => {
                if self.allowed_accounts.is_some() {
                    Err("account required when [mcp] allowed_accounts is set".to_string())
                } else {
                    Ok(None)
                }
            }
            Some(a) => {
                if accounts::account_allowed(a, self.allowed_accounts.as_deref()) {
                    Ok(Some(a.to_string()))
                } else {
                    Err(format!(
                        "account '{a}' is not allowed by [mcp] allowed_accounts = [{}]",
                        self.allowed_accounts
                            .as_ref()
                            .map(|l| l.join(", "))
                            .unwrap_or_default()
                    ))
                }
            }
        }
    }
}

// -------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp;
    use serde_json::{json, Value};

    fn policy_from_toml(doc: &str) -> McpPolicy {
        let cfg = crate::config::parse_str(doc).unwrap();
        McpPolicy::from_config(&cfg).unwrap()
    }

    fn names(tools: &[ToolDef]) -> Vec<&'static str> {
        tools.iter().map(|t| t.name).collect()
    }

    // (a) customisation group off -> no customisation tool in the served list
    #[test]
    fn customisation_disabled_removes_the_whole_group() {
        let p = policy_from_toml("[mcp]\ncustomisation = false\n");
        let tools = p.filter_tools(mcp::full_registry());
        assert!(tools.iter().all(|t| t.group != ToolGroup::Customisation));
        assert!(names(&tools).iter().all(|n| !n.starts_with("discord_profile_")));
        // other groups untouched
        assert!(tools.iter().any(|t| t.group == ToolGroup::Read));
        assert!(tools.iter().any(|t| t.group == ToolGroup::Write));
        assert!(tools.iter().any(|t| t.group == ToolGroup::Admin));
    }

    // (b) flipping one [mcp.tools.<name>] enabled key toggles exactly that tool
    #[test]
    fn per_tool_enabled_toggles_exactly_one_tool() {
        let all = mcp::full_registry();
        let before = names(&all);
        let p = policy_from_toml("[mcp.tools.discord_profile_status]\nenabled = false\n");
        let after = names(&p.filter_tools(all));
        let removed: Vec<_> = before.iter().filter(|n| !after.contains(n)).collect();
        assert_eq!(removed, vec![&"discord_profile_status"]);
        // everything else (including the rest of the customisation group) stays
        assert!(after.contains(&"discord_profile_show"));
        assert!(after.contains(&"discord_profile_set_avatar"));
        assert_eq!(after.len(), before.len() - 1);
    }

    // (c) dry_run_default override applies only to the targeted tool
    #[test]
    fn dry_run_default_override_targets_only_that_tool() {
        let p = policy_from_toml("[mcp.tools.discord_send]\ndry_run_default = false\n");
        let tools = p.filter_tools(mcp::full_registry());
        let send = tools.iter().find(|t| t.name == "discord_send").unwrap();
        let argv = send
            .argv_for(&json!({"channel": "c", "text": "x"}))
            .unwrap();
        assert!(!argv.iter().any(|a| a == "--dry-run"), "{argv:?}");
        // an explicit per-call dry_run=true still wins over the override
        let argv = send
            .argv_for(&json!({"channel": "c", "text": "x", "dry_run": true}))
            .unwrap();
        assert!(argv.iter().any(|a| a == "--dry-run"));
        // the sibling write tool keeps its v0 default (dry-run ON)
        let reply = tools.iter().find(|t| t.name == "discord_reply").unwrap();
        let argv = reply
            .argv_for(&json!({"channel": "c", "message_id": "1", "text": "x"}))
            .unwrap();
        assert!(argv.iter().any(|a| a == "--dry-run"), "{argv:?}");
    }

    // (c') same override on a customisation (ToolSpec-based) tool: the default
    // is applied to the argv because the spec mapper has no dry_run input
    #[test]
    fn dry_run_default_override_on_a_customisation_tool() {
        let p = policy_from_toml("[mcp.tools.discord_profile_set_about]\ndry_run_default = false\n");
        let tools = p.filter_tools(mcp::full_registry());
        let about = tools
            .iter()
            .find(|t| t.name == "discord_profile_set_about")
            .unwrap();
        let argv = about.argv_for(&json!({"text": "hi"})).unwrap();
        assert_eq!(argv, vec!["profile", "set", "about", "hi"]);
        // zero-config default for the same tool is dry-run ON
        let tools = McpPolicy::default().filter_tools(mcp::full_registry());
        let about = tools
            .iter()
            .find(|t| t.name == "discord_profile_set_about")
            .unwrap();
        let argv = about.argv_for(&json!({"text": "hi"})).unwrap();
        assert_eq!(argv, vec!["profile", "set", "about", "hi", "--dry-run"]);
    }

    // (d) allowed_accounts permits listed and rejects unlisted accounts; when
    // the list is set, a call with NO account is an error too (no silent
    // implicit default)
    #[test]
    fn allowed_accounts_gate() {
        let p = policy_from_toml("[mcp]\nallowed_accounts = [\"work\", \"home\"]\n");
        let err = p.check_account(None).unwrap_err();
        assert_eq!(
            err,
            "account required when [mcp] allowed_accounts is set"
        );
        assert_eq!(p.check_account(Some("work")).unwrap().as_deref(), Some("work"));
        assert_eq!(p.check_account(Some("home")).unwrap().as_deref(), Some("home"));
        let err = p.check_account(Some("default")).unwrap_err();
        assert!(err.contains("default") && err.contains("allowed_accounts"));
        assert!(p.check_account(Some("ghost")).is_err());
        // absent list = all accounts allowed, no account required (v0)
        let p0 = McpPolicy::default();
        assert!(p0.allowed_accounts.is_none());
        assert_eq!(p0.check_account(None).unwrap(), None);
        assert!(p0.check_account(Some("anything")).is_ok());
    }

    // (d') an allowed account rides the v2 envelope via accounts::build_envelope
    #[test]
    fn allowed_account_rides_the_v2_envelope() {
        let p = policy_from_toml("[mcp]\nallowed_accounts = [\"work\"]\n");
        let acc = p.check_account(Some("work")).unwrap();
        let env: Value = accounts::build_envelope(&["me".to_string()], None, acc.as_deref());
        assert_eq!(env.get("v").and_then(Value::as_u64), Some(accounts::ENVELOPE_V2));
        assert_eq!(env.get("account").and_then(Value::as_str), Some("work"));
        assert!(env.get("token").is_none(), "no tool path carries a token");
        // no account passed -> envelope without account, exactly v0
        let env = accounts::build_envelope(&["me".to_string()], None, None);
        assert_eq!(env.get("v").and_then(Value::as_u64), Some(accounts::ENVELOPE_V2));
        assert!(env.get("account").is_none());
    }

    // (e) zero-config policy = all tools enabled, identical to v0
    #[test]
    fn zero_config_policy_enables_everything_like_v0() {
        let p = McpPolicy::from_value(&toml::Value::Table(toml::value::Table::new())).unwrap();
        assert!(p.read && p.write && p.customisation && p.admin);
        assert!(p.tools.is_empty() && p.allowed_accounts.is_none());
        let all = mcp::full_registry();
        let filtered = p.filter_tools(all.clone());
        assert_eq!(filtered.len(), all.len(), "zero-config removes nothing");
        // v0 surface intact with v0 hints/defaults
        let send = filtered.iter().find(|t| t.name == "discord_send").unwrap();
        let argv = send.argv_for(&json!({"channel": "c", "text": "x"})).unwrap();
        assert!(argv.iter().any(|a| a == "--dry-run"), "v0 dry_run default");
        let del = filtered.iter().find(|t| t.name == "discord_del").unwrap();
        assert!(del.destructive && !del.read_only);
        // empty config document parses to the same zero-config policy
        let p = policy_from_toml("");
        let all = mcp::full_registry();
        assert_eq!(p.filter_tools(all.clone()).len(), all.len());
    }

    // fix: a non-table [mcp] is a config error, never silently all-enabled
    #[test]
    fn non_table_mcp_is_a_config_error() {
        for v in [
            toml::Value::Boolean(false),
            toml::Value::String("off".into()),
            toml::Value::Integer(0),
        ] {
            let err = McpPolicy::from_value(&v).unwrap_err();
            assert!(err.contains("[mcp] must be a table"), "{err}");
        }
        // and the same through a parsed config document: mcp = false
        let cfg = crate::config::parse_str("mcp = false\n").unwrap();
        assert!(McpPolicy::from_config(&cfg).is_err());
        let cfg = crate::config::parse_str("mcp = \"off\"\n").unwrap();
        assert!(McpPolicy::from_config(&cfg).is_err());
    }

    // fix: unknown keys in [mcp] / [mcp.tools.<name>] are strict config errors
    #[test]
    fn unknown_keys_are_strict_errors() {
        // typo at the top level
        let cfg = crate::config::parse_str("[mcp]\nenabeld = true\n").unwrap();
        let err = McpPolicy::from_config(&cfg).unwrap_err();
        assert!(err.contains("enabeld"), "{err}");
        assert!(err.contains("unknown key"), "{err}");
        // typo inside a per-tool table
        let cfg = crate::config::parse_str("[mcp.tools.discord_send]\nenabeld = true\n").unwrap();
        let err = McpPolicy::from_config(&cfg).unwrap_err();
        assert!(err.contains("mcp.tools.discord_send") && err.contains("enabeld"), "{err}");
        // the full valid matrix still parses
        let p = policy_from_toml(
            "[mcp]\n\
             enabled = true\nread = true\nwrite = false\ncustomisation = true\nadmin = true\n\
             allowed_accounts = [\"work\"]\n\
             [mcp.tools.discord_send]\n\
             enabled = true\ndry_run_default = false\nread_only = false\ndestructive = true\n",
        );
        assert!(!p.write && p.read && p.customisation && p.admin);
        assert_eq!(p.allowed_accounts.as_deref(), Some(&["work".to_string()][..]));
        let ov = p.tools.get("discord_send").unwrap();
        assert_eq!(
            *ov,
            ToolOverride {
                enabled: Some(true),
                dry_run_default: Some(false),
                read_only: Some(false),
                destructive: Some(true),
            }
        );
    }

    // (f) per-tool enabled=false beats group on; enabled=true beats group off
    #[test]
    fn per_tool_enabled_beats_group_toggle() {
        // group on (default), one tool off
        let p = policy_from_toml("[mcp.tools.discord_del]\nenabled = false\n");
        let tools = p.filter_tools(mcp::full_registry());
        assert!(tools.iter().all(|t| t.name != "discord_del"));
        assert!(names(&tools).contains(&"discord_send"));
        // group off, one tool back on
        let p = policy_from_toml(
            "[mcp]\ncustomisation = false\n[mcp.tools.discord_profile_status]\nenabled = true\n",
        );
        let tools = p.filter_tools(mcp::full_registry());
        let n = names(&tools);
        assert!(n.contains(&"discord_profile_status"));
        assert!(!n.contains(&"discord_profile_show"));
        assert!(tools
            .iter()
            .all(|t| t.group != ToolGroup::Customisation || t.name == "discord_profile_status"));
    }

    // annotation overrides apply per tool and survive into the rmcp hints
    #[test]
    fn annotation_overrides_apply_per_tool() {
        let p = policy_from_toml(
            "[mcp.tools.discord_read]\nread_only = false\n\
             [mcp.tools.discord_send]\ndestructive = true\n",
        );
        let tools = p.filter_tools(mcp::full_registry());
        let read = tools.iter().find(|t| t.name == "discord_read").unwrap();
        assert!(!read.read_only);
        let send = tools.iter().find(|t| t.name == "discord_send").unwrap();
        assert!(send.destructive);
        // untouched tools keep their hints
        let me = tools.iter().find(|t| t.name == "discord_me").unwrap();
        assert!(me.read_only && !me.destructive);
    }

    // registry shape: four groups, 9 customisation tools, admin accounts tool,
    // every tool advertises the optional `account` input
    #[test]
    fn full_registry_shape_and_account_prop() {
        let reg = mcp::full_registry();
        for g in [
            ToolGroup::Read,
            ToolGroup::Write,
            ToolGroup::Customisation,
            ToolGroup::Admin,
        ] {
            assert!(reg.iter().any(|t| t.group == g), "group {g:?} missing");
        }
        assert_eq!(
            reg.iter().filter(|t| t.group == ToolGroup::Customisation).count(),
            9
        );
        let admin = reg.iter().find(|t| t.group == ToolGroup::Admin).unwrap();
        assert_eq!(admin.name, "discord_accounts");
        assert!(admin.read_only && !admin.destructive);
        assert_eq!(
            admin.argv_for(&json!({})).unwrap(),
            vec!["accounts", "--json"]
        );
        for t in &reg {
            assert!(
                t.input_schema
                    .get("properties")
                    .and_then(|p| p.get("account"))
                    .is_some(),
                "{} is missing the account input prop",
                t.name
            );
        }
    }

    // customisation write tools dry-run by default under zero config
    #[test]
    fn customisation_writes_default_to_dry_run() {
        let tools = McpPolicy::default().filter_tools(mcp::full_registry());
        let status = tools
            .iter()
            .find(|t| t.name == "discord_profile_status")
            .unwrap();
        let argv = status.argv_for(&json!({"text": "hi"})).unwrap();
        assert_eq!(argv, vec!["profile", "status", "hi", "--dry-run"]);
        // explicit dry_run=false posts (that is the only way a write leaves)
        let argv = status
            .argv_for(&json!({"text": "hi", "dry_run": false}))
            .unwrap();
        assert_eq!(argv, vec!["profile", "status", "hi"]);
        // the read-only show tool has no dry_run concept
        let show = tools
            .iter()
            .find(|t| t.name == "discord_profile_show")
            .unwrap();
        assert_eq!(show.argv_for(&json!({})).unwrap(), vec!["profile", "show"]);
    }

    // parse errors are clean config errors, same style as config.rs
    #[test]
    fn parse_errors_are_clean() {
        let cases: [(&str, &str); 5] = [
            ("[mcp]\nread = \"yes\"", "mcp.read"),
            ("[mcp]\nadmin = 1", "mcp.admin"),
            ("[mcp]\nallowed_accounts = \"work\"", "allowed_accounts"),
            ("[mcp]\nallowed_accounts = [\"work\", 3]", "allowed_accounts"),
            ("[mcp]\ntools = 5", "[mcp.tools]"),
        ];
        for (doc, needle) in cases {
            let cfg = crate::config::parse_str(doc).unwrap();
            let err = McpPolicy::from_config(&cfg).unwrap_err();
            assert!(err.contains(needle), "{doc} -> {err}");
        }
        let cfg = crate::config::parse_str("[mcp.tools.discord_send]\nenabled = 1\n").unwrap();
        let err = McpPolicy::from_config(&cfg).unwrap_err();
        assert!(err.contains("mcp.tools.discord_send.enabled") && err.contains("boolean"));
        let cfg = crate::config::parse_str("[mcp]\ntools.discord_send = 3\n").unwrap();
        let err = McpPolicy::from_config(&cfg).unwrap_err();
        assert!(err.contains("mcp.tools.discord_send"));
    }

    // group toggles parse individually and default to true
    #[test]
    fn group_toggles_parse() {
        let p = policy_from_toml("[mcp]\nread = false\nadmin = false\n");
        assert!(!p.read && p.write && p.customisation && !p.admin);
        let tools = p.filter_tools(mcp::full_registry());
        assert!(tools.iter().all(|t| t.group != ToolGroup::Read));
        assert!(tools.iter().all(|t| t.group != ToolGroup::Admin));
        assert!(tools.iter().any(|t| t.group == ToolGroup::Write));
    }
}
