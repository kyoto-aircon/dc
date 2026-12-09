// dc — low-profile Discord CLI for agents.
//
// Architecture: `dc <cmd>` is a thin client. If a warm daemon is listening on the
// loopback port it forwards the argv there and prints the reply; the daemon holds the
// token (read once from the debug browser over CDP) and a keep-alive HTTP agent, so a
// command costs one loopback hop plus one warm HTTPS request instead of process start
// + token fetch + TLS handshake.
//
//   dc serve            run the daemon (spawned automatically when missing)
//   dc <cmd> ...        same command surface as before
//
// Token: --token, then $DISCORD_TOKEN, then CDP (localStorage['token'] on 127.0.0.1:9222).
// Held in memory only; never printed, never written.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::time::{Duration, Instant};

// phase 1
pub mod config;
pub mod parity;
// phase 3
pub mod accounts;
// phase 2
pub mod mcp;
// phase 4 — profile customisation (`dc profile ...`) lives in src/profile.rs
pub mod profile;
// phase 6 — granular MCP controls: the [mcp] policy matrix
pub mod mcp_policy;
// interactive hCaptcha relay for challenged writes
pub mod captcha;

const API: &str = "https://discord.com/api/v9";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/157.0.0.0 Safari/537.36";
const CDP: &str = "http://127.0.0.1:9223";
const PORT: u16 = 8790;
const IDLE_SECS: u64 = 600;

// ----------------------------------------------------------------------- args
#[derive(Clone)]
struct Args {
    cmd: String,
    rest: Vec<String>,
    json: bool,
    token: Option<String>,
    cdp: String,
    n: usize,
    /// true when `-n` was passed explicitly (a named window, not the default)
    n_set: bool,
    width: usize,
    since: Option<String>,
    dry_run: bool,
    fresh: bool,
    typing: bool,
    before: Option<String>,
    author: Option<String>,
    timeout: u64,
    listen: u16,
    idle: u64,
    // phase 1: config files — `--config <path>` plus a "was set on the command line"
    // marker per flag, so env vars and dc.toml can slot in underneath (precedence:
    // --flag > environment > config file > built-in default)
    config_path: Option<String>,
    json_set: bool,
    dry_run_set: bool,
    fresh_set: bool,
    typing_set: bool,
    timeout_set: bool,
    cdp_set: bool,
    width_set: bool,
    listen_set: bool,
    idle_set: bool,
    /// no --flag exists; env DC_CACHE_TTL / [defaults] cache_ttl_secs / built-in 30
    cache_ttl: u64,
    /// no --flag exists; env DC_AUTO_SPAWN / [daemon] auto_spawn / built-in true
    auto_spawn: bool,
    // phase 3: multi-account — `--account <id>` plus a "was set on the command
    // line" marker; precedence --account > DC_ACCOUNT > [defaults] account >
    // built-in "default" (resolved daemon-side by the safe routing rule)
    account: Option<String>,
    account_set: bool,
}

impl Args {
    /// Built-in defaults. parse_args layers explicit flags on top, then env vars and
    /// dc.toml underneath those (see config::merge_args).
    fn defaults() -> Args {
        Args {
            cmd: String::new(),
            rest: Vec::new(),
            json: false,
            token: None,
            cdp: CDP.to_string(),
            n: 10,
            n_set: false,
            width: 80,
            since: None,
            dry_run: false,
            typing: false,
            before: None,
            author: None,
            fresh: false,
            timeout: 60,
            listen: PORT,
            idle: IDLE_SECS,
            // phase 1
            config_path: None,
            json_set: false,
            dry_run_set: false,
            fresh_set: false,
            typing_set: false,
            timeout_set: false,
            cdp_set: false,
            width_set: false,
            listen_set: false,
            idle_set: false,
            cache_ttl: 30,
            auto_spawn: true,
            // phase 3
            account: None,
            account_set: false,
        }
    }
}

fn parse_args(argv: Vec<String>) -> Args {
    let mut a = Args::defaults();
    let mut it = argv.into_iter().peekable();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--json" => {
                a.json = true; // phase 1
                a.json_set = true;
            }
            "--dry-run" => {
                a.dry_run = true; // phase 1
                a.dry_run_set = true;
            }
            "--fresh" => {
                a.fresh = true; // phase 1
                a.fresh_set = true;
            }
            "--timeout" => {
                a.timeout = it.next().and_then(|v| v.parse().ok()).unwrap_or(60); // phase 1
                a.timeout_set = true;
            }
            "--token" => a.token = it.next(),
            "--config" => a.config_path = it.next(), // phase 1
            "--cdp" => {
                a.cdp = it.next().unwrap_or_else(|| CDP.to_string()); // phase 1
                a.cdp_set = true;
            }
            "--since" => a.since = it.next(),
            "--listen" => {
                a.listen = it.next().and_then(|v| v.parse().ok()).unwrap_or(PORT); // phase 1
                a.listen_set = true;
            }
            "--idle" => {
                a.idle = it.next().and_then(|v| v.parse().ok()).unwrap_or(IDLE_SECS); // phase 1
                a.idle_set = true;
            }
            "--type" => {
                a.typing = true; // phase 1
                a.typing_set = true;
            }
            "--before" => a.before = it.next(),
            "--author" => a.author = it.next(),
            "-n" => {
                a.n = it.next().and_then(|v| v.parse().ok()).unwrap_or(10);
                a.n_set = true;
            }
            "--width" => {
                a.width = it.next().and_then(|v| v.parse().ok()).unwrap_or(80); // phase 1
                a.width_set = true;
            }
            // phase 3
            "--account" => {
                a.account = it.next();
                a.account_set = true;
            }
            s if s.starts_with('-') => {
                // phase 3: unknown dash-flags are forwarded into `rest` (order
                // preserved) instead of exit(2), so subcommand-local flags such as
                // `dc profile status hi --emoji x` (Phase 4) reach the subcommand
                // parser, which consumes them from rest
                a.rest.push(s.to_string());
            }
            s => {
                if a.cmd.is_empty() {
                    a.cmd = s.to_string();
                } else {
                    a.rest.push(s.to_string());
                }
            }
        }
    }
    // phase 1: slot env vars and dc.toml underneath any explicitly passed flag
    // (precedence: --flag > environment > config file > built-in default)
    let cfg = config::Config::load(a.config_path.as_deref());
    config::merge_args(&mut a, &cfg);

    // phase 3: --account > DC_ACCOUNT > [defaults] account > built-in "default"
    // (the built-in "default" itself is resolved daemon-side by the safe routing
    // rule in accounts::route_account, so an ambiguous multi-account setup is a
    // clean error rather than a silent wrong-account pick)
    a.account = accounts::merge_account(
        a.account,
        a.account_set,
        std::env::var("DC_ACCOUNT").ok().filter(|s| !s.is_empty()),
        cfg.defaults.account.clone(),
    );
    a
}

// ------------------------------------------------------------------ websocket
/// Minimal client-side websocket for CDP: text frames only, ws:// only.
struct Ws {
    sock: TcpStream,
}

impl Ws {
    fn connect(url: &str) -> Result<Ws, String> {
        let rest = url
            .strip_prefix("ws://")
            .ok_or("only ws:// supported for CDP")?;
        let (host_port, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let (host, port) = match host_port.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse::<u16>().unwrap_or(80)),
            None => (host_port.to_string(), 80),
        };
        let mut sock = TcpStream::connect((host.as_str(), port))
            .map_err(|e| format!("ws connect {host}:{port}: {e}"))?;
        sock.set_read_timeout(Some(Duration::from_secs(10))).ok();
        let key = "dGhlIHNhbXBsZSBub25jZQ==";
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        sock.write_all(req.as_bytes())
            .map_err(|e| format!("ws handshake write: {e}"))?;
        let mut head = Vec::new();
        let mut buf = [0u8; 1024];
        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = sock.read(&mut buf).map_err(|e| format!("ws read: {e}"))?;
            if n == 0 {
                return Err("ws closed during handshake".into());
            }
            head.extend_from_slice(&buf[..n]);
        }
        if !String::from_utf8_lossy(&head).contains(" 101 ") {
            return Err(format!(
                "ws handshake rejected: {}",
                String::from_utf8_lossy(&head).lines().next().unwrap_or("")
            ));
        }
        Ok(Ws { sock })
    }

    fn send_text(&mut self, payload: &[u8]) -> Result<(), String> {
        let n = payload.len();
        let mut frame = vec![0x81u8];
        let mask = [0x37u8, 0xfa, 0x21, 0x3d];
        if n < 126 {
            frame.push(0x80 | n as u8);
        } else if n < 65536 {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(n as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(n as u64).to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        for (i, b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i % 4]);
        }
        self.sock
            .write_all(&frame)
            .map_err(|e| format!("ws write: {e}"))
    }

    fn read_frame(&mut self) -> Result<(u8, Vec<u8>), String> {
        let mut b = [0u8; 2];
        self.sock
            .read_exact(&mut b)
            .map_err(|e| format!("ws read: {e}"))?;
        let opcode = b[0] & 0x0f;
        let mut len = (b[1] & 0x7f) as u64;
        if len == 126 {
            let mut e = [0u8; 2];
            self.sock.read_exact(&mut e).map_err(|x| x.to_string())?;
            len = u16::from_be_bytes(e) as u64;
        } else if len == 127 {
            let mut e = [0u8; 8];
            self.sock.read_exact(&mut e).map_err(|x| x.to_string())?;
            len = u64::from_be_bytes(e);
        }
        let mut data = vec![0u8; len as usize];
        self.sock
            .read_exact(&mut data)
            .map_err(|e| format!("ws payload: {e}"))?;
        Ok((opcode, data))
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let payload = serde_json::to_vec(&json!({"id": 1, "method": method, "params": params}))
            .map_err(|e| format!("cdp encode: {e}"))?;
        self.send_text(&payload)?;
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(10) {
            let (op, data) = self.read_frame()?;
            match op {
                0x8 => return Err("ws closed by peer".into()),
                0x9 => continue,
                0x1 => {
                    let msg: Value =
                        serde_json::from_slice(&data).map_err(|e| format!("cdp json: {e}"))?;
                    if msg.get("id").and_then(Value::as_i64) == Some(1) {
                        if let Some(err) = msg.get("error") {
                            return Err(format!("cdp error: {err}"));
                        }
                        return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
                    }
                }
                _ => continue,
            }
        }
        Err(format!("cdp timeout on {method}"))
    }
}

