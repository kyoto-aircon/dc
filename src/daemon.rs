//! Per-profile loopback daemon: owns the token, REST client, pending write
//! confirmations and one shared Gateway connection with event buffers.

use crate::auth;
use crate::config::Config;
use crate::discord::{DcError, Discord};
use crate::ops::{Ctx, Pending, Watcher};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const GATEWAY_URL: &str = "wss://gateway.discord.gg/?v=10&encoding=json";
const MAX_EVENTS: usize = 1000;

#[derive(Default)]
pub struct GatewayState {
    pub connected: bool,
    pub seq: Option<u64>,
    pub events: Vec<Value>,
    pub gap: bool,
    pub gap_floor: u128,
    pub last_error: Option<String>,
    pub session: Option<String>,
}

pub struct Gateway {
    pub state: Arc<Mutex<GatewayState>>,
}

impl Gateway {
    pub fn start(token: auth::Token) -> Arc<Gateway> {
        let state = Arc::new(Mutex::new(GatewayState::default()));
        let st = state.clone();
        std::thread::spawn(move || loop {
            match gateway_once(&token, &st) {
                Ok(()) => {
                    let mut g = st.lock().unwrap_or_else(|e| e.into_inner());
                    g.connected = false;
                    g.gap = true;
                    g.gap_floor = g.gap_floor.max(last_event_id(&g.events));
                }
                Err(e) => {
                    let mut g = st.lock().unwrap_or_else(|e| e.into_inner());
                    g.connected = false;
                    g.gap = true;
                    g.gap_floor = g.gap_floor.max(last_event_id(&g.events));
                    g.last_error = Some(e);
                }
            }
            std::thread::sleep(Duration::from_secs(3));
        });
        Arc::new(Gateway { state })
    }
}

fn gateway_once(token: &auth::Token, state: &Arc<Mutex<GatewayState>>) -> Result<(), String> {
    use tungstenite::Message;
    let url = std::env::var("DC_GATEWAY_URL")
        .ok()
        .filter(|u| crate::discord::is_loopback_url(u))
        .unwrap_or_else(|| GATEWAY_URL.to_string());
    let (mut ws, _) = tungstenite::connect(&url).map_err(|e| format!("gateway connect: {e}"))?;
    match ws.get_mut() {
        tungstenite::stream::MaybeTlsStream::Plain(s) => {
            let _ = s.set_read_timeout(Some(Duration::from_millis(500)));
        }
        tungstenite::stream::MaybeTlsStream::Rustls(s) => {
            let _ = s.get_mut().set_read_timeout(Some(Duration::from_millis(500)));
        }
        _ => {}
    }
    let mut heartbeat = Duration::from_secs(41);
    let mut last_hb = Instant::now();
    loop {
        if last_hb.elapsed() >= heartbeat {
            let seq = state.lock().unwrap_or_else(|e| e.into_inner()).seq;
            let hb = json!({"op": 1, "d": seq});
            ws.send(Message::Text(hb.to_string().into())).map_err(|e| format!("heartbeat: {e}"))?;
            last_hb = Instant::now();
        }
        match ws.read() {
            Ok(Message::Text(t)) => {
                let v: Value = match serde_json::from_str(t.as_str()) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                if let Some(s) = v.get("s").and_then(Value::as_u64) {
                    state.lock().unwrap_or_else(|e| e.into_inner()).seq = Some(s);
                }
                match v.get("op").and_then(Value::as_u64) {
                    Some(10) => {
                        if let Some(ms) = v.pointer("/d/heartbeat_interval").and_then(Value::as_u64) {
                            heartbeat = Duration::from_millis(ms);
                        }
                        let (session, seq) = {
                            let g = state.lock().unwrap_or_else(|e| e.into_inner());
                            (g.session.clone(), g.seq)
                        };
                        let payload = match (session, seq) {
                            (Some(session_id), Some(seq)) => json!({
                                "op": 6,
                                "d": {"token": token.expose(), "session_id": session_id, "seq": seq}
                            }),
                            _ => json!({
                                "op": 2,
                                "d": {
                                    "token": token.expose(),
                                    "capabilities": 30717,
                                    "properties": {"os": "Windows", "browser": "Chrome", "device": "dc"},
                                    "compress": false
                                }
                            }),
                        };
                        ws.send(Message::Text(payload.to_string().into()))
                            .map_err(|e| format!("identify/resume: {e}"))?;
                    }
                    Some(1) => {
                        let seq = state.lock().unwrap_or_else(|e| e.into_inner()).seq;
                        ws.send(Message::Text(json!({"op": 1, "d": seq}).to_string().into()))
                            .map_err(|e| format!("heartbeat: {e}"))?;
                        last_hb = Instant::now();
                    }
                    Some(0) => {
                        let t = v.get("t").and_then(Value::as_str).unwrap_or("");
                        if t == "READY" {
                            let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
                            g.connected = true;
                            g.session = v.pointer("/d/session_id").and_then(Value::as_str).map(str::to_string);
                        }
                        if t == "RESUMED" {
                            state.lock().unwrap_or_else(|e| e.into_inner()).connected = true;
                        }
                        if matches!(t, "MESSAGE_CREATE" | "MESSAGE_UPDATE" | "MESSAGE_DELETE" | "THREAD_CREATE") {
                            if let Some(d) = v.get("d") {
                                let ev = json!({
                                    "type": t,
                                    "id": d.get("id"),
                                    "channel_id": d.get("channel_id"),
                                    "author": d.get("author").and_then(|a| a.get("id")),
                                    "content": d.get("content"),
                                    "timestamp": d.get("timestamp"),
                                });
                                let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
                                if g.events.len() >= MAX_EVENTS {
                                    let removed = g.events.remove(0);
                                    let rid = removed.get("id").and_then(Value::as_str).and_then(|s| s.parse::<u128>().ok()).unwrap_or(0);
                                    g.gap = true;
                                    g.gap_floor = g.gap_floor.max(rid);
                                }
                                g.events.push(ev);
                            }
                        }
                    }
                    Some(7) => return Ok(()),
                    Some(9) => return Err("gateway invalid session".into()),
                    _ => {}
                }
            }
            Ok(Message::Ping(p)) => {
                let _ = ws.send(Message::Pong(p));
            }
            Ok(Message::Close(_)) => return Ok(()),
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(e) => return Err(format!("gateway read: {e}")),
        }
    }
}

