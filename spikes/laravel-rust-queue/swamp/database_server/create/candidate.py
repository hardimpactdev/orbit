"""Exercise Rust private admission with real nested Gateway records and stock cleanup."""
import http.client
import json
import runpy
import secrets
import socket
import sys
import uuid
from pathlib import Path


class UnixConnection(http.client.HTTPConnection):
    def __init__(self, path):
        super().__init__("127.0.0.1", timeout=15)
        self.path = path

    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.settimeout(self.timeout)
        self.sock.connect(self.path)


def request(sock, peer, method, route, payload=None, key=None, digest=None):
    connection = UnixConnection(sock)
    request_id = str(uuid.uuid4())
    headers = {"Content-Type": "application/json", "X-Orbit-Ingress-Peer": peer,
               "X-Orbit-Request-Id": request_id}
    if key is not None:
        headers.update({"Idempotency-Key": key, "X-Orbit-Ingress-Fingerprint": digest})
    try:
        connection.request(method, "/api/v1/" + route,
                           None if payload is None else json.dumps(payload).encode(), headers)
        reply = connection.getresponse()
        assert reply.getheader("X-Orbit-Request-Id") == request_id
        return reply.status, json.load(reply)
    finally:
        connection.close()


def exercise(sock, fixture):
    api, db, current, provision, docker, container, valkey, operation = (
        fixture[name] for name in ("api", "db", "current", "provision", "docker",
                                   "container", "valkey", "operation"))
    case, name, server, connection, username = (
        fixture[name] for name in ("case", "name", "server", "connection", "username"))
    nodes = api("GET", "nodes")[1]
    gateway = "10.45.0.1"
    before = db.execute("select max(id) from operations").fetchone()[0] or 0
    if case == "server-create":
        node = next(row["id"] for row in nodes if row["name"] == "app-dev")
        method, route = "POST", "database-servers"
        payload = {"slug": name, "node_id": node, "driver": "redis", "port": 35000 + secrets.randbelow(24000)}
    else:
        data = provision()
        target = container(data)
        if case == "server-destroy":
            method, route, payload = "DELETE", server, None
        elif case == "server-close":
            password = fixture["root_password"]()
            assert valkey(target, f"AUTH default {password}\nACL SETUSER default nopass\nACL SAVE\n") == ["OK", "OK", "OK"]
            with db:
                db.execute("update database_servers set default_open=1 where id=? and slug=?", (data["id"], name))
            assert current()["default_open"] is True and valkey(target, "PING\n") == ["PONG"]
            method, route, payload = "PATCH", server, {"require_password": True}
        else:
            operation("POST", "database-connections", {"slug": name, "server": name})
            method, route = "POST", connection + "/users"
            payload = {"username": username, "password": secrets.token_hex(24), "read_only": True}
        before = db.execute("select max(id) from operations").fetchone()[0] or 0

    denied, denial = request(sock, "192.0.2.1", method, route, payload)
    assert denied == 403 and denial["error"]["code"] == "peer.identity_unknown"
    status, answer = request(sock, gateway, method, route, payload)
    assert status == 409 and answer["error"]["code"] == "database.executor_unavailable"
    assert answer["error"]["details"]["required_contract"]
    kind = {"server-create": "database_server.create", "server-destroy": "database_server.destroy",
            "server-close": "database_server.close", "user-create": "database_user.create"}[case]
    if case == "server-create":
        assert current() is None
        assert db.execute(
            "select count(*) from operations where id>? and kind=? and json_extract(input,'$.container') like ?",
            (before, kind, f"orbit-process-%-{name}")).fetchone() == (0,)
        assert db.execute("select count(*) from processes where name=?", (name,)).fetchone() == (0,)
        containers = docker("ps", "-aq", "--filter", f"name=^/orbit-process-[0-9]+-{name}$")
        volumes = docker("volume", "ls", "-q", "--filter", f"name=^{fixture['volume']}$")
        assert containers.returncode == volumes.returncode == 0 and not containers.stdout and not volumes.stdout
    else:
        assert current()["status"] == data["status"]
        assert db.execute("select count(*) from operations where id>? and kind=? and target_id=?",
                          (before, kind, data["id"])).fetchone() == (0,)
        assert docker("inspect", target).returncode == 0
        if case == "server-close":
            assert current()["default_open"] is True and valkey(target, "PING\n") == ["PONG"]
        if case == "user-create":
            assert all(user["username"] != username for user in api("GET", connection + "/users")[1])
            probe = fixture["sql"](target, "postgres", f"SELECT 1 FROM pg_roles WHERE rolname='{username}';")
            assert probe.returncode == 0 and not probe.stdout.strip()
        if case == "server-destroy":
            record_only(sock, fixture, data)
    print(json.dumps({"candidate_admission_verified": True, "case": case,
                      "candidate_http": status, "candidate_code": answer["error"]["code"],
                      "unknown_peer_http": denied, "host_mutation": False}))


def record_only(sock, fixture, source):
    db, slug, api = (fixture[name] for name in ("db", "name", "api"))
    slug += "-record"
    with db:
        inserted = db.execute(
            "insert into database_servers (slug,node_id,tag,port,root_password,status,driver) "
            "select ?,node_id,tag,?,root_password,'active',driver from database_servers where id=?",
            (slug, 59000 + secrets.randbelow(6000), source["id"]))
        identifier = inserted.lastrowid
    key, digest = slug, secrets.token_hex(32)
    route = f"database-servers/{slug}"
    status, answer = request(sock, "10.45.0.1", "DELETE", route, key=key, digest=digest)
    assert status == 202
    data = answer["data"]
    assert data["status"] == "succeeded" and data["sequence"] == 2 and data["target_id"] == identifier
    assert data["kind"] == "database_server.destroy" and data["result"] == {"backend": "absent"}
    assert api("GET", route)[0] == 404
    assert api("GET", f"operations/{data['id']}")[1]["result"] == {"backend": "absent"}
    again, replay = request(sock, "10.45.0.1", "DELETE", route, key=key, digest=digest)
    assert again == 202 and replay["data"] == data
    conflict, answer = request(sock, "10.45.0.1", "DELETE", route, key=key, digest=secrets.token_hex(32))
    assert conflict == 409 and answer["error"]["code"] == "operation.idempotency_conflict"
    print(json.dumps({"record_only_verified": True, "operation_id": data["id"]}))


def main():
    sock, case, name, phase = sys.argv[1:]
    adapter = Path(__file__).with_name("fixture.py")
    sys.argv = [str(adapter), case, name, phase]
    fixture = runpy.run_path(str(adapter))
    try:
        if phase == "exercise":
            exercise(sock, fixture)
        elif phase == "cleanup":
            if case == "server-destroy":
                code = fixture["api"]("GET", fixture["server"] + "-record")[0]
                if code == 200:
                    fixture["operation"]("DELETE", fixture["server"] + "-record")
                assert fixture["api"]("GET", fixture["server"] + "-record")[0] == 404
            fixture["cleanup"]()
        else:
            raise RuntimeError("unknown phase")
    except Exception as error:
        print(json.dumps({"case": case, "phase": phase, "failure": type(error).__name__,
                          "line": __import__("traceback").extract_tb(error.__traceback__)[-1].lineno}))
        sys.exit(1)


if __name__ == "__main__":
    main()
