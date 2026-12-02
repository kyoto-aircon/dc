// phase 1 — dc.toml config files.
//
// Search order: `--config <path>` > `$DC_CONFIG` > platform config dir
// (Windows: %APPDATA%/dc/dc.toml; otherwise $XDG_CONFIG_HOME/dc/dc.toml or
// ~/.config/dc/dc.toml). No file anywhere: built-in defaults, silently —
// zero-config behaviour is identical to no config support at all.
//
// Sections: [daemon], [defaults], and RESERVED [accounts.*] / [mcp] kept as raw
// toml::Value passthrough for phases 3 and 2/6 (parse-tolerant: they load without
// error and are ignored here, but stay reachable through this loader).
//
// Security: config stores token REFERENCES only (token_env / token_cmd /
// token_envfile). A token-shaped literal anywhere in the file is refused with a
// warning on stderr; the offending value is never printed, logged, or committed.

use std::path::{Path, PathBuf};

use crate::Args;

// ------------------------------------------------------------------- types

#[derive(Clone, Debug)]
pub struct Config {
    /// file the config was loaded from; None when zero-config defaults are in use
    pub path: Option<PathBuf>,
    pub daemon: DaemonCfg,
    pub defaults: DefaultsCfg,
    /// RESERVED for phase 3 (multi-account): raw passthrough, parsed but unused here.
    pub accounts: toml::value::Table,
    /// RESERVED for phases 2/6 (MCP policy): raw passthrough, parsed but unused here.
    pub mcp: toml::Value,
    /// Token references (never literals). First set wins, in this order.
    pub token_env: Option<String>,
    pub token_cmd: Option<String>,
    pub token_envfile: Option<String>,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            path: None,
            daemon: DaemonCfg::default(),
            defaults: DefaultsCfg::default(),
            accounts: toml::value::Table::new(),
            mcp: toml::Value::Table(toml::value::Table::new()),
            token_env: None,
            token_cmd: None,
            token_envfile: None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct DaemonCfg {
    pub port: Option<u16>,
    pub idle_timeout_secs: Option<u64>,
    pub auto_spawn: Option<bool>,
}

impl DaemonCfg {
    pub fn port_or(&self, default: u16) -> u16 {
        self.port.unwrap_or(default)
    }
    pub fn idle_timeout_secs_or(&self, default: u64) -> u64 {
        self.idle_timeout_secs.unwrap_or(default)
    }
    pub fn auto_spawn_or(&self, default: bool) -> bool {
        self.auto_spawn.unwrap_or(default)
    }
}

#[derive(Clone, Debug, Default)]
pub struct DefaultsCfg {
    pub json: Option<bool>,
    pub dry_run: Option<bool>,
    pub fresh: Option<bool>,
    pub typing: Option<bool>,
    pub timeout_secs: Option<u64>,
    pub n: Option<usize>,
    pub width: Option<usize>,
    pub cdp: Option<String>,
    pub since: Option<String>,
    pub before: Option<String>,
    pub author: Option<String>,
    pub cache_ttl_secs: Option<u64>,
    /// RESERVED for phase 3: default account id.
    pub account: Option<String>,
}

// ------------------------------------------------------------------ loader

impl Config {
    /// Load the effective config for this process. `explicit` is the `--config <path>`
    /// value and overrides every search location. On a malformed file or a refused
    /// token literal this prints the reason to stderr and exits with code 2; use
    /// `try_load` for the fallible form. Later phases (2/3/6) should call this same
    /// loader instead of re-parsing TOML.
    pub fn load(explicit: Option<&str>) -> Config {
        match Config::try_load(explicit) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(2);
            }
        }
    }

    pub fn try_load(explicit: Option<&str>) -> Result<Config, String> {
        let dc_config = std::env::var("DC_CONFIG")
            .ok()
            .filter(|s| !s.trim().is_empty());
        load_from(
            explicit.map(|s| s.to_string()),
            dc_config,
            platform_config_candidates(),
        )
    }
}

/// Pure search-order core, split from env access so tests need no process-global
/// environment. Order: explicit --config > $DC_CONFIG > candidates in order.
fn load_from(
    explicit: Option<String>,
    dc_config: Option<String>,
    candidates: Vec<PathBuf>,
) -> Result<Config, String> {
    if let Some(p) = explicit {
        let path = PathBuf::from(&p);
        if !path.is_file() {
            return Err(format!("dc: --config: no such file: {}", path.display()));
        }
        return parse_file(&path);
    }
    if let Some(p) = dc_config {
        let path = PathBuf::from(&p);
        if path.is_file() {
            return parse_file(&path);
        }
        eprintln!(
            "dc: warning: DC_CONFIG={} is not a file, continuing the search",
            path.display()
        );
    }
    for cand in candidates {
        if cand.is_file() {
            return parse_file(&cand);
        }
    }
    Ok(Config::default())
}

