"""Paired PHP vs Rust proof for Conn Instance alias destroy."""
from collections import Counter
import hashlib
from http.client import HTTPConnection
import json
from pathlib import Path
import re
import sqlite3
import sys
import time
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from relay_cases import check_changed_retry, check_rejections

mode, root_arg, host, owner = sys.argv[1:]
root = Path(root_arg)
fixture = json.loads((root / "destroy-fixture.json").read_text())
capture = root / owner
db = sqlite3.connect("file:/home/orbit/.orbit/gateway.sqlite?mode=ro", uri=True)


def http_req(method, path, body=None, headers=None, source_ip=None):
    src = (source_ip, 0) if source_ip else None
    client = HTTPConnection(host, 18080, timeout=15, source_address=src)
    req_id = str(uuid.uuid4())
    hdrs = {"Accept": "application/json", "X-Orbit-Request-Id": req_id}
    if body is not None:
        hdrs["Content-Type"] = "application/json"
    if headers:
        hdrs.update(headers)
    payload = json.dumps(body) if isinstance(body, (dict, list)) else (body or "")
    client.request(method, path, payload, hdrs)
    resp = client.getresponse()
    raw = resp.read()
    status = resp.status
    client.close()
    data = json.loads(raw) if raw else None
    return status, data, req_id


def mcp_call(tool, arguments):
    status, data, req_id = http_req(
        "POST",
        "/mcp",
        {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": tool, "arguments": arguments},
        },
    )
    assert status == 200, (mode, owner, tool, status, data)
    result = data["result"]
    assert not result.get("isError"), (mode, owner, tool, result)
    body = json.loads(result["content"][0]["text"])
    return body, req_id


def op_row(op_id):
    row = db.execute(
        "select input, write_nodes, state, lock_key, triggered_by from operations where id = ?",
        (op_id,),
    ).fetchone()
    assert row is not None, f"missing operation {op_id}"
    return (
        json.loads(row[0]),
        json.loads(row[1]) if row[1] else None,
        json.loads(row[2]) if row[2] else None,
        row[3],
        row[4],
    )


def normalize_str(s):
    s = re.sub(r"instance-\d+", "instance-<ID>", s)
    s = re.sub(r"route-\d+-router", "route-<RID>-router", s)
    s = re.sub(r"instance-repositories/\d+\.git", "instance-repositories/<ID>.git", s)
    s = re.sub(r"app-instance-\d+", "app-instance-<ID>", s)
    s = re.sub(r"runtime-activations/app-instance/\d+", "runtime-activations/app-instance/<ID>", s)
    s = re.sub(r"vk_\d+_", "vk_<ID>_", s)
    s = re.sub(r"\b(?:sa|cl)-(?:dest|pred)-(?:php|rust)\b", "<CLONE>", s)
    s = re.sub(r"10\.253\.(?:1|93)\.\d+", "10.253.<NET>.<HOST>", s)
    s = re.sub(r":(?:392[1-4]|393[1-2])\b", ":<T3_PORT>", s)
    s = re.sub(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}", "<UUID>", s)
    return s


def normalize_input(val):
    if isinstance(val, dict):
        out = {}
        for k, v in val.items():
            if k == "caddy" and isinstance(v, list):
                items = []
                for item in v:
                    if isinstance(item, dict) and isinstance(item.get("content"), str) and isinstance(item.get("version"), str):
                        expected = hashlib.sha256(item["content"].encode("utf-8")).hexdigest()[:32]
                        assert item["version"] == expected, f"caddy version mismatch: {item['version']} != {expected}"
                        ni = normalize_input(item)
                        ni["version"] = "<caddy_version>"
                        items.append(ni)
                    else:
                        items.append(normalize_input(item))
                out[k] = items
            elif k == "dns" and isinstance(v, list):
                items = []
                for item in v:
                    if isinstance(item, dict) and isinstance(item.get("catalog"), str) and isinstance(item.get("digest"), str):
                        expected = hashlib.sha256(item["catalog"].encode("utf-8")).hexdigest()
                        assert item["digest"] == expected, f"dns digest mismatch: {item['digest']} != {expected}"
                        ni = normalize_input(item)
                        ni["digest"] = "<dns_digest>"
                        items.append(ni)
                    else:
                        items.append(normalize_input(item))
                out[k] = items
            elif k in (
                "instance_id",
                "owner_instance_id",
                "route_id",
                "process_id",
                "intent_id",
                "after_operation_id",
                "removal_id",
                "inventory_digest",
                "source_prepare_id",
            ):
                out[k] = f"<{k}>" if v is not None else None
            elif k == "connection_ids" and isinstance(v, list):
                out[k] = ["<conn_id>" for _ in v]
            else:
                out[k] = normalize_input(v)
        return out
    if isinstance(val, list):
        return [normalize_input(x) for x in val]
    if isinstance(val, str):
        return normalize_str(val)
    return val


