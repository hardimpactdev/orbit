"""Paired PHP vs Rust proof for Conn Instance alias create and completion."""
from collections import Counter
import hashlib
from http.client import HTTPConnection
import json
from pathlib import Path
import re
import sqlite3
import sys
import uuid

mode, root_arg, host, owner = sys.argv[1:]
root = Path(root_arg)
fixture = json.loads((root / "alias-fixture.json").read_text())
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


def op_input(op_id):
    row = db.execute("select input, write_nodes, state from operations where id = ?", (op_id,)).fetchone()
    assert row is not None, f"missing operation {op_id}"
    return (
        json.loads(row[0]),
        json.loads(row[1]) if row[1] else None,
        json.loads(row[2]) if row[2] else None,
    )


def normalize_input(val, slug):
    """Normalize dynamic per-run identifiers while keeping full structural & topological parity."""
    if isinstance(val, dict):
        out = {}
        for k, v in val.items():
            if k == "dns" and isinstance(v, dict) and isinstance(v.get("catalog"), str) and isinstance(v.get("digest"), str):
                expected = hashlib.sha256(v["catalog"].encode("utf-8")).hexdigest()
                assert v["digest"] == expected, f"dns digest mismatch: {v['digest']} != {expected}"
                norm_dns = normalize_input(v, slug)
                norm_dns["digest"] = "<dns_digest>"
                out[k] = norm_dns
            elif k in (
                "instance_id",
                "route_id",
                "result_route_id",
                "connection_id",
                "intent_id",
                "create_operation_id",
                "prepare_id",
                "bridge_admitted_at",
                "key",
                "version",
                "t3_port",
                "bridge_address",
                "address",
                "public_key",
                "root_certificate",
                "root_sha256",
            ):
                out[k] = f"<{k}>" if v is not None else None
            elif k == "dns" and isinstance(v, list):
                items = []
                for item in v:
                    if isinstance(item, dict) and isinstance(item.get("catalog"), str) and isinstance(item.get("digest"), str):
                        expected = hashlib.sha256(item["catalog"].encode("utf-8")).hexdigest()
                        assert item["digest"] == expected, f"dns artifact digest mismatch: {item['digest']} != {expected}"
                        ni = normalize_input(item, slug)
                        ni["digest"] = "<dns_digest>"
                        items.append(ni)
                    else:
                        items.append(normalize_input(item, slug))
                out[k] = items
            elif k == "port" and isinstance(v, int) and 3800 <= v <= 3999:
                out[k] = "<t3_port>"
            elif k in ("name", "checkout", "source_root", "application", "route_domain", "domain", "root", "url"):
                out[k] = normalize_str(v, slug) if isinstance(v, str) else normalize_input(v, slug)
            elif k == "content" and isinstance(v, str):
                # Normalize instance-specific ids/names/ips/domains in Caddyfiles and drop-ins
                out[k] = normalize_str(v, slug)
            elif k == "sites" and isinstance(v, list):
                out[k] = [normalize_input(x, slug) for x in v]
            elif k == "listen_addresses" and isinstance(v, list):
                out[k] = v
            else:
                out[k] = normalize_input(v, slug)
        return out
    if isinstance(val, list):
        return [normalize_input(x, slug) for x in val]
    if isinstance(val, str):
        return normalize_str(val, slug)
    return val


