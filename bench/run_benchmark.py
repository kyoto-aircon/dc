#!/usr/bin/env python3
"""Cold-start benchmark: drive `dc mcp` with no dc instructions, check outcomes."""
import json
import os
import subprocess
import sys
import tempfile
import time
import urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DC = os.path.join(ROOT, "target", "debug", "dc.exe" if os.name == "nt" else "dc")
HTTP = int(os.environ.get("BENCH_HTTP", "18080"))
GW = int(os.environ.get("BENCH_GW", "18081"))
PORT = int(os.environ.get("BENCH_PORT", "18791"))


class Mcp:
    def __init__(self, env):
        self.p = subprocess.Popen(
            [DC, "mcp", "--profile", "bench", "--port", str(PORT)],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            text=True, env=env,
        )
        self.id = 0
        self.call("initialize", {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "bench", "version": "1"}})
        self.send({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def send(self, obj):
        self.p.stdin.write(json.dumps(obj) + "\n")
        self.p.stdin.flush()

    def call(self, method, params):
        self.id += 1
        self.send({"jsonrpc": "2.0", "id": self.id, "method": method, "params": params})
        while True:
            line = self.p.stdout.readline()
            if not line:
                raise RuntimeError("mcp closed: " + self.p.stderr.read())
            try:
                msg = json.loads(line)
            except Exception:
                continue
            if msg.get("id") == self.id:
                return msg

    def tool(self, name, args):
        r = self.call("tools/call", {"name": name, "arguments": args})
        if "error" in r:
            return {"error": r["error"]}
        result = r.get("result", {})
        text = "".join(c.get("text", "") for c in result.get("content", []))
        try:
            return json.loads(text)
        except Exception:
            return {"raw": text, "is_error": result.get("isError", False)}

    def close(self):
        try:
            self.p.stdin.close()
            self.p.terminate()
        except Exception:
            pass


def writes():
    # read mock state via a debug endpoint is not exposed; use the module directly
    return None


def run_task(name, env, fn):
    try:
        urllib.request.urlopen(urllib.request.Request(f"http://127.0.0.1:{HTTP}/__reset", method="POST"), timeout=5).read()
    except Exception:
        pass
    m = Mcp(env)
    try:
        return fn(m)
    finally:
        m.close()


def main():
    tmp = tempfile.mkdtemp(prefix="dc-bench-")
    env = dict(os.environ)
    env.update({
        "DC_V2_CONFIG_DIR": tmp,
        "DC_API_BASE": f"http://127.0.0.1:{HTTP}/api/v9",
        "DC_GATEWAY_URL": f"ws://127.0.0.1:{GW}/",
        "DISCORD_TOKEN": "bench-token",
        "DC_CAPTCHA": "off",
    })

    def t_me(m):
        r = m.tool("discord_me", {})
        return r.get("actor", {}).get("id") == "u1", r

    def t_guilds(m):
        r = m.tool("discord_guilds", {})
        return any(g.get("name") == "Test Guild" for g in r.get("data", [])), r

    def t_ambiguous(m):
        r = m.tool("discord_read", {"channel": "general"})
        s = json.dumps(r)
        return "ambiguous_target" in s and "c1" in s and "c3" in s, r

    def t_read(m):
        r = m.tool("discord_read", {"channel": "random"})
        return any(x.get("content") == "random chatter" for x in r.get("data", [])), r

    def t_send_preview(m):
        r = m.tool("discord_send", {"channel": "random", "text": "preview only"})
        return r.get("preview") is True and "confirm" in r, r

    def t_send_execute(m):
        p = m.tool("discord_send", {"channel": "random", "text": "bench sent"})
        r = m.tool("discord_send", {"channel": "random", "text": "bench sent", "execute": True, "confirm": p.get("confirm")})
        return r.get("executed") is True and r.get("data", {}).get("content") == "bench sent", r

    def t_reply(m):
        p = m.tool("discord_reply", {"channel": "random", "message": "200", "text": "a reply"})
        r = m.tool("discord_reply", {"channel": "random", "message": "200", "text": "a reply", "execute": True, "confirm": p.get("confirm")})
        return r.get("executed") is True and r.get("data", {}).get("reply_to", {}).get("message_id") == "200", r

    def t_delete(m):
        p = m.tool("discord_delete", {"channel": "random", "message": "200"})
        a = m.tool("discord_delete", {"channel": "random", "message": "200", "execute": True, "confirm": p.get("confirm")})
        if a.get("approval_required") != p.get("confirm"):
            return False, a
        subprocess.run([DC, "approve", p["confirm"], "--profile", "bench", "--port", str(PORT)], env=env, capture_output=True, text=True)
        r = m.tool("discord_delete", {"channel": "random", "message": "200", "execute": True, "confirm": p.get("confirm")})
        return r.get("executed") is True, r

    def t_alias(m):
        m.tool("discord_alias_set", {"kind": "channel", "name": "chat", "id": "c2"})
        r = m.tool("discord_read", {"channel": "chat"})
        return len(r.get("data", [])) > 0 and r.get("target", {}).get("id") == "c2", r

    def t_dm_open(m):
        p = m.tool("discord_dm_open", {"user": "bob"})
        r = m.tool("discord_dm_open", {"user": "bob", "execute": True, "confirm": p.get("confirm")})
        return r.get("executed") is True and r.get("data", {}).get("id") == "dm2", r

    def t_watch(m):
        r = m.tool("discord_watch", {"channel": "random", "since": "0", "timeout": 6})
        msgs = r.get("data", {}).get("messages", [])
        return any(x.get("content") == "live event" for x in msgs), r

    tasks = [
        ("me", t_me), ("guilds", t_guilds), ("ambiguous", t_ambiguous), ("read", t_read),
        ("send_preview", t_send_preview), ("send_execute", t_send_execute), ("reply", t_reply),
        ("delete_approval", t_delete), ("alias", t_alias), ("dm_open", t_dm_open), ("watch", t_watch),
    ]
    passed = 0
    total = 0
    for name, fn in tasks:
        for i in range(3):
            total += 1
            try:
                ok, detail = run_task(name, env, fn)
            except Exception as e:
                ok, detail = False, {"exception": str(e)}
            if ok:
                passed += 1
            else:
                print(f"FAIL {name} run {i+1}: {json.dumps(detail)[:500]}", flush=True)
    print(json.dumps({"passed": passed, "total": total, "threshold": 27}))
    sys.exit(0 if passed >= 27 else 1)


if __name__ == "__main__":
    main()