def leaf_diffs(a, b, path=""):
    if type(a) is not type(b):
        return [(path, a, b)]
    if isinstance(a, dict):
        diffs = []
        for k in sorted(set(a) | set(b)):
            p = f"{path}.{k}" if path else k
            if k not in a:
                diffs.append((p, "<MISSING>", b[k]))
            elif k not in b:
                diffs.append((p, a[k], "<MISSING>"))
            else:
                diffs.extend(leaf_diffs(a[k], b[k], p))
        return diffs
    if isinstance(a, list):
        if len(a) != len(b):
            return [(path, a, b)]
        diffs = []
        for i, (x, y) in enumerate(zip(a, b)):
            diffs.extend(leaf_diffs(x, y, f"{path}[{i}]"))
        return diffs
    if a != b:
        return [(path, a, b)]
    return []


def verify_peer_and_validation(leg):
    sa = fixture["standalone"]
    target_id = sa[leg]["instance_id"]
    path = f"/api/v1/conn/instances/{target_id}/destroy"
    if leg == "rust":
        check_rejections(host, db, path, "instance", target_id, db.execute("select node_id from instances where id=?", (target_id,)).fetchone()[0])

    # Unknown peer -> 403 peer.identity_unknown
    st, data, _ = http_req(
        "POST",
        path,
        {"acknowledge_unsaved": True},
        {"Idempotency-Key": f"unk-{leg}"},
        source_ip="10.45.0.242",
    )
    assert st == 403 and data["error"]["code"] == "peer.identity_unknown", (leg, "unknown-peer", st, data)

    # Unauthorized active peer -> 403 node_access.required
    st, data, _ = http_req(
        "POST",
        path,
        {"acknowledge_unsaved": True},
        {"Idempotency-Key": f"unauth-{leg}"},
        source_ip="10.45.0.241",
    )
    assert st == 403 and data["error"]["code"] == "node_access.required", (leg, "unauth-peer", st, data)

    # Missing Idempotency-Key -> 422
    st, no_key, _ = http_req("POST", path, {"acknowledge_unsaved": True})
    assert st == 422 and no_key["error"]["code"] == "validation.failed", (leg, "missing-key", st, no_key)

    # Missing acknowledge_unsaved -> 422
    st, no_ack, _ = http_req("POST", path, {}, {"Idempotency-Key": f"no-ack-{leg}"})
    assert st == 422 and no_ack["error"]["code"] == "validation.failed", (leg, "missing-ack", st, no_ack)

    # Non-bool acknowledge_unsaved -> 422
    st, bad_ack, _ = http_req(
        "POST", path, {"acknowledge_unsaved": "true"}, {"Idempotency-Key": f"bad-ack-{leg}"}
    )
    assert st == 422 and bad_ack["error"]["code"] == "validation.failed", (leg, "bad-ack", st, bad_ack)

    # Default instance protected -> 409 instance.default_protected
    st, def_err, _ = http_req(
        "POST",
        f"/api/v1/conn/instances/{sa['default_instance_id']}/destroy",
        {"acknowledge_unsaved": True},
        {"Idempotency-Key": f"def-{leg}-{uuid.uuid4().hex[:6]}"},
    )
    assert st == 409 and def_err["error"]["code"] == "instance.default_protected", (leg, "default", st, def_err)

    # Non-container instance -> 409 instance.not_container
    st, nc_err, _ = http_req(
        "POST",
        f"/api/v1/conn/instances/{sa['non_container_instance_id']}/destroy",
        {"acknowledge_unsaved": True},
        {"Idempotency-Key": f"nc-{leg}-{uuid.uuid4().hex[:6]}"},
    )
    assert st == 409 and nc_err["error"]["code"] == "instance.not_container", (leg, "not-container", st, nc_err)

    # Missing instance -> 404 http.404
    st, miss_err, _ = http_req(
        "POST",
        "/api/v1/conn/instances/99999999/destroy",
        {"acknowledge_unsaved": True},
        {"Idempotency-Key": f"miss-{leg}-{uuid.uuid4().hex[:6]}"},
    )
    assert st == 404 and miss_err["error"]["code"] == "http.404", (leg, "missing", st, miss_err)

    return {
        "missing_key": no_key["error"]["details"],
        "missing_ack": no_ack["error"]["details"],
        "bad_ack": bad_ack["error"]["details"],
        "default_code": def_err["error"]["code"],
        "non_container_code": nc_err["error"]["code"],
        "missing_code": miss_err["error"]["code"],
    }


