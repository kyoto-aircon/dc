//! Discord REST client for a personal account token.

use crate::auth::Token;
use crate::captcha;
use crate::parity::{self, Limiter, RetryAction};
use serde_json::{json, Value};
use std::time::Duration;

pub const API: &str = "https://discord.com/api/v9";
pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/157.0.0.0 Safari/537.36";

#[derive(Debug, Clone, PartialEq)]
pub struct DcError {
    pub code: String,
    pub message: String,
    pub status: Option<u16>,
    pub retry_after: Option<f64>,
}

impl DcError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        DcError { code: code.into(), message: message.into(), status: None, retry_after: None }
    }
    pub fn status(code: &str, status: u16, message: impl Into<String>) -> Self {
        DcError { code: code.into(), message: message.into(), status: Some(status), retry_after: None }
    }
    pub fn to_json(&self) -> Value {
        json!({
            "ok": false,
            "error": { "code": self.code, "message": self.message, "status": self.status, "retry_after": self.retry_after }
        })
    }
}

impl std::fmt::Display for DcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

pub struct Discord {
    agent: ureq::Agent,
    lim: Limiter,
    token: Token,
    base: String,
}

impl Discord {
    pub fn new(token: Token) -> Discord {
        let base = std::env::var("DC_API_BASE")
            .ok()
            .filter(|b| is_loopback_url(b))
            .unwrap_or_else(|| API.to_string());
        Discord {
            agent: ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(10))
                .timeout_read(Duration::from_secs(30))
                .user_agent(UA)
                .build(),
            lim: Limiter::new(),
            token,
            base,
        }
    }

    pub fn token(&self) -> &Token {
        &self.token
    }

    pub fn request(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value, DcError> {
        self.request_raw(method, path, body, None)
    }

    /// POST raw bytes with a content type (multipart uploads).
    pub fn request_bytes(
        &self,
        method: &str,
        path: &str,
        content_type: &str,
        bytes: &[u8],
    ) -> Result<Value, DcError> {
        self.request_raw(method, path, None, Some((content_type, bytes)))
    }

    fn request_raw(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        raw: Option<(&str, &[u8])>,
    ) -> Result<Value, DcError> {
        let route = parity::bucket_key(method, path);
        let lock = self.lim.serialization_lock(&route);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut attempt: u8 = 0;
        let mut solved: Option<captcha::Solution> = None;
        let mut prompts: u8 = 0;
        const MAX_ATTEMPTS: u8 = 5;
        loop {
            attempt += 1;
            self.lim.wait_global();
            if let Some(wait) = self.lim.check_window(&route) {
                std::thread::sleep(wait);
            }
            let mut req = self
                .agent
                .request(method, &format!("{}{}", self.base, path))
                .set("Authorization", self.token.expose())
                .set("Accept", "application/json");
            if let Some(sol) = &solved {
                for (k, v) in sol.headers() {
                    req = req.set(k, &v);
                }
            }
            let resp = match (&body, raw) {
                (_, Some((ct, bytes))) => req.set("Content-Type", ct).send_bytes(bytes),
                (Some(v), None) => req.set("Content-Type", "application/json").send_json(v.clone()),
                (None, None) => req.call(),
            };
            match resp {
                Ok(r) => {
                    let status = r.status();
                    let headers = collect_headers(&r);
                    let text = r.into_string().map_err(|e| DcError::new("network", format!("body: {e}")))?;
                    self.lim.observe(&route, &headers, status, "");
                    if text.is_empty() {
                        return Ok(Value::Null);
                    }
                    return serde_json::from_str(&text)
                        .map_err(|e| DcError::new("bad_response", format!("json: {e}")));
                }
                Err(ureq::Error::Status(code, r)) => {
                    let headers = collect_headers(&r);
                    let text = r.into_string().unwrap_or_default();
                    self.lim.observe(&route, &headers, code, &text);
                    match parity::decide(code, &headers, &text, attempt, MAX_ATTEMPTS) {
                        RetryAction::Wait(d) => {
                            std::thread::sleep(d + Duration::from_millis(50));
                            continue;
                        }
                        RetryAction::Fail => {
                            if code == 429 {
                                let ra = parity::retry_after_duration(
                                    parity::header_get(&headers, "retry-after"),
                                    &text,
                                )
                                .map(|d| d.as_secs_f64());
                                return Err(DcError {
                                    code: "rate_limited".into(),
                                    message: "rate limited — gave up".into(),
                                    status: Some(429),
                                    retry_after: ra,
                                });
                            }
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
                                            Err(e) => {
                                                return Err(DcError::status(
                                                    "captcha_required",
                                                    code,
                                                    format!("{msg} ({e})"),
                                                ))
                                            }
                                        }
                                    }
                                }
                                return Err(DcError::status("captcha_required", code, msg));
                            }
                            if code == 401 {
                                return Err(DcError::status(
                                    "auth_rejected",
                                    401,
                                    "token invalid or expired — run `dc setup` or check DISCORD_TOKEN",
                                ));
                            }
                            let code_name = match code {
                                403 => "forbidden",
                                404 => "not_found",
                                400 => "bad_request",
                                _ => "http_error",
                            };
                            return Err(DcError::status(
                                code_name,
                                code,
                                format!("http {code} on {method} {path}: {}", truncate(&text, 300)),
                            ));
                        }
                    }
                }
                Err(e) => {
                    if method != "GET" {
                        return Err(DcError::new(
                            "unknown_outcome",
                            format!("network error during {method} {path}; the write may or may not have landed: {e}"),
                        ));
                    }
                    if attempt >= 3 {
                        return Err(DcError::new("network", format!("network: {e}")));
                    }
                    std::thread::sleep(Duration::from_millis(700));
                }
            }
        }
    }
}