/// Minimal .env reader: `KEY=value`, `export KEY=value`, quotes optional.
fn dotenv_lookup(key: &str) -> Option<String> {
    let mut paths: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        paths.push(cwd.join(".env"));
    }
    if let Ok(home) = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")) {
        paths.push(std::path::Path::new(&home).join(".env"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            paths.push(dir.join(".env"));
        }
    }
    for path in paths {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let line = line.strip_prefix("export ").unwrap_or(line);
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            if k.trim() != key {
                continue;
            }
            let v = v.trim();
            let v = v
                .strip_prefix('"')
                .and_then(|x| x.strip_suffix('"'))
                .or_else(|| v.strip_prefix("'").and_then(|x| x.strip_suffix("'")))
                .unwrap_or(v);
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// --token, then DISCORD_TOKEN, then any .env, then the debug browser.
fn resolve_token(a: &Args) -> Option<String> {
    a.token
        .clone()
        .or_else(|| std::env::var("DISCORD_TOKEN").ok())
        .or_else(|| dotenv_lookup("DISCORD_TOKEN"))
        .filter(|t| !t.is_empty())
}

/// True when something answers CDP on this base url.
fn cdp_alive(base: &str) -> bool {
    ureq::get(&format!("{base}/json/version"))
        .timeout(Duration::from_millis(600))
        .call()
        .is_ok()
}

/// Bring up a dedicated Chromium with remote debugging when no token is configured.
/// The profile dir is shared with the manual setup, so a browser login persists.
fn launch_debug_browser() -> bool {
    let profile = std::env::var("DC_BROWSER_PROFILE")
        .unwrap_or_else(|_| r"C:\HermesBrowserAgent".to_string());
    let candidates = [
        r"C:\Users\Spheraz\AppData\Local\imput\Helium\Application\chrome.exe".to_string(),
        r"C:\Program Files\Google\Chrome\Application\chrome.exe".to_string(),
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe".to_string(),
        "chrome".to_string(),
        "chromium".to_string(),
        "google-chrome".to_string(),
    ];
    let binary = std::env::var("DC_BROWSER").ok().or_else(|| {
        candidates
            .into_iter()
            .find(|c| std::path::Path::new(c).exists())
    });
    let Some(bin) = binary else {
        return false;
    };
    Command::new(bin)
        .args([
            "--remote-debugging-port=9223",
            &format!("--user-data-dir={profile}"),
            "--no-first-run",
            "--no-default-browser-check",
            "https://discord.com/channels/@me",
        ])
        .spawn()
        .is_ok()
}

/// Token from env/.env if present, else from CDP, launching the browser once if needed.
fn acquire_token(a: &Args, allow_launch: bool) -> Result<(String, bool), String> {
    if let Some(t) = resolve_token(a) {
        return Ok((t, false));
    }
    if let Ok(t) = token_from_cdp(&a.cdp) {
        return Ok((t, true));
    }
    if allow_launch && !cdp_alive(&a.cdp) && launch_debug_browser() {
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(250));
            if let Ok(t) = token_from_cdp(&a.cdp) {
                return Ok((t, true));
            }
        }
        return Err("launched the debug browser but no token appeared - log in there once".into());
    }
    Err("no token: set DISCORD_TOKEN (env or .env), or start a Chromium with --remote-debugging-port=9222".into())
}

fn token_from_cdp(base: &str) -> Result<String, String> {
    let body = ureq::get(&format!("{base}/json/list"))
        .timeout(Duration::from_secs(2))
        .call()
        .map_err(|e| format!("cdp list: {e}"))?
        .into_string()
        .map_err(|e| format!("cdp list body: {e}"))?;
    let targets: Value = serde_json::from_str(&body).map_err(|e| format!("cdp list json: {e}"))?;
    let ws_url = targets
        .as_array()
        .and_then(|arr| {
            arr.iter().find(|t| {
                t.get("type").and_then(Value::as_str) == Some("page")
                    && t.get("url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .contains("discord.com")
            })
        })
        .and_then(|t| t.get("webSocketDebuggerUrl").and_then(Value::as_str))
        .ok_or("no discord page on the debug browser — is it running?")?;

    let mut ws = Ws::connect(ws_url)?;
    let res = ws.call(
        "DOMStorage.getDOMStorageItems",
        json!({"storageId": {"securityOrigin": "https://discord.com", "isLocalStorage": true}}),
    )?;
    let raw = res
        .get("entries")
        .and_then(Value::as_array)
        .and_then(|e| {
            e.iter()
                .find(|pair| pair.get(0).and_then(Value::as_str) == Some("token"))
        })
        .and_then(|pair| pair.get(1).and_then(Value::as_str))
        .ok_or("no token in that page's localStorage — log in first")?;

    let tok = serde_json::from_str::<String>(raw).unwrap_or_else(|_| raw.to_string());
    Ok(tok)
}

// ----------------------------------------------------------------------- REST
const AUTH_REJECTED: &str = "auth rejected";

/// Request body for `api_core`: JSON, or a raw byte body (multipart uploads).
enum Payload<'a> {
    Json(Option<Value>),
    Bytes(&'a str, &'a [u8]),
}

/// Collect response headers as lowercased (name, value) pairs for the limiter.
fn collect_headers(r: &ureq::Response) -> Vec<(String, String)> {
    r.headers_names()
        .iter()
        .filter_map(|n| r.header(n).map(|v| (n.clone(), v.to_string())))
        .collect()
}

/// Discord answers a challenged user-account write with an hCaptcha payload. Report
/// that as a blocked state with a next step, not a truncated JSON fragment.
fn captcha_blocked(code: u16, method: &str, path: &str, body: &str) -> Option<String> {
    let v = serde_json::from_str::<Value>(body).ok()?;
    // only a JSON object can carry a challenge; never guess from a raw substring
    v.as_object()?;
    let non_empty_str = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .map(|s| !s.is_empty())
            .unwrap_or(false)
    };
    let keyed = v
        .get("captcha_key")
        .and_then(Value::as_array)
        .map(|a| !a.is_empty())
        .unwrap_or(false);
    // a validation error nests the same marker under `errors`; an empty member is
    // still not a challenge
    let nested = v
        .get("errors")
        .and_then(Value::as_object)
        .and_then(|e| e.get("captcha_key"))
        .map(|c| match c {
            Value::Array(a) => !a.is_empty(),
            Value::Object(o) => !o.is_empty(),
            _ => false,
        })
        .unwrap_or(false);
    if !(keyed || nested || non_empty_str("captcha_sitekey") || non_empty_str("captcha_service")) {
        return None;
    }
    // the sitekey, session id and raw body stay out of the message on purpose
    Some(format!(
        "captcha required ({code} on {method} {path}) — Discord is challenging this write with a captcha; complete it once in the official client, then retry"
    ))
}

fn api(
    agent: &ureq::Agent,
    lim: &parity::Limiter,
    method: &str,
    path: &str,
    body: Option<Value>,
    tok: &str,
) -> Result<Value, String> {
    api_core(agent, lim, method, path, &Payload::Json(body), tok)
}

/// Single HTTP entry point. The rate-limit policy itself lives in `parity`
/// (pure decision fns + `Limiter`); this function only wires it: one
/// serialization lock per bucket is held across the request (and across any
/// 429 backoff), the known bucket window is waited out before sending, and
/// every response is observed so the next call in the same bucket is paced.
fn api_core(
    agent: &ureq::Agent,
    lim: &parity::Limiter,
    method: &str,
    path: &str,
    payload: &Payload,
    tok: &str,
) -> Result<Value, String> {
    use parity::RetryAction;
    let route = parity::bucket_key(method, path);
    const MAX_ATTEMPTS: u8 = 5;
    let ser = lim.serialization_lock(&route);
    let _ser = ser.lock().map_err(|_| "limiter lock poisoned".to_string())?;
    let mut attempt: u8 = 0;
    // headers from a human-solved captcha, sent on the retry; at most two prompts
    let mut solved: Option<captcha::Solution> = None;
    let mut prompts: u8 = 0;
    loop {
        attempt += 1;
        lim.wait_global();
        if let Some(wait) = lim.check_window(&route) {
            std::thread::sleep(wait);
        }
        let req = agent
            .request(method, &format!("{API}{path}"))
            .set("Authorization", tok)
            .set("Accept", "application/json");
        let req = match &solved {
            Some(sol) => sol.headers().into_iter().fold(req, |r, (k, v)| r.set(k, &v)),
            None => req,
        };
        let resp = match payload {
            Payload::Json(b) => match b {
                Some(v) => req.set("Content-Type", "application/json").send_json(v.clone()),
                None => req.call(),
            },
            Payload::Bytes(ct, bytes) => req.set("Content-Type", ct).send_bytes(bytes),
        };
        match resp {
            Ok(r) => {
                let status = r.status();
                let headers = collect_headers(&r);
                let text = r.into_string().map_err(|e| format!("body: {e}"))?;
                lim.observe(&route, &headers, status, "");
                if text.is_empty() {
                    return Ok(Value::Null);
                }
                return serde_json::from_str(&text).map_err(|e| format!("json: {e}"));
            }
            Err(ureq::Error::Status(code, r)) => {
                let headers = collect_headers(&r);
                let text = r.into_string().unwrap_or_default();
                lim.observe(&route, &headers, code, &text);
                match parity::decide(code, &headers, &text, attempt, MAX_ATTEMPTS) {
                    RetryAction::Wait(d) => {
                        let nanos = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|x| x.subsec_nanos() as u64)
                            .unwrap_or(0);
                        std::thread::sleep(d + Duration::from_millis(50 + nanos % 150));
                        continue;
                    }
                    RetryAction::Fail => {
                        if code == 429 {
                            return Err("rate limited — gave up".into());
                        }
                        // a challenge body is unambiguous, so it wins over the auth
                        // branch: "token invalid or expired" is the most misleading
                        // possible answer to a captcha
                        if let Some(mut msg) = captcha_blocked(code, method, path, &text) {
                            if solved.is_some() {
                                if let Some(why) = captcha::rejection_reason(&text) {
                                    msg = format!("{msg} [previous solve rejected: {why}]");
                                }
                            }
                            if code == 400 && prompts < 2 && captcha::enabled() {
                                if let Some(ch) = captcha::parse(&text) {
                                    prompts += 1;
                                    attempt = 0;
                                    match captcha::solve(&ch) {
                                        Ok(sol) => {
                                            solved = Some(sol);
                                            continue;
                                        }
                                        Err(e) => return Err(format!("{msg} ({e})")),
                                    }
                                }
                            }
                            return Err(msg);
                        }
                        if code == 401 || code == 403 {
                            if solved.is_some() {
                                // after a captcha solve this is a rejection of the solve, not the token
                                return Err(format!(
                                    "http {code} on {method} {path} after captcha solve: {}",
                                    truncate_chars(&text, 300)
                                ));
                            }
                            return Err(format!(
                                "{AUTH_REJECTED} ({code}) — token invalid or expired: check DISCORD_TOKEN, or log in again in the debug browser"
                            ));
                        }
                        return Err(format!(
                            "http {code} on {method} {path}: {}",
                            truncate_chars(&text, 200)
                        ));
                    }
                }
            }
            Err(e) => {
                if attempt >= 3 {
                    return Err(format!("network: {e}"));
                }
                std::thread::sleep(Duration::from_millis(700));
            }
        }
    }
}

