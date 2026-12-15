//! Rate-limit decision logic and per-route limiter (reused from dc v1).

use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub fn bucket_key(method: &str, path: &str) -> String {
    let base = path.split('?').next().unwrap_or(path);
    format!("{} {}", method.to_ascii_uppercase(), base)
}

pub fn header_get<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

pub struct RateInfo {
    pub bucket: Option<String>,
    pub remaining: Option<u32>,
    pub reset_after: Option<Duration>,
    pub reset_epoch: Option<f64>,
    pub global: bool,
}

pub fn rate_headers(headers: &[(String, String)]) -> RateInfo {
    RateInfo {
        bucket: header_get(headers, "x-ratelimit-bucket").map(str::to_string),
        remaining: header_get(headers, "x-ratelimit-remaining").and_then(|v| v.parse().ok()),
        reset_after: header_get(headers, "x-ratelimit-reset-after")
            .and_then(|v| v.parse::<f64>().ok())
            .map(|s| Duration::from_secs_f64(s.max(0.0))),
        reset_epoch: header_get(headers, "x-ratelimit-reset").and_then(|v| v.parse::<f64>().ok()),
        global: header_get(headers, "x-ratelimit-global")
            .map(|v| v.eq_ignore_ascii_case("true"))
            .unwrap_or(false),
    }
}

pub fn retry_after_duration(header: Option<&str>, body: &str) -> Option<Duration> {
    let mut best: Option<Duration> = None;
    if let Some(h) = header.and_then(|h| h.trim().parse::<f64>().ok()) {
        let d = Duration::from_secs_f64(h.max(0.0));
        if d > best.unwrap_or(Duration::ZERO) {
            best = Some(d);
        }
    }
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        if let Some(ra) = v.get("retry_after").and_then(Value::as_f64) {
            let d = if ra > 86_400.0 {
                Duration::from_millis(ra.max(0.0) as u64)
            } else {
                Duration::from_secs_f64(ra.max(0.0))
            };
            if d > best.unwrap_or(Duration::ZERO) {
                best = Some(d);
            }
        }
        if let Some(ms) = v.get("retry_after_ms").and_then(Value::as_f64) {
            let d = Duration::from_millis(ms.max(0.0) as u64);
            if d > best.unwrap_or(Duration::ZERO) {
                best = Some(d);
            }
        }
    }
    best
}

pub fn is_global_ratelimit(headers: &[(String, String)], body: &str) -> bool {
    if rate_headers(headers).global {
        return true;
    }
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("global").and_then(Value::as_bool))
        .unwrap_or(false)
}

pub const MAX_RETRY_WAIT: Duration = Duration::from_secs(60);

pub enum RetryAction {
    Wait(Duration),
    Fail,
}

pub fn decide(
    status: u16,
    headers: &[(String, String)],
    body: &str,
    attempt: u8,
    max_attempts: u8,
) -> RetryAction {
    match status {
        429 => {
            if attempt >= max_attempts {
                RetryAction::Fail
            } else {
                let d = retry_after_duration(header_get(headers, "retry-after"), body)
                    .unwrap_or(Duration::from_secs(1));
                RetryAction::Wait(d.min(MAX_RETRY_WAIT))
            }
        }
        500..=599 => {
            if attempt >= max_attempts {
                RetryAction::Fail
            } else {
                RetryAction::Wait(Duration::from_millis(700))
            }
        }
        _ => RetryAction::Fail,
    }
}

pub fn bucket_blocked(remaining: i64, reset_in: Option<Duration>) -> Option<Duration> {
    if remaining <= 0 {
        Some(reset_in.unwrap_or(Duration::ZERO))
    } else {
        None
    }
}

pub fn merge_reset_wait(
    reset_after: Option<Duration>,
    reset_epoch: Option<f64>,
    now_secs: f64,
) -> Option<Duration> {
    let mut wait = reset_after;
    if let Some(ep) = reset_epoch {
        if ep > now_secs {
            let ext = Duration::from_secs_f64(ep - now_secs).min(MAX_RETRY_WAIT);
            wait = Some(match wait {
                Some(w) if w >= ext => w,
                _ => ext,
            });
        }
    }
    wait
}

pub struct Limiter {
    state: Mutex<LimiterState>,
    locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    global_cvar: Condvar,
}

struct LimiterState {
    windows: HashMap<String, Window>,
    route_key: HashMap<String, String>,
    global_until: Option<Instant>,
}

