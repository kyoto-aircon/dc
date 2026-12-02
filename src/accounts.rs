// phase 3 — multi-account.
//
// The daemon keeps one `State` per account (see `serve`/`handle_conn` in main.rs):
// each account gets its own `Ctx`, and with it its own Phase 5 `Limiter`, message
// cache and token, so a send routed to account A never touches account B's state.
//
// Daemon protocol v2 (one JSON line per connection, loopback 127.0.0.1 only):
//
//   v1 (back-compat): {"argv": [...], "token": "..."}            — no "v", no "account"
//   v2:               {"argv": [...], "token": "...", "account": "work", "v": 2}
//
// Routing rule (enforced by `route_account`, applied to every envelope that does
// not name an account — v1 or v2 alike):
//
//   - an explicitly requested account must be the built-in "default" or a
//     configured `[accounts.<id>]`; anything else is a CLEAN ERROR, never a
//     silent fallback to another account;
//   - no account requested: an explicit `[defaults] account` wins; otherwise
//     exactly one configured account is unambiguous and wins; zero configured
//     accounts means the built-in "default"; MULTIPLE configured accounts with
//     no default is a CLEAN ERROR listing the ids — a v1 envelope must never
//     get a silent wrong-account reply;
//   - a "v" other than 2 is rejected as an unsupported envelope version.
//
// Tokens never leave memory: config stores references only (`token_env` /
// `token_cmd` / `token_envfile` per account), resolved at first use via Phase 1's
// `Config::resolve_token_reference` and held in the account's `Ctx`.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Duration;

use crate::config::Config;
use crate::{Args, Ctx, State};

/// Built-in account id, always present (env/.env/CDP token path).
pub const DEFAULT_ACCOUNT: &str = "default";
/// Current daemon envelope version.
pub const ENVELOPE_V2: u64 = 2;

// ------------------------------------------------------------------- specs

/// One `[accounts.<id>]` entry. Token fields are REFERENCES, never literals.
#[derive(Clone, Debug)]
pub struct AccountSpec {
    pub id: String,
    pub note: Option<String>,
    pub token_env: Option<String>,
    pub token_cmd: Option<String>,
    pub token_envfile: Option<String>,
}

/// Parse the reserved `[accounts.*]` passthrough into typed specs, sorted by id
/// so `dc accounts` and routing errors are deterministic.
pub fn specs_from_config(cfg: &Config) -> Vec<AccountSpec> {
    let mut keys: Vec<&String> = cfg.accounts.keys().collect();
    keys.sort();
    keys.into_iter()
        .filter_map(|k| {
            let t = cfg.accounts.get(k)?.as_table()?;
            Some(AccountSpec {
                id: k.clone(),
                note: opt_str(t, "note"),
                token_env: opt_str(t, "token_env"),
                token_cmd: opt_str(t, "token_cmd"),
                token_envfile: opt_str(t, "token_envfile"),
            })
        })
        .collect()
}

fn opt_str(t: &toml::value::Table, key: &str) -> Option<String> {
    t.get(key).and_then(|v| v.as_str()).map(|s| s.to_string())
}

pub fn spec_by_id(cfg: &Config, id: &str) -> Option<AccountSpec> {
    specs_from_config(cfg).into_iter().find(|s| s.id == id)
}

/// Resolve one account's token reference IN MEMORY ONLY, reusing Phase 1's
/// `Config::resolve_token_reference` (order: token_env, token_envfile, token_cmd).
/// The result is never printed, logged, or written anywhere.
pub fn resolve_spec_token(spec: &AccountSpec) -> Option<String> {
    let c = Config {
        token_env: spec.token_env.clone(),
        token_cmd: spec.token_cmd.clone(),
        token_envfile: spec.token_envfile.clone(),
        ..Default::default()
    };
    c.resolve_token_reference()
}

// ------------------------------------------------------------------ accounts

