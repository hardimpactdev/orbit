"""Read the Gateway store independently of its HTTP and writer processes."""
import json
import sqlite3
import sys

connection = sqlite3.connect(f"file:{sys.argv[1]}?mode=ro", uri=True)
connection.row_factory = sqlite3.Row
connection.execute("BEGIN")

def rows(query):
    return [dict(row) for row in connection.execute(query)]

def optional_count(table):
    exists = connection.execute(
        "select 1 from sqlite_schema where type='table' and name=?", (table,)
    ).fetchone()
    return int(connection.execute(f"select count(*) from {table}").fetchone()[0]) if exists else 0

operations = rows("select id,kind,target_type,target_id,node_id,operation_version,child_versions,"
                  "input,state,result,status,sequence,attempts,triggered_by,request_id,lock_key,"
                  "started_at,finished_at,created_at,updated_at,dispatched_at,write_nodes,"
                  "executor_accepted_us,executor_result_received_us,executor_result from operations order by id")
for operation in operations:
    for name in ("input", "state", "result", "child_versions", "write_nodes"):
        if operation[name] is not None:
            operation[name] = json.loads(operation[name])

print(json.dumps({
    "journal": connection.execute("PRAGMA journal_mode").fetchone()[0],
    "clusters": rows("select id,name,state,tld from clusters order by id"),
    "nodes": rows("select id,name,cluster_id,status,wireguard_ip,user from nodes order by id"),
    "roles": rows("select id,node_id,cluster_id,role,status,failed_step,error_code from node_roles order by id"),
    "operations": operations,
    "activity": rows("select request_id,command,caller_node_id,caller_ip,status,error_code from activity_log order by id"),
    "counts": {name: optional_count(name) for name in (
        "routes", "jobs", "route_publication_holds", "route_withdrawal_holds",
        "rust_firewall_notices", "rust_cluster_router_unset_notices",
    )},
}, indent=2))