fn last_event_id(events: &[Value]) -> u128 {
    events
        .iter()
        .filter_map(|e| e.get("id").and_then(Value::as_str).and_then(|s| s.parse::<u128>().ok()))
        .max()
        .unwrap_or(0)
}

impl Watcher for Gateway {
    fn wait(&self, channel: &str, since: Option<&str>, timeout: u64) -> Result<Value, DcError> {
        let since_num: u128 = since.and_then(|s| s.parse().ok()).unwrap_or(0);
        let deadline = Instant::now() + Duration::from_secs(timeout);
        loop {
            {
                let g = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let msgs: Vec<Value> = g
                    .events
                    .iter()
                    .filter(|e| {
                        if e.get("channel_id").and_then(Value::as_str) != Some(channel) {
                            return false;
                        }
                        let Some(id) = e.get("id").and_then(Value::as_str).and_then(|s| s.parse::<u128>().ok()) else {
                            return false;
                        };
                        let is_create = e.get("type").and_then(Value::as_str) == Some("MESSAGE_CREATE");
                        if is_create {
                            id > since_num
                        } else {
                            id >= since_num
                        }
                    })
                    .cloned()
                    .collect();
                let gap = since_num < g.gap_floor;
                if !msgs.is_empty() {
                    return Ok(json!({
                        "messages": msgs,
                        "gap": gap,
                        "connected": g.connected,
                        "timed_out": false
                    }));
                }
                if Instant::now() >= deadline {
                    return Ok(json!({
                        "messages": [],
                        "gap": gap,
                        "connected": g.connected,
                        "timed_out": true
                    }));
                }
            }
            std::thread::sleep(Duration::from_millis(150));
        }
    }

    fn status(&self) -> Value {
        let g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        json!({
            "connected": g.connected,
            "gap": g.gap,
            "gap_floor": g.gap_floor.to_string(),
            "buffered_events": g.events.len(),
            "last_error": g.last_error,
        })
    }
}

struct Daemon {
    discord: Discord,
    config: Config,
    pending: HashMap<String, Pending>,
    actors: HashMap<String, Value>,
    gateway: Arc<Gateway>,
}

fn token_key(token: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    token.hash(&mut h);
    format!("{:016x}", h.finish())
}

/// Per-profile loopback secret; created on first use.
pub fn secret(profile: &str) -> String {
    let path = crate::config::profile_dir(profile).join("daemon.secret");
    if let Ok(s) = std::fs::read_to_string(&path) {
        let s = s.trim().to_string();
        if !s.is_empty() {
            return s;
        }
    }
    let s = format!("{:016x}{:016x}", std::process::id() as u64, std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0));
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&path, &s);
    s
}

pub fn serve(profile: &str, port: u16) -> Result<(), String> {
    let token = auth::resolve_token(None, profile)?;
    let config = Config::load(profile);
    let gateway = Gateway::start(token.clone());
    let _ = secret(profile);
    let daemon = Arc::new(Mutex::new(Daemon {
        discord: Discord::new(token),
        config,
        pending: HashMap::new(),
        actors: HashMap::new(),
        gateway,
    }));
    let listener = TcpListener::bind(("127.0.0.1", port)).map_err(|e| format!("bind {port}: {e}"))?;
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let d = daemon.clone();
        std::thread::spawn(move || handle(stream, d));
    }
    Ok(())
}

