//! dc v2 — agent-first Discord toolkit. One catalogue drives CLI and MCP.

mod auth;
mod captcha;
mod catalogue;
mod config;
mod daemon;
mod discord;
mod mcp;
mod ops;
mod parity;
mod resolve;

use catalogue::{Effect, Kind, Operation};
use serde_json::{json, Map, Value};
use std::process::exit;

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.is_empty() || argv[0] == "help" || argv[0] == "--help" || argv[0] == "-h" {
        if argv.len() > 1 && argv[0] == "help" {
            print_op_help(&argv[1]);
        } else {
            print_help();
        }
        return;
    }
    let cmd = argv[0].as_str();
    let rest = &argv[1..];
    let (profile, port, token, mut args, positionals) = match parse_common(rest) {
        Ok(v) => v,
        Err(e) => fail(&e, 2),
    };
    match cmd {
        "setup" => {
            if let Some(p) = positionals.first() {
                args.insert("token".into(), json!(p));
            }
            setup(&profile, token.as_deref(), &args)
        }
        "logout" => {
            let removed = auth::clear_token(&profile);
            print_json(&json!({"ok": true, "removed": removed, "profile": profile}));
        }
        "serve" => {
            if let Err(e) = daemon::serve(&profile, port) {
                fail(&e, 1);
            }
        }
        "stop" => {
            let stopped = daemon::stop(&profile, port);
            print_json(&json!({"ok": true, "stopped": stopped}));
        }
        "mcp" => mcp::run(&profile, port),
        "approve" => {
            let Some(t) = positionals.first().map(String::as_str) else {
                fail("usage: dc approve <token>", 2);
            };
            let req = json!({"op": "approve", "args": {"token": t}, "profile": profile});
            match call_daemon(&profile, port, &req) {
                Ok(v) => print_json(&v),
                Err(e) => fail(&e, 1),
            }
        }
        op => {
            let Some(def) = catalogue::find(op) else {
                fail(&format!("unknown operation `{op}`; run `dc help`"), 2);
            };
            let mut req_args = args.clone();
            // Positional arguments fill parameters in declaration order.
            for (value, param) in positionals.iter().zip(def.params.iter()) {
                if !req_args.contains_key(param.name) {
                    let v = if value == "true" {
                        json!(true)
                    } else if value == "false" {
                        json!(false)
                    } else if let Ok(n) = value.parse::<i64>() {
                        json!(n)
                    } else {
                        json!(value)
                    };
                    req_args.insert(param.name.to_string(), v);
                }
            }
            let req = json!({"op": op, "args": req_args, "profile": profile, "token": token});
            match call_daemon(&profile, port, &req) {
                Ok(v) => {
                    print_json(&v);
                    if v.get("ok").and_then(Value::as_bool) == Some(false) {
                        exit(1);
                    }
                }
                Err(e) => fail(&e, 1),
            }
        }
    }
}

type Parsed = (String, u16, Option<String>, Map<String, Value>, Vec<String>);

fn parse_common(rest: &[String]) -> Result<Parsed, String> {
    let mut profile = config::DEFAULT_PROFILE.to_string();
    let mut port: Option<u16> = None;
    let mut token: Option<String> = None;
    let mut args = Map::new();
    let mut positionals: Vec<String> = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        let a = &rest[i];
        if let Some(flag) = a.strip_prefix("--") {
            let (key, inline) = match flag.split_once('=') {
                Some((k, v)) => (k, Some(v.to_string())),
                None => (flag, None),
            };
            let value = if let Some(v) = inline {
                Some(v)
            } else if i + 1 < rest.len() && !rest[i + 1].starts_with("--") {
                i += 1;
                Some(rest[i].clone())
            } else {
                None
            };
            match key {
                "profile" => profile = value.ok_or("--profile needs a value")?,
                "port" => port = Some(value.ok_or("--port needs a value")?.parse().map_err(|_| "--port must be a number")?),
                "token" => token = Some(value.ok_or("--token needs a value")?),
                "json" => {}
                _ => {
                    let v = match value {
                        Some(v) => {
                            if v == "true" {
                                json!(true)
                            } else if v == "false" {
                                json!(false)
                            } else if let Ok(n) = v.parse::<i64>() {
                                json!(n)
                            } else {
                                json!(v)
                            }
                        }
                        None => json!(true),
                    };
                    args.insert(key.to_string(), v);
                }
            }
        } else {
            positionals.push(a.clone());
        }
        i += 1;
    }
    let cfg = config::Config::load(&profile);
    Ok((profile, port.unwrap_or(cfg.port), token, args, positionals))
}