/// Everything the daemon needs to route and to lazily create per-account state.
pub struct Accounts {
    pub specs: Vec<AccountSpec>,
    /// `[defaults] account` — an explicit default, if configured
    pub explicit_default: Option<String>,
    /// token for the built-in "default" account from the existing env/.env path,
    /// resolved once at serve time (CDP still lazy, as before)
    pub env_token: Option<String>,
    pub cdp: String,
    pub ttl: Duration,
}

impl Accounts {
    pub(crate) fn new(a: &Args, cfg: &Config) -> Accounts {
        Accounts {
            specs: specs_from_config(cfg),
            explicit_default: cfg.defaults.account.clone(),
            env_token: crate::resolve_token(a),
            cdp: a.cdp.clone(),
            // the daemon has always used a hard 30s cache TTL
            ttl: Duration::from_secs(30),
        }
    }

    /// Configured account ids (not including the built-in "default").
    pub fn ids(&self) -> Vec<String> {
        self.specs.iter().map(|s| s.id.clone()).collect()
    }

    pub fn explicit_default(&self) -> Option<&str> {
        self.explicit_default.as_deref()
    }

    /// The per-account state map `serve` starts with: the built-in "default"
    /// plus one entry per configured account. Named accounts start with an
    /// empty token — their reference resolves at first use (see `ensure_token`).
    pub(crate) fn initial_map(&self) -> HashMap<String, State> {
        let mut m = HashMap::new();
        m.insert(DEFAULT_ACCOUNT.to_string(), self.state_for(DEFAULT_ACCOUNT));
        for s in &self.specs {
            m.insert(s.id.clone(), self.state_for(&s.id));
        }
        m
    }

    /// Get (or lazily create) the state for a routed account id.
    pub(crate) fn ensure<'m>(&self, map: &'m mut HashMap<String, State>, id: &str) -> &'m mut State {
        if !map.contains_key(id) {
            map.insert(id.to_string(), self.state_for(id));
        }
        map.get_mut(id).expect("state just inserted")
    }

    fn state_for(&self, id: &str) -> State {
        let tok = if id == DEFAULT_ACCOUNT {
            self.env_token.clone().unwrap_or_default()
        } else {
            String::new()
        };
        State::new(Ctx::new(tok, self.cdp.clone()), self.ttl)
    }

    /// Resolve a named account's token reference in memory (first use).
    pub fn spec_token(&self, id: &str) -> Option<String> {
        self.specs
            .iter()
            .find(|s| s.id == id)
            .and_then(resolve_spec_token)
    }
}

/// Make sure a routed account's state holds a token, in memory only.
///
/// The envelope token (already resolved client-side for this account) wins;
/// `ra.token` is never consulted (a --token smuggled in argv is stripped
/// daemon-side before parse_args and cleared again below regardless).
/// Otherwise a NAMED account resolves ONLY its own `[accounts.<id>]` reference —
/// falling back to the default account's token or the browser would be a silent
/// wrong-account reply, so it is a clean error instead. The built-in "default"
/// keeps the existing path: `[accounts.default]` reference if present, then
/// env/.env/CDP via `acquire_token`.
pub(crate) fn ensure_token(
    st: &mut State,
    ra: &Args,
    accts: &Accounts,
    target: &str,
    envelope_tok: Option<&str>,
) -> Result<(), String> {
    if let Some(t) = envelope_tok {
        if !t.is_empty() {
            st.ctx.tok = t.to_string();
            st.ctx.from_cdp = false;
        }
    }
    if !st.ctx.tok.is_empty() {
        return Ok(());
    }
    if target != DEFAULT_ACCOUNT {
        return match accts.spec_token(target) {
            Some(t) => {
                st.ctx.tok = t;
                st.ctx.from_cdp = false;
                Ok(())
            }
            None => Err(format!(
                "account '{target}' has no token: [accounts.{target}] token_env/token_cmd/token_envfile did not resolve"
            )),
        };
    }
    if let Some(t) = accts.spec_token(DEFAULT_ACCOUNT) {
        st.ctx.tok = t;
        st.ctx.from_cdp = false;
        return Ok(());
    }
    // never ra.token: the daemon takes a token only from the envelope's "token"
    // field (handled above) or the account's own reference / env / CDP. argv is
    // stripped of --token before parse_args daemon-side; this clears it again so
    // no argv-smuggled token can ever reach the fallback path
    let mut ra_safe = ra.clone();
    ra_safe.token = None;
    let (t, from_cdp) = crate::acquire_token(&ra_safe, true)?;
    st.ctx.tok = t;
    st.ctx.from_cdp = from_cdp;
    Ok(())
}