#[derive(Clone, Copy)]
pub struct Window {
    pub remaining: i64,
    pub reset_at: Option<Instant>,
}

impl Default for Limiter {
    fn default() -> Self {
        Self::new()
    }
}

impl Limiter {
    pub fn new() -> Limiter {
        Limiter {
            state: Mutex::new(LimiterState {
                windows: HashMap::new(),
                route_key: HashMap::new(),
                global_until: None,
            }),
            locks: Mutex::new(HashMap::new()),
            global_cvar: Condvar::new(),
        }
    }

    fn key_for(&self, route: &str) -> String {
        self.state
            .lock()
            .map(|st| st.route_key.get(route).cloned().unwrap_or_else(|| route.to_string()))
            .unwrap_or_else(|_| route.to_string())
    }

    pub fn serialization_lock(&self, route: &str) -> Arc<Mutex<()>> {
        let key = self.key_for(route);
        self.locks
            .lock()
            .map(|mut m| m.entry(key).or_default().clone())
            .unwrap_or_else(|_| Arc::new(Mutex::new(())))
    }

    pub fn wait_global(&self) {
        let mut st = match self.state.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        while let Some(t) = st.global_until {
            let now = Instant::now();
            if t <= now {
                st.global_until = None;
                break;
            }
            let (g, _) = match self.global_cvar.wait_timeout(st, t - now) {
                Ok(x) => x,
                Err(e) => e.into_inner(),
            };
            st = g;
        }
    }

    pub fn check_window(&self, route: &str) -> Option<Duration> {
        let mut st = self.state.lock().ok()?;
        let key = st
            .route_key
            .get(route)
            .cloned()
            .unwrap_or_else(|| route.to_string());
        let now = Instant::now();
        let w = st
            .windows
            .entry(key)
            .or_insert(Window { remaining: 1, reset_at: None });
        let reset_in = w.reset_at.map(|t| t.saturating_duration_since(now));
        match bucket_blocked(w.remaining, reset_in) {
            Some(d) => {
                w.remaining = 1;
                Some(d)
            }
            None => {
                w.remaining -= 1;
                None
            }
        }
    }

    pub fn observe(&self, route: &str, headers: &[(String, String)], status: u16, body: &str) {
        let info = rate_headers(headers);
        let wait_429 = if status == 429 {
            retry_after_duration(header_get(headers, "retry-after"), body)
                .map(|d| d.min(MAX_RETRY_WAIT))
        } else {
            None
        };
        let global = status == 429 && is_global_ratelimit(headers, body);
        let mut st = match self.state.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        let mut key = st
            .route_key
            .get(route)
            .cloned()
            .unwrap_or_else(|| route.to_string());
        if let Some(b) = &info.bucket {
            if &key != b {
                st.route_key.insert(route.to_string(), b.clone());
                key = b.clone();
            }
        }
        let now = Instant::now();
        let w = st
            .windows
            .entry(key)
            .or_insert(Window { remaining: 1, reset_at: None });
        if let Some(rem) = info.remaining {
            w.remaining = rem as i64;
        }
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        if let Some(wait) = merge_reset_wait(info.reset_after, info.reset_epoch, now_secs) {
            w.reset_at = Some(now + wait);
        }
        if let Some(d) = wait_429 {
            w.remaining = 0;
            w.reset_at = Some(now + d);
        }
        if global {
            st.global_until = Some(now + wait_429.unwrap_or(Duration::from_secs(1)));
        }
        drop(st);
        if global {
            self.global_cvar.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_reads_header_and_body() {
        assert_eq!(
            retry_after_duration(Some("2"), ""),
            Some(Duration::from_secs(2))
        );
        assert_eq!(
            retry_after_duration(None, r#"{"retry_after":1.5}"#),
            Some(Duration::from_millis(1500))
        );
    }

    #[test]
    fn decide_waits_on_429_and_5xx() {
        assert!(matches!(decide(429, &[], r#"{"retry_after":1}"#, 1, 5), RetryAction::Wait(_)));
        assert!(matches!(decide(500, &[], "", 1, 5), RetryAction::Wait(_)));
        assert!(matches!(decide(404, &[], "", 1, 5), RetryAction::Fail));
    }

    #[test]
    fn bucket_key_drops_query() {
        assert_eq!(bucket_key("get", "/channels/1/messages?limit=5"), "GET /channels/1/messages");
    }
}