/// Platform config dir candidates: %APPDATA%/dc/dc.toml on Windows, else
/// $XDG_CONFIG_HOME/dc/dc.toml then ~/.config/dc/dc.toml.
fn platform_config_candidates() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if cfg!(windows) {
        if let Ok(appdata) = std::env::var("APPDATA") {
            if !appdata.is_empty() {
                v.push(PathBuf::from(appdata).join("dc").join("dc.toml"));
            }
        }
    } else {
        if let Ok(x) = std::env::var("XDG_CONFIG_HOME") {
            if !x.is_empty() {
                v.push(PathBuf::from(x).join("dc").join("dc.toml"));
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            if !home.is_empty() {
                v.push(PathBuf::from(home).join(".config").join("dc").join("dc.toml"));
            }
        }
    }
    v
}

fn parse_file(path: &Path) -> Result<Config, String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("dc: read {}: {e}", path.display()))?;
    let mut cfg = parse_str(&text)?;
    cfg.path = Some(path.to_path_buf());
    Ok(cfg)
}

/// Parse TOML text into a Config, running the token-literal security scan first.
pub fn parse_str(text: &str) -> Result<Config, String> {
    let val: toml::Value = toml::from_str(text).map_err(|e| {
        // The toml error's Display embeds the offending SOURCE LINE, which can
        // contain a token literal — rebuild the message from message()/span()
        // only (line/col derived from the span, never the snippet), then run a
        // redaction pass over the final string as a second layer
        let mut msg = match e.span() {
            Some(span) => {
                let (line, col) = line_col_of(text, span.start);
                format!(
                    "dc: config parse error at line {line}, column {col}: {}",
                    e.message()
                )
            }
            None => format!("dc: config parse error: {}", e.message()),
        };
        msg = redact_token_shapes(&msg);
        msg
    })?;
    scan_token_literals(&val, "")?;
    Config::from_value(&val)
}

/// 1-based (line, column) of a byte offset in `text` — counts chars only and
/// never includes the line itself in any output.
fn line_col_of(text: &str, byte: usize) -> (usize, usize) {
    let mut line = 1usize;
    let mut col = 1usize;
    for (i, ch) in text.char_indices() {
        if i >= byte {
            break;
        }
        if ch == '\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line, col)
}

/// Append `run` to `out`, replacing it with `<redacted>` when it is token-shaped.
fn push_run(out: &mut String, run: &mut String) {
    if looks_like_token(run) {
        out.push_str("<redacted>");
    } else {
        out.push_str(run);
    }
    run.clear();
}

/// Replace every token-shaped run in `s` with `<redacted>`: split on any char
/// outside the token alphabet so literals embedded in a longer string are caught.
fn redact_token_shapes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut run = String::new();
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || ch == '.' {
            run.push(ch);
        } else {
            push_run(&mut out, &mut run);
            out.push(ch);
        }
    }
    push_run(&mut out, &mut run);
    out
}

// ------------------------------------------------------- token-literal scan

/// Discord token shape: three dot-separated base64url segments (id . ts . hmac),
/// roughly 24+ / 5+ / 20+ chars, total length >= 50. Heuristic on purpose — when in
/// doubt the loader refuses; only token_env/token_cmd/token_envfile are accepted.
fn looks_like_token(s: &str) -> bool {
    if s.len() < 50
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.')
    {
        return false;
    }
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() == 3 && parts[0].len() >= 20 && parts[1].len() >= 5 && parts[2].len() >= 20
}

