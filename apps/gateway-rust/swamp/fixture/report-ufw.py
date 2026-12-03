"""Store the installed agent reader's current UFW report in this fixture's private SQLite."""
import json
import sqlite3
import subprocess
import sys
import tempfile
from datetime import datetime, timezone
from pathlib import Path

fx, name, reader, database = sys.argv[1:]
with tempfile.TemporaryDirectory() as directory:
    for filename in ("ufw.conf", "user.rules", "user6.rules"):
        content = subprocess.check_output([fx, "target", name, "--", "cat", f"/etc/ufw/{filename}"])
        (Path(directory) / filename).write_bytes(content)
    line = subprocess.check_output([reader, directory], text=True)
digest, data = line.strip().split(" ", 1)
observed = datetime.now(timezone.utc).strftime("%Y-%m-%d %H:%M:%S")
with sqlite3.connect(database) as db:
    db.execute("""
        INSERT INTO node_facts(node_id, kind, subject, digest, data, observed_at, received_at, confirmed_at)
        VALUES (2, 'ufw', '', ?, ?, ?, ?, ?)
        ON CONFLICT(node_id, kind, subject) DO UPDATE SET
            digest=excluded.digest, data=excluded.data, observed_at=excluded.observed_at,
            received_at=excluded.received_at, confirmed_at=excluded.confirmed_at
    """, (digest, data, observed, observed, observed))
print(json.dumps({"digest": digest, "observed_at": observed.replace(" ", "T") + "Z",
                  "rows": len(json.loads(data)["rules"])}))
