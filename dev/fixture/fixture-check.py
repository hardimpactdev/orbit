"""Checks one fixture Instance from inside the inner fleet. Standard library only; run with `python3 -I -`.

Input on stdin, one JSON object (no secret: the Route's and Reverb's certificate authorities are public):

    {"label": "dev", "domain": "fixture-dev.omega", "address": "10.232.2.12", "port": 443, "route_ca": "<PEM>",
     "reverb": {"host": "reverb.omega", "address": "10.232.2.12", "port": 8443, "ca": "<PEM>", "key": "<app key>"},
     "expect": {"database": "fixture_dev", "app_id": "<app id>", "version": "1" | null}}

Checks, in order:
  route      GET /up and GET / answer 200 through the Route (TLS to `address`, SNI and Host `domain`, verified by route_ca)
  status     GET /fixture/status: PostgreSQL reachable and named `expect.database`; Reverb is the broadcaster with app
             `expect.app_id` at `reverb.host`; the `web` Process answers; the version, when expected
  websocket  a Pusher client subscribes to the public channel `fixture` on Reverb (TLS to `reverb.address`, SNI
             `reverb.host`, verified by reverb.ca)
  queue      POST /fixture/pings with a new nonce; the queue worker writes the row and broadcasts `fixture.pinged`
             with that nonce; the client hears it, and GET /fixture/pings/<nonce> shows the row in `expect.database`

Prints one JSON line per check and a summary line; exits 1 when a check fails.
"""

import base64
import http.client
import json
import os
import socket
import ssl
import sys
import tempfile
import time
import uuid

TIMEOUT = 10
EVENT_WAIT = 60


def context(pem):
    with tempfile.NamedTemporaryFile("w", suffix=".pem", delete=False) as f:
        f.write(pem)
        path = f.name
    try:
        return ssl.create_default_context(cafile=path)
    finally:
        os.unlink(path)


class Route:
    """HTTPS to the Route's node by address, with the Route's name for SNI, Host and the certificate check."""

    def __init__(self, c):
        self.domain, self.address, self.port = c["domain"], c["address"], int(c.get("port", 443))
        self.ctx = context(c["route_ca"])

    def request(self, method, path, body=None):
        raw = socket.create_connection((self.address, self.port), timeout=TIMEOUT)
        sock = self.ctx.wrap_socket(raw, server_hostname=self.domain)
        conn = http.client.HTTPConnection(self.domain, self.port, timeout=TIMEOUT)
        conn.sock = sock
        headers = {"Host": self.domain, "Accept": "application/json"}
        data = None
        if body is not None:
            data = json.dumps(body).encode()
            headers["Content-Type"] = "application/json"
        conn.request(method, path, body=data, headers=headers)
        res = conn.getresponse()
        text = res.read().decode("utf-8", "replace")
        conn.close()
        return res.status, text


class Pusher:
    """A minimal Pusher protocol 7 client over one TLS WebSocket."""

    def __init__(self, r):
        raw = socket.create_connection((r["address"], int(r["port"])), timeout=TIMEOUT)
        self.sock = context(r["ca"]).wrap_socket(raw, server_hostname=r["host"])
        key = base64.b64encode(os.urandom(16)).decode()
        path = f"/app/{r['key']}?protocol=7&client=orbit-fixture&version=1.0&flash=false"
        self.sock.sendall(
            (
                f"GET {path} HTTP/1.1\r\nHost: {r['host']}:{r['port']}\r\nUpgrade: websocket\r\n"
                f"Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
            ).encode()
        )
        head = b""
        while b"\r\n\r\n" not in head:
            chunk = self.sock.recv(1)
            if not chunk:
                raise RuntimeError("Reverb closed the connection during the handshake")
            head += chunk
        status = head.split(b"\r\n", 1)[0].decode()
        if " 101 " not in status:
            raise RuntimeError(f"Reverb refused the upgrade: {status}")
        hello = self.next_event(TIMEOUT)
        if hello.get("event") != "pusher:connection_established":
            raise RuntimeError(f"no connection_established: {hello}")

    def _read(self, n):
        out = b""
        while len(out) < n:
            chunk = self.sock.recv(n - len(out))
            if not chunk:
                raise RuntimeError("Reverb closed the connection")
            out += chunk
        return out

    def _frame(self):
        b1, b2 = self._read(2)
        opcode, size = b1 & 0x0F, b2 & 0x7F
        if size == 126:
            size = int.from_bytes(self._read(2), "big")
        elif size == 127:
            size = int.from_bytes(self._read(8), "big")
        mask = self._read(4) if b2 & 0x80 else None
        data = self._read(size)
        if mask:
            data = bytes(b ^ mask[i % 4] for i, b in enumerate(data))
        return opcode, data

    def send(self, message):
        payload = json.dumps(message).encode()
        mask = os.urandom(4)
        head = bytes([0x81])
        size = len(payload)
        if size < 126:
            head += bytes([0x80 | size])
        elif size < 65536:
            head += bytes([0x80 | 126]) + size.to_bytes(2, "big")
        else:
            head += bytes([0x80 | 127]) + size.to_bytes(8, "big")
        self.sock.sendall(head + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(payload)))

    def next_event(self, wait):
        self.sock.settimeout(wait)
        while True:
            opcode, data = self._frame()
            if opcode == 0x8:
                raise RuntimeError("Reverb closed the connection")
            if opcode != 0x1:
                continue
            message = json.loads(data)
            if message.get("event") == "pusher:ping":
                self.send({"event": "pusher:pong", "data": {}})
                continue
            if isinstance(message.get("data"), str):
                try:
                    message["data"] = json.loads(message["data"])
                except ValueError:
                    pass
            return message

    def subscribe(self, channel):
        self.send({"event": "pusher:subscribe", "data": {"channel": channel}})
        deadline = time.time() + TIMEOUT
        while time.time() < deadline:
            m = self.next_event(max(0.1, deadline - time.time()))
            if m.get("event") == "pusher_internal:subscription_succeeded" and m.get("channel") == channel:
                return
            if m.get("event") == "pusher:subscription_error":
                raise RuntimeError(f"subscription refused: {m}")
        raise RuntimeError(f"no subscription_succeeded for {channel}")

    def wait_for(self, event, nonce, wait):
        deadline = time.time() + wait
        while time.time() < deadline:
            try:
                m = self.next_event(max(0.1, deadline - time.time()))
            except socket.timeout:
                break
            if m.get("event") == event and isinstance(m.get("data"), dict) and m["data"].get("nonce") == nonce:
                return m["data"]
        return None