/// Walk the whole document: refuse a `token = "..."` key outright, and refuse any
/// string value that matches the Discord token shape — exactly, or as a run inside
/// a longer string — wherever it appears (including inside reserved sections).
/// The offending value is never included in any message.
fn scan_token_literals(v: &toml::Value, path: &str) -> Result<(), String> {
    if let Some(s) = v.as_str() {
        // exact match, plus any RUN inside a longer string: split on every char
        // outside the token alphabet and refuse if any run is token-shaped
        // (catches `token_cmd = "echo <lit>"` and `note = "backup: <lit> ok"`)
        let embedded = s
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.'))
            .any(looks_like_token);
        if looks_like_token(s) || embedded {
            return Err(refuse_token_literal(path));
        }
    }
    match v {
        toml::Value::Table(t) => {
            for (k, val) in t {
                let p = if path.is_empty() {
                    k.clone()
                } else {
                    format!("{path}.{k}")
                };
                if k == "token" && val.is_str() {
                    return Err(refuse_token_literal(&p));
                }
                scan_token_literals(val, &p)?;
            }
        }
        toml::Value::Array(arr) => {
            for (i, item) in arr.iter().enumerate() {
                scan_token_literals(item, &format!("{path}[{i}]"))?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn refuse_token_literal(path: &str) -> String {
    eprintln!(
        "dc: warning: config key '{path}' holds a token literal — refused. Store a \
         reference instead (token_env / token_cmd / token_envfile). The value is never printed."
    );
    format!(
        "dc: config refuses a token literal at '{path}'; use token_env / token_cmd / \
         token_envfile references only (the value is never printed)"
    )
}

// ------------------------------------------------------------ value parsing

impl Config {
    fn from_value(v: &toml::Value) -> Result<Config, String> {
        let root = v
            .as_table()
            .ok_or_else(|| "dc: config root must be a table".to_string())?;
        let mut c = Config::default();
        if let Some(d) = root.get("daemon") {
            c.daemon = DaemonCfg::from_value(d, "daemon")?;
        }
        if let Some(d) = root.get("defaults") {
            c.defaults = DefaultsCfg::from_value(d, "defaults")?;
        }
        if let Some(a) = root.get("accounts") {
            c.accounts = a
                .as_table()
                .cloned()
                .ok_or_else(|| "dc: config [accounts] must be a table".to_string())?;
        }
        if let Some(m) = root.get("mcp") {
            c.mcp = m.clone();
        }
        c.token_env = opt_str(root.get("token_env"), "token_env")?;
        c.token_cmd = opt_str(root.get("token_cmd"), "token_cmd")?;
        c.token_envfile = opt_str(root.get("token_envfile"), "token_envfile")?;
        Ok(c)
    }
}

impl DaemonCfg {
    fn from_value(v: &toml::Value, path: &str) -> Result<DaemonCfg, String> {
        let t = table_of(v, path)?;
        Ok(DaemonCfg {
            port: opt_u16(t.get("port"), "daemon.port")?,
            idle_timeout_secs: opt_u64(t.get("idle_timeout_secs"), "daemon.idle_timeout_secs")?,
            auto_spawn: opt_bool(t.get("auto_spawn"), "daemon.auto_spawn")?,
        })
    }
}

impl DefaultsCfg {
    fn from_value(v: &toml::Value, path: &str) -> Result<DefaultsCfg, String> {
        let t = table_of(v, path)?;
        Ok(DefaultsCfg {
            json: opt_bool(t.get("json"), "defaults.json")?,
            dry_run: opt_bool(t.get("dry_run"), "defaults.dry_run")?,
            fresh: opt_bool(t.get("fresh"), "defaults.fresh")?,
            typing: opt_bool(t.get("typing"), "defaults.typing")?,
            timeout_secs: opt_u64(t.get("timeout_secs"), "defaults.timeout_secs")?,
            n: opt_usize(t.get("n"), "defaults.n")?,
            width: opt_usize(t.get("width"), "defaults.width")?,
            cdp: opt_str(t.get("cdp"), "defaults.cdp")?,
            since: opt_str(t.get("since"), "defaults.since")?,
            before: opt_str(t.get("before"), "defaults.before")?,
            author: opt_str(t.get("author"), "defaults.author")?,
            cache_ttl_secs: opt_u64(t.get("cache_ttl_secs"), "defaults.cache_ttl_secs")?,
            account: opt_str(t.get("account"), "defaults.account")?,
        })
    }
}

fn table_of<'a>(v: &'a toml::Value, path: &str) -> Result<&'a toml::value::Table, String> {
    v.as_table()
        .ok_or_else(|| format!("dc: config [{path}] must be a table"))
}

fn opt_str(v: Option<&toml::Value>, key: &str) -> Result<Option<String>, String> {
    match v {
        None => Ok(None),
        Some(toml::Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("dc: config key '{key}' must be a string")),
    }
}

fn opt_bool(v: Option<&toml::Value>, key: &str) -> Result<Option<bool>, String> {
    match v {
        None => Ok(None),
        Some(toml::Value::Boolean(b)) => Ok(Some(*b)),
        Some(_) => Err(format!("dc: config key '{key}' must be a boolean")),
    }
}

fn opt_u64(v: Option<&toml::Value>, key: &str) -> Result<Option<u64>, String> {
    match v {
        None => Ok(None),
        Some(toml::Value::Integer(i)) if *i >= 0 => Ok(Some(*i as u64)),
        Some(_) => Err(format!("dc: config key '{key}' must be a non-negative integer")),
    }
}

fn opt_u16(v: Option<&toml::Value>, key: &str) -> Result<Option<u16>, String> {
    match v {
        None => Ok(None),
        Some(toml::Value::Integer(i)) if (0..=65535).contains(i) => Ok(Some(*i as u16)),
        Some(_) => Err(format!("dc: config key '{key}' must be an integer in 0..=65535")),
    }
}

fn opt_usize(v: Option<&toml::Value>, key: &str) -> Result<Option<usize>, String> {
    match v {
        None => Ok(None),
        Some(toml::Value::Integer(i)) if *i >= 0 => Ok(Some(*i as usize)),
        Some(_) => Err(format!("dc: config key '{key}' must be a non-negative integer")),
    }
}

// ------------------------------------------------------- token references

impl Config {
    /// Resolve the configured token reference to a secret, held in memory only.
    /// Order: token_env, then token_envfile, then token_cmd. The result is never
    /// printed or written anywhere; None means "no reference configured/resolvable".
    pub fn resolve_token_reference(&self) -> Option<String> {
        if let Some(var) = &self.token_env {
            if let Ok(v) = std::env::var(var) {
                if !v.is_empty() {
                    return Some(v);
                }
            }
        }
        if let Some(path) = &self.token_envfile {
            if let Ok(text) = std::fs::read_to_string(path) {
                let t = token_from_envfile(&text);
                if !t.is_empty() {
                    return Some(t);
                }
            }
        }
        if let Some(cmd) = &self.token_cmd {
            let t = token_from_cmd(cmd);
            if !t.is_empty() {
                return Some(t);
            }
        }
        None
    }
}

/// A token_envfile holds either the raw token on a single line, or KEY=value lines
/// (DISCORD_TOKEN wins, else the first non-empty pair).
fn token_from_envfile(text: &str) -> String {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    if lines.len() == 1 {
        let l = lines[0];
        if !l.contains('=') || looks_like_token(l) {
            return l.to_string();
        }
    }
    let mut first: Option<String> = None;
    for l in lines {
        if let Some((k, v)) = l.split_once('=') {
            let v = v.trim().trim_matches('"').trim_matches('\'');
            if k.trim() == "DISCORD_TOKEN" {
                return v.to_string();
            }
            if first.is_none() && !v.is_empty() {
                first = Some(v.to_string());
            }
        }
    }
    first.unwrap_or_default()
}

/// Run a token_cmd reference (`cmd /C` on Windows, `sh -c` elsewhere) and take its
/// stdout, trimmed. Only the exit status is inspected; output never reaches a log.
fn token_from_cmd(cmd: &str) -> String {
    let out = if cfg!(windows) {
        std::process::Command::new("cmd").args(["/C", cmd]).output()
    } else {
        std::process::Command::new("sh").args(["-c", cmd]).output()
    };
    match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => String::new(),
    }
}

// ------------------------------------------------- precedence merge into Args

/// Merge environment variables and config-file values into parsed args.
///
/// Precedence everywhere: `--flag` > environment > config file > built-in default.
/// A flag already present in `a` (its `_set` marker / Some value) always wins.
pub(crate) fn merge_args(a: &mut Args, cfg: &Config) {
    merge_with(a, cfg, &|k| std::env::var(k).ok())
}

fn merge_with(a: &mut Args, cfg: &Config, env: &dyn Fn(&str) -> Option<String>) {
    // phase 1: --flag > env > config > built-in default, per setting
    if !a.json_set {
        if let Some(v) = env_bool("DC_JSON", env) {
            a.json = v;
        } else if let Some(v) = cfg.defaults.json {
            a.json = v;
        }
    }
    if !a.dry_run_set {
        if let Some(v) = env_bool("DC_DRY_RUN", env) {
            a.dry_run = v;
        } else if let Some(v) = cfg.defaults.dry_run {
            a.dry_run = v;
        }
    }
    if !a.fresh_set {
        if let Some(v) = env_bool("DC_FRESH", env) {
            a.fresh = v;
        } else if let Some(v) = cfg.defaults.fresh {
            a.fresh = v;
        }
    }
    if !a.typing_set {
        if let Some(v) = env_bool("DC_TYPE", env) {
            a.typing = v;
        } else if let Some(v) = cfg.defaults.typing {
            a.typing = v;
        }
    }
    if !a.timeout_set {
        if let Some(v) = env_num::<u64>("DC_TIMEOUT", env) {
            a.timeout = v;
        } else if let Some(v) = cfg.defaults.timeout_secs {
            a.timeout = v;
        }
    }
    if !a.cdp_set {
        if let Some(v) = env_str("DC_CDP", env) {
            a.cdp = v;
        } else if let Some(v) = &cfg.defaults.cdp {
            a.cdp = v.clone();
        }
    }
    if !a.n_set {
        if let Some(v) = env_num::<usize>("DC_N", env) {
            a.n = v;
        } else if let Some(v) = cfg.defaults.n {
            a.n = v;
        }
    }
    if !a.width_set {
        if let Some(v) = env_num::<usize>("DC_WIDTH", env) {
            a.width = v;
        } else if let Some(v) = cfg.defaults.width {
            a.width = v;
        }
    }
    if a.since.is_none() {
        if let Some(v) = env_str("DC_SINCE", env) {
            a.since = Some(v);
        } else if let Some(v) = &cfg.defaults.since {
            a.since = Some(v.clone());
        }
    }
    if a.before.is_none() {
        if let Some(v) = env_str("DC_BEFORE", env) {
            a.before = Some(v);
        } else if let Some(v) = &cfg.defaults.before {
            a.before = Some(v.clone());
        }
    }
    if a.author.is_none() {
        if let Some(v) = env_str("DC_AUTHOR", env) {
            a.author = Some(v);
        } else if let Some(v) = &cfg.defaults.author {
            a.author = Some(v.clone());
        }
    }
    if !a.listen_set {
        if let Some(v) = env_num::<u16>("DC_LISTEN", env) {
            a.listen = v;
        } else if let Some(v) = cfg.daemon.port {
            a.listen = v;
        }
    }
    if !a.idle_set {
        if let Some(v) = env_num::<u64>("DC_IDLE", env) {
            a.idle = v;
        } else if let Some(v) = cfg.daemon.idle_timeout_secs {
            a.idle = v;
        }
    }
    // no --flag exists for these two; env > config > built-in default
    if let Some(v) = env_num::<u64>("DC_CACHE_TTL", env) {
        a.cache_ttl = v;
    } else if let Some(v) = cfg.defaults.cache_ttl_secs {
        a.cache_ttl = v;
    }
    if let Some(v) = env_bool("DC_AUTO_SPAWN", env) {
        a.auto_spawn = v;
    } else if let Some(v) = cfg.daemon.auto_spawn {
        a.auto_spawn = v;
    }
}

fn env_bool(name: &str, env: &dyn Fn(&str) -> Option<String>) -> Option<bool> {
    let raw = env(name)?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => {
            eprintln!("dc: warning: ignoring {name}={raw:?} (expected true/false/1/0)");
            None
        }
    }
}

