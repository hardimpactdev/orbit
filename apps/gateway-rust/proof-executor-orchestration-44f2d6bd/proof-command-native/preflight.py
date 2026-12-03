"""Shortlist existing warm proof copies from Gateway inventory opened read-only."""

import argparse
from contextlib import closing
import json
from pathlib import Path
import sqlite3


def inventory(database: Path, project_id: int) -> dict:
    with closing(sqlite3.connect(database.resolve().as_uri() + "?mode=ro", uri=True)) as connection:
        connection.row_factory = sqlite3.Row
        owned = connection.execute(
            "select count(*) from instances where task_workspace_owner_id is not null"
        ).fetchone()[0]
        ready = connection.execute(
            """
            select w.id as warm_id, g.id as group_id, i.id as instance_id,
                   i.node_id, w.seed_commit, w.seed_taken_at, r.fleet_ready_at
            from proof_warm_copies w
            join tasks g on g.id = w.task_id and g.parent_id is null
            join instances i on i.id = g.taskable_id and i.task_workspace_owner_id = g.id
                and i.project_id = g.project_id and i.node_id = w.node_id
            join instance_runtimes r on r.instance_id = i.id and r.node_id = i.node_id
            join projects p on p.id = i.project_id and p.nested_fleet = 1
            join nodes n on n.id = i.node_id and n.status = 'active'
            join instances d on d.project_id = i.project_id and d.name = 'default' and d.status = 'active'
            join instance_runtimes s on s.instance_id = d.id and s.node_id = d.node_id
                and s.incus_project = 'orbit-instances-nested'
                and s.seed_commit = w.seed_commit and s.seed_taken_at = w.seed_taken_at
            where p.id = ?
              and w.dropped_at is null and g.status not in ('completed', 'failed', 'cancelled')
              and i.status = 'active' and i.branch <> '' and i.first_setup_pending = 0
              and r.power_state = 'running' and r.incus_project = 'orbit-instances-nested'
              and r.t3_port is not null and r.fleet_ready_at is not null and r.fleet_failed_at is null
              and json_extract(n.settings, '$.nested_fleet') = 1
              and not exists (
                  select 1 from operations o where o.status in ('queued', 'running', 'waiting')
                    and ((o.target_type = 'task_group' and o.target_id = g.id)
                      or (o.target_type = 'instance' and o.target_id = i.id))
              )
            order by w.id
            """,
            (project_id,),
        ).fetchall()
    return {
        "task_owned_instances": owned,
        "warm_candidates": [dict(row) for row in ready],
        "qualified_copies": [],
    }


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("database", type=Path)
    parser.add_argument("proof_project_id", type=int)
    args = parser.parse_args()
    print(json.dumps(inventory(args.database, args.proof_project_id), indent=2))