def frames(path):
    if not path.exists():
        return []
    return [json.loads(line) for line in path.read_text().splitlines()]


if mode == "busy":
    target = fixture["standalone"][owner]["instance_id"]
    key = str(uuid.uuid4())
    st, reply, _ = http_req("POST", f"/api/v1/conn/instances/{target}/destroy",
                            {"acknowledge_unsaved": True}, {"Idempotency-Key": key})
    assert st == 409 and reply["error"]["code"] == "operation.target_busy", (owner, "busy-sync", st)
    assert db.execute("select status, failed_step, error_code from schedules where target_type='instance' and target_id=?",
                      (target,)).fetchall() == [("active", None, None)], (owner, "busy-sync schedule was touched")
    assert not db.execute("select 1 from operations where idempotency_key=?", (key,)).fetchone()
    print("conn-destroy-busy-sync=matched")

elif mode == "schedule-timeout":
    case = json.loads((capture / "cases.json").read_text())["sa_pred_destroy"]
    target = case["instance_id"]
    st, reply, _ = http_req("POST", f"/api/v1/conn/instances/{target}/destroy",
                            {"acknowledge_unsaved": True}, {"Idempotency-Key": case["key"]})
    assert st == 202 and reply["data"]["id"] == case["op"] and reply["data"]["status"] == "failed"
    assert reply["data"]["error_code"] == "swamp.schedule_publish_unavailable", (owner, reply["data"]["error_code"])
    print("conn-destroy-schedule-timeout=matched")

elif mode == "deleted":
    case = json.loads((capture / "cases.json").read_text())["sa_destroy"]
    target = case["instance_id"]
    assert not db.execute("select 1 from instances where id=?", (target,)).fetchone()
    path = f"/api/v1/conn/instances/{target}/destroy"
    for peer, expected in [(None, 202), ("10.45.0.241", 403)]:
        st, reply, _ = http_req("POST", path, {"acknowledge_unsaved": True},
                                {"Idempotency-Key": case["key"]}, source_ip=peer)
        assert st == expected, (owner, "replay-after-delete", st)
        if expected == 202:
            assert reply["data"]["id"] == case["op"] and reply["data"]["status"] == "succeeded"
        else:
            assert reply["error"]["code"] == "node_access.required"
    print("conn-destroy-replay-after-delete=matched")

