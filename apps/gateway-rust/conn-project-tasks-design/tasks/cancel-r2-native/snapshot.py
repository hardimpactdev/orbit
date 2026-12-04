#!/usr/bin/env python3
import json
from pathlib import Path
import sqlite3
import sys

path, seed = map(Path, sys.argv[1:])
ids = json.loads(seed.read_text())
with sqlite3.connect(f'{path.as_uri()}?mode=ro', uri=True) as db:
    db.row_factory = sqlite3.Row

    def rows(sql, *bind):
        return [dict(row) for row in db.execute(sql, bind)]

    snapshot = {
        'file': [path.stat().st_dev, path.stat().st_ino],
        'group': rows('SELECT * FROM tasks WHERE id = ?', ids['group']),
        'children': rows('SELECT * FROM tasks WHERE parent_id = ? ORDER BY position', ids['group']),
        'operations': rows('SELECT * FROM operations ORDER BY id'),
        'insights': rows('SELECT * FROM task_insight_records WHERE task_id = ?', ids['group']),
        'activity': rows("SELECT command, status, request_id FROM activity_log WHERE command = 'task:cancel' ORDER BY id"),
        'counts': {table: db.execute(f'SELECT count(*) FROM {table}').fetchone()[0]
                   for table in ('task_workspace_operations', 'operation_engine_steps', 'jobs', 'rust_firewall_notices')},
    }
    if db.execute("SELECT 1 FROM sqlite_schema WHERE name = 'rust_task_cancel_effects'").fetchone():
        snapshot['effects_pending'] = db.execute('SELECT count(*) FROM rust_task_cancel_effects').fetchone()[0]
    print(json.dumps(snapshot, sort_keys=True))
