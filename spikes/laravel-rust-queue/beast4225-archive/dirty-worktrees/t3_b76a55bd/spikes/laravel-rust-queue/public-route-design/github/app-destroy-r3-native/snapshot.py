import hashlib
import json
from pathlib import Path
import sqlite3
import sys

path = Path(sys.argv[1])
with sqlite3.connect(f'{path.as_uri()}?mode=ro', uri=True) as db:
    db.row_factory = sqlite3.Row
    settings = []
    for row in db.execute("SELECT id, scope_type, scope_id, key, value, is_secret, created_at, updated_at FROM settings WHERE key LIKE 'github.app%' ORDER BY id"):
        fields = dict(row)
        value = fields.pop('value')
        fields['stored_digest'] = hashlib.sha256(value.encode()).hexdigest() if value is not None else None
        settings.append(fields)
    activity = [dict(row) for row in db.execute("SELECT command, status, request_id FROM activity_log WHERE command IN ('github:app:destroy', 'github:app:show') ORDER BY id")]
    counts = {table: db.execute(f'SELECT count(*) FROM {table}').fetchone()[0]
              for table in ('operations', 'operation_engine_steps', 'jobs')}
identity = path.stat()
print(json.dumps({'settings': settings, 'activity': activity, 'counts': counts, 'device': identity.st_dev, 'inode': identity.st_ino}, sort_keys=True))