def normalize_str(s, slug):
    s = re.sub(r"instance-\d+", "instance-<ID>", s)
    s = re.sub(r"database-\d+", "database-<DBID>", s)
    s = re.sub(r"instance-repositories/\d+\.git", "instance-repositories/<ID>.git", s)
    s = re.sub(r"versions/[0-9a-f]{16}", "versions/<VER>", s)
    s = re.sub(r"Orbit Instance \d+", "Orbit Instance <ID>", s)
    s = re.sub(r"app-instance/\d+", "app-instance/<ID>", s)
    s = re.sub(r"INSTANCE_ID=\d+", "INSTANCE_ID=<ID>", s)
    s = re.sub(r"ORBIT_INSTANCE_ID=\d+", "ORBIT_INSTANCE_ID=<ID>", s)
    s = re.sub(r"route-[0-9a-f]{16}", "route-<HEX>", s)
    s = re.sub(r"route_material_\d+", "route_material_<ID>", s)
    s = re.sub(r"\b(?:sa|cl-vpn|cl-novpn)-(?:http|mcp|comp)-(?:php|rust)\b", "<CLONE>", s)
    s = re.sub(r"10\.253\.(?:1|92)\.\d+", "10.253.<NET>.<HOST>", s)
    s = re.sub(r"t3:\d+", "t3:<PORT>", s)
    s = re.sub(r"listen=tcp:10\.45\.0\.\d+:\d+", "listen=tcp:10.45.0.<N>:<PORT>", s)
    s = re.sub(r"route-\d+-router", "route-<RID>-router", s)
    s = re.sub(r"route-\d+\.(?:crt|key)", "route-<ID>.<EXT>", s)
    s = re.sub(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}", "<UUID>", s)
    s = re.sub(r"\b(?:38\d\d|39\d\d)\b", "<T3PORT>", s)
    return s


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
    sa_pid = fixture["standalone"]["project_id"]
    comp_id = fixture["standalone"]["complete"][leg]["instance_id"]
    unauth_ip = fixture["unauth_ip"]
    unknown_ip = fixture["unknown_ip"]

    # Unknown peer -> 403 peer.identity_unknown on create & complete
    for path, body, hdrs in [
        (f"/api/v1/conn/projects/{sa_pid}/instances", {"name": f"unk-{leg}"}, {}),
        (f"/api/v1/conn/instances/{comp_id}/complete", {}, {"Idempotency-Key": f"unk-{leg}"}),
    ]:
        st, payload, _ = http_req("POST", path, body, hdrs, source_ip=unknown_ip)
        assert st == 403 and payload["error"]["code"] == "peer.identity_unknown", (leg, path, st, payload)

    # Unauthorized active peer -> 403 node_access.required on create & complete
    for path, body, hdrs in [
        (f"/api/v1/conn/projects/{sa_pid}/instances", {"name": f"unauth-{leg}"}, {}),
        (f"/api/v1/conn/instances/{comp_id}/complete", {}, {"Idempotency-Key": f"unauth-{leg}"}),
    ]:
        st, payload, _ = http_req("POST", path, body, hdrs, source_ip=unauth_ip)
        assert st == 403 and payload["error"]["code"] == "node_access.required", (leg, path, st, payload)

    # Validation: create with default alias -> 422
    st, create_val, _ = http_req("POST", f"/api/v1/conn/projects/{sa_pid}/instances", {"name": "default"})
    assert st == 422 and create_val["error"]["code"] == "validation.failed", (leg, st, create_val)

    # Validation: complete without Idempotency-Key -> 422
    st, comp_nokey, _ = http_req("POST", f"/api/v1/conn/instances/{comp_id}/complete", {})
    assert st == 422 and comp_nokey["error"]["code"] == "validation.failed", (leg, st, comp_nokey)

    # Validation: complete with extra body field -> 422
    st, comp_body, _ = http_req(
        "POST",
        f"/api/v1/conn/instances/{comp_id}/complete",
        {"extra": 1},
        {"Idempotency-Key": f"bad-body-{leg}-{uuid.uuid4().hex[:6]}"},
    )
    assert st == 422 and comp_body["error"]["code"] == "validation.failed", (leg, st, comp_body)

    return {
        "create_default_details": create_val["error"]["details"],
        "complete_nokey_details": comp_nokey["error"]["details"],
        "complete_body_message": comp_body["error"]["message"],
    }


def frames(path):
    if not path.exists():
        return []
    return [json.loads(line) for line in path.read_text().splitlines()]


