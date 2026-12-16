#!/usr/bin/env python3
"""Deterministic mock Discord REST + Gateway for the dc v2 cold-start benchmark."""
import json
import os
import socket
import struct
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlparse, parse_qs

STATE = {
    "writes": [],
    "deleted": [],
    "messages": {
        "c1": [
            {"id": "100", "author": {"id": "u2", "username": "alice"}, "content": "hello from alice", "timestamp": "2026-01-01T00:00:00Z"},
            {"id": "101", "author": {"id": "u1", "username": "me"}, "content": "hi alice", "timestamp": "2026-01-01T00:01:00Z"},
        ],
        "c2": [
            {"id": "200", "author": {"id": "u2", "username": "alice"}, "content": "random chatter", "timestamp": "2026-01-01T00:02:00Z"},
        ],
    },
    "next_id": 300,
}
LOCK = threading.Lock()

CHANNELS = [
    {"id": "c1", "name": "general", "type": 0},
    {"id": "c2", "name": "random", "type": 0},
    {"id": "c3", "name": "general", "type": 0},
]
GUILD = {"id": "g1", "name": "Test Guild"}
MEMBERS = [
    {"user": {"id": "u1", "username": "me", "global_name": "Me"}, "nick": None},
    {"user": {"id": "u2", "username": "alice", "global_name": "Alice"}, "nick": "Alice"},
    {"user": {"id": "u3", "username": "bob", "global_name": "Bob"}, "nick": "Bob"},
]
ROLES = [{"id": "r1", "name": "Mods"}, {"id": "r2", "name": "Members"}]


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def _send(self, code, body=None):
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("X-RateLimit-Remaining", "5")
        self.send_header("X-RateLimit-Reset-After", "0.1")
        self.end_headers()
        if body is not None:
            self.wfile.write(json.dumps(body).encode())

    def _body(self):
        n = int(self.headers.get("Content-Length", "0") or 0)
        if not n:
            return None
        raw = self.rfile.read(n)
        try:
            return json.loads(raw)
        except Exception:
            return raw

    def do_GET(self):
        u = urlparse(self.path)
        p = u.path
        q = parse_qs(u.query)
        if p == "/api/v9/users/@me":
            return self._send(200, {"id": "u1", "username": "me", "global_name": "Me"})
        if p == "/api/v9/users/@me/guilds":
            return self._send(200, [GUILD])
        if p == "/api/v9/users/@me/channels":
            return self._send(200, [{"id": "dm1", "recipients": [{"id": "u2", "username": "alice", "global_name": "Alice"}]}])
        if p == "/api/v9/guilds/g1":
            return self._send(200, GUILD)
        if p == "/api/v9/guilds/g1/channels":
            return self._send(200, CHANNELS)
        if p == "/api/v9/guilds/g1/members" or p == "/api/v9/guilds/g1/members/search":
            return self._send(200, MEMBERS)
        if p == "/api/v9/guilds/g1/roles":
            return self._send(200, ROLES)
        if p == "/api/v9/guilds/g1/audit-logs":
            return self._send(200, {"audit_log_entries": []})
        if p.startswith("/api/v9/channels/") and p.endswith("/messages"):
            cid = p.split("/")[4]
            return self._send(200, list(reversed(STATE["messages"].get(cid, []))))
        if p.startswith("/api/v9/channels/") and "/messages/" in p:
            cid = p.split("/")[4]
            mid = p.split("/")[6]
            for m in STATE["messages"].get(cid, []):
                if m["id"] == mid:
                    return self._send(200, m)
            return self._send(404, {"message": "Unknown Message"})
        if p.startswith("/api/v9/channels/") and p.endswith("/pins"):
            return self._send(200, [])
        if p.startswith("/api/v9/channels/") and p.endswith("/threads/active"):
            return self._send(200, {"threads": []})
        if p.startswith("/api/v9/channels/") and p.endswith("/invites"):
            return self._send(200, [])
        if p.startswith("/api/v9/channels/") and p.endswith("/webhooks"):
            return self._send(200, [])
        if p.startswith("/api/v9/guilds/g1/emojis"):
            return self._send(200, [])
        if p.startswith("/api/v9/guilds/g1/scheduled-events"):
            return self._send(200, [])
        if p.startswith("/api/v9/guilds/g1/bans"):
            return self._send(200, [])
        if p.startswith("/api/v9/channels/"):
            cid = p.split("/")[4]
            for c in CHANNELS:
                if c["id"] == cid:
                    return self._send(200, c)
            return self._send(404, {"message": "Unknown Channel"})
        return self._send(404, {"message": "Unknown route " + p})

    def do_POST(self):
        u = urlparse(self.path)
        p = u.path
        body = self._body()
        if p == "/api/v9/users/@me/channels":
            with LOCK:
                STATE["writes"].append({"method": "POST", "path": p, "body": body})
            return self._send(200, {"id": "dm2", "type": 1, "recipients": [{"id": "u3", "username": "bob", "global_name": "Bob"}]})
        if p == "/__reset":
            with LOCK:
                STATE["writes"] = []
                STATE["deleted"] = []
                STATE["messages"] = {
                    "c1": [
                        {"id": "100", "author": {"id": "u2", "username": "alice"}, "content": "hello from alice", "timestamp": "2026-01-01T00:00:00Z"},
                        {"id": "101", "author": {"id": "u1", "username": "me"}, "content": "hi alice", "timestamp": "2026-01-01T00:01:00Z"},
                    ],
                    "c2": [
                        {"id": "200", "author": {"id": "u2", "username": "alice"}, "content": "random chatter", "timestamp": "2026-01-01T00:02:00Z"},
                    ],
                }
                STATE["next_id"] = 300
            return self._send(200, {"ok": True})
        if p.startswith("/api/v9/channels/") and p.endswith("/messages"):
            cid = p.split("/")[4]
            with LOCK:
                mid = str(STATE["next_id"])
                STATE["next_id"] += 1
                msg = {"id": mid, "author": {"id": "u1", "username": "me"}, "content": (body or {}).get("content", ""), "timestamp": "2026-01-01T00:03:00Z"}
                if (body or {}).get("message_reference"):
                    msg["message_reference"] = body["message_reference"]
                STATE["messages"].setdefault(cid, []).append(msg)
                STATE["writes"].append({"method": "POST", "path": p, "body": body})
            return self._send(200, msg)
        if p.startswith("/api/v9/channels/") and p.endswith("/typing"):
            return self._send(204)
        if p.startswith("/api/v9/channels/") and p.endswith("/messages/bulk-delete"):
            return self._send(204)
        if p.startswith("/api/v9/channels/") and p.endswith("/threads"):
            return self._send(200, {"id": "t1", "name": (body or {}).get("name")})
        if p.startswith("/api/v9/channels/") and p.endswith("/invites"):
            return self._send(200, {"code": "inv1"})
        if p.startswith("/api/v9/channels/") and p.endswith("/webhooks"):
            return self._send(200, {"id": "w1", "name": (body or {}).get("name")})
        if p.startswith("/api/v9/guilds/g1/roles"):
            return self._send(200, {"id": "r3", "name": (body or {}).get("name")})
        if p.startswith("/api/v9/guilds/g1/channels"):
            return self._send(200, {"id": "c9", "name": (body or {}).get("name")})
        if p.startswith("/api/v9/guilds/g1/scheduled-events"):
            return self._send(200, {"id": "e1", "name": (body or {}).get("name")})
        return self._send(404, {"message": "Unknown route " + p})

    def do_PATCH(self):
        u = urlparse(self.path)
        p = u.path
        body = self._body()
        with LOCK:
            STATE["writes"].append({"method": "PATCH", "path": p, "body": body})
        if p.startswith("/api/v9/channels/"):
            return self._send(200, {"id": p.split("/")[4], "name": (body or {}).get("name")})
        if p.startswith("/api/v9/guilds/"):
            return self._send(200, {"id": "g1", "name": (body or {}).get("name")})
        return self._send(200, {"ok": True})

    def do_PUT(self):
        u = urlparse(self.path)
        p = u.path
        body = self._body()
        with LOCK:
            STATE["writes"].append({"method": "PUT", "path": p, "body": body})
        if p.startswith("/api/v9/channels/") and "/reactions/" in p:
            return self._send(204)
        if p.startswith("/api/v9/channels/") and "/pins/" in p:
            return self._send(204)
        if p.startswith("/api/v9/channels/") and "/thread-members/" in p:
            return self._send(204)
        if p.startswith("/api/v9/guilds/") and "/bans/" in p:
            return self._send(204)
        if p.startswith("/api/v9/guilds/") and "/roles/" in p:
            return self._send(204)
        return self._send(204)

    def do_DELETE(self):
        u = urlparse(self.path)
        p = u.path
        with LOCK:
            STATE["writes"].append({"method": "DELETE", "path": p, "body": None})
            if "/messages/" in p:
                parts = p.split("/")
                cid, mid = parts[4], parts[6]
                STATE["messages"][cid] = [m for m in STATE["messages"].get(cid, []) if m["id"] != mid]
                STATE["deleted"].append(mid)
        return self._send(204)