fn handle(mut stream: TcpStream, daemon: Arc<Mutex<Daemon>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut line = String::new();
    let Ok(cloned) = stream.try_clone() else { return };
    if BufReader::new(cloned).read_line(&mut line).is_err() || line.trim().is_empty() {
        return;
    }
    let req: Value = match serde_json::from_str(line.trim()) {
        Ok(v) => v,
        Err(_) => {
            let _ = writeln!(stream, "{}", json!({"ok": false, "error": {"code": "bad_request", "message": "bad json"}}));
            return;
        }
    };
    if req.get("stop").and_then(Value::as_bool) == Some(true) {
        let _ = writeln!(stream, "{}", json!({"ok": true, "result": {"stopped": true}}));
        let _ = stream.flush();
        std::process::exit(0);
    }
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    let args = req.get("args").cloned().unwrap_or_else(|| json!({}));
    let override_token = req.get("token").and_then(Value::as_str).map(auth::Token::new);
    let reply = {
        let mut d = daemon.lock().unwrap_or_else(|e| e.into_inner());
        let expected = secret(&d.config.profile);
        if req.get("secret").and_then(Value::as_str) != Some(expected.as_str()) {
            let _ = writeln!(stream, "{}", json!({"ok": false, "error": {"code": "unauthorized", "message": "daemon secret mismatch"}}));
            let _ = stream.flush();
            return;
        }
        let Daemon { discord, config, pending, actors, gateway } = &mut *d;
        let override_discord = override_token.map(Discord::new);
        let discord = override_discord.as_ref().unwrap_or(discord);
        let key = token_key(discord.token().expose());
        let mut ctx = Ctx {
            discord,
            config,
            pending,
            watcher: Some(gateway.as_ref()),
            actor: actors.get(&key).cloned(),
        };
        let res = if op == "approve" {
            ctx.approve(args.get("token").and_then(Value::as_str).unwrap_or(""))
        } else {
            ctx.dispatch(op, &args)
        };
        if let Some(a) = ctx.actor.clone() {
            actors.insert(key, a);
        }
        match res {
            Ok(v) => json!({"ok": true, "result": v}),
            Err(e) => e.to_json(),
        }
    };
    let _ = writeln!(stream, "{reply}");
    let _ = stream.flush();
}

/// Send one request to a running daemon. Returns the inner `result` value.
pub fn request(port: u16, req: &Value) -> Result<Value, String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).map_err(|e| format!("daemon unreachable: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(130)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    writeln!(stream, "{req}").map_err(|e| format!("daemon write: {e}"))?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).map_err(|e| format!("daemon read: {e}"))?;
    let v: Value = serde_json::from_str(line.trim()).map_err(|e| format!("daemon json: {e}"))?;
    if v.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(v.get("result").cloned().unwrap_or(Value::Null))
    } else {
        Err(v.get("error").cloned().unwrap_or(v).to_string())
    }
}

pub fn spawn(profile: &str, port: u16) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("exe: {e}"))?;
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["serve", "--profile", profile, "--port", &port.to_string()]);
    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(std::process::Stdio::null());
    cmd.stderr(std::process::Stdio::null());
    cmd.spawn().map_err(|e| format!("spawn daemon: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(120));
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return Ok(());
        }
    }
    Err("daemon did not start".into())
}

pub fn stop(profile: &str, port: u16) -> bool {
    request(port, &json!({"stop": true, "secret": secret(profile)})).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_state_starts_disconnected() {
        let g = GatewayState::default();
        assert!(!g.connected);
        assert!(!g.gap);
    }

    #[test]
    fn wait_reports_gap_and_timeout() {
        let gw = Gateway { state: Arc::new(Mutex::new(GatewayState { gap: true, gap_floor: 5, ..Default::default() })) };
        let v = gw.wait("c1", Some("0"), 1).unwrap();
        assert_eq!(v["messages"].as_array().unwrap().len(), 0);
        assert_eq!(v["gap"], true);
        assert_eq!(v["timed_out"], true);
    }

    #[test]
    fn wait_returns_matching_events_only() {
        let gw = Gateway {
            state: Arc::new(Mutex::new(GatewayState {
                connected: true,
                events: vec![
                    json!({"id": "10", "channel_id": "c1", "content": "a"}),
                    json!({"id": "11", "channel_id": "c2", "content": "b"}),
                ],
                ..Default::default()
            })),
        };
        let v = gw.wait("c1", Some("9"), 1).unwrap();
        assert_eq!(v["messages"].as_array().unwrap().len(), 1);
        assert_eq!(v["messages"][0]["content"], "a");
    }
}