// ------------------------------------------------------------------ envelope

/// Parsed request envelope.
pub struct Envelope {
    pub argv: Vec<String>,
    pub token: Option<String>,
    pub account: Option<String>,
    pub v: Option<u64>,
}

/// Parse a request line. `token` stays tolerant (non-string ignored, as v1 did);
/// `account` and `v` must have the right type when present.
pub fn parse_envelope(req: &Value) -> Result<Envelope, String> {
    let argv = req
        .get("argv")
        .and_then(Value::as_array)
        .map(|v| {
            v.iter()
                .map(|x| x.as_str().unwrap_or("").to_string())
                .collect()
        })
        .unwrap_or_default();
    let token = req
        .get("token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let account = match req.get("account") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err("envelope 'account' must be a string".to_string()),
    };
    let v = match req.get("v") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => Some(
            n.as_u64()
                .ok_or_else(|| "envelope 'v' must be a non-negative integer".to_string())?,
        ),
        Some(_) => return Err("envelope 'v' must be an integer".to_string()),
    };
    Ok(Envelope {
        argv,
        token,
        account,
        v,
    })
}

/// Version gate: v1 (no "v") is accepted, v2 is current, anything else is a clean error.
pub fn check_version(v: Option<u64>) -> Result<(), String> {
    match v {
        None => Ok(()),
        Some(ENVELOPE_V2) => Ok(()),
        Some(x) => Err(format!(
            "unsupported envelope version {x} (this daemon speaks v{ENVELOPE_V2}; v1 envelopes without \"v\" are accepted)"
        )),
    }
}

/// Client-side envelope: always v2, `account`/`token` only when present.
pub fn build_envelope(argv: &[String], token: Option<&str>, account: Option<&str>) -> Value {
    let mut m = serde_json::Map::new();
    m.insert("argv".to_string(), json!(argv));
    if let Some(t) = token {
        m.insert("token".to_string(), json!(t));
    }
    if let Some(a) = account {
        m.insert("account".to_string(), json!(a));
    }
    m.insert("v".to_string(), json!(ENVELOPE_V2));
    Value::Object(m)
}

/// `--account <id>` (or `--account=<id>`) inside an argv vector.
pub fn account_flag_in_argv(argv: &[String]) -> Option<String> {
    let mut it = argv.iter();
    while let Some(a) = it.next() {
        if a == "--account" {
            return it.next().cloned();
        }
        if let Some(v) = a.strip_prefix("--account=") {
            return Some(v.to_string());
        }
    }
    None
}

// ------------------------------------------------------------------ routing

/// Pure routing decision: (requested account, configured ids, explicit default)
/// -> target account id. See the module header for the rule. Never falls back
/// silently: ambiguous or unknown requests are clean errors.
pub fn route_account(
    requested: Option<&str>,
    configured: &[String],
    explicit_default: Option<&str>,
) -> Result<String, String> {
    let configured_list = || {
        if configured.is_empty() {
            "none".to_string()
        } else {
            configured.join(", ")
        }
    };
    if let Some(id) = requested {
        if id == DEFAULT_ACCOUNT || configured.iter().any(|c| c == id) {
            return Ok(id.to_string());
        }
        return Err(format!(
            "unknown account '{id}' (configured: {}; built-in '{DEFAULT_ACCOUNT}')",
            configured_list()
        ));
    }
    if let Some(d) = explicit_default {
        if d == DEFAULT_ACCOUNT || configured.iter().any(|c| c == d) {
            return Ok(d.to_string());
        }
        return Err(format!(
            "default account '{d}' is not a configured account (configured: {})",
            configured_list()
        ));
    }
    match configured.len() {
        0 => Ok(DEFAULT_ACCOUNT.to_string()),
        1 => Ok(configured[0].clone()),
        _ => Err(format!(
            "multiple accounts configured ({}) but no [defaults] account: pass an explicit account (envelope \"account\" / --account / DC_ACCOUNT)",
            configured.join(", ")
        )),
    }
}

