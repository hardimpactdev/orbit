"""Check public admission and caller handling on a disposable PHP Gateway."""
import json
import os
import signal
import secrets
import sqlite3
import subprocess
import sys
import uuid

base, stock, dbpath, listener_pid, scenario = sys.argv[1:]
db = sqlite3.connect(dbpath)
password = secrets.token_urlsafe(27)


def request(path, data, key=None, peer="127.0.0.1", endpoint=None, method="POST"):
    request_id = str(uuid.uuid4())
    cmd = ["curl", "-sS", "--noproxy", "*", "--interface", peer,
           "--max-time", "12", "--request", method, "-H", "Content-Type: application/json", "-H", "Accept: application/json",
           "-H", "X-Orbit-Request-Id: " + request_id, "-w", "\n%{http_code}", "--data-binary", "@-", (endpoint or base) + path]
    if key is not None:
        cmd.extend(["-H", "Idempotency-Key: " + key])
    raw, status = subprocess.check_output(cmd, input=json.dumps(data), text=True).rsplit("\n", 1)
    assert password not in raw, "response contained a credential"
    return int(status), json.loads(raw), request_id


def activity(id_, status, command="database:user:create"):
    rows = db.execute("select command,status,properties from activity_log where request_id=? and command=?",
                      (id_, command)).fetchall()
    assert len(rows) == 1, f"Activity count was {len(rows)}"
    assert rows[0][1] == status and password not in rows[0][2], "Activity status or credential redaction"


payload = {"username": "app_writer", "password": password, "read_only": False}
route = "/api/v1/database-connections/shop-mysql/users"
if scenario in ("missing-identity", "missing-host-key"):
    expected = {
        "missing-identity": ("swamp.ssh_identity_unavailable",
                             "Configure the swamp worker SSH public key before starting native SSH work."),
        "missing-host-key": ("swamp.ssh_target_unavailable",
                             "Official SSH requires the stored target address, user and host key."),
    }
    error, message = expected[scenario]
    cases = [
        ("database:user:create", route, payload),
        ("database:create", "/api/v1/database-connections", {"slug": "fixture-db", "server": "proof-mysql"}),
    ]
    if scenario == "missing-identity":
        cases.append(("database:query", "/api/v1/database-connections/proof-external/query",
                      {"sql": "SELECT 1", "write": True}))
    observations = {}
    for command, path, data in cases:
        observations[command] = {}
        for leg, endpoint in [("php", stock), ("rust", base)]:
            code, body, request_id = request(path, data, endpoint=endpoint)
            assert code == 503 and body == {"error": {"code": error, "message": message, "details": {}}}, (leg, command, code, body)
            activity(request_id, "failed", command)
            counts = db.execute("select (select count(*) from operations),"
                                "(select count(*) from database_execution_intents)").fetchone()
            assert counts == (0, 0), (leg, command, counts)
            observations[command][leg] = {"http": code, "body": body, "failed_activities": 1,
                                          "operations": counts[0], "intents": counts[1]}
    # The candidate really crossed the selected socket, even though its refusal matched PHP.
    os.kill(int(listener_pid), signal.SIGTERM)
    for _ in range(20):
        code, body, _ = request(route, payload)
        if code == 503 and body["error"]["code"] == "database_user.gateway_unavailable":
            break
    else:
        raise AssertionError("Candidate did not depend on the Rust listener")
    print(json.dumps({"scenario": scenario, **observations, "verified": True}))
    sys.exit(0)

code, http, id_ = request(route, payload, "proof-mysql")
assert code == 202, f"HTTP writer admission returned {code} {http.get('error', {}).get('code')}"
activity(id_, "succeeded")
op = http["data"]["id"]
code, replay, id_ = request(route, payload, "proof-mysql")
assert code == 202 and replay["data"]["id"] == op, "HTTP replay returned another Operation"
activity(id_, "succeeded")

code, mcp, _ = request("/mcp", {
    "jsonrpc": "2.0", "id": 9, "method": "tools/call",
    "params": {"name": "database-user-create", "arguments": {
        "database_connection": "shop-pgsql", "Idempotency-Key": "proof-pgsql",
        "username": "replica", "password": password, "replication": True,
    }},
})
assert code == 200 and not mcp.get("result", {}).get("isError"), f"MCP admission returned {code}"
mcp_payload = json.loads(mcp["result"]["content"][0]["text"])
mcp_op = mcp_payload["operation"]["id"]
assert mcp_payload["poll"]["tool"] == "operation-show" and mcp_op != op, "MCP Operation receipt"

for peer, expected in [("127.0.0.4", "peer.identity_unknown"), ("127.0.0.2", "peer.identity_unknown"),
                       ("127.0.0.3", "node_access.required")]:
    code, response, id_ = request(route, payload, peer=peer)
    assert code == 403 and response["error"]["code"] == expected, "peer refusal"
    activity(id_, "failed")
code, response, id_ = request(route, {**payload, "username": "1bad"})
assert code == 422 and response["error"]["code"] == "validation.failed", "validation"
activity(id_, "failed")