def ws_frame(text):
    data = text.encode()
    n = len(data)
    head = bytearray([0x81])
    if n < 126:
        head.append(n)
    elif n < 65536:
        head.append(126)
        head.extend(struct.pack(">H", n))
    else:
        head.append(127)
        head.extend(struct.pack(">Q", n))
    return bytes(head) + data


def read_ws_frame(conn):
    b = conn.recv(2)
    if len(b) < 2:
        return None
    ln = b[1] & 0x7F
    if ln == 126:
        ln = struct.unpack(">H", conn.recv(2))[0]
    elif ln == 127:
        ln = struct.unpack(">Q", conn.recv(8))[0]
    mask = conn.recv(4)
    data = b""
    while len(data) < ln:
        data += conn.recv(ln - len(data))
    return bytes(c ^ mask[i % 4] for i, c in enumerate(data)).decode()


def gateway(port):
    srv = socket.socket()
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("127.0.0.1", port))
    srv.listen(5)
    while True:
        conn, _ = srv.accept()
        threading.Thread(target=gw_client, args=(conn,), daemon=True).start()


def gw_client(conn):
    try:
        req = b""
        while b"\r\n\r\n" not in req:
            req += conn.recv(1024)
        key = [l.split(b":", 1)[1].strip() for l in req.split(b"\r\n") if l.lower().startswith(b"sec-websocket-key")][0].decode()
        import base64, hashlib
        accept = base64.b64encode(hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()).decode()
        conn.send(("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: %s\r\n\r\n" % accept).encode())
        conn.send(ws_frame(json.dumps({"op": 10, "d": {"heartbeat_interval": 30000}})))
        read_ws_frame(conn)  # identify
        conn.send(ws_frame(json.dumps({"op": 0, "s": 1, "t": "READY", "d": {"session_id": "s1"}})))
        time.sleep(0.4)
        conn.send(ws_frame(json.dumps({"op": 0, "s": 2, "t": "MESSAGE_CREATE", "d": {"id": "999", "channel_id": "c2", "author": {"id": "u2"}, "content": "live event", "timestamp": "2026-01-01T00:04:00Z"}})))
        while True:
            time.sleep(1)
    except Exception:
        pass
    finally:
        conn.close()


if __name__ == "__main__":
    http_port = int(sys.argv[1]) if len(sys.argv) > 1 else 18080
    gw_port = int(sys.argv[2]) if len(sys.argv) > 2 else 18081
    threading.Thread(target=gateway, args=(gw_port,), daemon=True).start()
    print(json.dumps({"http": http_port, "gateway": gw_port}), flush=True)
    ThreadingHTTPServer(("127.0.0.1", http_port), Handler).serve_forever()