/// Combined pure routing over a whole envelope: parse + version gate + account
/// selection (envelope "account" first, then a --account flag inside argv).
/// NOTE: `handle_conn` itself routes on the envelope "account" field ONLY — it
/// strips --account/--token from argv before parse_args — so this helper is the
/// stricter superset used by tests and any caller that has not sanitized argv.
pub fn route_envelope(
    req: &Value,
    configured: &[String],
    explicit_default: Option<&str>,
) -> Result<String, String> {
    let env = parse_envelope(req)?;
    check_version(env.v)?;
    let argv_flag = account_flag_in_argv(&env.argv);
    let requested = env.account.as_deref().or(argv_flag.as_deref());
    route_account(requested, configured, explicit_default)
}

/// Phase 6 hook (MCP `allowed_accounts`): pure allow-list check.
/// `None` means all accounts are allowed.
pub fn account_allowed(account: &str, allowed: Option<&[String]>) -> bool {
    match allowed {
        None => true,
        Some(list) => list.iter().any(|a| a == account),
    }
}

// ------------------------------------------------------------- client-side

/// Pure precedence merge for account selection: --account > DC_ACCOUNT >
/// [defaults] account. The built-in "default" is applied daemon-side by the
/// safe routing rule (unambiguous single/no account, else a clean error).
pub fn merge_account(
    flag: Option<String>,
    flag_set: bool,
    env: Option<String>,
    config: Option<String>,
) -> Option<String> {
    if flag_set {
        flag
    } else {
        env.or(config)
    }
}

/// Client-side token for the requested account. A named account resolves ONLY
/// its own `[accounts.<id>]` reference — never the default account's token.
/// The default account (or no explicit account) keeps the existing
/// --token/env/.env/config-reference path.
pub(crate) fn client_token(a: &Args, cfg: &Config) -> Option<String> {
    if let Some(id) = &a.account {
        if id != DEFAULT_ACCOUNT {
            return spec_by_id(cfg, id).and_then(|s| resolve_spec_token(&s));
        }
    }
    crate::resolve_token(a).or_else(|| cfg.resolve_token_reference())
}

/// In-process fallback (auto_spawn = false): token for the requested account.
/// A named account must resolve its own reference; unknown ids are a clean error.
pub(crate) fn inprocess_token(a: &Args, cfg: &Config) -> Result<(String, bool), String> {
    if let Some(id) = &a.account {
        if id != DEFAULT_ACCOUNT {
            return match spec_by_id(cfg, id) {
                Some(spec) => match resolve_spec_token(&spec) {
                    Some(t) => Ok((t, false)),
                    None => Err(format!(
                        "account '{id}' has no token: [accounts.{id}] token_env/token_cmd/token_envfile did not resolve"
                    )),
                },
                None => {
                    let specs = specs_from_config(cfg);
                    Err(format!(
                        "unknown account '{id}' (configured: {})",
                        if specs.is_empty() {
                            "none".to_string()
                        } else {
                            specs.iter().map(|s| s.id.as_str()).collect::<Vec<_>>().join(", ")
                        }
                    ))
                }
            };
        }
    }
    crate::acquire_token(a, true)
}

// ------------------------------------------------------------------ command