if mode == "capture-create":
    sa = fixture["standalone"]
    cl = fixture["clustered"]
    cases = {}

    # 1. Standalone create (HTTP) with PgSQL + Valkey + shared DB + Laravel Route
    sa_key = f"sa-create-{owner}-{uuid.uuid4().hex[:8]}"
    sa_name = f"sa-http-{owner}"
    st, data, req_id = http_req(
        "POST",
        f"/api/v1/conn/projects/{sa['project_id']}/instances",
        {"name": sa_name},
        {"Idempotency-Key": sa_key},
    )
    assert st == 202, (owner, "sa-http-create", st, data)
    sa_op = data["data"]["id"]
    cases["sa_create_http"] = {
        "op": sa_op,
        "req_id": req_id,
        "key": sa_key,
        "project_id": sa["project_id"],
        "name": sa_name,
    }

    # Same-owner replay check
    st_r, data_r, _ = http_req(
        "POST",
        f"/api/v1/conn/projects/{sa['project_id']}/instances",
        {"name": sa_name},
        {"Idempotency-Key": sa_key},
    )
    assert st_r == 202 and data_r["data"]["id"] == sa_op, (owner, "sa-replay", st_r, data_r)

    # 2. Standalone create (MCP)
    sa_mcp_key = f"sa-mcp-create-{owner}-{uuid.uuid4().hex[:8]}"
    sa_mcp_name = f"sa-mcp-{owner}"
    mcp_res, mcp_req = mcp_call(
        "conn-instance-create",
        {"project": sa["project_id"], "Idempotency-Key": sa_mcp_key, "name": sa_mcp_name},
    )
    sa_mcp_op = (mcp_res.get("operation") or mcp_res["data"])["id"]
    cases["sa_create_mcp"] = {"op": sa_mcp_op, "req_id": mcp_req, "key": sa_mcp_key}

    # 3. Clustered-with-VPN create (HTTP)
    cl_vpn_key = f"cl-vpn-create-{owner}-{uuid.uuid4().hex[:8]}"
    cl_vpn_name = f"cl-vpn-http-{owner}"
    st, cl_data, cl_req = http_req(
        "POST",
        f"/api/v1/conn/projects/{cl['project_id']}/instances",
        {"name": cl_vpn_name},
        {"Idempotency-Key": cl_vpn_key},
    )
    assert st == 202, (owner, "cl-vpn-create", st, cl_data)
    cases["cl_vpn_create"] = {"op": cl_data["data"]["id"], "req_id": cl_req, "key": cl_vpn_key}

    (capture / "cases.json").write_text(json.dumps(cases))

elif mode == "capture-complete":
    sa = fixture["standalone"]
    cl = fixture["clustered"]
    cases = json.loads((capture / "cases.json").read_text())

    # 1. Standalone complete (HTTP + MCP replay)
    comp_inst = sa["complete"][owner]["instance_id"]
    comp_key = f"sa-complete-{owner}-{uuid.uuid4().hex[:8]}"
    st, cdata, creq = http_req(
        "POST",
        f"/api/v1/conn/instances/{comp_inst}/complete",
        {},
        {"Idempotency-Key": comp_key},
    )
    assert st == 202, (owner, "sa-http-complete", st, cdata)
    comp_op = cdata["data"]["id"]
    mcp_comp, _ = mcp_call(
        "conn-instance-complete",
        {"instance_id": comp_inst, "Idempotency-Key": comp_key},
    )
    assert (mcp_comp.get("operation") or mcp_comp["data"])["id"] == comp_op, (owner, "sa-mcp-complete-replay", mcp_comp)
    cases["sa_complete"] = {"op": comp_op, "req_id": creq, "key": comp_key, "instance_id": comp_inst}

    # 2. Clustered-with-VPN complete (HTTP)
    cl_vpn_comp_inst = cl["complete_vpn"][owner]["instance_id"]
    cl_vpn_comp_key = f"cl-vpn-comp-{owner}-{uuid.uuid4().hex[:8]}"
    st, cl_cdata, cl_creq = http_req(
        "POST",
        f"/api/v1/conn/instances/{cl_vpn_comp_inst}/complete",
        {},
        {"Idempotency-Key": cl_vpn_comp_key},
    )
    assert st == 202, (owner, "cl-vpn-complete", st, cl_cdata)
    cases["cl_vpn_complete"] = {"op": cl_cdata["data"]["id"], "req_id": cl_creq, "key": cl_vpn_comp_key}

    # 3. Peer refusals & validation
    cases["validation"] = verify_peer_and_validation(owner)

    # 4. Cross-owner retry when running on Rust: replay PHP-admitted keys!
    if owner == "rust":
        php_cases = json.loads((root / "php" / "cases.json").read_text())
        pc = php_cases["sa_create_http"]
        st, rdata, _ = http_req(
            "POST",
            f"/api/v1/conn/projects/{pc['project_id']}/instances",
            {"name": pc["name"]},
            {"Idempotency-Key": pc["key"]},
        )
        assert st == 202 and rdata["data"]["id"] == pc["op"], ("php->rust create replay", st, rdata)
        st_c, c_err, _ = http_req(
            "POST",
            f"/api/v1/conn/projects/{pc['project_id']}/instances",
            {"name": "different-name"},
            {"Idempotency-Key": pc["key"]},
        )
        assert st_c == 409 and c_err["error"]["code"] == "operation.idempotency_conflict", (
            "php->rust create conflict",
            st_c,
            c_err,
        )
        pcomp = php_cases["sa_complete"]
        st, rcdata, _ = http_req(
            "POST",
            f"/api/v1/conn/instances/{pcomp['instance_id']}/complete",
            {},
            {"Idempotency-Key": pcomp["key"]},
        )
        assert st == 202 and rcdata["data"]["id"] == pcomp["op"], ("php->rust complete replay", st, rcdata)
        print("conn-aliases-two-owners-php-to-rust=matched")

    (capture / "cases.json").write_text(json.dumps(cases))

