#!/usr/bin/env python3
"""Exercise and compare PHP vs Rust Proof pool drain on the disposable nested Gateway."""

from __future__ import annotations

import http.client
import json
import os
import secrets
import sqlite3
import subprocess
import sys
import time
import uuid
from pathlib import Path

ROOT = Path("/home/orbit/orbit")
APP = ROOT / "apps/gateway"
PHP = "/opt/orbit-runtime/current/php/8.5/bin/php"
DB_PATH = Path("/home/orbit/.orbit/gateway.sqlite")
SETUP_PHP = ROOT / "apps/gateway-rust/swamp/tasks/proof-pool-drain/setup.php"
NODE_HOST = "10.45.0.2"
NESTED_PROJECT = "orbit-instances-nested"


def run_php(*args: str, stdin_text: str | None = None) -> str:
    cmd = ["runuser", "-u", "orbit", "--", PHP, str(SETUP_PHP), *args]
    proc = subprocess.run(
        cmd,
        cwd=str(APP),
        input=stdin_text,
        text=True,
        capture_output=True,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(
            f"setup.php {args} failed ({proc.returncode}):\nSTDOUT:\n{proc.stdout}\nSTDERR:\n{proc.stderr}"
        )
    return proc.stdout


def ssh_node(cmd: str, check: bool = True) -> subprocess.CompletedProcess[str]:
    proc = subprocess.run(
        [
            "runuser",
            "-u",
            "orbit",
            "--",
            "ssh",
            "-o",
            "BatchMode=yes",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            "ConnectTimeout=10",
            "-o",
            "UserKnownHostsFile=/home/orbit/.orbit/ssh/known_hosts",
            "-i",
            "/home/orbit/.orbit/ssh/id_ed25519",
            f"orbit@{NODE_HOST}",
            cmd,
        ],
        stdin=subprocess.DEVNULL,
        text=True,
        capture_output=True,
        check=False,
    )
    if check and proc.returncode != 0:
        raise RuntimeError(
            f"ssh {NODE_HOST} failed ({proc.returncode}): {cmd}\nSTDOUT:\n{proc.stdout}\nSTDERR:\n{proc.stderr}"
        )
    return proc


def ensure_nested_project() -> bool:
    """Ensure orbit-instances-nested exists on nested-app-dev; return True if we created it."""
    existing = ssh_node("sudo -n incus project list -f csv -c n").stdout.splitlines()
    if NESTED_PROJECT in [line.strip() for line in existing]:
        return False
    ssh_node(
        f"sudo -n incus project create {NESTED_PROJECT} "
        "-c features.images=true -c features.networks=false -c features.profiles=true "
        "-c features.storage.volumes=true -c features.storage.buckets=true"
    )
    # Copy default profile from orbit-instances into orbit-instances-nested
    ssh_node(
        f"sudo -n incus profile show --project orbit-instances default | "
        f"sudo -n incus profile edit --project {NESTED_PROJECT} default"
    )
    return True


def launch_nested_container(cname: str, ip: str) -> None:
    ssh_node(
        f"sudo -n incus init --project orbit-instances orbit-instance {cname} -c security.idmap.isolated=true && "
        f"sudo -n incus config device override --project orbit-instances {cname} eth0 ipv4.address={ip} security.acls=orbitinst0-proxy && "
        f"sudo -n incus move --project orbit-instances {cname} --target-project {NESTED_PROJECT} && "
        f"sudo -n incus start --project {NESTED_PROJECT} {cname}"
    )
    # Prepare clean /srv/workspace git repo so TaskEnd workspace read returns clean!
    ssh_node(
        f"sudo -n incus exec --project {NESTED_PROJECT} {cname} -- bash -lc "
        "'mkdir -p /srv/workspace && cd /srv/workspace && "
        "git init -b main && git config user.email proof@orbit.test && git config user.name Orbit && "
        "echo ok > README.md && git add README.md && git commit -m init && "
        "git clone --bare /srv/workspace /tmp/origin.git && git remote add origin /tmp/origin.git && "
        "git fetch origin && git branch --set-upstream-to=origin/main main'"
    )


def container_exists(cname: str) -> bool:
    res = ssh_node(f"sudo -n incus info --project {NESTED_PROJECT} {cname}", check=False)
    return res.returncode == 0


def http_call(
    address: str,
    method: str,
    path: str,
    body: dict | None = None,
    headers: dict[str, str] | None = None,
    source_ip: str | None = None,
) -> tuple[int, dict, dict[str, str]]:
    conn = http.client.HTTPConnection(
        address,
        18080,
        timeout=30,
        source_address=(source_ip, 0) if source_ip else None,
    )
    req_headers = {"Accept": "application/json"}
    raw_body = None
    if body is not None:
        req_headers["Content-Type"] = "application/json"
        raw_body = json.dumps(body)
    if headers:
        req_headers.update(headers)
    try:
        conn.request(method, path, raw_body, req_headers)
        resp = conn.getresponse()
        raw = resp.read().decode()
        resp_headers = {k.lower(): v for k, v in resp.getheaders()}
        parsed = json.loads(raw) if raw.strip() else {}
        return resp.status, parsed, resp_headers
    finally:
        conn.close()


def db_connect() -> sqlite3.Connection:
    conn = sqlite3.connect(str(DB_PATH), timeout=30)
    conn.row_factory = sqlite3.Row
    return conn


def wait_operation(op_id: int, timeout_s: float = 120.0) -> dict:
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        with db_connect() as conn:
            row = conn.execute("select * from operations where id=?", (op_id,)).fetchone()
            assert row is not None, f"Operation {op_id} missing"
            status = row["status"]
            if status == "succeeded":
                return dict(row)
            if status in ("failed", "cancelled", "interrupted"):
                raise RuntimeError(
                    f"Operation {op_id} ({row['kind']}) ended in {status}: error={row['error_code']} result={row['result']}"
                )
        time.sleep(0.5)
    raise RuntimeError(f"Operation {op_id} timed out after {timeout_s}s")


def load_fixture(proof_dir: Path) -> dict:
    return json.loads((proof_dir / "fixture.json").read_text())


def save_fixture(proof_dir: Path, fixture: dict) -> None:
    (proof_dir / "fixture.json").write_text(json.dumps(fixture, indent=2))


def do_setup(proof_dir: Path, address: str) -> None:
    slug = secrets.token_hex(4)
    created_project = ensure_nested_project()
    fixture = json.loads(run_php(slug))
    fixture["created_nested_project"] = created_project
    # Add alias IPs on loopback for ungranted peer and unknown peer refusal checks.
    fixture["unknown_peer_ip"] = "10.45.0.212"
    for ip in (fixture["ungranted_peer_ip"], fixture["unknown_peer_ip"]):
        subprocess.run(
            ["ip", "addr", "add", f"{ip}/32", "dev", "lo"],
            check=False,
            capture_output=True,
        )
    save_fixture(proof_dir, fixture)


def do_leg(proof_dir: Path, address: str, leg: str) -> None:
    fixture = load_fixture(proof_dir)
    slug = fixture["slug"]
    ip = "10.253.1.231" if leg == "php" else "10.253.1.232"

    # Reset drain flag before leg.
    run_php("clear-drain")
    leg_data = json.loads(run_php("seed-leg", slug, leg, ip))
    fixture["all_groups"].extend(
        [leg_data["idle_group"], leg_data["busy_group"], leg_data["proof_group"]]
    )
    fixture["all_instances"].extend(
        [leg_data["idle_instance"], leg_data["busy_instance"], leg_data["proof_instance"]]
    )
    fixture["containers"].append(leg_data["idle_container"])
    fixture[f"leg_{leg}"] = leg_data
    save_fixture(proof_dir, fixture)

    launch_nested_container(leg_data["idle_container"], ip)
    assert container_exists(leg_data["idle_container"]), "Warm container did not start"

    # 1. Unknown peer refusal -> 403 peer.identity_unknown
    s_unk, b_unk, _ = http_call(
        address, "POST", "/api/v1/proof/pool/drain", source_ip=fixture["unknown_peer_ip"]
    )
    assert s_unk == 403, f"{leg} unknown peer expected 403 got {s_unk}: {b_unk}"
    assert b_unk["error"]["code"] == "peer.identity_unknown", b_unk

    # 2. Ungranted active peer refusal -> 403 node_access.required
    s_ung, b_ung, _ = http_call(
        address, "POST", "/api/v1/proof/pool/drain", source_ip=fixture["ungranted_peer_ip"]
    )
    assert s_ung == 403, f"{leg} ungranted peer expected 403 got {s_ung}: {b_ung}"
    assert b_ung["error"]["code"] == "node_access.required", b_ung

    # 3. Disabled tasks extension refusal -> 409 extension.disabled
    run_php("set-extension", "0")
    try:
        s_ext, b_ext, _ = http_call(address, "POST", "/api/v1/proof/pool/drain")
        assert s_ext == 409, f"{leg} disabled ext expected 409 got {s_ext}: {b_ext}"
        assert b_ext["error"]["code"] == "extension.disabled", b_ext
    finally:
        run_php("set-extension", "1")

    # Verify refusals did not set proof.warm_pool_drained
    with db_connect() as conn:
        drained_row = conn.execute(
            "select value from settings where scope_type='gateway' and scope_id=0 and key='proof.warm_pool_drained'"
        ).fetchone()
        assert drained_row is None, f"{leg}: drain flag was set despite refusals"

    # 4. Authorized drain -> 200 OK, no meta key, destroys the idle copy, drops the busy copy and preserves the running proof.
    req_id = str(uuid.uuid4())
    s_ok, b_ok, h_ok = http_call(
        address,
        "POST",
        "/api/v1/proof/pool/drain",
        headers={"X-Orbit-Request-Id": req_id},
    )
    assert s_ok == 200, f"{leg} drain expected 200 got {s_ok}: {b_ok}"
    assert "meta" not in b_ok, f"{leg} unexpected meta key: {b_ok}"
    assert b_ok["data"]["drained"] is True, b_ok
    assert leg_data["idle_instance"] in b_ok["data"]["warm_copies"], b_ok
    assert leg_data["busy_instance"] in b_ok["data"]["warm_copies"], b_ok
    assert leg_data["proof_instance"] in b_ok["data"]["proof_copies"], b_ok
    assert h_ok.get("x-orbit-request-id"), f"{leg} missing x-orbit-request-id"

    # Verify the admitted tasks.cancel and its child instance.destroy succeed!
    with db_connect() as conn:
        cancel_op = conn.execute(
            "select * from operations where kind='tasks.cancel' and target_type='task_group' and target_id=? order by id desc limit 1",
            (leg_data["idle_group"],),
        ).fetchone()
        assert cancel_op is not None, f"{leg}: missing tasks.cancel for idle warm copy"
        assert cancel_op["triggered_by"] == "proof-pool", dict(cancel_op)
        assert cancel_op["request_id"] is None, dict(cancel_op)
        assert cancel_op["idempotency_key"] == f"proof:{leg_data['idle_group']}:tasks.cancel", dict(cancel_op)

        destroy_op = conn.execute(
            "select * from operations where kind='instance.destroy' and target_type='instance' and target_id=? order by id desc limit 1",
            (leg_data["idle_instance"],),
        ).fetchone()
        assert destroy_op is not None, f"{leg}: missing instance.destroy for idle warm copy"
        dropped = dict(
            conn.execute(
                "select id, dropped_at is not null from proof_warm_copies where id in (?,?)",
                (leg_data["idle_warm"], leg_data["busy_warm"]),
            )
        )
        assert dropped.get(leg_data["busy_warm"]) == 1, f"{leg}: busy warm copy was not marked dropped"
        if leg == "rust":
            assert dropped.get(leg_data["idle_warm"]) == 1, f"{leg}: idle warm copy was not marked dropped"
        busy_ops = conn.execute(
            "select id, kind, status from operations where target_type='instance' and target_id=?",
            (leg_data["busy_instance"],),
        )
        assert [tuple(row) for row in busy_ops] == [(leg_data["busy_op"], "instance.create", "running")], leg
        destroy_id = destroy_op["id"]
        cancel_id = cancel_op["id"]

    # Admission is verified. Let the queue run the idle copy's destroy and settle the cancel.
    subprocess.run(["systemctl", "kill", "--kill-whom=all", "--signal=CONT", "orbit-gateway-horizon.service"], check=True)
    wait_operation(destroy_id)
    wait_operation(cancel_id)

    # Container must be gone, idle group cancelled, running proof group still running!
    assert not container_exists(leg_data["idle_container"]), f"{leg}: container still exists after destroy"
    with db_connect() as conn:
        gateway_id = conn.execute("select id from nodes where wireguard_ip=?", (address,)).fetchone()["id"]
        targets = conn.execute(
            "select target_node_id from activity_log where command='proof:pool:drain' and request_id=?", (req_id,)
        ).fetchall()
        assert [row["target_node_id"] for row in targets] == [gateway_id], f"{leg}: incorrect drain Activity target"
        idle_status = conn.execute("select status from tasks where id=?", (leg_data["idle_group"],)).fetchone()["status"]
        proof_status = conn.execute("select status from tasks where id=?", (leg_data["proof_group"],)).fetchone()["status"]
        assert idle_status == "cancelled", f"{leg}: idle group status={idle_status}"
        assert proof_status == "running", f"{leg}: proof group status={proof_status}"

    # 5. Repeat drain (already drained, idle copy gone) -> 200 OK
    s_rep, b_rep, _ = http_call(address, "POST", "/api/v1/proof/pool/drain")
    assert s_rep == 200, f"{leg} repeat drain expected 200 got {s_rep}: {b_rep}"
    assert "meta" not in b_rep, b_rep
    assert b_rep["data"]["drained"] is True, b_rep
    assert leg_data["idle_instance"] not in b_rep["data"]["warm_copies"], b_rep
    assert leg_data["busy_instance"] in b_rep["data"]["warm_copies"], b_rep
    assert leg_data["proof_instance"] in b_rep["data"]["proof_copies"], b_rep

    summary = {
        "unknown_peer": {"status": s_unk, "code": b_unk["error"]["code"]},
        "ungranted_peer": {"status": s_ung, "code": b_ung["error"]["code"]},
        "disabled_extension": {"status": s_ext, "code": b_ext["error"]["code"]},
        "drain": {
            "status": s_ok,
            "has_meta": "meta" in b_ok,
            "drained": b_ok["data"]["drained"],
            "idle_in_warm": leg_data["idle_instance"] in b_ok["data"]["warm_copies"],
            "busy_in_warm": leg_data["busy_instance"] in b_ok["data"]["warm_copies"],
            "proof_in_proof": leg_data["proof_instance"] in b_ok["data"]["proof_copies"],
        },
        "repeat": {
            "status": s_rep,
            "has_meta": "meta" in b_rep,
            "drained": b_rep["data"]["drained"],
            "idle_in_warm": leg_data["idle_instance"] in b_rep["data"]["warm_copies"],
            "busy_in_warm": leg_data["busy_instance"] in b_rep["data"]["warm_copies"],
            "proof_in_proof": leg_data["proof_instance"] in b_rep["data"]["proof_copies"],
        },
        "cancel_op": {
            "triggered_by": "proof-pool",
            "request_id_is_null": True,
            "destroy_succeeded": True,
            "container_gone": True,
            "idle_status": idle_status,
            "proof_status": proof_status,
        },
    }
    (proof_dir / leg / "identity.json").write_text(
        json.dumps(
            {
                "drain_req": req_id,
                "cancel_op": cancel_id,
                "destroy_op": destroy_id,
            }
        )
    )
    (proof_dir / f"summary-{leg}.json").write_text(json.dumps(summary, indent=2))
    print(
        f"pool-drain-{leg}=ok idle_destroy=succeeded busy=dropped-create-running proof=preserved",
        flush=True,
    )


def collect_frames(proof_dir: Path, leg: str) -> list[tuple[str, dict]]:
    capture_dir = proof_dir / leg
    identity = json.loads((capture_dir / "identity.json").read_text())
    publishers: dict[tuple, int] = {}
    if leg == "rust":
        for line in (proof_dir / "rust-publishers").read_text().splitlines():
            key = tuple(json.loads(line))
            publishers[key] = publishers.get(key, 0) + 1
    out: list[tuple[str, dict]] = []
    for line in (capture_dir / "frames.jsonl").read_text().splitlines():
        frame = json.loads(line)
        payload = json.loads(frame["data"])
        data = payload["data"]
        event = frame["event"]
        is_drain = (
            (event.startswith("activity.") and data.get("request_id") == identity["drain_req"])
            or (
                event == "operation.created"
                and payload["id"] in {identity["cancel_op"], identity["destroy_op"]}
            )
            or (
                event == "operation.updated"
                and payload["id"] == identity["cancel_op"]
                and data.get("status") == "running"
            )
        )
        if not is_drain:
            continue
        assert frame["channel"] == "private-orbit", frame
        if leg == "rust":
            pub_key = ("orbit", event, payload["id"], data.get("sequence"))
            assert publishers.get(pub_key, 0) > 0, (pub_key, publishers)
            publishers[pub_key] -= 1
        norm = dict(payload)
        norm_data = dict(data)
        if event.startswith("activity."):
            norm_data.update(
                id=0,
                request_id="req",
                occurred_at="ts",
                duration_ms=None if norm_data.get("duration_ms") is None else 0,
            )
        elif event.startswith("operation."):
            kind_tag = "destroy" if payload["id"] == identity["destroy_op"] else "cancel"
            norm_data.update(id=0, target_id=0, _tag=kind_tag)
        norm.update(id=0, at="ts", data=norm_data)
        out.append((event, norm))
    counts: dict[str, int] = {}
    for ev, _ in out:
        counts[ev] = counts.get(ev, 0) + 1
    assert counts == {
        "activity.created": 1,
        "activity.updated": 1,
        "operation.created": 2,
        "operation.updated": 1,
    }, (leg, counts, out)
    return out


def do_compare(proof_dir: Path) -> None:
    php_summary = json.loads((proof_dir / "summary-php.json").read_text())
    rust_summary = json.loads((proof_dir / "summary-rust.json").read_text())
    assert php_summary == rust_summary, f"Summary mismatch:\nPHP:  {php_summary}\nRUST: {rust_summary}"

    php_frames = collect_frames(proof_dir, "php")
    rust_frames = collect_frames(proof_dir, "rust")
    php_act = [f for f in php_frames if f[0].startswith("activity.")]
    rust_act = [f for f in rust_frames if f[0].startswith("activity.")]
    php_ops = [f for f in php_frames if f[0].startswith("operation.")]
    rust_ops = [f for f in rust_frames if f[0].startswith("operation.")]
    assert php_act == rust_act, f"Reverb activity mismatch:\nPHP:  {php_act}\nRUST: {rust_act}"
    assert php_ops == rust_ops, f"Reverb operation mismatch:\nPHP:  {php_ops}\nRUST: {rust_ops}"
    print("pool-drain-reverb=matched", flush=True)


def do_outage(proof_dir: Path, address: str) -> None:
    with db_connect() as conn:
        before = conn.execute(
            "select count(*) from activity_log where command='proof:pool:drain'"
        ).fetchone()[0]
    status, body, _ = http_call(address, "POST", "/api/v1/proof/pool/drain")
    assert status == 503, f"Outage expected 503 got {status}: {body}"
    assert body["error"]["code"] == "proof.gateway_unavailable", body
    with db_connect() as conn:
        after = conn.execute(
            "select count(*) from activity_log where command='proof:pool:drain'"
        ).fetchone()[0]
    assert after == before + 1, f"Outage expected +1 Activity row, got {after - before}"


def do_switchback(proof_dir: Path, address: str) -> None:
    status, body, _ = http_call(address, "POST", "/api/v1/proof/pool/drain")
    assert status == 200, f"Switchback expected 200 got {status}: {body}"
    assert body["data"]["drained"] is True, body
    assert "meta" not in body, body


def do_cleanup(proof_dir: Path) -> None:
    fixture_path = proof_dir / "fixture.json"
    if not fixture_path.exists():
        return
    fixture = load_fixture(proof_dir)
    for cname in fixture.get("containers", []):
        ssh_node(f"sudo -n incus delete --project {NESTED_PROJECT} --force {cname}", check=False)
    if fixture.get("created_nested_project"):
        ssh_node(f"sudo -n incus project delete {NESTED_PROJECT}", check=False)
    for key in ("ungranted_peer_ip", "unknown_peer_ip"):
        ip = fixture.get(key)
        if ip:
            subprocess.run(
                ["ip", "addr", "del", f"{ip}/32", "dev", "lo"],
                check=False,
                capture_output=True,
            )
    run_php("cleanup", stdin_text=json.dumps(fixture))


def main() -> None:
    proof_dir = Path(sys.argv[1])
    address = sys.argv[2]
    action = sys.argv[3]
    if action == "setup":
        do_setup(proof_dir, address)
    elif action in ("php", "rust"):
        do_leg(proof_dir, address, action)
    elif action == "compare":
        do_compare(proof_dir)
    elif action == "outage":
        do_outage(proof_dir, address)
    elif action == "switchback":
        do_switchback(proof_dir, address)
    elif action == "cleanup":
        do_cleanup(proof_dir)
    else:
        raise ValueError(f"Unknown action: {action}")


if __name__ == "__main__":
    main()