/// `dc accounts`: list account ids, note, and masked live identity (username + id
/// via GET /users/@me). NEVER prints a token.
pub(crate) fn cmd_accounts(a: &Args, st: &mut State) -> Result<String, String> {
    let cfg = Config::load(a.config_path.as_deref());
    let specs = specs_from_config(&cfg);
    let configured: Vec<String> = specs.iter().map(|s| s.id.clone()).collect();
    let mut ids = vec![DEFAULT_ACCOUNT.to_string()];
    for id in &configured {
        if !ids.contains(id) {
            ids.push(id.clone());
        }
    }
    let effective_default =
        route_account(None, &configured, cfg.defaults.account.as_deref())
            .unwrap_or_else(|_| DEFAULT_ACCOUNT.to_string());
    // handle_conn stamps the routed account id onto ra.account before execute
    let self_id = a.account.clone().unwrap_or_else(|| DEFAULT_ACCOUNT.to_string());

    let mut rows: Vec<Value> = Vec::new();
    for id in &ids {
        let spec = specs.iter().find(|s| &s.id == id);
        let note = spec.and_then(|s| s.note.clone()).unwrap_or_default();
        // live identity via GET /users/@me with this account's own token
        let me = if *id == self_id {
            st.ctx.call("GET", "/users/@me", None).ok()
        } else {
            let tok = if *id == DEFAULT_ACCOUNT {
                crate::resolve_token(a).or_else(|| cfg.resolve_token_reference())
            } else {
                spec.and_then(resolve_spec_token)
            };
            match tok {
                Some(t) => {
                    let mut c = Ctx::new(t, a.cdp.clone());
                    c.call("GET", "/users/@me", None).ok()
                }
                None => None,
            }
        };
        let (username, uid) = match &me {
            Some(u) => (
                u.get("username")
                    .and_then(Value::as_str)
                    .unwrap_or("?")
                    .to_string(),
                crate::id_of(u),
            ),
            None => (String::new(), String::new()),
        };
        rows.push(json!({
            "account": id,
            "default": id == &effective_default,
            "note": note,
            "username": username,
            "id": uid,
        }));
    }
    if a.json {
        return Ok(Value::Array(rows).to_string());
    }
    let mut out: Vec<String> = Vec::new();
    for r in &rows {
        let id = r.get("account").and_then(Value::as_str).unwrap_or("?");
        let def = r.get("default").and_then(Value::as_bool) == Some(true);
        let note = r.get("note").and_then(Value::as_str).unwrap_or("");
        let user = r.get("username").and_then(Value::as_str).unwrap_or("");
        let uid = r.get("id").and_then(Value::as_str).unwrap_or("");
        let mut line = if def {
            format!("{id} (default)")
        } else {
            id.to_string()
        };
        if !user.is_empty() {
            line.push_str(&format!("  {user} ({uid})"));
        } else {
            line.push_str("  no live identity (no resolvable token)");
        }
        if !note.is_empty() {
            line.push_str(&format!("  # {note}"));
        }
        out.push(line);
    }
    Ok(out.join("\n"))
}

