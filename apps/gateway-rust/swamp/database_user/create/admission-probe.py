"""Check public admission and caller handling on a disposable PHP Gateway."""
import json
import secrets
import sqlite3
import subprocess
import sys
import uuid

base, dbpath = sys.argv[1:]
db = sqlite3.connect(dbpath)
password = secrets.token_urlsafe(27)


def request(path, data, key=None, peer="127.0.0.1"):
    request_id = str(uuid.uuid4())
    cmd = ["curl", "-sS", "--noproxy", "*", "--interface", peer,
           "--max-time", "12", "-H", "Content-Type: application/json", "-H", "Accept: application/json",
           "-H", "X-Orbit-Request-Id: " + request_id, "-w", "\n%{http_code}", "--data-binary", "@-", base + path]
    if key is not None:
        cmd.extend(["-H", "Idempotency-Key: " + key])
    raw, status = subprocess.check_output(cmd, input=json.dumps(data), text=True).rsplit("\n", 1)
    assert password not in raw, "response contained a credential"
    return int(status), json.loads(raw), request_id


def activity(id_, status):
    rows = db.execute("select command,status,properties from activity_log where request_id=? and command=?",
                      (id_, "database:user:create")).fetchall()
    assert len(rows) == 1, f"Activity count was {len(rows)}"
    assert rows[0][1] == status and password not in rows[0][2], "Activity status or credential redaction"


payload = {"username": "app_writer", "password": password, "read_only": False}
route = "/api/v1/database-connections/shop-mysql/users"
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
print(json.dumps({"verified": True, "http": 202, "mcp": 200, "replay": True, "denied_peers": 3,
                  "validation": 422, "admitted": 2, "sealed": True, "activity": 7}))