fn call_daemon(profile: &str, port: u16, req: &Value) -> Result<Value, String> {
    let mut req = req.clone();
    req["secret"] = json!(daemon::secret(profile));
    let req = &req;
    match daemon::request(port, req) {
        Ok(v) => Ok(v),
        Err(e) if e.contains("unreachable") => {
            daemon::spawn(profile, port)?;
            daemon::request(port, req)
        }
        Err(e) => Err(e),
    }
}

fn setup(profile: &str, token: Option<&str>, args: &Map<String, Value>) {
    let token = token
        .map(str::to_string)
        .or_else(|| args.get("token").and_then(Value::as_str).map(str::to_string))
        .or_else(|| std::env::var("DISCORD_TOKEN").ok())
        .or_else(|| auth::resolve_token_local(None, profile).map(|t| t.expose().to_string()));
    let Some(token) = token.filter(|t| !t.is_empty()) else {
        fail("no token: pass --token <token> or set DISCORD_TOKEN", 2);
    };
    if let Err(e) = auth::store_token(profile, &token) {
        fail(&e, 1);
    }
    let d = discord::Discord::new(auth::Token::new(token));
    match d.request("GET", "/users/@me", None) {
        Ok(me) => print_json(&json!({
            "ok": true,
            "profile": profile,
            "stored": true,
            "identity": {
                "id": me.get("id"),
                "username": me.get("username"),
                "global_name": me.get("global_name"),
            }
        })),
        Err(e) => {
            print_json(&e.to_json());
            exit(1);
        }
    }
}

fn print_json(v: &Value) {
    println!("{}", serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string()));
}

fn fail(msg: &str, code: i32) -> ! {
    print_json(&json!({"ok": false, "error": {"code": "cli", "message": msg}}));
    exit(code);
}

fn print_help() {
    println!("dc v{} — Discord toolkit for agents (personal account token)", env!("CARGO_PKG_VERSION"));
    println!("usage: dc <operation> [--param value ...] [--profile P] [--port N]");
    println!("       dc setup --token <token> | dc logout | dc doctor | dc approve <token>");
    println!("       dc serve | dc stop | dc mcp | dc help [operation]");
    println!();
    let mut last = "";
    for op in catalogue::all() {
        let g = op.group.as_str();
        if g != last {
            println!("[{}]", g);
            last = g;
        }
        println!("  {:<16} {:<11} {}", op.name, op.effect.as_str(), op.summary);
    }
}

fn print_op_help(name: &str) {
    let Some(op) = catalogue::find(name) else {
        fail(&format!("unknown operation `{name}`"), 2);
    };
    print_op(op);
}

fn print_op(op: &Operation) {
    println!("dc {} — {}", op.name, op.summary);
    println!("effect: {}", op.effect.as_str());
    if op.params.is_empty() {
        println!("no arguments");
        return;
    }
    println!("arguments:");
    for p in op.params {
        let ty = match p.kind {
            Kind::Str => "string",
            Kind::Int => "integer",
            Kind::Bool => "boolean",
        };
        println!(
            "  --{:<22} {:<8} {}{}",
            p.name,
            ty,
            if p.required { "required  " } else { "optional  " },
            p.desc
        );
    }
    if op.effect != Effect::Read {
        println!();
        println!("writes preview by default; pass --execute --confirm <token> to perform.");
        if op.effect == Effect::Destructive {
            println!("destructive writes may need `dc approve <token>` from the operator.");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_flags_and_positionals() {
        let rest: Vec<String> = ["--channel", "general", "--limit=5", "--execute", "--profile", "work"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let (profile, _port, _token, args, positionals) = parse_common(&rest).unwrap();
        assert_eq!(profile, "work");
        assert_eq!(args["channel"], "general");
        assert_eq!(args["limit"], 5);
        assert_eq!(args["execute"], true);
        assert!(positionals.is_empty());
    }

    #[test]
    fn positionals_are_collected() {
        let rest: Vec<String> = vec!["random".to_string(), "hello".to_string()];
        let (_p, _port, _tok, args, positionals) = parse_common(&rest).unwrap();
        assert!(args.is_empty());
        assert_eq!(positionals, vec!["random", "hello"]);
    }
}