elif mode == "capture":
    sa = fixture["standalone"]
    cl = fixture["clustered"]
    cases = {}

    cases["validation"] = verify_peer_and_validation(owner)

    # 1. Standalone destroy (HTTP) + same-owner HTTP replay + MCP replay
    sa_target = sa[owner]["instance_id"]
    sa_key = f"sa-dest-{owner}-{uuid.uuid4().hex[:8]}"
    st, data, req_id = http_req(
        "POST",
        f"/api/v1/conn/instances/{sa_target}/destroy",
        {"acknowledge_unsaved": True},
        {"Idempotency-Key": sa_key},
    )
    assert st == 202, (owner, "sa-destroy", st, data)
    sa_op = data["data"]["id"]

    # Same-owner HTTP replay
    st_r, rdata, _ = http_req(
        "POST",
        f"/api/v1/conn/instances/{sa_target}/destroy",
        {"acknowledge_unsaved": True},
        {"Idempotency-Key": sa_key},
    )
    assert st_r == 202 and rdata["data"]["id"] == sa_op, (owner, "sa-replay", st_r, rdata)

    check_changed_retry(host, db, f"/api/v1/conn/instances/{sa_target}/destroy", sa_key, sa_op, b"{}")

    # Same-owner MCP replay
    mcp_res, _ = mcp_call(
        "conn-instance-destroy",
        {"instance_id": sa_target, "Idempotency-Key": sa_key, "acknowledge_unsaved": True},
    )
    assert (mcp_res.get("operation") or mcp_res["data"])["id"] == sa_op, (owner, "sa-mcp-replay", mcp_res)

    cases["sa_destroy"] = {
        "op": sa_op,
        "req_id": req_id,
        "key": sa_key,
        "instance_id": sa_target,
        "route_id": sa[owner]["route_id"],
    }

    # 2. Standalone destroy with queued predecessor instance.complete (HTTP)
    pred_info = sa[f"pred_{owner}"]
    pred_key = f"sa-pred-{owner}-{uuid.uuid4().hex[:8]}"
    st, pdata, preq = http_req(
        "POST",
        f"/api/v1/conn/instances/{pred_info['instance_id']}/destroy",
        {"acknowledge_unsaved": True},
        {"Idempotency-Key": pred_key},
    )
    assert st == 202, (owner, "pred-destroy", st, pdata)
    target = pred_info["instance_id"]
    schedule_id, status = db.execute(
        "select id, status from schedules where target_type='instance' and target_id=?", (target,)
    ).fetchone()
    assert status == "active", (owner, "Schedule changed before queued destroy started", status)
    runtime = op_row(pdata["data"]["id"])[0]["direct_destroy"]["runtime"]
    assert runtime["schedules"] == [{"id": schedule_id, "group": "orbit", "cascade": True}]

    pred_status = db.execute("select status from operations where id = ?", (pred_info["pred_id"],)).fetchone()[0]
    assert pred_status == "cancelled", (owner, "pred-cancelled", pred_status)
    cases["sa_pred_destroy"] = {
        "op": pdata["data"]["id"],
        "req_id": preq,
        "key": pred_key,
        "instance_id": pred_info["instance_id"],
        "pred_id": pred_info["pred_id"],
    }

    # 3. Clustered-with-VPN destroy (MCP fresh admission!)
    cl_target = cl[owner]["instance_id"]
    cl_key = f"cl-dest-{owner}-{uuid.uuid4().hex[:8]}"
    mcp_cl, cl_req = mcp_call(
        "conn-instance-destroy",
        {"instance_id": cl_target, "Idempotency-Key": cl_key, "acknowledge_unsaved": True},
    )
    cl_op = (mcp_cl.get("operation") or mcp_cl["data"])["id"]
    pred = cl[owner]["pred_id"]
    start = db.execute("select status, lock_key, finished_at, cancel_requested_at from operations where id=?", (pred,)).fetchone()
    assert start[:3] == ("running", f"instance:{cl_target}", None) and start[3], (owner, "starting-predecessor", start)
    assert db.execute("select 1 from route_publication_holds where operation_id=?", (pred,)).fetchone()
    assert db.execute("select status,json_extract(input,'$.after_operation_id') from operations where id=?", (cl_op,)).fetchone() == ("waiting", pred)
    print("conn-destroy-starting-predecessor=matched")
    cases["cl_destroy"] = {
        "op": cl_op,
        "req_id": cl_req,
        "key": cl_key,
        "instance_id": cl_target,
        "route_id": cl[owner]["route_id"],
    }

    # 4. When on Rust, replay PHP-admitted destroy key + verify conflict on mismatched body
    if owner == "rust":
        php_cases = json.loads((root / "php" / "cases.json").read_text())
        pc = php_cases["sa_destroy"]
        st, rdata, _ = http_req(
            "POST",
            f"/api/v1/conn/instances/{pc['instance_id']}/destroy",
            {"acknowledge_unsaved": True},
            {"Idempotency-Key": pc["key"]},
        )
        assert st == 202 and rdata["data"]["id"] == pc["op"], ("php->rust replay", st, rdata)
        st_c, cerr, _ = http_req(
            "POST",
            f"/api/v1/conn/instances/{pc['instance_id']}/destroy",
            {"acknowledge_unsaved": False},
            {"Idempotency-Key": pc["key"]},
        )
        assert st_c == 409 and cerr["error"]["code"] == "operation.idempotency_conflict", ("php->rust conflict", st_c, cerr)
        print("conn-destroy-two-owners-php-to-rust=matched")

    # The Rust outbox drains in batches. Keep the subscriber connected until
    # both cancellation updates actually arrive, including the last admission.
    pending = {pred_info["pred_id"], cl[owner]["pred_id"]}
    until = time.monotonic() + 30
    while pending and time.monotonic() < until:
        for frame in frames(capture / "frames.jsonl"):
            if frame["event"] == "operation.updated" and frame["channel"] == "private-orbit":
                pending.discard(json.loads(frame["data"])["id"])
        if pending:
            time.sleep(0.1)
    assert not pending, (owner, "missing predecessor updates", pending)
    (capture / "cases.json").write_text(json.dumps(cases))