// ------------------------------------------------------------------- helpers
struct Ctx {
    agent: ureq::Agent,
    tok: String,
    cdp: String,
    /// true only when `tok` came from the debug browser, so a 401 can be retried
    /// with a freshly read token instead of failing the user's own token
    from_cdp: bool,
    /// per-account rate limiter; Phase 3 gives each account its own Ctx and
    /// gets per-account buckets without restructuring
    limiter: parity::Limiter,
}

impl Ctx {
    fn new(tok: String, cdp: String) -> Ctx {
        Ctx {
            agent: ureq::AgentBuilder::new()
                .user_agent(UA)
                .timeout_connect(Duration::from_secs(5))
                .timeout(Duration::from_secs(20))
                .build(),
            tok,
            cdp,
            from_cdp: false,
            limiter: parity::Limiter::new(),
        }
    }

    /// One retry with a freshly read token when Discord rejects the cached one.
    fn reauth(&mut self) -> Result<(), String> {
        self.tok = token_from_cdp(&self.cdp)?;
        self.from_cdp = true;
        Ok(())
    }

    fn call(&mut self, method: &str, path: &str, body: Option<Value>) -> Result<Value, String> {
        let tok = self.tok.clone();
        match api(&self.agent, &self.limiter, method, path, body.clone(), &tok) {
            Err(e) if e.starts_with(AUTH_REJECTED) && self.from_cdp => {
                self.reauth()?;
                let tok = self.tok.clone();
                api(&self.agent, &self.limiter, method, path, body, &tok)
            }
            other => other,
        }
    }

    /// Raw-body variant (multipart upload); same limiter, retries and reauth.
    fn call_bytes(
        &mut self,
        method: &str,
        path: &str,
        content_type: &str,
        bytes: &[u8],
    ) -> Result<Value, String> {
        let tok = self.tok.clone();
        match api_core(
            &self.agent,
            &self.limiter,
            method,
            path,
            &Payload::Bytes(content_type, bytes),
            &tok,
        ) {
            Err(e) if e.starts_with(AUTH_REJECTED) && self.from_cdp => {
                self.reauth()?;
                let tok = self.tok.clone();
                api_core(
                    &self.agent,
                    &self.limiter,
                    method,
                    path,
                    &Payload::Bytes(content_type, bytes),
                    &tok,
                )
            }
            other => other,
        }
    }
}

/// POST /channels/{ch}/typing so the client shows a typing indicator (lasts ~10s).
fn show_typing(ctx: &mut Ctx, ch: &str) {
    let _ = ctx.call("POST", &format!("/channels/{ch}/typing"), Some(json!({})));
}

/// Human-ish pause before a send: a bit per character plus jitter, capped.
fn typing_pause(text: &str) {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let base = 260 + (text.chars().count() as u64) * 34 + (nanos % 420);
    std::thread::sleep(std::time::Duration::from_millis(base.min(6000)));
}

/// Uploads larger than this are refused before a single byte is read.
const MAX_UPLOAD_BYTES: u64 = 25 * 1024 * 1024;

/// Multipart boundary, unique per upload: process id plus an atomic counter, so a
/// boundary never repeats within or across processes (a fixed boundary can be
/// smuggled into file content and break the multipart framing).
fn multipart_boundary() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("----dcBoundary{:x}-{:x}", std::process::id(), n)
}

/// POST a file as an attachment with an optional caption (multipart/form-data).
fn upload(ctx: &mut Ctx, ch: &str, path: &str, caption: &str) -> Result<Value, String> {
    const CRLF: &str = "\r\n";
    // stat first: an oversized file is a clean error BEFORE it is read into memory
    let meta = std::fs::metadata(path).map_err(|e| format!("stat {path}: {e}"))?;
    if !meta.is_file() {
        return Err(format!("not a regular file: {path}"));
    }
    if meta.len() > MAX_UPLOAD_BYTES {
        return Err(format!(
            "file {path} is {} bytes, over the {}MB upload limit",
            meta.len(),
            MAX_UPLOAD_BYTES / (1024 * 1024)
        ));
    }
    let bytes = std::fs::read(path).map_err(|e| format!("read {path}: {e}"))?;
    let name = std::path::Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file.png");
    let boundary = multipart_boundary();
    let payload = json!({ "content": caption }).to_string();

    let mut body: Vec<u8> = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}{CRLF}Content-Disposition: form-data; name=\"payload_json\"{CRLF}{CRLF}{payload}{CRLF}"
        )
        .as_bytes(),
    );
    body.extend_from_slice(
        format!(
            "--{boundary}{CRLF}Content-Disposition: form-data; name=\"files[0]\"; filename=\"{name}\"{CRLF}Content-Type: application/octet-stream{CRLF}{CRLF}"
        )
        .as_bytes(),
    );
    body.extend_from_slice(&bytes);
    body.extend_from_slice(format!("{CRLF}--{boundary}--{CRLF}").as_bytes());

    ctx.call_bytes(
        "POST",
        &format!("/channels/{ch}/messages"),
        &format!("multipart/form-data; boundary={boundary}"),
        &body,
    )
}

/// First `n` chars of `s`. Byte slicing (`&s[..n]`) panics when `n` lands inside a
/// multibyte UTF-8 char, which is exactly what an API error body can contain.
fn truncate_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn short(s: &str, n: usize) -> String {
    let one_line: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= n {
        one_line
    } else {
        let t: String = one_line.chars().take(n.saturating_sub(1)).collect();
        format!("{t}~")
    }
}

fn chan_label(c: &Value) -> String {
    if let Some(name) = c.get("name").and_then(Value::as_str) {
        if !name.is_empty() {
            return name.to_string();
        }
    }
    let recs: Vec<String> = c
        .get("recipients")
        .and_then(Value::as_array)
        .map(|rs| {
            rs.iter()
                .map(|r| {
                    r.get("global_name")
                        .and_then(Value::as_str)
                        .or_else(|| r.get("username").and_then(Value::as_str))
                        .unwrap_or("?")
                        .to_string()
                })
                .collect()
        })
        .unwrap_or_default();
    if recs.is_empty() {
        return c
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_string();
    }
    let head: Vec<String> = recs.iter().take(3).cloned().collect();
    let mut s = head.join(", ");
    if recs.len() > 3 {
        s.push_str("...");
    }
    s
}