elif mode == "capture-novpn-create":
    cl = fixture["clustered"]
    cases = json.loads((capture / "cases.json").read_text())
    cl_key = f"cl-novpn-create-{owner}-{uuid.uuid4().hex[:8]}"
    cl_name = f"cl-novpn-http-{owner}"
    st, data, req = http_req(
        "POST",
        f"/api/v1/conn/projects/{cl['project_id']}/instances",
        {"name": cl_name},
        {"Idempotency-Key": cl_key},
    )
    assert st == 202, (owner, "cl-novpn-create", st, data)
    cases["cl_novpn_create"] = {"op": data["data"]["id"], "req_id": req, "key": cl_key}
    (capture / "cases.json").write_text(json.dumps(cases))

elif mode == "capture-novpn-complete":
    cl = fixture["clustered"]
    cases = json.loads((capture / "cases.json").read_text())
    comp_inst = cl["complete_novpn"][owner]["instance_id"]
    comp_key = f"cl-novpn-comp-{owner}-{uuid.uuid4().hex[:8]}"
    st, cdata, creq = http_req(
        "POST",
        f"/api/v1/conn/instances/{comp_inst}/complete",
        {},
        {"Idempotency-Key": comp_key},
    )
    assert st == 202, (owner, "cl-novpn-complete", st, cdata)
    cases["cl_novpn_complete"] = {"op": cdata["data"]["id"], "req_id": creq, "key": comp_key}
    (capture / "cases.json").write_text(json.dumps(cases))

elif mode == "offline":
    sa = fixture["standalone"]
    comp_inst = sa["complete"]["rust"]["instance_id"]
    for path, body, hdrs in [
        (f"/api/v1/conn/projects/{sa['project_id']}/instances", {"name": "offline-clone"}, {"Idempotency-Key": "offline-create"}),
        (f"/api/v1/conn/instances/{comp_inst}/complete", {}, {"Idempotency-Key": "offline-complete"}),
    ]:
        st, payload, req_id = http_req("POST", path, body, hdrs)
        assert st == 503 and payload["error"]["code"] == "conn.gateway_unavailable", (path, st, payload)
        count = db.execute(
            "select count(*) from activity_log where request_id = ? and error_code = ?",
            (req_id, "conn.gateway_unavailable"),
        ).fetchone()[0]
        assert count == 1, (path, req_id, count)
    print("conn-aliases-backend-outage=matched")

elif mode == "switchback":
    # Replay Rust-admitted create & complete keys on PHP!
    rust_cases = json.loads((root / "rust" / "cases.json").read_text())
    rc = rust_cases["sa_create_http"]
    st, rdata, _ = http_req(
        "POST",
        f"/api/v1/conn/projects/{rc['project_id']}/instances",
        {"name": rc["name"]},
        {"Idempotency-Key": rc["key"]},
    )
    assert st == 202 and rdata["data"]["id"] == rc["op"], ("rust->php create replay", st, rdata)
    rcomp = rust_cases["sa_complete"]
    st, rcdata, _ = http_req(
        "POST",
        f"/api/v1/conn/instances/{rcomp['instance_id']}/complete",
        {},
        {"Idempotency-Key": rcomp["key"]},
    )
    assert st == 202 and rcdata["data"]["id"] == rcomp["op"], ("rust->php complete replay", st, rcdata)

    # Fresh create admitted by PHP after switchback
    st, fresh, _ = http_req(
        "POST",
        f"/api/v1/conn/projects/{rc['project_id']}/instances",
        {"name": "sa-switchback-php"},
        {"Idempotency-Key": f"switchback-{uuid.uuid4().hex[:8]}"},
    )
    assert st == 202, ("switchback fresh php create", st, fresh)
    print("conn-aliases-switchback=matched")

