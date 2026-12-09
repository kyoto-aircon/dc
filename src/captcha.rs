// Interactive hCaptcha relay for challenged user-account writes.
//
// When Discord answers a write with a captcha (400 + `captcha_key`), `solve`
// serves a one-shot page on 127.0.0.1 at a random path, opens it in the default
// browser and waits for the human to tick the box. The page loads hCaptcha with
// `host=discord.com` (the hostname the challenge was issued for), passes the
// enterprise `rqdata`, and posts the token back. The caller retries the request
// with `X-Captcha-Key` / `X-Captcha-Rqtoken` / `X-Captcha-Session-Id`.
//
// Nothing is solved automatically: a person always completes the challenge.
// Set DC_CAPTCHA=off to disable and get the plain "captcha required" error.

use serde_json::Value;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

/// How long the page waits for the human before giving up.
pub const WAIT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, PartialEq)]
pub struct Challenge {
    pub sitekey: String,
    pub rqdata: Option<String>,
    pub rqtoken: Option<String>,
    pub session_id: Option<String>,
    pub invisible: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Solution {
    pub key: String,
    /// the solving browser's user agent; Discord checks the retry against it
    pub ua: Option<String>,
    pub rqtoken: Option<String>,
    pub session_id: Option<String>,
}

impl Solution {
    /// Headers Discord expects on the retried request.
    pub fn headers(&self) -> Vec<(&'static str, String)> {
        let mut h = vec![("X-Captcha-Key", self.key.clone())];
        if let Some(ua) = &self.ua {
            h.push(("User-Agent", ua.clone()));
        }
        if let Some(t) = &self.rqtoken {
            h.push(("X-Captcha-Rqtoken", t.clone()));
        }
        if let Some(s) = &self.session_id {
            h.push(("X-Captcha-Session-Id", s.clone()));
        }
        h
    }
}

pub fn enabled() -> bool {
    !matches!(
        std::env::var("DC_CAPTCHA").ok().as_deref(),
        Some("off") | Some("0") | Some("false")
    )
}

/// Pull an hCaptcha challenge out of a 400 body; None for anything else.
pub fn parse(body: &str) -> Option<Challenge> {
    let v: Value = serde_json::from_str(body).ok()?;
    let s = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .filter(|x| !x.is_empty())
            .map(str::to_string)
    };
    let service = s("captcha_service").unwrap_or_else(|| "hcaptcha".into());
    if service != "hcaptcha" {
        return None;
    }
    Some(Challenge {
        sitekey: s("captcha_sitekey")?,
        rqdata: s("captcha_rqdata"),
        rqtoken: s("captcha_rqtoken"),
        session_id: s("captcha_session_id"),
        invisible: v
            .get("should_serve_invisible")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

/// JSON-encode for safe embedding inside a <script> block.
fn js_str(s: &str) -> String {
    serde_json::to_string(s)
        .unwrap_or_else(|_| "\"\"".into())
        .replace('<', "\\u003c")
}

pub fn page(c: &Challenge, done_path: &str) -> String {
    let rq = c
        .rqdata
        .as_deref()
        .map(js_str)
        .unwrap_or_else(|| "null".into());
    format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><title>dc · captcha</title>
<style>html,body{{margin:0;height:100%;background:#1e1f22;color:#dbdee1;font:14px system-ui,sans-serif}}
body{{display:grid;place-items:center}}#s{{text-align:center;margin-top:12px;opacity:.8}}</style></head>
<body><div><div id="c"></div><div id="s">dc needs one tick to finish</div></div>
<script>
var SK={sk},RQ={rq},INV={inv};
function done(t){{fetch({dp},{{method:'POST',body:JSON.stringify({{t:t,ua:navigator.userAgent}})}}).then(function(){{
  document.getElementById('s').textContent='done, closing';setTimeout(function(){{window.close()}},400);}});}}
function dcInit(){{
  var id=hcaptcha.render('c',{{sitekey:SK,theme:'dark',size:INV?'invisible':'normal',callback:done}});
  if(RQ)hcaptcha.setData(id,{{rqdata:RQ}});
  if(INV)hcaptcha.execute(id);
}}
</script>
<script src="https://js.hcaptcha.com/1/api.js?render=explicit&onload=dcInit&host=discord.com&sentry=false" async defer></script>
</body></html>"#,
        sk = js_str(&c.sitekey),
        rq = rq,
        inv = c.invisible,
        dp = js_str(done_path),
    )
}

fn random_hex() -> String {
    let mut x = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
        ^ (std::process::id() as u64).rotate_left(32);
    let mut out = String::new();
    for _ in 0..4 {
        // xorshift64*
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        out.push_str(&format!("{:016x}", x.wrapping_mul(0x2545F4914F6CDD1D)));
    }
    out
}

/// A Chromium-family browser, so the token is minted with a UA close to dc's own
/// and privacy forks (LibreWolf, resistFingerprinting) don't stall the widget.
fn chromium() -> Option<String> {
    if let Ok(b) = std::env::var("DC_BROWSER") {
        if !b.is_empty() {
            return Some(b);
        }
    }
    let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
    [
        format!(r"{local}\imput\Helium\Application\chrome.exe"),
        r"C:\Program Files\Google\Chrome\Application\chrome.exe".to_string(),
        format!(r"{local}\Google\Chrome\Application\chrome.exe"),
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe".to_string(),
    ]
    .into_iter()
    .find(|p| std::path::Path::new(p).exists())
}

fn open_browser(url: &str) {
    // small app window: no tabs, no address bar, gone after the tick
    if let Some(bin) = chromium() {
        if std::process::Command::new(bin)
            .args([&format!("--app={url}"), "--window-size=420,620"])
            .spawn()
            .is_ok()
        {
            return;
        }
    }
    #[cfg(windows)]
    let r = std::process::Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", url])
        .spawn();
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("open").arg(url).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let r = std::process::Command::new("xdg-open").arg(url).spawn();
    let _ = r;
}

fn respond(s: &mut TcpStream, status: &str, ctype: &str, body: &str) {
    let _ = write!(
        s,
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

/// Read one HTTP request: (method, path, body).
fn read_request(s: &mut TcpStream) -> Option<(String, String, String)> {
    s.set_read_timeout(Some(Duration::from_secs(5))).ok();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        let n = s.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if buf.len() > 64 * 1024 {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut first = head.lines().next()?.split_whitespace();
    let method = first.next()?.to_string();
    let path = first.next()?.to_string();
    let len = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0)
        .min(64 * 1024);
    let mut body = buf[head_end..].to_vec();
    while body.len() < len {
        let n = s.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    Some((method, path, String::from_utf8_lossy(&body).to_string()))
}

/// The page posts `{"t": token, "ua": userAgent}`; a bare token is accepted too.
fn parse_done(body: &str) -> (String, Option<String>) {
    match serde_json::from_str::<Value>(body.trim()) {
        Ok(v) if v.is_object() => (
            v.get("t").and_then(Value::as_str).unwrap_or("").to_string(),
            v.get("ua")
                .and_then(Value::as_str)
                .filter(|u| !u.is_empty())
                .map(str::to_string),
        ),
        _ => (body.trim().to_string(), None),
    }
}

/// Discord's reason when it re-challenges a retried request, e.g. `invalid-response`.
pub fn rejection_reason(body: &str) -> Option<String> {
    let v: Value = serde_json::from_str(body).ok()?;
    let keys: Vec<&str> = v
        .get("captcha_key")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    (!keys.is_empty()).then(|| keys.join(", "))
}

/// Show the challenge to the human and wait for the token.
pub fn solve(c: &Challenge) -> Result<Solution, String> {
    let listener =
        TcpListener::bind("127.0.0.1:0").map_err(|e| format!("captcha listener: {e}"))?;
    listener.set_nonblocking(true).ok();
    let port = listener
        .local_addr()
        .map_err(|e| format!("captcha listener: {e}"))?
        .port();
    let secret = random_hex();
    let page_path = format!("/{secret}");
    let done_path = format!("/{secret}/done");
    let html = page(c, &done_path);
    open_browser(&format!("http://127.0.0.1:{port}{page_path}"));

    let deadline = Instant::now() + WAIT;
    while Instant::now() < deadline {
        let mut s = match listener.accept() {
            Ok((s, _)) => s,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            Err(e) => return Err(format!("captcha listener: {e}")),
        };
        s.set_nonblocking(false).ok();
        let Some((method, path, body)) = read_request(&mut s) else {
            continue;
        };
        if method == "GET" && path == page_path {
            respond(&mut s, "200 OK", "text/html; charset=utf-8", &html);
        } else if method == "POST" && path == done_path && !body.trim().is_empty() {
            respond(&mut s, "200 OK", "text/plain", "ok");
            let (key, ua) = parse_done(&body);
            if key.is_empty() {
                continue;
            }
            return Ok(Solution {
                key,
                ua,
                rqtoken: c.rqtoken.clone(),
                session_id: c.session_id.clone(),
            });
        } else {
            respond(&mut s, "404 Not Found", "text/plain", "");
        }
    }
    Err("captcha not completed within 120s".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_enterprise_challenge() {
        let b = json!({"captcha_key":["captcha-required"],"captcha_sitekey":"sk","captcha_service":"hcaptcha",
            "captcha_rqdata":"rd","captcha_rqtoken":"rt","captcha_session_id":"sid","should_serve_invisible":true})
        .to_string();
        let c = parse(&b).unwrap();
        assert_eq!(c.sitekey, "sk");
        assert_eq!(c.rqdata.as_deref(), Some("rd"));
        assert!(c.invisible);
    }

    #[test]
    fn no_sitekey_or_other_service_is_not_solvable() {
        assert!(parse(&json!({"captcha_key":["x"]}).to_string()).is_none());
        assert!(
            parse(&json!({"captcha_sitekey":"s","captcha_service":"recaptcha"}).to_string())
                .is_none()
        );
        assert!(parse("not json").is_none());
    }

    #[test]
    fn headers_include_only_present_fields() {
        let s = Solution {
            key: "k".into(),
            ua: None,
            rqtoken: None,
            session_id: Some("sid".into()),
        };
        let h = s.headers();
        assert_eq!(
            h,
            vec![
                ("X-Captcha-Key", "k".into()),
                ("X-Captcha-Session-Id", "sid".into())
            ]
        );
    }

    #[test]
    fn page_escapes_script_breakout() {
        let c = Challenge {
            sitekey: "</script><b>".into(),
            rqdata: None,
            rqtoken: None,
            session_id: None,
            invisible: false,
        };
        let p = page(&c, "/x/done");
        assert!(!p.contains("</script><b>"));
    }

    #[test]
    fn done_body_carries_token_and_ua() {
        assert_eq!(
            parse_done(r#"{"t":"tok","ua":"Mozilla/5.0 X"}"#),
            ("tok".into(), Some("Mozilla/5.0 X".into()))
        );
        assert_eq!(parse_done("tok"), ("tok".into(), None));
        let s = Solution {
            key: "k".into(),
            ua: Some("U".into()),
            rqtoken: None,
            session_id: None,
        };
        assert!(s.headers().contains(&("User-Agent", "U".into())));
    }

    #[test]
    fn rejection_reason_lists_captcha_errors() {
        assert_eq!(
            rejection_reason(r#"{"captcha_key":["invalid-response"]}"#).as_deref(),
            Some("invalid-response")
        );
        assert_eq!(rejection_reason(r#"{"captcha_key":[]}"#), None);
    }
}
