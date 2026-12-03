"""Revoke a signed firewall admission after its Operation snapshot was staged."""
from http.client import HTTPConnection
import json
from pathlib import Path
import sqlite3
import sys
import time
from uuid import uuid4

host, target, capture = sys.argv[1:]
request = str(uuid4())
port = "49287"
db = sqlite3.connect("/home/orbit/.orbit/gateway.sqlite", isolation_level=None, timeout=5)
assert db.execute("SELECT id FROM firewall_rules WHERE node_id = ? AND port = ?", (target, port)).fetchone() is None
operation_id = db.execute("SELECT seq + 1 FROM sqlite_sequence WHERE name = 'operations'").fetchone()[0]
db.execute(f"""
    CREATE TRIGGER proof_firewall_rollback BEFORE INSERT ON operation_engine_steps
    WHEN EXISTS (SELECT 1 FROM operations WHERE id = NEW.operation_id AND request_id = '{request}')
    BEGIN SELECT RAISE(ROLLBACK, 'proof forced rollback'); END
""")
try:
    client = HTTPConnection(host, 18080, timeout=4)
    client.request("POST", f"/api/v1/nodes/{target}/firewall-rules/allow",
                   json.dumps({"port": port, "protocol": "tcp", "source": "10.45.0.1/32"}),
                   {"Accept": "application/json", "Content-Type": "application/json",
                    "X-Orbit-Request-Id": request, "Idempotency-Key": request})
    response = client.getresponse()
    response.read()
    client.close()
    assert response.status == 500, response.status
finally:
    db.execute("DROP TRIGGER proof_firewall_rollback")

assert db.execute("SELECT id FROM operations WHERE request_id = ?", (request,)).fetchone() is None
assert db.execute("SELECT id FROM firewall_rules WHERE node_id = ? AND port = ?", (target, port)).fetchone() is None

frames = Path(capture) / "frames.jsonl"
for _ in range(50):
    completed = False
    for line in frames.read_text().splitlines():
        frame = json.loads(line)
        payload = json.loads(frame["data"])
        event = frame["event"]
        if event.startswith("operation."):
            assert payload["id"] != operation_id, ("Rolled-back Operation reached Reverb", operation_id)
        if event.startswith("firewall."):
            assert payload["data"]["port"] != port, ("Rolled-back firewall rule reached Reverb", port)
        if event == "activity.updated" and payload["data"]["request_id"] == request:
            completed = True
    if completed:
        break
    time.sleep(0.1)
assert completed, "Missing Activity outcome for the rejected request"
print("broadcast-rollback=no-operation-or-firewall-frame")