def main():
    c = json.load(sys.stdin)
    label, expect = c["label"], c["expect"]
    failed = []

    def report(check, ok, **detail):
        print(json.dumps({"instance": label, "check": check, "ok": ok, **detail}), flush=True)
        if not ok:
            failed.append(check)

    route = Route(c)
    try:
        up, _ = route.request("GET", "/up")
        home, text = route.request("GET", "/")
        report("route", up == 200 and home == 200, domain=route.domain, up=up, home=home, body=text.strip()[:80])
    except Exception as e:  # noqa: BLE001 - a failed check reports its reason
        report("route", False, domain=route.domain, error=repr(e))
        print(json.dumps({"instance": label, "ok": False, "failed": ["route"]}))
        return 1

    status, text = route.request("GET", "/fixture/status")
    try:
        s = json.loads(text)
    except ValueError:
        s = {}
    db, reverb = s.get("database", {}), s.get("reverb", {})
    reasons = []
    if status != 200:
        reasons.append(f"HTTP {status}")
    if not (db.get("reachable") and db.get("driver") == "pgsql" and db.get("name") == expect["database"]):
        reasons.append(f"database {db} is not pgsql {expect['database']}")
    if reverb.get("broadcaster") != "reverb" or reverb.get("app_id") != expect["app_id"]:
        reasons.append(f"reverb app {reverb.get('app_id')} ({reverb.get('broadcaster')}) is not {expect['app_id']}")
    if reverb.get("host") != c["reverb"]["host"]:
        reasons.append(f"reverb host {reverb.get('host')}")
    if not s.get("web_process", {}).get("reachable"):
        reasons.append("the web Process does not answer")
    if expect.get("version") and s.get("version") != expect["version"]:
        reasons.append(f"version {s.get('version')} is not {expect['version']}")
    report(
        "status",
        not reasons,
        version=s.get("version"),
        database=db.get("name"),
        db_user=db.get("username"),
        app_id=reverb.get("app_id"),
        reasons=reasons,
    )

    try:
        pusher = Pusher(c["reverb"])
        pusher.subscribe("fixture")
        report("websocket", True, host=c["reverb"]["host"], address=c["reverb"]["address"], channel="fixture")
    except Exception as e:  # noqa: BLE001
        report("websocket", False, error=repr(e))
        pusher = None

    nonce = f"{label}-{uuid.uuid4().hex[:16]}"
    started = time.time()
    status, text = route.request("POST", "/fixture/pings", {"nonce": nonce})
    heard = pusher.wait_for("fixture.pinged", nonce, EVENT_WAIT) if pusher and status == 202 else None
    row = None
    for _ in range(20):
        code, body = route.request("GET", f"/fixture/pings/{nonce}")
        if code == 200:
            row = json.loads(body)
            break
        time.sleep(1)
    report(
        "queue",
        status == 202 and heard is not None and row is not None and row.get("database") == expect["database"],
        nonce=nonce,
        queued=status,
        heard=heard is not None,
        seconds=round(time.time() - started, 2),
        row_database=row and row.get("database"),
        worker_pid=row and row.get("worker_pid"),
    )
    print(json.dumps({"instance": label, "ok": not failed, "failed": failed}))
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