/// Bot messages usually carry embeds and no content; surface something readable.
fn body_of(m: &Value, width: usize) -> String {
    let text = m.get("content").and_then(Value::as_str).unwrap_or("");
    let files: Vec<String> = m
        .get("attachments")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|f| {
                    f.get("filename")
                        .and_then(Value::as_str)
                        .unwrap_or("file")
                        .to_string()
                })
                .collect()
        })
        .unwrap_or_default();
    if !text.trim().is_empty() {
        if files.is_empty() {
            return short(text, width);
        }
        return format!("{} [file: {}]", short(text, width), files.join(", "));
    }
    if let Some(e) = m
        .get("embeds")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
    {
        let title = e.get("title").and_then(Value::as_str).unwrap_or("");
        let desc = e.get("description").and_then(Value::as_str).unwrap_or("");
        let author = e
            .get("author")
            .and_then(|a| a.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let fields: Vec<String> = e
            .get("fields")
            .and_then(Value::as_array)
            .map(|fs| {
                fs.iter()
                    .map(|f| {
                        format!(
                            "{} {}",
                            f.get("name").and_then(Value::as_str).unwrap_or(""),
                            f.get("value").and_then(Value::as_str).unwrap_or("")
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let joined = [author, title, desc, &fields.join(" | ")]
            .iter()
            .filter(|x| !x.trim().is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join(" - ");
        if !joined.is_empty() {
            return format!("[embed] {}", short(&joined, width));
        }
        return "[embed]".to_string();
    }
    if m.get("attachments")
        .and_then(Value::as_array)
        .map(|a| !a.is_empty())
        .unwrap_or(false)
    {
        return "[attachment]".to_string();
    }
    String::new()
}

fn author(m: &Value) -> String {
    m.get("author")
        .and_then(|a| {
            a.get("global_name")
                .and_then(Value::as_str)
                .or_else(|| a.get("username").and_then(Value::as_str))
        })
        .unwrap_or("?")
        .to_string()
}

fn id_of(v: &Value) -> String {
    v.get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn need(a: &Args, i: usize) -> Result<&str, String> {
    a.rest
        .get(i)
        .map(|s| s.as_str())
        .ok_or_else(|| format!("missing argument {}", i + 1))
}

/// A message id must be a snowflake (all digits, >= 15 chars) — refuse anything
/// else before it is interpolated into a route.
fn check_mid(mid: &str) -> Result<(), String> {
    if mid.len() >= 15 && mid.bytes().all(|b| b.is_ascii_digit()) {
        Ok(())
    } else {
        Err(format!(
            "invalid message id {mid:?} (expected a numeric snowflake)"
        ))
    }
}

/// `~/.dc_nicks.json` — local alias map, alias -> user id.
fn nick_path() -> Option<std::path::PathBuf> {
    std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .ok()
        .map(|h| std::path::Path::new(&h).join(".dc_nicks.json"))
}

fn load_nicks() -> std::collections::BTreeMap<String, String> {
    let mut m = std::collections::BTreeMap::new();
    if let Some(p) = nick_path() {
        if let Ok(s) = std::fs::read_to_string(&p) {
            if let Ok(Value::Object(o)) = serde_json::from_str::<Value>(&s) {
                for (k, v) in o {
                    if let Some(id) = v.as_str() {
                        m.insert(k.to_lowercase(), id.to_string());
                    }
                }
            }
        }
    }
    m
}

fn save_nicks(m: &std::collections::BTreeMap<String, String>) -> Result<(), String> {
    let p = nick_path().ok_or("no home directory")?;
    let mut o = serde_json::Map::new();
    for (k, v) in m {
        o.insert(k.clone(), json!(v));
    }
    std::fs::write(
        &p,
        serde_json::to_string_pretty(&Value::Object(o)).unwrap_or_default(),
    )
    .map_err(|e| format!("write {}: {e}", p.display()))
}

/// Friends only (relationship type 1), user objects unwrapped.
fn friends_list(c: &mut Ctx) -> Vec<Value> {
    let rel = c
        .call("GET", "/users/@me/relationships", None)
        .unwrap_or(Value::Null);
    rel.as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.get("type").and_then(Value::as_i64) == Some(1))
        .filter_map(|r| r.get("user").cloned())
        .filter(|u| u.get("id").is_some())
        .collect()
}

fn person_label(u: &Value) -> String {
    format!(
        "{} @{} {}",
        u.get("id").and_then(Value::as_str).unwrap_or("?"),
        u.get("username").and_then(Value::as_str).unwrap_or("?"),
        u.get("global_name").and_then(Value::as_str).unwrap_or("")
    )
}

/// Nickname / @username / display name / snowflake -> user id.
fn resolve_person(c: &mut Ctx, needle: &str) -> Result<String, String> {
    let q = needle.trim().trim_start_matches('@').to_lowercase();
    if q.is_empty() {
        return Err("empty name".into());
    }
    if q.len() >= 15 && q.chars().all(|ch| ch.is_ascii_digit()) {
        return Ok(q);
    }
    if let Some(id) = load_nicks().get(&q) {
        return Ok(id.clone());
    }
    let fs = friends_list(c);
    let mut rank: Vec<(u8, String)> = Vec::new();
    for u in fs.iter() {
        let un = u
            .get("username")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase();
        let gn = u
            .get("global_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase();
        let r = if un == q || gn == q {
            0
        } else if un.starts_with(&q) || gn.starts_with(&q) {
            1
        } else if un.contains(&q) || gn.contains(&q) {
            2
        } else {
            9
        };
        if r < 9 {
            rank.push((
                r,
                u.get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            ));
        }
    }
    rank.sort();
    let best = rank
        .first()
        .map(|x| x.0)
        .ok_or_else(|| format!("no friend matches '{needle}'"))?;
    let hits: Vec<String> = rank
        .iter()
        .filter(|x| x.0 == best)
        .map(|x| x.1.clone())
        .collect();
    if hits.len() > 1 {
        let names: Vec<String> = fs
            .iter()
            .filter(|u| {
                hits.iter()
                    .any(|h| u.get("id").and_then(Value::as_str) == Some(h.as_str()))
            })
            .map(person_label)
            .collect();
        return Err(format!("ambiguous '{}': {}", needle, names.join(" | ")));
    }
    Ok(hits[0].clone())
}

/// Rewrite `@alias` / `@friend` in outgoing text into a real mention.
fn expand_mentions(c: &mut Ctx, text: &str) -> String {
    if !text.contains('@') {
        return text.to_string();
    }
    let nicks = load_nicks();
    let mut friends: Option<Vec<Value>> = None;
    let mut out = String::with_capacity(text.len());
    for (i, chunk) in text.split(' ').enumerate() {
        if i > 0 {
            out.push(' ');
        }
        if let Some(tok) = chunk.strip_prefix('@') {
            let (bare, rest) = parity::split_mention(tok);
            let key = bare.to_lowercase();
            if !bare.is_empty() && key != "everyone" && key != "here" {
                let direct = nicks.get(&key).cloned();
                let id = direct.or_else(|| {
                    if friends.is_none() {
                        friends = Some(friends_list(c));
                    }
                    let fs = friends.as_ref()?;
                    let hits: Vec<String> = fs
                        .iter()
                        .filter(|u| {
                            let un = u
                                .get("username")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_lowercase();
                            let gn = u
                                .get("global_name")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_lowercase();
                            un == key || gn == key
                        })
                        .filter_map(|u| u.get("id").and_then(Value::as_str).map(str::to_string))
                        .collect();
                    if hits.len() == 1 {
                        Some(hits[0].clone())
                    } else {
                        None
                    }
                });
                if let Some(id) = id {
                    out.push_str(&format!("<@{id}>{rest}"));
                    continue;
                }
            }
        }
        out.push_str(chunk);
    }
    out
}

fn resolve_channel(c: &mut Ctx, arg: &str) -> Result<String, String> {
    if arg.len() >= 15 && arg.chars().all(|c| c.is_ascii_digit()) {
        return Ok(arg.to_string());
    }
    let chans = c.call("GET", "/users/@me/channels", None)?;
    let list = chans.as_array().cloned().unwrap_or_default();
    if arg.is_empty() || arg.eq_ignore_ascii_case("me") || arg == "@me" {
        return list
            .first()
            .and_then(|c| c.get("id").and_then(Value::as_str))
            .map(str::to_string)
            .ok_or_else(|| "no DM channels".to_string());
    }
    let needle = arg.to_lowercase();
    if let Some(c) = list
        .iter()
        .find(|c| chan_label(c).to_lowercase().contains(&needle))
    {
        return Ok(c
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string());
    }
    Err(format!("no DM matching {arg:?} (try: dc dms)"))
}

/// History-fetch route; `before` must be a valid snowflake cursor (validated, then
/// interpolated as a canonical u128 so no query injection is possible).
fn messages_url(ch: &str, want: usize, before: Option<&str>) -> Result<String, String> {
    match before {
        Some(b) => {
            let cur = parity::parse_cursor(b)
                .ok_or_else(|| "invalid --before cursor (expected a snowflake id)".to_string())?;
            Ok(format!("/channels/{ch}/messages?limit={want}&before={cur}"))
        }
        None => Ok(format!("/channels/{ch}/messages?limit={want}")),
    }
}

/// Minimal percent-encoding for query strings.
fn urlenc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push_str("%20"),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn resolve_guild(c: &mut Ctx, arg: &str) -> Result<String, String> {
    if arg.len() >= 15 && arg.chars().all(|ch| ch.is_ascii_digit()) {
        return Ok(arg.to_string());
    }
    let gs = c.call("GET", "/users/@me/guilds", None)?;
    let list = gs.as_array().cloned().unwrap_or_default();
    let needle = arg.to_lowercase();
    if let Some(g) = list.iter().find(|g| {
        g.get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase()
            .contains(&needle)
    }) {
        return Ok(id_of(g));
    }
    Err(format!("no guild matching {arg:?} (try: dc guilds)"))
}

// ------------------------------------------------------------------ commands
/// One cached page of a channel's newest messages.
struct Cached {
    /// messages oldest-first
    msgs: Vec<Value>,
    /// API `limit` that fetched this page, so a narrow snapshot is never widened
    asked: usize,
    at: Instant,
}

/// Whether a cached page may answer a read of the newest `want` messages.
///
/// All three must hold: the page is younger than `ttl`; it was fetched with a
/// request at least as wide as `want` (a page filled by a smaller request is a
/// narrower snapshot, not a shorter answer); and it either holds `want` messages
/// or proves the channel has nothing older (`len < asked`, i.e. the API returned
/// a short page because we reached the start of the channel).
fn cache_covers(len: usize, asked: usize, want: usize, age: Duration, ttl: Duration) -> bool {
    age < ttl && asked >= want && (len < asked || len >= want)
}

struct State {
    ctx: Ctx,
    /// channel id -> newest page plus when and for what width it was fetched
    cache: std::collections::HashMap<String, Cached>,
    /// last time a channel was polled by a watcher
    checked: std::collections::HashMap<String, Instant>,
    ttl: Duration,
}

impl State {
    fn new(ctx: Ctx, ttl: Duration) -> State {
        State {
            ctx,
            cache: std::collections::HashMap::new(),
            checked: std::collections::HashMap::new(),
            ttl,
        }
    }
}

impl State {
    /// Recent messages for a channel, served from the daemon cache when it is fresh.
    ///
    /// `explicit` marks an explicit `-n N` read. Those always call the API: a
    /// cached page can be up to `ttl` seconds old, and by the time it is served it
    /// may already be missing the newest messages, which is silent data loss for a
    /// caller that named a window. The fetch still fills the cache, so the plain
    /// default read and the watchers stay warm.
    ///
    /// `before` pages backwards through history; a paged read never uses the cache.
    fn messages(
        &mut self,
        ch: &str,
        limit: usize,
        fresh: bool,
        before: Option<&str>,
        explicit: bool,
    ) -> Result<Vec<Value>, String> {
        if !fresh && !explicit && before.is_none() {
            if let Some(c) = self.cache.get(ch) {
                if cache_covers(c.msgs.len(), c.asked, limit, c.at.elapsed(), self.ttl) {
                    return Ok(c.msgs.clone());
                }
            }
        }
        let want = limit.clamp(20, 100);
        let msgs = self
            .ctx
            .call("GET", &messages_url(ch, want, before)?, None)?;
        let mut list = msgs.as_array().cloned().unwrap_or_default();
        list.reverse();
        if list.len() > 100 {
            list = list.split_off(list.len() - 100);
        }
        self.cache.insert(
            ch.to_string(),
            Cached {
                msgs: list.clone(),
                asked: want,
                at: Instant::now(),
            },
        );
        Ok(list)
    }

    /// Poll a channel at most once per `min`, sharing the result with every watcher.
    fn refresh(&mut self, ch: &str, min: Duration) -> Result<(), String> {
        if let Some(at) = self.checked.get(ch) {
            if at.elapsed() < min {
                return Ok(());
            }
        }
        let msgs = self
            .ctx
            .call("GET", &format!("/channels/{ch}/messages?limit=25"), None)?;
        let mut list = msgs.as_array().cloned().unwrap_or_default();
        list.reverse();
        self.cache.insert(
            ch.to_string(),
            Cached {
                msgs: list,
                asked: 25,
                at: Instant::now(),
            },
        );
        self.checked.insert(ch.to_string(), Instant::now());
        Ok(())
    }

    fn cached(&self, ch: &str) -> Vec<Value> {
        self.cache
            .get(ch)
            .map(|c| c.msgs.clone())
            .unwrap_or_default()
    }
}

fn execute(a: &Args, st: &mut State) -> Result<String, String> {
    let mut out: Vec<String> = Vec::new();
    match a.cmd.as_str() {
        "me" => {
            let u = st.ctx.call("GET", "/users/@me", None)?;
            if a.json {
                out.push(
                    json!({"id": id_of(&u), "username": u.get("username"), "global_name": u.get("global_name")})
                        .to_string(),
                );
            } else {
                out.push(format!(
                    "{} ({})",
                    u.get("username").and_then(Value::as_str).unwrap_or("?"),
                    id_of(&u)
                ));
            }
        }
        "dms" => {
            let chans = st.ctx.call("GET", "/users/@me/channels", None)?;
            let list = chans.as_array().cloned().unwrap_or_default();
            if a.json {
                let rows: Vec<Value> = list
                    .iter()
                    .map(|c| json!({"id": id_of(c), "name": chan_label(c), "type": c.get("type")}))
                    .collect();
                out.push(Value::Array(rows).to_string());
            } else {
                for c in list.iter().take(a.n) {
                    out.push(format!("{}  {}", id_of(c), chan_label(c)));
                }
            }
        }
        "guilds" => {
            let gs = st.ctx.call("GET", "/users/@me/guilds", None)?;
            let list = gs.as_array().cloned().unwrap_or_default();
            for g in list.iter().take(a.n.max(50)) {
                out.push(format!(
                    "{}  {}",
                    id_of(g),
                    g.get("name").and_then(Value::as_str).unwrap_or("?")
                ));
            }
        }
        "who" => {
            let ch = resolve_channel(&mut st.ctx, need(a, 0)?)?;
            let c = st.ctx.call("GET", &format!("/channels/{ch}"), None)?;
            if let Some(name) = c.get("name").and_then(Value::as_str) {
                out.push(format!("#{name}"));
            }
            let rec = c
                .get("recipients")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for u in rec.iter() {
                out.push(format!(
                    "{}  @{}  {}",
                    u.get("id").and_then(Value::as_str).unwrap_or("?"),
                    u.get("username").and_then(Value::as_str).unwrap_or("?"),
                    u.get("global_name").and_then(Value::as_str).unwrap_or("")
                ));
            }
        }
        "friends" => {
            let needle = a.rest.first().map(|s| s.to_lowercase());
            let fs = friends_list(&mut st.ctx);
            let mut n = 0;
            for u in fs.iter() {
                let id = u.get("id").and_then(Value::as_str).unwrap_or("?");
                let un = u.get("username").and_then(Value::as_str).unwrap_or("?");
                let gn = u.get("global_name").and_then(Value::as_str).unwrap_or("");
                if let Some(q) = &needle {
                    let hay = format!("{id} {un} {gn}").to_lowercase();
                    if !hay.contains(q) {
                        continue;
                    }
                }
                if a.json {
                    out.push(
                        json!({"id": id, "username": un, "global_name": gn,
                               "mention": format!("<@{id}>")})
                        .to_string(),
                    );
                } else {
                    out.push(person_label(u));
                }
                n += 1;
            }
            if n == 0 {
                out.push("no friends matched".to_string());
            }
        }
        "friend" => {
            let id = resolve_person(&mut st.ctx, need(a, 0)?)?;
            if a.json {
                out.push(json!({"id": id, "mention": format!("<@{id}>")}).to_string());
            } else {
                out.push(format!("{id} <@{id}>"));
            }
        }
        "nick" => {
            let mut m = load_nicks();
            match a.rest.len() {
                0 => {
                    if m.is_empty() {
                        out.push("no nicknames set".to_string());
                    }
                    for (k, v) in m.iter() {
                        out.push(format!("{k} -> {v}"));
                    }
                }
                1 => {
                    let k = a.rest[0].trim_start_matches('@').to_lowercase();
                    match m.get(&k) {
                        Some(id) => out.push(format!("{k} -> {id}")),
                        None => {
                            let id = resolve_person(&mut st.ctx, &k)?;
                            out.push(format!("{k} -> {id} (friend, not aliased)"));
                        }
                    }
                }
                _ => {
                    let k = a.rest[0].trim_start_matches('@').to_lowercase();
                    let id = resolve_person(&mut st.ctx, &a.rest[1])?;
                    m.insert(k.clone(), id.clone());
                    save_nicks(&m)?;
                    out.push(format!("{k} -> {id}"));
                }
            }
        }
        "mutual" => {
            let uid = need(a, 0)?.to_string();
            let gs = st.ctx.call("GET", "/users/@me/guilds", None)?;
            let arr = gs.as_array().cloned().unwrap_or_default();
            for g in arr.iter() {
                let gid = id_of(g);
                let name = g
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("?")
                    .to_string();
                let probe = format!("/guilds/{gid}/members/{uid}");
                if st.ctx.call("GET", &probe, None).is_ok() {
                    out.push(format!("{gid} {name}"));
                }
            }
            if out.is_empty() {
                out.push(format!("no mutual guilds with {uid}"));
            }
        }
        "guildsfull" => {
            let gid = resolve_guild(&mut st.ctx, need(a, 0)?)?;
            let chs = st
                .ctx
                .call("GET", &format!("/guilds/{gid}/channels"), None)?;
            for c in chs.as_array().cloned().unwrap_or_default().iter() {
                out.push(format!(
                    "{} #{} type {}",
                    id_of(c),
                    c.get("name").and_then(Value::as_str).unwrap_or("?"),
                    c.get("type").and_then(Value::as_u64).unwrap_or(0)
                ));
            }
        }
        "search" => {
            let raw = need(a, 0)?.to_string();
            let ch = if raw.starts_with("guild:") {
                raw
            } else {
                resolve_channel(&mut st.ctx, &raw)?
            };
            let q = need(a, 1)?.to_string();
            let scope = if let Some(gid) = ch.strip_prefix("guild:") {
                format!("/guilds/{gid}/messages/search")
            } else {
                format!("/channels/{ch}/messages/search")
            };
            let mut url = format!("{scope}?content={}&limit={}", urlenc(&q), a.n.clamp(1, 25));
            if let Some(au) = &a.author {
                url.push_str(&format!("&author_id={}", urlenc(au)));
            }
            match st.ctx.call("GET", &url, None) {
                Ok(v) => {
                    let hit = v.get("total_results").and_then(Value::as_u64).unwrap_or(0);
                    let groups = v
                        .get("messages")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    for g in groups.iter() {
                        let arr = g.as_array().cloned().unwrap_or_default();
                        for m in arr.iter() {
                            out.push(format!(
                                "{} {} {}: {}",
                                id_of(m),
                                m.get("channel_id").and_then(Value::as_str).unwrap_or("-"),
                                author(m),
                                body_of(m, a.width)
                            ));
                        }
                    }
                    if groups.is_empty() {
                        out.push(format!("0 results (total_results {hit})"));
                    }
                }
                Err(e) => out.push(format!("search failed: {e}")),
            }
        }
        "members" => {
            let gid = resolve_guild(&mut st.ctx, need(a, 0)?)?;
            let ms = st
                .ctx
                .call("GET", &format!("/guilds/{gid}/members?limit=1000"), None)?;
            let list = ms.as_array().cloned().unwrap_or_default();
            for m in list.iter() {
                let u = m.get("user").cloned().unwrap_or(Value::Null);
                let nick = m.get("nick").and_then(Value::as_str).unwrap_or("");
                let user = u.get("username").and_then(Value::as_str).unwrap_or("?");
                let gname = u.get("global_name").and_then(Value::as_str).unwrap_or("");
                out.push(format!(
                    "{}  {:<20} @{}  {}",
                    u.get("id").and_then(Value::as_str).unwrap_or(""),
                    nick,
                    user,
                    gname
                ));
            }
        }
        "channels" => {
            let gid = resolve_guild(&mut st.ctx, need(a, 0)?)?;
            let cs = st
                .ctx
                .call("GET", &format!("/guilds/{gid}/channels"), None)?;
            let list = cs.as_array().cloned().unwrap_or_default();
            let needle = a.rest.get(1).map(|s| s.to_lowercase());
            for c in list.iter() {
                let name = c.get("name").and_then(Value::as_str).unwrap_or("?");
                if let Some(n) = &needle {
                    if !name.to_lowercase().contains(n) {
                        continue;
                    }
                }
                out.push(format!(
                    "{}  #{}  type {}",
                    id_of(c),
                    name,
                    c.get("type").and_then(Value::as_u64).unwrap_or(0)
                ));
            }
        }
        "read" | "poll" => {
            let ch = resolve_channel(&mut st.ctx, need(a, 0)?)?;
            let limit = if a.cmd == "read" {
                a.n.clamp(1, 100)
            } else {
                100
            };
            let mut list = st.messages(
                &ch,
                limit,
                a.fresh,
                a.before.as_deref(),
                a.cmd == "read" && a.n_set,
            )?;
            if let Some(since) = &a.since {
                let floor: u128 = since.parse().unwrap_or(0);
                list.retain(|m| id_of(m).parse::<u128>().unwrap_or(0) > floor);
            }
            if a.cmd == "read" && list.len() > limit {
                list = list.split_off(list.len() - limit);
            }
            if a.json {
                let rows: Vec<Value> = list
                    .iter()
                    .map(|m| {
                        json!({"id": id_of(m), "author": author(m), "author_id": m.get("author").and_then(|x| x.get("id")), "content": m.get("content"),
                               "body": body_of(m, 200),
                               "ts": m.get("timestamp"),
                               "attachments": m.get("attachments"),
                               "quoted": m.get("referenced_message").and_then(|q| q.get("id"))})
                    })
                    .collect();
                out.push(Value::Array(rows).to_string());
            } else {
                for m in &list {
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
        "find" => {
            let ch = resolve_channel(&mut st.ctx, need(a, 0)?)?;
            let needle = need(a, 1)?.to_lowercase();
            let list = st.messages(&ch, 100, a.fresh, a.before.as_deref(), false)?;
            match list.iter().find(|m| {
                m.get("content")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_lowercase()
                    .contains(&needle)
            }) {
                Some(m) => {
                    if a.json {
                        out.push(
                            json!({"id": id_of(m), "author": author(m), "content": m.get("content")})
                                .to_string(),
                        );
                    } else {
                        out.push(format!(
                            "{} {}",
                            id_of(m),
                            short(m.get("content").and_then(Value::as_str).unwrap_or(""), 70)
                        ));
                    }
                }
                None => return Err(format!("no message containing {needle:?} in last 100")),
            }
        }
        "typing" => {
            let ch = resolve_channel(&mut st.ctx, need(a, 0)?)?;
            if a.dry_run {
                out.push(
                    json!({"dry_run": true, "method": "POST", "route": format!("/channels/{ch}/typing"), "channel": ch})
                        .to_string(),
                );
            } else {
                show_typing(&mut st.ctx, &ch);
                out.push("typing".to_string());
            }
        }
        "send" => {
            let ch = resolve_channel(&mut st.ctx, need(a, 0)?)?;
            let text = expand_mentions(&mut st.ctx, need(a, 1)?);
            if a.dry_run {
                out.push(json!({"dry_run": true, "channel": ch, "content": text}).to_string());
            } else {
                if a.typing {
                    show_typing(&mut st.ctx, &ch);
                    typing_pause(&text);
                }
                let m = st.ctx.call(
                    "POST",
                    &format!("/channels/{ch}/messages"),
                    Some(json!({"content": text})),
                )?;
                if a.json {
                    out.push(json!({"id": id_of(&m), "channel": ch}).to_string());
                } else {
                    out.push(format!("sent {}", id_of(&m)));
                }
            }
        }
        "reply" => {
            let ch = resolve_channel(&mut st.ctx, need(a, 0)?)?;
            let mid = need(a, 1)?.to_string();
            let text = expand_mentions(&mut st.ctx, need(a, 2)?);
            if a.dry_run {
                out.push(
                    json!({"dry_run": true, "channel": ch, "message_reference": mid, "content": text})
                        .to_string(),
                );
            } else {
                if a.typing {
                    show_typing(&mut st.ctx, &ch);
                    typing_pause(&text);
                }
                let m = st.ctx.call(
                    "POST",
                    &format!("/channels/{ch}/messages"),
                    Some(json!({
                        "content": text,
                        "message_reference": {"message_id": mid, "channel_id": ch}
                    })),
                )?;
                st.cache.remove(&ch);
                let quoted = m
                    .get("referenced_message")
                    .and_then(|q| q.get("content"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if a.json {
                    out.push(json!({"id": id_of(&m), "quoted": quoted, "channel": ch}).to_string());
                } else {
                    out.push(format!("sent {} quoting {}", id_of(&m), short(&quoted, 40)));
                }
            }
        }
        "attach" => {
            let ch = resolve_channel(&mut st.ctx, need(a, 0)?)?;
            let path = need(a, 1)?.to_string();
            let caption = a.rest.get(2).cloned().unwrap_or_default();
            if a.dry_run {
                out.push(
                    json!({"dry_run": true, "channel": ch, "file": path, "content": caption})
                        .to_string(),
                );
            } else {
                let m = upload(&mut st.ctx, &ch, &path, &caption)?;
                st.cache.remove(&ch);
                if a.json {
                    out.push(json!({"id": id_of(&m), "channel": ch}).to_string());
                } else {
                    out.push(format!("sent {} with {path}", id_of(&m)));
                }
            }
        }
        "del" => {
            let ch = resolve_channel(&mut st.ctx, need(a, 0)?)?;
            let mid = need(a, 1)?.to_string();
            check_mid(&mid)?;
            if a.dry_run {
                out.push(
                    json!({"dry_run": true, "method": "DELETE", "route": format!("/channels/{ch}/messages/{mid}"), "message": mid})
                        .to_string(),
                );
            } else {
                st.ctx
                    .call("DELETE", &format!("/channels/{ch}/messages/{mid}"), None)?;
                if a.json {
                    out.push(json!({"deleted": mid}).to_string());
                } else {
                    out.push(format!("deleted {mid}"));
                }
            }
        }
        "watch" => {
            let ch = resolve_channel(&mut st.ctx, need(a, 0)?)?;
            let since_raw = a
                .since
                .clone()
                .or_else(|| a.rest.get(1).cloned())
                .unwrap_or_default();
            let since: u128 = since_raw.parse().unwrap_or(0);
            let deadline = Instant::now() + Duration::from_secs(a.timeout);
            loop {
                st.refresh(&ch, Duration::from_millis(1500))?;
                let list = st.cached(&ch);
                let fresh: Vec<Value> = list
                    .iter()
                    .filter(|m| id_of(m).parse::<u128>().unwrap_or(0) > since)
                    .cloned()
                    .collect();
                if !fresh.is_empty() {
                    if a.json {
                        let rows: Vec<Value> = fresh
                            .iter()
                            .map(|m| {
                                json!({"id": id_of(m), "author": author(m), "content": m.get("content")})
                            })
                            .collect();
                        out.push(Value::Array(rows).to_string());
                    } else {
                        for m in &fresh {
                            out.push(format!(
                                "{} {}: {}",
                                id_of(m),
                                author(m),
                                body_of(m, a.width)
                            ));
                        }
                    }
                    break;
                }
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
        // phase 5
        "edit" | "react" | "pin" | "thread" | "treply" | "esend" | "ereply" | "after" | "ack"
        | "unread" | "user" | "requests" | "blocks" | "friend-add" | "friend-accept"
        | "friend-deny" | "block" | "unblock" => return parity::dispatch(a, st),
        // phase 3: list account ids, notes and masked live identities (never tokens)
        "accounts" => return accounts::cmd_accounts(a, st),
        // phase 4
        "profile" => {
            out.push(profile::run(a, &mut st.ctx)?);
        }
        other => return Err(format!("unknown command {other}")),
    }
    Ok(out.join("\n"))
}

// -------------------------------------------------------------------- daemon
/// Remove `--account` / `--token` (both `--flag value` and `--flag=value` forms)
/// from an argv vector. Daemon-side, argv must never carry security-relevant
/// flags: routing comes from the envelope's `account` field only and the token
/// from the envelope's `token` field only, so a flag smuggled inside argv (e.g.
/// through the MCP surface) can never reroute a request or inject a token.
fn strip_security_flags(argv: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(argv.len());
    let mut i = 0;
    while i < argv.len() {
        let a = argv[i].as_str();
        if a == "--account" || a == "--token" {
            i += 2; // the flag and its separate value
            continue;
        }
        if a.starts_with("--account=") || a.starts_with("--token=") {
            i += 1;
            continue;
        }
        out.push(argv[i].clone());
        i += 1;
    }
    out
}

/// Lock a mutex even when a previous holder panicked while holding it: a
/// poisoned daemon must keep serving (the shared state is a cache, not a
/// transaction), so the guard is recovered instead of propagating the poison.
fn lock_tolerant<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn serve(argv: Vec<String>) {
    let a = parse_args(argv.clone());
    let listener = match TcpListener::bind(("127.0.0.1", a.listen)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("dc serve: {e}");
            return;
        }
    };
    // Bind and accept immediately: token acquisition (CDP read, browser launch) can
    // take seconds and blocking the accept loop made the first client hang.
    //
    // phase 3: one State per account instead of a single shared one. The built-in
    // "default" account comes from the existing token path (env/.env now, CDP
    // lazily on first use); each configured [accounts.<id>] gets its own State
    // whose token reference resolves in memory at first use. Per-account Ctx
    // means per-account rate buckets (Phase 5 Limiter) and caches.
    let cfg = config::Config::load(a.config_path.as_deref());
    let accts = std::sync::Arc::new(accounts::Accounts::new(&a, &cfg));
    let shared = std::sync::Arc::new(std::sync::Mutex::new(accts.initial_map()));
    let idle = std::sync::Arc::new(std::sync::Mutex::new(Instant::now()));

    listener.set_nonblocking(true).ok();

    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                let s = shared.clone();
                let ac = accts.clone();
                let i = idle.clone();
                let port = a.listen;
                std::thread::spawn(move || handle_conn(stream, s, ac, i, port));
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                let since = *lock_tolerant(&idle);
                if since.elapsed() > Duration::from_secs(a.idle) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

/// Long-poll a channel without holding the daemon lock: check, release, sleep, repeat.
/// Holding the lock for the whole timeout starves every other client (measured: a 20s
/// watch pushed concurrent reads to 19-52s).
fn watch_loop(
    shared: &std::sync::Arc<
        std::sync::Mutex<std::collections::HashMap<String, State>>,
    >,
    ra: &Args,
    // phase 3: which account's State to poll
    target: &str,
    accts: &accounts::Accounts,
    envelope_tok: Option<&str>,
) -> Result<String, String> {
    let since_raw = ra
        .since
        .clone()
        .or_else(|| ra.rest.get(1).cloned())
        .unwrap_or_default();
    let since: u128 = since_raw.parse().unwrap_or(0);

    let ch = {
        let mut g = lock_tolerant(shared);
        let st = accts.ensure(&mut g, target);
        accounts::ensure_token(st, ra, accts, target, envelope_tok)?;
        resolve_channel(&mut st.ctx, need(ra, 0)?)?
    };
    let deadline = Instant::now() + Duration::from_secs(ra.timeout);
    loop {
        let fresh = {
            let mut g = lock_tolerant(shared);
            let st = accts.ensure(&mut g, target);
            st.refresh(&ch, Duration::from_millis(1500))?;
            let list = st.cached(&ch);
            list.into_iter()
                .filter(|m| id_of(m).parse::<u128>().unwrap_or(0) > since)
                .collect::<Vec<Value>>()
        };
        if !fresh.is_empty() {
            if ra.json {
                let rows: Vec<Value> = fresh
                    .iter()
                    .map(|m| {
                        json!({"id": id_of(m), "author": author(m), "content": m.get("content")})
                    })
                    .collect();
                return Ok(Value::Array(rows).to_string());
            }
            let mut out = Vec::new();
            for m in &fresh {
                out.push(format!(
                    "{} {}: {}",
                    id_of(m),
                    author(m),
                    body_of(m, ra.width)
                ));
            }
            return Ok(out.join(
                "
",
            ));
        }
        if Instant::now() >= deadline {
            return Ok(String::new());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// One connection: read a JSON request line, run it, write a JSON reply line.
///
/// phase 3: the shared state is a per-account map (`account id -> State`). The
/// request envelope is v2 (`{"argv":[...], "account":"work", "v":2}`); v1
/// envelopes (no `v`) are accepted and routed by the same safe rule. Routing is
/// a pure fn (`accounts::route_envelope`) over (envelope, configured ids) ->
/// target id; an unknown or ambiguous account is a clean error reply, never a
/// silent wrong-account execution.
fn handle_conn(
    mut stream: TcpStream,
    shared: std::sync::Arc<
        std::sync::Mutex<std::collections::HashMap<String, State>>,
    >,
    accts: std::sync::Arc<accounts::Accounts>,
    idle: std::sync::Arc<std::sync::Mutex<Instant>>,
    listen: u16,
) {
    stream.set_nonblocking(false).ok();
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
    let mut line = String::new();
    let cloned = match stream.try_clone() {
        Ok(c) => c,
        Err(_) => return,
    };
    if BufReader::new(cloned).read_line(&mut line).is_err() || line.trim().is_empty() {
        return;
    }
    *lock_tolerant(&idle) = Instant::now();
    let req: Value = match serde_json::from_str(line.trim()) {
        Ok(v) => v,
        Err(_) => {
            let _ = stream.write_all(b"{\"ok\":false,\"err\":\"bad json\"}\n");
            return;
        }
    };
    if req.get("stop").and_then(Value::as_bool) == Some(true) {
        let _ = stream.write_all(b"{\"ok\":true,\"out\":\"stopped\"}\n");
        let _ = stream.flush();
        std::process::exit(0);
    }
    // phase 3: envelope v2 — optional "account" plus the "v" version marker
    let env = match accounts::parse_envelope(&req) {
        Ok(e) => e,
        Err(e) => {
            let _ = stream.write_all(format!("{}
", json!({"ok": false, "err": e})).as_bytes());
            return;
        }
    };
    if let Err(e) = accounts::check_version(env.v) {
        let _ = stream.write_all(format!("{}
", json!({"ok": false, "err": e})).as_bytes());
        return;
    }
    // security: strip --account/--token (and their =value forms) from argv
    // BEFORE parse_args — daemon-side routing uses ONLY the envelope's "account"
    // field and tokens ONLY the envelope's "token" field, so flags smuggled in
    // argv can never reroute a request or inject a token
    let clean_argv = strip_security_flags(&env.argv);
    let mut ra = parse_args(clean_argv);
    ra.listen = listen;

    // phase 3 routing: the envelope's "account" field is the ONLY routing input;
    // the pure decision never falls back silently (unknown/ambiguous = clean error)
    let target = match accounts::route_account(
        env.account.as_deref(),
        &accts.ids(),
        accts.explicit_default(),
    ) {
        Ok(t) => t,
        Err(e) => {
            let _ = stream.write_all(format!("{}
", json!({"ok": false, "err": e})).as_bytes());
            return;
        }
    };
    ra.account = Some(target.clone());

    let reply = if ra.cmd == "watch" {
        match watch_loop(&shared, &ra, &target, &accts, env.token.as_deref()) {
            Ok(o) => json!({"ok": true, "out": o}),
            Err(e) => json!({"ok": false, "err": e}),
        }
    } else {
        let mut guard = lock_tolerant(&shared);
        // phase 3: run against the routed account's own State only
        let st = accts.ensure(&mut guard, &target);
        if let Err(e) = accounts::ensure_token(st, &ra, &accts, &target, env.token.as_deref()) {
            let msg = json!({"ok": false, "err": e});
            let _ = stream.write_all(format!("{msg}
").as_bytes());
            return;
        }
        // a panic in execute must not kill the connection thread (and through it
        // poison the shared mutex): catch it and answer with a clean error reply
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| execute(&ra, st))) {
            Ok(Ok(o)) => json!({"ok": true, "out": o}),
            Ok(Err(e)) => json!({"ok": false, "err": e}),
            Err(_) => json!({"ok": false, "err": "internal panic"}),
        }
    };
    let _ = stream.write_all(format!("{reply}\n").as_bytes());
    let _ = stream.flush();
}

enum Reach {
    /// nothing listening on the port
    Unreachable,
    /// the daemon answered, but with an error
    Error(String),
}

fn daemon_roundtrip(
    argv: &[String],
    port: u16,
    token: Option<&str>,
    // phase 3: requested account id for the envelope v2 "account" field
    // (read client-side from --account / DC_ACCOUNT / [defaults] account)
    account: Option<&str>,
) -> Result<String, Reach> {
    let mut s = TcpStream::connect_timeout(
        &format!("127.0.0.1:{port}").parse().unwrap(),
        Duration::from_millis(250),
    )
    .map_err(|_| Reach::Unreachable)?;
    // the socket must outlive the longest watch: --timeout + slack, else a long poll
    // dies with "daemon read" before its own deadline
    let mut wait = 200u64;
    if let Some(i) = argv.iter().position(|a| a == "--timeout") {
        if let Some(v) = argv.get(i + 1).and_then(|x| x.parse::<u64>().ok()) {
            wait = v + 30;
        }
    }
    s.set_read_timeout(Some(Duration::from_secs(wait))).ok();
    // phase 3: envelope v2 — version marker always, "account"/"token" when known
    let body = accounts::build_envelope(argv, token, account);
    s.write_all(format!("{body}\n").as_bytes())
        .map_err(|e| Reach::Error(format!("daemon write: {e}")))?;
    let mut line = String::new();
    BufReader::new(s)
        .read_line(&mut line)
        .map_err(|e| Reach::Error(format!("daemon read: {e}")))?;
    let v: Value =
        serde_json::from_str(line.trim()).map_err(|e| Reach::Error(format!("resp json: {e}")))?;
    if v.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(v.get("out")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string())
    } else {
        Err(Reach::Error(
            v.get("err")
                .and_then(Value::as_str)
                .unwrap_or("daemon error")
                .to_string(),
        ))
    }
}

fn daemon_stop(port: u16) -> bool {
    let addr = format!("127.0.0.1:{port}");
    match TcpStream::connect_timeout(&addr.parse().unwrap(), Duration::from_millis(250)) {
        Ok(mut s) => {
            let _ = s.write_all(
                b"{\"stop\":true}
",
            );
            true
        }
        Err(_) => false,
    }
}

fn spawn_daemon(port: u16) {
    let exe = std::env::current_exe().unwrap_or_else(|_| "dc".into());
    let _ = Command::new(exe)
        .arg("serve")
        .arg("--listen")
        .arg(port.to_string())
        .spawn();
}

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.is_empty() {
        eprintln!("usage: dc <me|friends|friend|nick|dms|channels|read|find|send|reply|attach|del|poll|typing> [args] [--json]");
        std::process::exit(2);
    }
    if argv[0] == "serve" {
        serve(argv);
        return;
    }
    if argv[0] == "stop" {
        let port = parse_args(argv.clone()).listen;
        println!(
            "{}",
            if daemon_stop(port) {
                "stopped"
            } else {
                "no daemon"
            }
        );
        return;
    }
    // phase 2
    if argv[0] == "mcp" {
        mcp::run(argv);
        return;
    }
    let a = parse_args(argv.clone());

    // A token from the environment (or --token) is handed to the daemon on every
    // request, so a warm daemon works with no browser at all.
    // phase 1: a dc.toml token reference (token_env/token_cmd/token_envfile) also
    // resolves here, in memory only — below --token/$DISCORD_TOKEN/.env, above CDP
    let cfg = config::Config::load(a.config_path.as_deref());
    // phase 3: the token is resolved for the REQUESTED account — a named
    // [accounts.<id>] resolves its own reference only, never the default's
    let env_tok = accounts::client_token(&a, &cfg);
    let account = a.account.clone();

    // the envelope carries token/account as dedicated fields; the argv copy sent
    // to the daemon is stripped of --token/--account so a raw secret from the
    // command line never rides inside the envelope argv (the local `a`, parsed
    // from the raw argv, is unaffected and keeps working in-process)
    let daemon_argv = strip_security_flags(&argv);
    match daemon_roundtrip(&daemon_argv, a.listen, env_tok.as_deref(), account.as_deref()) {
        Ok(out) => {
            println!("{out}");
            return;
        }
        Err(Reach::Error(e)) => {
            // the daemon is alive and the command failed: report it, don't respawn
            eprintln!("dc: {e}");
            std::process::exit(1);
        }
        Err(Reach::Unreachable) => {
            // phase 1: [daemon] auto_spawn = false (or DC_AUTO_SPAWN=0) skips the
            // spawn and runs the command in-process below
            if a.auto_spawn {
                spawn_daemon(a.listen);
            }
            let deadline = Instant::now() + Duration::from_millis(600);
            while Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(25));
                match daemon_roundtrip(&daemon_argv, a.listen, env_tok.as_deref(), account.as_deref()) {
                    Ok(out) => {
                        println!("{out}");
                        return;
                    }
                    Err(Reach::Error(e)) => {
                        eprintln!("dc: {e}");
                        std::process::exit(1);
                    }
                    Err(Reach::Unreachable) => continue,
                }
            }
        }
    }

    // phase 3: in-process fallback resolves the requested account's token
    // (a named account only ever its own reference; default keeps env/CDP)
    let (tok, from_cdp) = match accounts::inprocess_token(&a, &cfg) {
        Ok(pair) => pair,
        Err(e) => {
            eprintln!("dc: {e}");
            std::process::exit(1);
        }
    };
    // phase 1: cache TTL from DC_CACHE_TTL / [defaults] cache_ttl_secs / built-in 30
    let mut st = State::new(Ctx::new(tok, a.cdp.clone()), Duration::from_secs(a.cache_ttl));
    st.ctx.from_cdp = from_cdp;
    match execute(&a, &mut st) {
        Ok(out) => println!("{out}"),
        Err(e) => {
            eprintln!("dc: {e}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TTL: Duration = Duration::from_secs(30);
    const YOUNG: Duration = Duration::from_secs(1);

    #[test]
    fn wide_fresh_page_answers_smaller_reads() {
        assert!(cache_covers(100, 100, 10, YOUNG, TTL));
        assert!(cache_covers(100, 100, 100, YOUNG, TTL));
    }

    #[test]
    fn messages_url_validates_before_cursor() {
        let ok = messages_url("123", 50, Some("111111111111111111")).unwrap();
        assert_eq!(ok, "/channels/123/messages?limit=50&before=111111111111111111");
        // query injection via before is rejected, not spliced
        assert!(messages_url("123", 50, Some("999&limit=100")).is_err());
        assert!(messages_url("123", 50, Some("0")).is_err());
        assert_eq!(
            messages_url("123", 50, None).unwrap(),
            "/channels/123/messages?limit=50"
        );
    }

    #[test]
    fn page_from_a_narrower_request_is_not_a_hit() {
        // refetching -n 50 must not reuse a 20-message snapshot
        assert!(!cache_covers(20, 20, 50, YOUNG, TTL));
        assert!(!cache_covers(50, 20, 50, YOUNG, TTL));
    }

    #[test]
    fn stale_page_is_not_a_hit() {
        assert!(!cache_covers(100, 100, 10, Duration::from_secs(31), TTL));
        // the boundary is exclusive: exactly ttl old is stale
        assert!(!cache_covers(100, 100, 10, TTL, TTL));
    }

    #[test]
    fn short_page_means_end_of_channel() {
        // asked 25, got 8: the channel only has 8 messages, so it covers -n 10
        assert!(cache_covers(8, 25, 10, YOUNG, TTL));
        // but it still cannot answer a read wider than the request it came from
        assert!(!cache_covers(8, 25, 30, YOUNG, TTL));
    }

    #[test]
    fn unknown_flags_forward_into_rest_in_order() {
        // phase 3: subcommand-local flags (e.g. Phase 4's `dc profile status hi
        // --emoji x`) are forwarded into rest, not exit(2)'d
        let a = parse_args(vec![
            "profile".into(),
            "status".into(),
            "hi".into(),
            "--emoji".into(),
            "x".into(),
        ]);
        assert_eq!(a.cmd, "profile");
        assert_eq!(a.rest, vec!["status", "hi", "--emoji", "x"]);
        // a leading unknown flag lands at the front of rest, order preserved
        let a = parse_args(vec!["--foo".into(), "read".into(), "123".into(), "--bar".into()]);
        assert_eq!(a.cmd, "read");
        assert_eq!(a.rest, vec!["--foo", "123", "--bar"]);
    }

    #[test]
    fn account_flag_parses_into_args() {
        // phase 3: --account is a known flag, consumed like the others
        let a = parse_args(vec![
            "read".into(),
            "123".into(),
            "--account".into(),
            "work".into(),
        ]);
        assert_eq!(a.cmd, "read");
        assert_eq!(a.rest, vec!["123"]);
        assert_eq!(a.account.as_deref(), Some("work"));
        assert!(a.account_set);
        // absent -> None, not set
        let a = parse_args(vec!["me".into()]);
        assert_eq!(a.account, None);
        assert!(!a.account_set);
    }

    fn test_state() -> State {
        State::new(Ctx::new(String::new(), CDP.to_string()), Duration::from_secs(30))
    }

    // --- fix: truncate_chars (byte-boundary panic on error bodies) ---

    #[test]
    fn truncate_chars_never_splits_a_multibyte_char() {
        let s = format!("{}é{}", "a".repeat(199), "tail");
        let t = truncate_chars(&s, 200);
        assert_eq!(t.chars().count(), 200);
        assert!(t.ends_with('é'));
        assert_eq!(t.len(), 199 + 2); // é is 2 bytes: byte slicing at 200 would panic
        assert_eq!(truncate_chars("short", 200), "short");
        assert_eq!(truncate_chars("", 5), "");
    }

    // --- fix: upload size cap + dynamic multipart boundary ---

    #[test]
    fn multipart_boundary_is_unique_per_call_and_header_safe() {
        let b1 = multipart_boundary();
        let b2 = multipart_boundary();
        assert!(b1.starts_with("----dcBoundary"));
        assert!(b1.contains(&format!("{:x}", std::process::id())));
        assert_ne!(b1, b2, "boundary must differ across calls");
        assert!(b1.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
    }

    // --- fix: daemon argv stripping (security flags never route daemon-side) ---

    #[test]
    fn strip_security_flags_removes_account_and_token_in_all_forms() {
        let argv: Vec<String> = [
            "send", "1", "hi", "--account", "work", "--account=home", "--token", "SECRET",
            "--token=xyz", "--dry-run", "--timeout", "5", "--json",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let clean = strip_security_flags(&argv);
        assert_eq!(clean, vec!["send", "1", "hi", "--dry-run", "--timeout", "5", "--json"]);
        let a = parse_args(clean);
        assert_eq!(a.account, None, "smuggled --account must not survive stripping");
        assert_eq!(a.token, None, "smuggled --token must not survive stripping");
        assert!(a.dry_run && a.json);
        assert_eq!(a.timeout, 5);
        // trailing flag with no value is dropped too
        assert_eq!(strip_security_flags(&["me".into(), "--token".into()]), vec!["me".to_string()]);
        // lookalike flags are preserved
        assert_eq!(
            strip_security_flags(&["--tokenfoo".into(), "x".into()]),
            vec!["--tokenfoo".to_string(), "x".to_string()]
        );
    }

    #[test]
    fn smuggled_argv_account_flag_cannot_route_daemon_side() {
        let ids = vec!["home".to_string(), "work".to_string()];
        // envelope without an account, argv smuggled with --account=work: after
        // stripping there is no account input at all, so the safe routing rule
        // applies (two configured accounts, no default -> clean ambiguity error)
        let env = accounts::parse_envelope(&json!({"argv": ["send", "1", "hi", "--account=work"], "v": 2})).unwrap();
        let clean = strip_security_flags(&env.argv);
        let a = parse_args(clean);
        assert_eq!(a.account, None);
        assert!(
            accounts::route_account(env.account.as_deref(), &ids, None).is_err(),
            "the smuggled flag must not pick an account"
        );
        // the envelope's own "account" field still routes, even against the smuggle
        let env2 = accounts::parse_envelope(&json!({"argv": ["send", "1", "hi", "--account=work"], "account": "home", "v": 2})).unwrap();
        assert_eq!(
            accounts::route_account(env2.account.as_deref(), &ids, None).unwrap(),
            "home"
        );
    }

    #[test]
    fn daemon_envelope_argv_never_carries_secrets() {
        // main() sends the daemon a stripped copy: token/account ride as fields
        let argv: Vec<String> = ["send", "1", "hi", "--token", "SECRET_VALUE", "--token=abc", "--account=work"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let body = accounts::build_envelope(&strip_security_flags(&argv), Some("field-tok"), Some("work"));
        let s = body.to_string();
        assert!(!s.contains("SECRET_VALUE") && !s.contains("abc"));
        assert!(!s.contains("--token") && !s.contains("--account"));
        assert_eq!(body["argv"], json!(["send", "1", "hi"]));
        assert_eq!(body["token"], "field-tok");
        assert_eq!(body["account"], "work");
    }

    #[test]
    fn ensure_token_uses_envelope_token_and_never_ra_token() {
        use std::sync::Mutex;
        static ENV_LOCK: Mutex<()> = Mutex::new(());
        let _g = ENV_LOCK.lock().unwrap();
        let saved = std::env::var("DISCORD_TOKEN").ok();
        std::env::set_var("DISCORD_TOKEN", "env-resolved-secret");

        let accts = accounts::Accounts {
            specs: vec![],
            explicit_default: None,
            env_token: None,
            cdp: CDP.to_string(),
            ttl: Duration::from_secs(30),
        };
        let mut ra = Args::defaults();
        ra.token = Some("argv-smuggled-secret".into());

        // envelope token wins outright
        let mut st = test_state();
        accounts::ensure_token(&mut st, &ra, &accts, accounts::DEFAULT_ACCOUNT, Some("envelope-secret")).unwrap();
        assert_eq!(st.ctx.tok, "envelope-secret");

        // no envelope token: ra.token must NOT be consulted — the env path resolves
        let mut st = test_state();
        accounts::ensure_token(&mut st, &ra, &accts, accounts::DEFAULT_ACCOUNT, None).unwrap();
        assert_eq!(st.ctx.tok, "env-resolved-secret", "ra.token leaked into the daemon token path");

        match saved {
            Some(v) => std::env::set_var("DISCORD_TOKEN", v),
            None => std::env::remove_var("DISCORD_TOKEN"),
        }
    }

    // --- fix: del dry-run + check_mid ---

    #[test]
    fn del_dry_run_prints_method_route_message_without_calling() {
        let mut a = Args::defaults();
        a.cmd = "del".into();
        a.rest = vec!["123456789012345678".into(), "123456789012345679".into()];
        a.dry_run = true;
        a.dry_run_set = true;
        let mut st = test_state();
        let out = execute(&a, &mut st).unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["dry_run"], true);
        assert_eq!(v["method"], "DELETE");
        assert_eq!(v["route"], "/channels/123456789012345678/messages/123456789012345679");
        assert_eq!(v["message"], "123456789012345679");
    }

    #[test]
    fn del_rejects_non_snowflake_message_id() {
        assert!(check_mid("123456789012345679").is_ok());
        assert!(check_mid("12").is_err());
        assert!(check_mid("12345678901234567x").is_err());
        let mut a = Args::defaults();
        a.cmd = "del".into();
        a.rest = vec!["123456789012345678".into(), "not-a-mid".into()];
        let mut st = test_state();
        let err = execute(&a, &mut st).unwrap_err();
        assert!(err.contains("not-a-mid"), "unexpected: {err}");
    }

    // --- fix: typing dry-run ---

    #[test]
    fn typing_dry_run_prints_route_without_posting() {
        let mut a = Args::defaults();
        a.cmd = "typing".into();
        a.rest = vec!["123456789012345678".into()];
        a.dry_run = true;
        a.dry_run_set = true;
        let mut st = test_state();
        let out = execute(&a, &mut st).unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["dry_run"], true);
        assert_eq!(v["method"], "POST");
        assert_eq!(v["route"], "/channels/123456789012345678/typing");
        assert_eq!(v["channel"], "123456789012345678");
    }

    // --- fix: hCaptcha challenges reported as blocked, not a truncated JSON blob ---

    #[test]
    fn captcha_challenge_is_a_blocked_state_with_a_next_step() {
        let body = json!({
            "captcha_key": ["You need to update your app to perform this action."],
            "captcha_sitekey": "a9b5fb07-4f28-4a3e-9f21-1e0d4c6a77aa",
            "captcha_service": "hcaptcha",
            "captcha_session_id": "0f1e2d3c4b5a69788796a5b4c3d2e1f0"
        })
        .to_string();
        let msg = captcha_blocked(400, "PATCH", "/users/@me", &body).expect("challenge must be reported");
        assert!(msg.starts_with("captcha required"), "unstable marker: {msg}");
        assert!(msg.contains("official client"), "no next step: {msg}");
        // nothing from the payload itself may ride along
        assert!(!msg.contains("a9b5fb07"), "sitekey leaked: {msg}");
        assert!(!msg.contains("captcha_session_id") && !msg.contains("0f1e2d3c"));
        assert!(!msg.contains("captcha_key") && !msg.contains("app to perform this action"));
    }

    #[test]
    fn ordinary_json_error_is_not_a_captcha_challenge() {
        let body = json!({"message": "Invalid Form Body", "code": 50035}).to_string();
        assert_eq!(captcha_blocked(400, "PATCH", "/users/@me", &body), None);
    }

    #[test]
    fn non_json_and_empty_bodies_are_not_captcha_challenges() {
        let html = "<html>bad gateway</html>";
        assert_eq!(captcha_blocked(502, "GET", "/users/@me", html), None);
        assert_eq!(captcha_blocked(400, "PATCH", "/users/@me", ""), None);
        // the keys named in a plain-text body are not evidence of a challenge
        assert_eq!(captcha_blocked(400, "PATCH", "/users/@me", "captcha_key: []"), None);
    }

    #[test]
    fn empty_captcha_key_array_is_not_a_challenge() {
        let body = json!({"captcha_key": [], "captcha_sitekey": ""}).to_string();
        assert_eq!(captcha_blocked(400, "PATCH", "/users/@me", &body), None);
    }

    #[test]
    fn captcha_service_alone_marks_the_write_blocked() {
        let body = json!({"captcha_service": "hcaptcha"}).to_string();
        let msg = captcha_blocked(400, "PATCH", "/users/@me", &body).expect("service alone is a challenge");
        assert!(msg.starts_with("captcha required"));
        assert!(msg.contains("400 on PATCH /users/@me"), "no route: {msg}");
    }

    #[test]
    fn captcha_403_is_a_blocked_state_not_an_auth_failure() {
        // a 403 challenge is a blocked state, not "token invalid or expired"
        let body = json!({
            "captcha_key": ["You need to update your app to perform this action."],
            "captcha_sitekey": "a9b5fb07-4f28-4a3e-9f21-1e0d4c6a77aa",
            "captcha_service": "hcaptcha"
        })
        .to_string();
        let msg = captcha_blocked(403, "PATCH", "/users/@me", &body).expect("403 challenge must be a blocked state");
        assert!(msg.starts_with("captcha required"));
        assert!(msg.contains("403 on PATCH /users/@me"), "no route: {msg}");
        assert!(!msg.contains(AUTH_REJECTED), "reported as an auth failure: {msg}");
    }

    #[test]
    fn nested_captcha_key_marks_the_write_blocked() {
        // validation errors carry the marker one level down: {"errors":{"captcha_key":...}}
        let body = json!({
            "code": 50035,
            "message": "Invalid Form Body",
            "errors": {
                "captcha_key": {
                    "_errors": [{"code": "CAPTCHA_REQUIRED", "message": "This action requires a captcha."}],
                    "message": "This action requires a captcha."
                }
            }
        })
        .to_string();
        let msg = captcha_blocked(400, "PATCH", "/users/@me", &body).expect("nested challenge must be reported");
        assert!(msg.starts_with("captcha required"));
        assert!(!msg.contains("CAPTCHA_REQUIRED") && !msg.contains("Invalid Form Body"));
        // an empty nested member is still not a challenge
        assert_eq!(
            captcha_blocked(400, "PATCH", "/users/@me", "{\"errors\":{\"captcha_key\":{}}}"),
            None
        );
    }

    #[test]
    fn captcha_message_survives_the_daemon_envelope() {
        // mcp.rs hands the daemon's {"ok":false,"err":...} straight to
        // CallToolResult::error: nothing between the daemon and the tool result
        // truncates, so even a message past the old 200-char cut arrives whole
        let path = format!("/guilds/{}/members/{}", "1".repeat(40), "2".repeat(40));
        let body = json!({"captcha_key": ["challenge"], "captcha_service": "hcaptcha"}).to_string();
        let msg = captcha_blocked(400, "PATCH", &path, &body).unwrap();
        assert!(msg.chars().count() > 200, "case must outrun the 200-char cut");
        let reply = json!({"ok": false, "err": msg}).to_string();
        let v: Value = serde_json::from_str(&reply).unwrap();
        let forwarded = v.get("err").and_then(Value::as_str).unwrap();
        assert_eq!(forwarded, msg, "the error envelope must not shorten the message");
        assert!(forwarded.starts_with("captcha required") && forwarded.ends_with("then retry"));
    }
}
