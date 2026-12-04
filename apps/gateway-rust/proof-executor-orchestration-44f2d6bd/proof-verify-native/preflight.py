"""Read the Gateway inventory without admitting a task, proof or native run."""

import json
from pathlib import Path
import sqlite3
import sys
from contextlib import closing


def inventory(database: Path) -> dict:
    with closing(sqlite3.connect(database.resolve().as_uri() + "?mode=ro", uri=True)) as connection:
        connection.row_factory = sqlite3.Row
        owned = connection.execute(
            "select count(*) from instances where task_workspace_owner_id is not null"
        ).fetchone()[0]
        ready = connection.execute("""
            select g.id as group_id, i.id as instance_id, i.node_id, i.starting_commit,
                   r.incus_project, r.container_name, r.seed_commit, r.fleet_ready_at
            from instances i
            join instance_runtimes r on r.instance_id = i.id and r.node_id = i.node_id
            join tasks g on g.id = i.task_workspace_owner_id and g.taskable_id = i.id
                and g.project_id = i.project_id and g.parent_id is null
            join projects p on p.id = i.project_id
            join nodes n on n.id = i.node_id
            where g.status not in ('completed', 'failed', 'cancelled')
              and i.status = 'active' and i.branch <> ''
              and r.power_state = 'running' and r.incus_project = 'orbit-instances-nested'
              and r.t3_port is not null and r.fleet_ready_at is not null and r.fleet_failed_at is null
              and p.nested_fleet = 1 and n.status = 'active'
              and json_extract(n.settings, '$.nested_fleet') = 1
              and not exists (
                  select 1 from operations o
                  where o.target_type = 'task_group' and o.target_id = g.id
                    and o.status in ('queued', 'running', 'waiting')
              )
            order by g.id
        """).fetchall()
    return {
        "task_owned_instances": owned,
        "recorded_ready_candidates": [dict(row) for row in ready],
        "qualification_required": True,
    }


if __name__ == "__main__":
    print(json.dumps(inventory(Path(sys.argv[1])), indent=2))
