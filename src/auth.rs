//! Personal account token resolution and storage.
//! Order: explicit flag → `$DISCORD_TOKEN` → config `token_env` → `.env` →
//! stored credential (`dc setup`) → CDP fallback.

use crate::config;
use serde_json::{json, Value};
use std::fmt;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// A token that never prints itself.
#[derive(Clone, PartialEq, Eq)]
pub struct Token(String);

impl Token {
    pub fn new(s: impl Into<String>) -> Self {
        Token(s.into())
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(<redacted>)")
    }
}

pub fn token_path(profile: &str) -> PathBuf {
    config::profile_dir(profile).join("token")
}

const KEYRING_SERVICE: &str = "dc-v2";

pub fn store_token(profile: &str, token: &str) -> Result<(), String> {
    let token = token.trim();
    if let Ok(entry) = keyring::Entry::new(KEYRING_SERVICE, profile) {
        if entry.set_password(token).is_ok() {
            let _ = std::fs::remove_file(token_path(profile));
            return Ok(());
        }
    }
    // Fallback for headless environments without an OS credential store.
    let dir = config::profile_dir(profile);
    std::fs::create_dir_all(&dir).map_err(|e| format!("credential dir: {e}"))?;
    let path = token_path(profile);
    std::fs::write(&path, token).map_err(|e| format!("credential write: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

pub fn clear_token(profile: &str) -> bool {
    let mut removed = false;
    if let Ok(entry) = keyring::Entry::new(KEYRING_SERVICE, profile) {
        if entry.delete_credential().is_ok() {
            removed = true;
        }
    }
    if std::fs::remove_file(token_path(profile)).is_ok() {
        removed = true;
    }
    removed
}

pub fn stored_token(profile: &str) -> Option<String> {
    if let Ok(entry) = keyring::Entry::new(KEYRING_SERVICE, profile) {
        if let Ok(pw) = entry.get_password() {
            let pw = pw.trim().to_string();
            if !pw.is_empty() {
                return Some(pw);
            }
        }
    }
    std::fs::read_to_string(token_path(profile))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn dotenv_lookup(key: &str) -> Option<String> {
    let mut paths: Vec<PathBuf> = Vec::new();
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
                .or_else(|| v.strip_prefix('\'').and_then(|x| x.strip_suffix('\'')))
                .unwrap_or(v);
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// Resolve a token without network access (CDP is handled by `resolve_token`).
pub fn resolve_token_local(explicit: Option<&str>, profile: &str) -> Option<Token> {
    if let Some(t) = explicit.filter(|t| !t.is_empty()) {
        return Some(Token::new(t));
    }
    if let Ok(t) = std::env::var("DISCORD_TOKEN") {
        if !t.is_empty() {
            return Some(Token::new(t));
        }
    }
    let cfg = config::Config::load(profile);
    if let Some(var) = cfg.token_env.as_deref() {
        if let Ok(t) = std::env::var(var) {
            if !t.is_empty() {
                return Some(Token::new(t));
            }
        }
    }
    if let Some(t) = dotenv_lookup("DISCORD_TOKEN") {
        return Some(Token::new(t));
    }
    stored_token(profile).map(Token::new)
}

/// Full resolution including the debug-browser CDP fallback.
pub fn resolve_token(explicit: Option<&str>, profile: &str) -> Result<Token, String> {
    if let Some(t) = resolve_token_local(explicit, profile) {
        return Ok(t);
    }
    let base = std::env::var("DC_CDP").unwrap_or_else(|_| "http://127.0.0.1:9223".into());
    if let Ok(t) = token_from_cdp(&base) {
        return Ok(Token::new(t));
    }
    Err("no token: run `dc setup`, set DISCORD_TOKEN (env or .env), or start a debug browser on 127.0.0.1:9223".into())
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
        .and_then(|e| e.iter().find(|pair| pair.get(0).and_then(Value::as_str) == Some("token")))
        .and_then(|pair| pair.get(1).and_then(Value::as_str))
        .ok_or("no token in that page's localStorage — log in first")?;
    Ok(serde_json::from_str::<String>(raw).unwrap_or_else(|_| raw.to_string()))
}

/// Minimal ws:// client used only for the local CDP connection.
struct Ws {
    sock: TcpStream,
}

impl Ws {
    fn connect(url: &str) -> Result<Ws, String> {
        let rest = url.strip_prefix("ws://").ok_or("only ws:// supported for CDP")?;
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
        sock.write_all(req.as_bytes()).map_err(|e| format!("ws handshake write: {e}"))?;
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
            return Err("ws handshake rejected".into());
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
        self.sock.write_all(&frame).map_err(|e| format!("ws write: {e}"))
    }

    fn read_frame(&mut self) -> Result<(u8, Vec<u8>), String> {
        let mut b = [0u8; 2];
        self.sock.read_exact(&mut b).map_err(|e| format!("ws read: {e}"))?;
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
        self.sock.read_exact(&mut data).map_err(|e| format!("ws payload: {e}"))?;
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
                    let msg: Value = serde_json::from_slice(&data).map_err(|e| format!("cdp json: {e}"))?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_prints_token() {
        let t = Token::new("super-secret-value");
        assert_eq!(format!("{t:?}"), "Token(<redacted>)");
        assert!(!format!("{t:?}").contains("super-secret"));
    }

    #[test]
    fn explicit_beats_everything() {
        let t = resolve_token_local(Some("explicit"), "nonexistent-profile").unwrap();
        assert_eq!(t.expose(), "explicit");
    }

    #[test]
    fn stored_token_round_trips() {
        let dir = std::env::temp_dir().join(format!("dc-v2-auth-{}", std::process::id()));
        std::env::set_var("DC_V2_CONFIG_DIR", &dir);
        store_token("p1", "stored-token").unwrap();
        assert_eq!(stored_token("p1").as_deref(), Some("stored-token"));
        assert!(clear_token("p1"));
        assert!(stored_token("p1").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