elif mode == "outage":
    target = fixture["standalone"]["switchback"]["instance_id"]
    st, data, req_id = http_req(
        "POST",
        f"/api/v1/conn/instances/{target}/destroy",
        {"acknowledge_unsaved": True},
        {"Idempotency-Key": f"outage-{uuid.uuid4().hex[:8]}"},
    )
    assert st == 503 and data["error"]["code"] == "conn.gateway_unavailable", (st, data)
    count = db.execute(
        "select count(*) from activity_log where request_id = ? and error_code = ?",
        (req_id, "conn.gateway_unavailable"),
    ).fetchone()[0]
    assert count == 1, (req_id, count)
    print("conn-destroy-backend-outage=matched")

elif mode == "switchback":
    rust_cases = json.loads((root / "rust" / "cases.json").read_text())
    rc = rust_cases["sa_destroy"]
    st, rdata, _ = http_req(
        "POST",
        f"/api/v1/conn/instances/{rc['instance_id']}/destroy",
        {"acknowledge_unsaved": True},
        {"Idempotency-Key": rc["key"]},
    )
    assert st == 202 and rdata["data"]["id"] == rc["op"], ("rust->php replay", st, rdata)

    # Fresh destroy admitted by PHP after switchback
    sb_id = fixture["standalone"]["switchback"]["instance_id"]
    st, fresh, _ = http_req(
        "POST",
        f"/api/v1/conn/instances/{sb_id}/destroy",
        {"acknowledge_unsaved": True},
        {"Idempotency-Key": f"sb-{uuid.uuid4().hex[:8]}"},
    )
    assert st == 202, ("switchback fresh php destroy", st, fresh)
    print("conn-destroy-switchback=matched")