fn env_num<T: std::str::FromStr>(name: &str, env: &dyn Fn(&str) -> Option<String>) -> Option<T> {
    let raw = env(name)?;
    match raw.trim().parse::<T>() {
        Ok(v) => Some(v),
        Err(_) => {
            eprintln!("dc: warning: ignoring {name}={raw:?} (expected a number)");
            None
        }
    }
}

fn env_str(name: &str, env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    env(name).filter(|s| !s.is_empty())
}

// -------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// Serializes the tests that touch process-global env vars.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "dc-config-test-{}-{tag}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn write(path: &Path, text: &str) {
        std::fs::write(path, text).unwrap();
    }

    /// Remove every DC_* env var, returning them so the test can restore.
    fn clear_dc_env() -> Vec<(String, String)> {
        let mut saved = Vec::new();
        for (k, v) in std::env::vars() {
            if k.starts_with("DC_") {
                saved.push((k.clone(), v));
                std::env::remove_var(&k);
            }
        }
        saved
    }

    fn restore_env(saved: Vec<(String, String)>) {
        for (k, v) in saved {
            std::env::set_var(&k, &v);
        }
    }

    fn fake_env<'a>(map: &'a HashMap<&'a str, &'a str>) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| map.get(k).map(|s| s.to_string())
    }

    /// Path as a TOML-safe string (forward slashes; Windows accepts them in fs calls).
    fn toml_path(p: &Path) -> String {
        p.to_string_lossy().replace('\\', "/")
    }

    // --- zero-config defaults ---

    #[test]
    fn zero_config_defaults_are_silent() {
        let cfg = load_from(None, None, vec![]).unwrap();
        assert!(cfg.path.is_none());
        assert!(cfg.daemon.port.is_none());
        assert!(cfg.defaults.json.is_none());
        assert_eq!(cfg.daemon.port_or(crate::PORT), 8790);
        assert_eq!(cfg.daemon.idle_timeout_secs_or(crate::IDLE_SECS), 600);
        assert!(cfg.daemon.auto_spawn_or(true));
        assert!(cfg.accounts.is_empty());
        assert!(cfg.token_env.is_none() && cfg.token_cmd.is_none() && cfg.token_envfile.is_none());

        // merging a default config with a clean env changes nothing
        let mut a = Args::defaults();
        let env = HashMap::new();
        merge_with(&mut a, &cfg, &fake_env(&env));
        assert_eq!(a.listen, crate::PORT);
        assert_eq!(a.idle, crate::IDLE_SECS);
        assert_eq!(a.timeout, 60);
        assert_eq!(a.n, 10);
        assert_eq!(a.width, 80);
        assert_eq!(a.cache_ttl, 30);
        assert!(a.auto_spawn);
        assert!(!a.json && !a.dry_run && !a.fresh && !a.typing);
    }

    // --- search order ---

    #[test]
    fn search_order_explicit_then_dc_config_then_candidates() {
        let dir = temp_dir("search");
        let explicit = dir.join("explicit.toml");
        let dc = dir.join("env.toml");
        let c1 = dir.join("cand1.toml");
        let c2 = dir.join("cand2.toml");
        write(&explicit, "[daemon]\nport = 1111\n");
        write(&dc, "[daemon]\nport = 2222\n");
        write(&c1, "[daemon]\nport = 3333\n");
        write(&c2, "[daemon]\nport = 4444\n");

        // candidates in order, first hit wins
        let cfg = load_from(None, None, vec![c1.clone(), c2.clone()]).unwrap();
        assert_eq!(cfg.daemon.port, Some(3333));
        assert_eq!(cfg.path.as_deref(), Some(c1.as_path()));

        // $DC_CONFIG beats the platform candidates
        let cfg = load_from(None, Some(dc.to_string_lossy().into_owned()), vec![c1.clone()]).unwrap();
        assert_eq!(cfg.daemon.port, Some(2222));

        // --config beats everything
        let cfg = load_from(
            Some(explicit.to_string_lossy().into_owned()),
            Some(dc.to_string_lossy().into_owned()),
            vec![c1.clone()],
        )
        .unwrap();
        assert_eq!(cfg.daemon.port, Some(1111));
        assert_eq!(cfg.path.as_deref(), Some(explicit.as_path()));

        // explicit path that does not exist is a hard error
        let missing = dir.join("nope.toml");
        assert!(load_from(Some(missing.to_string_lossy().into_owned()), None, vec![]).is_err());

        // $DC_CONFIG set but missing falls through to the candidates
        let cfg = load_from(
            None,
            Some(missing.to_string_lossy().into_owned()),
            vec![c2.clone()],
        )
        .unwrap();
        assert_eq!(cfg.daemon.port, Some(4444));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn dc_config_env_var_is_honored() {
        let _g = ENV_LOCK.lock().unwrap();
        let saved = clear_dc_env();
        let dir = temp_dir("dcenv");
        let f = dir.join("dc.toml");
        write(&f, "[daemon]\nport = 7777\n");
        std::env::set_var("DC_CONFIG", &f);
        let cfg = Config::try_load(None).unwrap();
        assert_eq!(cfg.daemon.port, Some(7777));
        assert_eq!(cfg.path.as_deref(), Some(f.as_path()));
        std::env::remove_var("DC_CONFIG");
        restore_env(saved);
        std::fs::remove_dir_all(&dir).ok();
    }

    // --- precedence merge: flag > env > config > default ---

    #[test]
    fn precedence_flag_beats_env_beats_config_beats_default() {
        let toml = r#"
            [daemon]
            port = 9999
            idle_timeout_secs = 111
            auto_spawn = false
            [defaults]
            json = true
            dry_run = true
            timeout_secs = 120
            n = 42
            width = 200
            cdp = "http://127.0.0.1:9999"
            cache_ttl_secs = 99
            since = "123"
        "#;
        let cfg = parse_str(toml).unwrap();

        // config alone applies where no flag/env exists
        let mut a = Args::defaults();
        merge_with(&mut a, &cfg, &fake_env(&HashMap::new()));
        assert!(a.json); // config
        assert!(a.dry_run); // config
        assert_eq!(a.timeout, 120); // config
        assert_eq!(a.n, 42); // config
        assert_eq!(a.width, 200); // config
        assert_eq!(a.cdp, "http://127.0.0.1:9999");
        assert_eq!(a.listen, 9999); // [daemon] port
        assert_eq!(a.idle, 111);
        assert_eq!(a.cache_ttl, 99);
        assert!(!a.auto_spawn);
        assert_eq!(a.since.as_deref(), Some("123"));

        // env beats config
        let mut env = HashMap::new();
        env.insert("DC_TIMEOUT", "45");
        env.insert("DC_LISTEN", "7777");
        env.insert("DC_JSON", "0");
        env.insert("DC_CACHE_TTL", "7");
        env.insert("DC_AUTO_SPAWN", "1");
        let mut a = Args::defaults();
        merge_with(&mut a, &cfg, &fake_env(&env));
        assert_eq!(a.timeout, 45);
        assert_eq!(a.listen, 7777);
        assert!(!a.json);
        assert_eq!(a.cache_ttl, 7);
        assert!(a.auto_spawn);

        // flags beat env and config
        let mut a = Args::defaults();
        a.json = true; // --json passed
        a.json_set = true;
        a.timeout_set = true;
        a.listen_set = true;
        a.n_set = true;
        a.since = Some("9".into()); // --since passed
        let mut env = HashMap::new();
        env.insert("DC_JSON", "0");
        env.insert("DC_TIMEOUT", "45");
        env.insert("DC_LISTEN", "7777");
        env.insert("DC_N", "5");
        env.insert("DC_SINCE", "77");
        merge_with(&mut a, &cfg, &fake_env(&env));
        assert!(a.json); // flag, not env "0" nor config
        assert_eq!(a.timeout, 60); // flag marker keeps the parsed/default value
        assert_eq!(a.listen, crate::PORT);
        assert_eq!(a.n, 10);
        assert_eq!(a.since.as_deref(), Some("9"));

        // nothing anywhere: built-in defaults
        let mut a = Args::defaults();
        merge_with(&mut a, &Config::default(), &fake_env(&HashMap::new()));
        assert_eq!(a.timeout, 60);
        assert_eq!(a.listen, crate::PORT);
        assert_eq!(a.idle, crate::IDLE_SECS);
        assert_eq!(a.cache_ttl, 30);
        assert!(a.auto_spawn);
    }

    #[test]
    fn parse_args_loads_config_file() {
        let _g = ENV_LOCK.lock().unwrap();
        let saved = clear_dc_env();
        let dir = temp_dir("parseargs");
        let f = dir.join("dc.toml");
        write(&f, "[daemon]\nport = 6666\nidle_timeout_secs = 42\n[defaults]\njson = true\n");
        let a = crate::parse_args(vec![
            "--config".into(),
            f.to_string_lossy().into_owned(),
            "read".into(),
            "123".into(),
        ]);
        assert_eq!(a.cmd, "read");
        assert_eq!(a.config_path.as_deref(), Some(f.to_string_lossy().as_ref()));
        assert_eq!(a.listen, 6666);
        assert_eq!(a.idle, 42);
        assert!(a.json);
        // a flag still wins over the file
        let a = crate::parse_args(vec![
            "--config".into(),
            f.to_string_lossy().into_owned(),
            "--listen".into(),
            "5555".into(),
            "read".into(),
        ]);
        assert_eq!(a.listen, 5555);
        restore_env(saved);
        std::fs::remove_dir_all(&dir).ok();
    }

    // --- token-literal refusal ---

    #[test]
    fn token_key_literal_is_refused_without_echoing_value() {
        let err = parse_str("token = \"super-secret-value-xyz\"\n").unwrap_err();
        assert!(err.contains("'token'"), "unexpected error: {err}");
        assert!(!err.contains("super-secret-value-xyz"), "value leaked: {err}");
    }

    #[test]
    fn token_shaped_string_anywhere_is_refused() {
        let lit = "MTIzNDU2Nzg5MDEyMzQ1Njc4OTAx.GhyeTg.aBcDeFgHiJkLmNoPqRsTuVwXyZ1234567890ab";
        assert!(looks_like_token(lit));
        let toml = format!("[defaults]\nnote = \"{lit}\"\n");
        let err = parse_str(&toml).unwrap_err();
        assert!(!err.contains(lit), "value leaked: {err}");

        // inside a reserved section too
        let toml = format!("[accounts.alice]\ntoken = \"{lit}\"\n");
        let err = parse_str(&toml).unwrap_err();
        assert!(err.contains("accounts.alice.token"));
        assert!(!err.contains(lit));

        // inside an array
        let toml = format!("[mcp]\nkeys = [\"{lit}\"]\n");
        assert!(parse_str(&toml).is_err());
    }

    #[test]
    fn token_reference_keys_are_accepted() {
        let cfg = parse_str(
            "token_env = \"DISCORD_TOKEN\"\ntoken_cmd = \"pass discord\"\ntoken_envfile = \"/run/secret\"\n",
        )
        .unwrap();
        assert_eq!(cfg.token_env.as_deref(), Some("DISCORD_TOKEN"));
        assert_eq!(cfg.token_cmd.as_deref(), Some("pass discord"));
        assert_eq!(cfg.token_envfile.as_deref(), Some("/run/secret"));
    }

    #[test]
    fn token_shape_heuristics() {
        assert!(looks_like_token(
            "MTIzNDU2Nzg5MDEyMzQ1Njc4OTAx.GhyeTg.aBcDeFgHiJkLmNoPqRsTuVwXyZ1234567890ab"
        ));
        assert!(!looks_like_token("hello world"));
        assert!(!looks_like_token("1.2.3"));
        assert!(!looks_like_token("a.b.c"));
        assert!(!looks_like_token("short.notation.here"));
        assert!(!looks_like_token(&"x".repeat(80))); // no dots
    }

    // --- reserved sections ---

    #[test]
    fn reserved_sections_load_and_stay_accessible() {
        let cfg = parse_str(
            r#"
            [daemon]
            port = 8790
            [accounts.alice]
            token_env = "ALICE_TOKEN"
            note = "main"
            [accounts.bob]
            token_cmd = "pass show discord/bob"
            [mcp]
            enabled = true
            allowed_accounts = ["alice"]
            [mcp.tools.discord_send]
            dry_run_default = true
            [defaults]
            account = "alice"
            "#,
        )
        .unwrap();
        // [accounts.*] passthrough for phase 3
        let alice = cfg.accounts.get("alice").and_then(|a| a.get("token_env")).and_then(|v| v.as_str());
        assert_eq!(alice, Some("ALICE_TOKEN"));
        let bob = cfg.accounts.get("bob").and_then(|a| a.get("token_cmd")).and_then(|v| v.as_str());
        assert_eq!(bob, Some("pass show discord/bob"));
        // [mcp] passthrough for phases 2/6
        assert_eq!(
            cfg.mcp.get("enabled").and_then(|v| v.as_bool()),
            Some(true)
        );
        assert_eq!(
            cfg.mcp
                .get("tools")
                .and_then(|t| t.get("discord_send"))
                .and_then(|s| s.get("dry_run_default"))
                .and_then(|v| v.as_bool()),
            Some(true)
        );
        // reserved default account noted for phase 3
        assert_eq!(cfg.defaults.account.as_deref(), Some("alice"));
        // and the known sections still parse
        assert_eq!(cfg.daemon.port, Some(8790));
    }

    // --- token reference resolution ---

    #[test]
    fn token_reference_resolution_from_env_envfile_and_cmd() {
        let _g = ENV_LOCK.lock().unwrap();
        let saved = clear_dc_env();
        std::env::set_var("DC_TEST_TOKEN_VAR", "secret-from-env-123");

        let dir = temp_dir("tokenref");
        let raw = dir.join("raw-token");
        write(&raw, "raw-secret-line-456\n");
        let envf = dir.join("env-style");
        write(&envf, "# comment\nOTHER=x\nDISCORD_TOKEN=\"file-secret-789\"\n");

        let cfg = parse_str(&format!(
            "token_env = \"DC_TEST_TOKEN_VAR\"\ntoken_envfile = \"{}\"\n",
            toml_path(&envf)
        ))
        .unwrap();
        // token_env wins first
        assert_eq!(cfg.resolve_token_reference().as_deref(), Some("secret-from-env-123"));

        let cfg = parse_str(&format!("token_envfile = \"{}\"\n", toml_path(&envf))).unwrap();
        assert_eq!(cfg.resolve_token_reference().as_deref(), Some("file-secret-789"));

        let cfg = parse_str(&format!("token_envfile = \"{}\"\n", toml_path(&raw))).unwrap();
        assert_eq!(cfg.resolve_token_reference().as_deref(), Some("raw-secret-line-456"));

        // `echo` works under both `cmd /C` and `sh -c`
        let cfg = parse_str("token_cmd = \"echo cmd-secret-000\"\n").unwrap();
        assert_eq!(cfg.resolve_token_reference().as_deref(), Some("cmd-secret-000"));

        // unresolvable reference -> None (falls through to CDP at runtime)
        let cfg = parse_str("token_env = \"DC_DEFINITELY_MISSING_VAR\"\n").unwrap();
        assert!(cfg.resolve_token_reference().is_none());

        restore_env(saved);
        std::fs::remove_dir_all(&dir).ok();
    }

    // --- type strictness on known keys ---

    #[test]
    fn wrong_types_in_known_keys_are_errors() {
        assert!(parse_str("[daemon]\nport = \"abc\"\n").is_err());
        assert!(parse_str("[daemon]\nport = 70000\n").is_err());
        assert!(parse_str("[defaults]\njson = \"yes\"\n").is_err());
        assert!(parse_str("[defaults]\ntimeout_secs = -5\n").is_err());
        assert!(parse_str("not a table").is_err());
        // but reserved sections stay parse-tolerant at any shape
        assert!(parse_str("[mcp]\nanything = [1, 2, {x = \"y\"}]\n").is_ok());
        assert!(parse_str("[accounts]\nnotatable = 5\n").is_ok()); // table of anything goes
        assert!(parse_str("accounts = 5\n").is_err()); // [accounts] itself must be a table
    }

    // --- parse errors never echo the source line (token redaction) ---

    #[test]
    fn parse_error_does_not_echo_a_source_line_containing_a_token_literal() {
        let lit = "MTIzNDU2Nzg5MDEyMzQ1Njc4OTAx.GhyeTg.aBcDeFgHiJkLmNoPqRsTuVwXyZ1234567890ab";
        assert!(looks_like_token(lit));
        // unterminated string -> parse error whose Display would embed the line
        let text = format!("note = \"{lit}");
        let err = parse_str(&text).unwrap_err();
        assert!(err.contains("parse error"), "unexpected: {err}");
        assert!(err.contains("line 1"), "still names the position: {err}");
        assert!(!err.contains(lit), "parse error leaked the literal: {err}");
    }

    #[test]
    fn redact_token_shapes_replaces_token_runs_anywhere_in_a_string() {
        let lit = "MTIzNDU2Nzg5MDEyMzQ1Njc4OTAx.GhyeTg.aBcDeFgHiJkLmNoPqRsTuVwXyZ1234567890ab";
        let s = format!("boom at {lit} near end");
        let r = redact_token_shapes(&s);
        assert!(!r.contains(lit), "redaction missed the literal: {r}");
        assert!(r.contains("<redacted>"));
        assert!(r.contains("boom at"));
        // dotted but not token-shaped strings survive untouched
        assert_eq!(redact_token_shapes("v1.2.3 ok"), "v1.2.3 ok");
        assert_eq!(redact_token_shapes(""), "");
    }

    #[test]
    fn line_col_of_counts_chars_not_bytes() {
        assert_eq!(line_col_of("abc", 0), (1, 1));
        assert_eq!(line_col_of("abc", 2), (1, 3));
        assert_eq!(line_col_of("ab\ncd", 3), (2, 1));
        assert_eq!(line_col_of("ab\ncd", 4), (2, 2));
        assert_eq!(line_col_of("aé\nb", 4), (2, 1)); // é is 2 bytes; offset 4 is 'b'
    }

    // --- token runs embedded inside longer strings are refused ---

    #[test]
    fn token_runs_embedded_in_longer_strings_are_refused() {
        let lit = "MTIzNDU2Nzg5MDEyMzQ1Njc4OTAx.GhyeTg.aBcDeFgHiJkLmNoPqRsTuVwXyZ1234567890ab";
        // inside a token_cmd reference value
        let err = parse_str(&format!("token_cmd = \"echo {lit}\"")).unwrap_err();
        assert!(err.contains("'token_cmd'"), "names the key path: {err}");
        assert!(!err.contains(lit), "value leaked: {err}");
        // inside a free-form note, surrounded by other text
        let err = parse_str(&format!("[defaults]\nnote = \"backup: {lit} ok\"\n")).unwrap_err();
        assert!(err.contains("defaults.note"), "names the key path: {err}");
        assert!(!err.contains(lit), "value leaked: {err}");
        // near-misses that are dotted but not token-shaped stay accepted
        assert!(parse_str("note = \"see v1.2.3-4.5 ok\"").is_ok());
        assert!(parse_str("token_cmd = \"pass show discord\"").is_ok());
    }
}