elif mode == "compare":
    php_cases = json.loads((root / "php" / "cases.json").read_text())
    rust_cases = json.loads((root / "rust" / "cases.json").read_text())

    # 1. Validation & peer refusal parity
    assert php_cases["validation"] == rust_cases["validation"], (
        "validation mismatch",
        php_cases["validation"],
        rust_cases["validation"],
    )
    print("conn-aliases-peer-and-validation=matched")

    # 2. Deep input parity across standalone, clustered-with-VPN, and clustered-no-VPN
    all_failures = []
    for key, slug in [
        ("sa_create_http", fixture["standalone"]["project_slug"]),
        ("sa_complete", fixture["standalone"]["project_slug"]),
        ("cl_vpn_create", fixture["clustered"]["project_slug"]),
        ("cl_vpn_complete", fixture["clustered"]["project_slug"]),
        ("cl_novpn_create", fixture["clustered"]["project_slug"]),
        ("cl_novpn_complete", fixture["clustered"]["project_slug"]),
    ]:
        p_in, p_wn, _ = op_input(php_cases[key]["op"])
        r_in, r_wn, _ = op_input(rust_cases[key]["op"])

        # Verify key topology invariants before normalization
        if key == "sa_create_http":
            assert p_in["direct_provisioning"]["server_database"] is not None
            assert r_in["direct_provisioning"]["server_database"] is not None
            assert p_in["direct_provisioning"]["server_valkey"] is not None
            assert r_in["direct_provisioning"]["server_valkey"] is not None
            assert "ANALYTICS_HOST" in p_in["environment_clone"]["shared"]
            assert "ANALYTICS_HOST" in r_in["environment_clone"]["shared"]
            assert p_in.get("route_create") is not None and r_in.get("route_create") is not None
        elif key == "cl_vpn_create":
            assert len(p_in["route_create"]["lan"]) > 0 and len(r_in["route_create"]["lan"]) > 0
            assert len(p_in["route_create"]["dns"]) > 0 and len(r_in["route_create"]["dns"]) > 0
        elif key == "cl_novpn_create":
            assert len(p_in["route_create"]["lan"]) > 0 and len(r_in["route_create"]["lan"]) > 0
            assert len(p_in["route_create"]["dns"]) == 0 and len(r_in["route_create"]["dns"]) == 0

        assert p_wn == r_wn, (key, "write_nodes mismatch", p_wn, r_wn)
        p_norm = normalize_input(p_in, slug)
        r_norm = normalize_input(r_in, slug)
        if "participant_node_ids" in p_norm and isinstance(p_norm["participant_node_ids"], list):
            p_norm["participant_node_ids"] = sorted(p_norm["participant_node_ids"])
        if "participant_node_ids" in r_norm and isinstance(r_norm["participant_node_ids"], list):
            r_norm["participant_node_ids"] = sorted(r_norm["participant_node_ids"])
        diffs = leaf_diffs(p_norm, r_norm)
        if diffs:
            for path, pv, rv in diffs[:15]:
                print(f"DIFF {key}.{path}:", file=sys.stderr)
                print("  PHP :", json.dumps(pv, sort_keys=True)[:600], file=sys.stderr)
                print("  RUST:", json.dumps(rv, sort_keys=True)[:600], file=sys.stderr)
            all_failures.append((key, len(diffs)))
    if all_failures:
        raise AssertionError(f"input mismatches: {all_failures}")
    print("conn-aliases-topologies-parity=matched")

    # 3. Reverb parity: compare operation.created and activity.created frames for standalone create & complete
    notices = Counter()
    for line in (root / "publishers").read_text().splitlines():
        _, runtime, notice = line.split(" ", 2)
        notices[runtime, *json.loads(notice)] += 1

    batches = {}
    for leg, leg_cases in (("php", php_cases), ("rust", rust_cases)):
        watched_ops = {
            leg_cases["sa_create_http"]["op"]: "create",
            leg_cases["sa_complete"]["op"]: "complete",
        }
        watched_reqs = {
            leg_cases["sa_create_http"]["req_id"]: "create",
            leg_cases["sa_complete"]["req_id"]: "complete",
        }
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
                if isinstance(data.get("properties"), dict) and isinstance(data["properties"].get("input"), dict):
                    inp = data["properties"]["input"]
                    if "name" in inp:
                        inp["name"] = "<CLONE>"
                payload["at"] = "timestamp"
                batch.append((label, event, payload))
        batch.sort(key=lambda row: (row[0], row[1]))
        assert [(r[0], r[1]) for r in batch] == [
            ("complete", "activity.created"),
            ("complete", "operation.created"),
            ("create", "activity.created"),
            ("create", "operation.created"),
        ], (leg, [(r[0], r[1]) for r in batch])
        batches[leg] = batch

    assert batches["php"] == batches["rust"], ("reverb frame mismatch", batches["php"], batches["rust"])
    print("conn-aliases-reverb-parity=matched")
else:
    raise SystemExit(f"unknown mode: {mode}")