elif mode == "compare":
    php_cases = json.loads((root / "php" / "cases.json").read_text())
    rust_cases = json.loads((root / "rust" / "cases.json").read_text())

    assert php_cases["validation"] == rust_cases["validation"], (
        "validation mismatch",
        php_cases["validation"],
        rust_cases["validation"],
    )
    print("conn-destroy-peer-and-validation=matched")

    all_failures = []
    for key in ("sa_destroy", "sa_pred_destroy", "cl_destroy"):
        p_in, p_wn, p_st, p_lk, p_tb = op_row(php_cases[key]["op"])
        r_in, r_wn, r_st, r_lk, r_tb = op_row(rust_cases[key]["op"])

        assert p_wn == r_wn, (key, "write_nodes", p_wn, r_wn)
        assert p_lk == r_lk, (key, "lock_key", p_lk, r_lk)
        assert p_tb == r_tb, (key, "triggered_by", p_tb, r_tb)
        assert p_st.get("conn_destroy_caller_node_id") == r_st.get("conn_destroy_caller_node_id"), (
            key,
            "conn_destroy_caller_node_id",
            p_st,
            r_st,
        )

        # Verify DB inventory side effects on both legs
        for leg, c in (("php", php_cases[key]), ("rust", rust_cases[key])):
            inst_status = db.execute("select status from instances where id = ?", (c["instance_id"],)).fetchone()[0]
            assert inst_status == "removing", (key, leg, inst_status)
            if "route_id" in c:
                r_status, r_pub = db.execute(
                    "select status, sites_published from routes where id = ?", (c["route_id"],)
                ).fetchone()
                assert r_status == "retiring" and r_pub == 0, (key, leg, r_status, r_pub)

        if key == "sa_destroy":
            assert len(p_in["direct_destroy"]["database"]["servers"]) == 1
            assert len(r_in["direct_destroy"]["database"]["servers"]) == 1
        elif key == "cl_destroy":
            assert len(p_in["native_destroy"]["route_mutations"]["forward"]["lan"]) > 0
            assert len(r_in["native_destroy"]["route_mutations"]["forward"]["lan"]) > 0
            assert len(p_in["native_destroy"]["route_mutations"]["forward"]["cleanup"]) >= 2
            assert len(r_in["native_destroy"]["route_mutations"]["forward"]["cleanup"]) >= 2

        p_norm = normalize_input(p_in)
        r_norm = normalize_input(r_in)
        diffs = leaf_diffs(p_norm, r_norm)
        if diffs:
            for path, _, _ in diffs[:15]:
                print(f"DIFF {key}.{path}", file=sys.stderr)
            all_failures.append((key, len(diffs)))
    if all_failures:
        raise AssertionError(f"destroy input mismatches: {all_failures}")
    print("conn-destroy-topologies-parity=matched")

    # Reverb parity
    notices = Counter()
    for line in (root / "publishers").read_text().splitlines():
        _, runtime, notice = line.split(" ", 2)
        notices[runtime, *json.loads(notice)] += 1

    batches = {}
    for leg, leg_cases in (("php", php_cases), ("rust", rust_cases)):
        for predecessor, status in [(leg_cases["sa_pred_destroy"]["pred_id"], "cancelled"),
                                    (fixture["clustered"][leg]["pred_id"], "running")]:
            updates = [json.loads(frame["data"])["data"] for frame in frames(root / leg / "frames.jsonl")
                       if frame["event"] == "operation.updated" and frame["channel"] == "private-orbit"
                       and json.loads(frame["data"])["id"] == predecessor]
            assert [(u["status"], u["sequence"]) for u in updates] == [(status, 2)], (leg, predecessor, updates)
        watched_ops = {leg_cases["sa_destroy"]["op"]: "sa_destroy"}
        watched_reqs = {leg_cases["sa_destroy"]["req_id"]: "sa_destroy"}
        batch = []
        for frame in frames(root / leg / "frames.jsonl"):
            event = frame["event"]
            payload = json.loads(frame["data"])
            data = payload["data"]
            ident = payload["id"]
            if event == "operation.created" and ident in watched_ops:
                assert frame["channel"] == "private-orbit"
                assert notices[leg, "orbit", event, ident, data.get("sequence")] == 1, (leg, event, ident)
                data["id"] = payload["id"] = f"op-{watched_ops[ident]}"
                data["target_id"] = "instance"
                payload["at"] = "timestamp"
                batch.append((watched_ops[ident], event, payload))
            elif event == "activity.created" and data.get("request_id") in watched_reqs:
                assert frame["channel"] == "private-orbit"
                assert notices[leg, "orbit", event, ident, None] == 1, (leg, event, ident)
                label = watched_reqs[data["request_id"]]
                data["id"] = payload["id"] = f"act-{label}"
                data["request_id"] = f"req-{label}"
                data["occurred_at"] = "timestamp"
                data["duration_ms"] = 0
                payload["at"] = "timestamp"
                batch.append((label, event, payload))
        batch.sort(key=lambda row: (row[0], row[1]))
        assert [(r[0], r[1]) for r in batch] == [
            ("sa_destroy", "activity.created"),
            ("sa_destroy", "operation.created"),
        ], (leg, [(r[0], r[1]) for r in batch])
        batches[leg] = batch

    assert batches["php"] == batches["rust"], ("reverb frame mismatch", batches["php"], batches["rust"])
    print("conn-destroy-reverb-parity=matched")