fn collect_headers(r: &ureq::Response) -> Vec<(String, String)> {
    r.headers_names()
        .iter()
        .filter_map(|n| r.header(n).map(|v| (n.clone(), v.to_string())))
        .collect()
}

fn captcha_blocked(code: u16, method: &str, path: &str, body: &str) -> Option<String> {
    let v = serde_json::from_str::<Value>(body).ok()?;
    v.as_object()?;
    let non_empty = |k: &str| v.get(k).and_then(Value::as_str).map(|s| !s.is_empty()).unwrap_or(false);
    let keyed = v.get("captcha_key").and_then(Value::as_array).map(|a| !a.is_empty()).unwrap_or(false);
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
    if !(keyed || nested || non_empty("captcha_sitekey") || non_empty("captcha_service")) {
        return None;
    }
    Some(format!(
        "captcha required ({code} on {method} {path}) — complete the challenge in the browser page, then retry"
    ))
}

/// Only loopback overrides are honoured so the token cannot be sent to another host.
pub fn is_loopback_url(url: &str) -> bool {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .or_else(|| url.strip_prefix("ws://"))
        .or_else(|| url.strip_prefix("wss://"));
    let Some(rest) = rest else { return false };
    let host = rest.split('/').next().unwrap_or("").split(':').next().unwrap_or("");
    matches!(host, "127.0.0.1" | "localhost" | "[::1]" | "::1")
}

pub fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        s.chars().take(n).collect::<String>() + "…"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_json_has_code_and_no_token() {
        let e = DcError::status("auth_rejected", 401, "token invalid");
        let j = e.to_json();
        assert_eq!(j["error"]["code"], "auth_rejected");
        assert_eq!(j["ok"], false);
    }

    #[test]
    fn captcha_body_is_detected() {
        let body = r#"{"captcha_key":["x"],"captcha_sitekey":"abc","captcha_service":"hcaptcha"}"#;
        assert!(captcha_blocked(400, "POST", "/x", body).is_some());
        assert!(captcha_blocked(400, "POST", "/x", r#"{"message":"bad"}"#).is_none());
    }
}