rows = db.execute("select id,input,state from operations where kind='database_user.create' order by id").fetchall()
assert [row[0] for row in rows] == [op, mcp_op], "expected two distinct admissions"
for _, input_, state in rows:
    assert password not in input_ and "intent_id" in json.loads(input_), "operation leaked credentials"
    assert json.loads(state)["swamp_start"]["owner"] == "swamp", "worker did not record native start"
assert db.execute("select count(*) from rust_firewall_starts").fetchone()[0] == 2, "native start outbox size"
assert db.execute("select count(*) from database_execution_intents where instr(payload, ?) <> 0",
                  (password,)).fetchone()[0] == 0, "intent contained plaintext password"
assert db.execute("select count(*) from activity_log where command='database:user:create' and status='succeeded'").fetchone()[0] == 3, "one Activity per accepted call"
code, response, request_id = request("/api/v1/database-servers/proof-valkey", {"require_password": True},
                                    "proof-close", method="PATCH")
assert code == 202, f"server close admission returned {code} {response.get('error', {}).get('code')}"
close_id = response["data"]["id"]
closed = db.execute("select input from operations where id=? and kind='database_server.close'", (close_id,)).fetchone()
assert closed and "intent_id" in json.loads(closed[0]), "server close intent"
rows = db.execute("select status,properties from activity_log where request_id=? and command='database:server:update'",
                  (request_id,)).fetchall()
assert len(rows) == 1 and rows[0][0] == "succeeded" and json.loads(rows[0][1])["method"] == "PATCH", "server Activity"

code, response, request_id = request("/api/v1/database-servers/proof-pgsql", {}, method="DELETE")
assert code == 409 and response["error"]["code"] == "database.server_in_use", "server in use"
code, response, request_id = request("/api/v1/database-servers/proof-unused", {}, "proof-destroy", method="DELETE")
assert code == 202, f"server destroy admission returned {code} {response.get('error', {}).get('code')}"
row = db.execute("select status,result from operations where id=? and kind='database_server.destroy'",
                 (response["data"]["id"],)).fetchone()
assert row and row[0] == "succeeded" and json.loads(row[1])["backend"] == "absent", "record-only destroy"
assert not db.execute("select id from database_servers where slug='proof-unused'").fetchone()
destroy_id = response["data"]["id"]
for endpoint in (base, stock):
    code, replay, _ = request("/api/v1/database-servers/proof-unused", {}, "proof-destroy",
                              endpoint=endpoint, method="DELETE")
    assert code == 202 and replay["data"]["id"] == destroy_id, "removed server replay"
    code, conflict, _ = request("/api/v1/database-servers/proof-pgsql", {}, "proof-destroy",
                                endpoint=endpoint, method="DELETE")
    assert code == 409 and conflict["error"]["code"] == "operation.idempotency_conflict", "removed server key conflict"

assert db.execute("select status from activity_log where request_id=? and command='database:server:destroy'",
                  (request_id,)).fetchall() == [("succeeded",)], "server destroy Activity"

update_route = "/api/v1/database-connections/proof-external"
patch = {"host": "current.orbit", "password": password}
code, updated, update_request = request(update_route, patch, "proof-update", method="PATCH")
assert code == 202 and updated["data"]["status"] == "succeeded", "record-only update"
update_id = updated["data"]["id"]
assert db.execute("select host,instr(password,?) from database_connections where slug='proof-external'",
                  (password,)).fetchone() == ("current.orbit", 0), "updated connection and sealed password"
code, mcp, _ = request("/mcp", {
    "jsonrpc": "2.0", "id": 10, "method": "tools/call",
    "params": {"name": "database-update", "arguments": {
        "database_connection": "proof-external", "Idempotency-Key": "proof-update", **patch,
    }},
})
assert code == 200 and not mcp.get("result", {}).get("isError"), "MCP update replay"
assert json.loads(mcp["result"]["content"][0]["text"])["operation"]["id"] == update_id
assert db.execute("select count(*) from activity_log where command='database:update'").fetchone()[0] == 2
assert db.execute("select count(*) from activity_log where command='database:update' and instr(properties,?)<>0",
                  (password,)).fetchone()[0] == 0
code, refused, _ = request("/api/v1/database-connections/shop-pgsql", {"host": "other.orbit"}, method="PATCH")
assert code == 409 and refused["error"]["code"] == "database.server_connection_managed"

os.kill(int(listener_pid), signal.SIGTERM)
for _ in range(20):
    code, response, id_ = request(route, payload, "proof-mysql")
    if code == 503:
        break
    activity(id_, "succeeded")
else:
    raise AssertionError("Rust listener did not stop")
assert response["error"]["code"] == "database_user.gateway_unavailable", "Rust outage error"
activity(id_, "failed")
code, response, id_ = request(route, payload, "proof-mysql", endpoint=stock)
assert code == 202 and response["data"]["id"] == op, "PHP switchback replay"
activity(id_, "succeeded")
assert db.execute("select count(*) from operations").fetchone()[0] == 5, "switchback replay admitted another Operation"
print(json.dumps({"verified": True, "http": 202, "mcp": 200, "replay": True, "denied_peers": 3,
                  "validation": 422, "admitted": 2, "sealed": True, "rust_down": 503, "php_switchback_replay": True, "server_close_http": 202, "server_destroy_http": 202, "database_update_http": 202, "database_update_mcp_replay": True}))