// -------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Instant;

    /// Serializes tests that touch process-global env vars.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn spec(id: &str) -> AccountSpec {
        AccountSpec {
            id: id.to_string(),
            note: None,
            token_env: None,
            token_cmd: None,
            token_envfile: None,
        }
    }

    // --- envelope parsing / versioning ---

    #[test]
    fn envelope_v1_has_no_version_and_no_account() {
        let req = json!({"argv": ["read", "123"], "token": "t"});
        let e = parse_envelope(&req).unwrap();
        assert_eq!(e.v, None);
        assert_eq!(e.account, None);
        assert_eq!(e.argv, vec!["read".to_string(), "123".to_string()]);
        assert_eq!(e.token.as_deref(), Some("t"));
        check_version(e.v).unwrap(); // v1 accepted
    }

    #[test]
    fn envelope_v2_carries_account_and_version() {
        let req = json!({"argv": ["me"], "account": "work", "v": 2});
        let e = parse_envelope(&req).unwrap();
        assert_eq!(e.v, Some(ENVELOPE_V2));
        assert_eq!(e.account.as_deref(), Some("work"));
        assert!(e.token.is_none());
        check_version(e.v).unwrap();
    }

    #[test]
    fn envelope_rejects_future_versions_and_bad_types() {
        let req = json!({"argv": ["me"], "v": 3});
        let e = parse_envelope(&req).unwrap();
        let err = check_version(e.v).unwrap_err();
        assert!(err.contains("unsupported envelope version 3"));
        assert!(parse_envelope(&json!({"argv": ["me"], "v": "two"})).is_err());
        assert!(parse_envelope(&json!({"argv": ["me"], "account": 5})).is_err());
        // empty strings are treated as absent
        let e = parse_envelope(&json!({"argv": ["me"], "account": "", "v": 2})).unwrap();
        assert_eq!(e.account, None);
    }

    #[test]
    fn build_envelope_is_v2_and_omits_absent_fields() {
        let e = build_envelope(&["read".into(), "1".into()], Some("t"), Some("work"));
        assert_eq!(e.get("v").and_then(Value::as_u64), Some(2));
        assert_eq!(e.get("account").and_then(Value::as_str), Some("work"));
        assert_eq!(e.get("token").and_then(Value::as_str), Some("t"));
        assert_eq!(
            e.get("argv").and_then(Value::as_array).unwrap().len(),
            2
        );
        let e2 = build_envelope(&["me".into()], None, None);
        assert_eq!(e2.get("v").and_then(Value::as_u64), Some(2));
        assert!(e2.get("account").is_none());
        assert!(e2.get("token").is_none());
    }

    // --- routing decisions ---

    #[test]
    fn routing_prefers_the_requested_account() {
        let ids = vec!["work".to_string(), "home".to_string()];
        assert_eq!(route_account(Some("work"), &ids, None).unwrap(), "work");
        // an explicit request beats the configured default
        assert_eq!(route_account(Some("home"), &ids, Some("work")).unwrap(), "home");
        // the built-in default is always routable
        assert_eq!(route_account(Some("default"), &ids, None).unwrap(), "default");
    }

    #[test]
    fn routing_unknown_account_is_a_clean_error() {
        let ids = vec!["work".to_string()];
        let err = route_account(Some("nope"), &ids, None).unwrap_err();
        assert!(err.contains("unknown account 'nope'"));
        assert!(err.contains("work"));
    }

    #[test]
    fn no_request_single_account_routes_to_it() {
        // v1 envelope, exactly one configured account: unambiguous
        assert_eq!(route_account(None, &["work".to_string()], None).unwrap(), "work");
    }

    #[test]
    fn no_request_no_accounts_uses_builtin_default() {
        assert_eq!(route_account(None, &[], None).unwrap(), "default");
    }

    #[test]
    fn no_request_explicit_default_wins() {
        let ids = vec!["work".to_string(), "home".to_string()];
        assert_eq!(route_account(None, &ids, Some("home")).unwrap(), "home");
    }

    #[test]
    fn multiple_accounts_no_default_is_a_clean_error_never_silent() {
        let ids = vec!["work".to_string(), "home".to_string()];
        let err = route_account(None, &ids, None).unwrap_err();
        assert!(err.contains("multiple accounts"));
        assert!(err.contains("work") && err.contains("home"));
        assert!(err.contains("account"));
    }

    #[test]
    fn explicit_default_must_be_configured() {
        let ids = vec!["work".to_string()];
        let err = route_account(None, &ids, Some("ghost")).unwrap_err();
        assert!(err.contains("ghost"));
        assert_eq!(route_account(None, &ids, Some("default")).unwrap(), "default");
    }

    #[test]
    fn route_envelope_v2_prefers_envelope_account_over_argv_flag() {
        let ids = vec!["a".to_string(), "b".to_string()];
        let req = json!({"argv": ["me", "--account", "b"], "account": "a", "v": 2});
        assert_eq!(route_envelope(&req, &ids, None).unwrap(), "a");
        let req2 = json!({"argv": ["me", "--account", "b"], "v": 2});
        assert_eq!(route_envelope(&req2, &ids, None).unwrap(), "b");
        let req3 = json!({"argv": ["me", "--account=home"], "v": 2});
        assert!(route_envelope(&req3, &ids, None).is_err()); // home not configured
    }

    #[test]
    fn route_envelope_v1_ambiguous_is_clean_error() {
        let ids = vec!["a".to_string(), "b".to_string()];
        let req = json!({"argv": ["read", "1"], "token": "t"});
        let err = route_envelope(&req, &ids, None).unwrap_err();
        assert!(err.contains("multiple accounts"));
        // same v1 envelope is fine with a single account or an explicit default
        assert_eq!(route_envelope(&req, &["a".to_string()], None).unwrap(), "a");
        assert_eq!(route_envelope(&req, &ids, Some("b")).unwrap(), "b");
        assert_eq!(route_envelope(&req, &[], None).unwrap(), "default");
        // and a future version is rejected outright
        let err = route_envelope(&json!({"argv": ["me"], "v": 9}), &ids, None).unwrap_err();
        assert!(err.contains("unsupported envelope version"));
    }

    /// Proof that a request routed to account A never touches account B's State:
    /// routing is a pure fn over (envelope, ids) -> target id, and the per-account
    /// map hands out disjoint entries per id.
    #[test]
    fn routing_to_a_never_touches_b_state() {
        let accts = Accounts {
            specs: vec![
                AccountSpec { note: Some("job".into()), ..spec("a") },
                AccountSpec { ..spec("b") },
            ],
            explicit_default: None,
            env_token: None,
            cdp: "http://127.0.0.1:9223".into(),
            ttl: Duration::from_secs(30),
        };
        let mut map = accts.initial_map();
        assert!(map.contains_key("default") && map.contains_key("a") && map.contains_key("b"));

        // a "send" envelope for account a routes to a only
        let req = json!({"argv": ["send", "1", "hi"], "account": "a", "v": 2});
        let target = route_envelope(&req, &accts.ids(), accts.explicit_default()).unwrap();
        assert_eq!(target, "a");
        {
            let st = accts.ensure(&mut map, &target);
            st.ctx.tok = "tok-a-in-use".to_string();
            st.cache.insert(
                "1".to_string(),
                crate::Cached {
                    msgs: vec![json!({"id": "1"})],
                    asked: 20,
                    at: Instant::now(),
                },
            );
        }
        // b's state is untouched: different (empty) token, empty cache
        let b = map.get("b").unwrap();
        assert_ne!(b.ctx.tok, "tok-a-in-use");
        assert!(b.cache.is_empty());
        // routing for b lands on b's own, distinct entry
        let req_b = json!({"argv": ["send", "1", "hi"], "account": "b", "v": 2});
        let target_b = route_envelope(&req_b, &accts.ids(), accts.explicit_default()).unwrap();
        assert_eq!(target_b, "b");
        assert!(!std::ptr::eq(map.get("a").unwrap(), map.get("b").unwrap()));
        // and a v1 envelope with two accounts and no default never picks one silently
        assert!(route_envelope(&json!({"argv": ["send", "1", "hi"]}), &accts.ids(), None).is_err());
    }

    // --- account_allowed (Phase 6 hook) ---

    #[test]
    fn account_allowed_none_means_all() {
        assert!(account_allowed("anything", None));
        assert!(account_allowed("work", None));
        assert!(account_allowed("default", None));
    }

    #[test]
    fn account_allowed_list_is_exact() {
        let list = vec!["work".to_string()];
        assert!(account_allowed("work", Some(&list)));
        assert!(!account_allowed("home", Some(&list)));
        assert!(!account_allowed("default", Some(&list)));
        assert!(!account_allowed("", Some(&list)));
    }

    // --- account selection precedence ---

    #[test]
    fn merge_account_precedence_flag_env_config() {
        assert_eq!(
            merge_account(Some("flag".into()), true, Some("env".into()), Some("cfg".into())),
            Some("flag".to_string())
        );
        assert_eq!(
            merge_account(None, false, Some("env".into()), Some("cfg".into())),
            Some("env".to_string())
        );
        assert_eq!(merge_account(None, false, None, Some("cfg".into())), Some("cfg".to_string()));
        assert_eq!(merge_account(None, false, None, None), None);
    }

    #[test]
    fn account_flag_in_argv_variants() {
        assert_eq!(
            account_flag_in_argv(&["read".into(), "--account".into(), "work".into()]).as_deref(),
            Some("work")
        );
        assert_eq!(
            account_flag_in_argv(&["--account=home".into()]).as_deref(),
            Some("home")
        );
        assert_eq!(account_flag_in_argv(&["read".into(), "1".into()]), None);
    }

    // --- config passthrough -> specs ---

    #[test]
    fn specs_parse_from_accounts_passthrough_sorted() {
        let cfg = crate::config::parse_str(
            "[accounts.work]\ntoken_env = \"WORK_TOKEN\"\nnote = \"job\"\n\
             [accounts.home]\ntoken_cmd = \"pass show home\"\n\
             [defaults]\naccount = \"work\"\n",
        )
        .unwrap();
        let specs = specs_from_config(&cfg);
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].id, "home");
        assert_eq!(specs[0].token_cmd.as_deref(), Some("pass show home"));
        assert_eq!(specs[1].id, "work");
        assert_eq!(specs[1].note.as_deref(), Some("job"));
        assert_eq!(specs[1].token_env.as_deref(), Some("WORK_TOKEN"));
        assert_eq!(cfg.defaults.account.as_deref(), Some("work"));
    }

    // --- token reference resolution (temp env / envfile / cmd), in memory only ---

    #[test]
    fn spec_token_resolves_env_envfile_cmd_and_precedence() {
        let _g = ENV_LOCK.lock().unwrap();
        let var = "DC_PHASE3_TEST_TOKEN_VAR";
        let saved = std::env::var(var).ok();
        std::env::set_var(var, "tok-from-env");

        let mut s = spec("x");
        s.token_env = Some(var.to_string());
        s.token_envfile = Some("/nonexistent-dc-phase3".into());
        s.token_cmd = Some("echo tok-from-cmd".into());
        // token_env wins over envfile and cmd
        assert_eq!(resolve_spec_token(&s).as_deref(), Some("tok-from-env"));

        // envfile: raw single line
        let dir = std::env::temp_dir().join(format!("dc-accounts-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("token.txt");
        std::fs::write(&f, "tok-from-file\n").unwrap();
        s.token_env = None;
        s.token_envfile = Some(f.to_string_lossy().into_owned());
        assert_eq!(resolve_spec_token(&s).as_deref(), Some("tok-from-file"));

        // envfile KEY=value form: DISCORD_TOKEN wins
        std::fs::write(&f, "OTHER=abc\nDISCORD_TOKEN=tok-kv\n").unwrap();
        assert_eq!(resolve_spec_token(&s).as_deref(), Some("tok-kv"));

        // cmd: stdout of the command (cross-platform via config's runner)
        s.token_envfile = None;
        s.token_cmd = Some("echo tok-from-cmd".into());
        assert_eq!(resolve_spec_token(&s).as_deref(), Some("tok-from-cmd"));

        // nothing set -> None
        let empty = spec("x");
        assert_eq!(resolve_spec_token(&empty), None);

        match saved {
            Some(v) => std::env::set_var(var, v),
            None => std::env::remove_var(var),
        }
        std::fs::remove_dir_all(&dir).ok();
    }
}
