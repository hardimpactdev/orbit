#!/usr/bin/env python3
"""Exercise the ordinary API from each isolated fixture's WireGuard peer."""
import json
import re
import subprocess
import sys
import time
import urllib.error
import urllib.request
import ssl
import sqlite3
import uuid
from pathlib import Path


class BaselineError(Exception):
    pass


def require(condition, message):
    if not condition:
        raise BaselineError(message)


def adapter(fixture, action, payload=None):
    result = subprocess.run(
        [str(fixture / "fixture"), action],
        cwd=fixture, capture_output=True, timeout=555 if action == "proof" else 90, check=True,
        input=None if payload is None else json.dumps(payload).encode(),
    )
    return json.loads(result.stdout)


def request(base, path, expected, method="GET", body=None, key=None):
    headers = {"Accept": "application/json"}
    if body is not None:
        headers["Content-Type"] = "application/json"
    if key is not None:
        headers["Idempotency-Key"] = key
    req = urllib.request.Request(
        base.rstrip("/") + "/api/v1/" + path,
        data=None if body is None else json.dumps(body).encode(),
        headers=headers, method=method,
    )
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with opener.open(req, timeout=12) as response:
        require(response.status == expected, "Unexpected HTTP status")
        return json.load(response)["data"]


def reverb_records(fixture, operation_id, command):
    with sqlite3.connect(fixture / "gateway.sqlite") as db:
        rows = db.execute(
            "select id,request_id,status,properties,target_node_id,subject_id from activity_log where command=? order by id",
            (command,),
        ).fetchall()
    require(len(rows) == 3 and len({row[1] for row in rows}) == 3, "Expected one Activity per request")
    require(all(row[2] == "succeeded" and json.loads(row[3]) == {"input": []} and row[4:] == (None, None)
                for row in rows), "Tool Activity differs from its stock projection")
    activities = {row[0]: (i, row[1]) for i, row in enumerate(rows)}
    feed = fixture / "reverb.jsonl"
    for _ in range(100):
        records = [json.loads(line) for line in feed.read_text().splitlines()] if feed.exists() else []
        operation_events = [record for record in records if record["type"].startswith("operation.")
                            and record["id"] == operation_id]
        activity_events = [record for record in records if record["type"].startswith("activity.")
                           and record["id"] in activities]
        if len(activity_events) >= 6 and any(record["data"]["status"] == "succeeded" for record in operation_events):
            break
        time.sleep(0.1)
    require(len(activity_events) == 6, "Expected two Reverb Activity events per request")
    require(operation_events and operation_events[0]["type"] == "operation.created"
            and operation_events[-1]["data"]["status"] == "succeeded", "Missing Operation snapshots")
    for record in activity_events:
        data = record["data"]
        logical_id, request_id = activities[record["id"]]
        require(data["request_id"] == request_id, "Reverb Activity request ID differs from the store")
        data["id"] = record["id"] = logical_id
        data["request_id"] = str(logical_id)
        data["duration_ms"] = data["duration_ms"] is not None
        del data["occurred_at"]
    for record in operation_events:
        record["data"]["id"] = record["id"] = 0
    for record in operation_events + activity_events:
        require(bool(record.pop("at")), "Missing Reverb event timestamp")
    return {"operation": operation_events, "activity": activity_events}


def run(fixture, case, owner):
    config = json.loads((fixture / "config.json").read_text())
    require(config["owner"] == owner, "Fixture owner mismatch")
    require(config["case"] == case, "Fixture case mismatch")
    reverb = (fixture / "reverb-pair").is_file()
    execution_owner = "rust" if reverb else owner
    oversized = config.get("oversized_plan", False)
    interruption = config.get("release_scenario")
    terminal = "failed" if oversized or interruption else "succeeded"
    retained = interruption == "after-publication"
    before = adapter(fixture, "observe")
    require(before["qualified"] is True, "Fixture qualification failed")

    def api(path, expected, method="GET", body=None, key=None):
        response = adapter(fixture, "request", [path, expected, method, body, key])
        require("http_error" not in response, f"Gateway HTTP status {response.get('http_error')}")
        return response

    key = str(uuid.uuid4())
    node = int(config["node_id"])
    if case == "cluster.router_set":
        require(before["router_ids"] == [] and before["apt_indexes"] == []
                and before["package_versions"] == dict.fromkeys(("caddy", "openssl"), "99.0+orbitproof1"),
                "Expected an empty Router assignment set and prequalified older packages")
        path = f'clusters/{int(config["cluster_id"])}/router/{node}'
        method, body = "PUT", None
    elif case == "tool.apt_repository_add":
        require(before["repository_id"] is None and before["fixtures_present"] == [],
                "Expected absent repository record and files")
        path, method = "apt-repositories", "POST"
        body = {"node_id": node, "name": config["name"], "definition": config["definition"]}
    elif case == "tool.install":
        path, method = "tools", "POST"
        body = {"node_id": node, "manager": "apt", "package": "orbit-proof-fixture", "desired_version": "1.0.0"}
    elif case == "tool.update":
        path, method, body = "tools/1/update", "POST", {"desired_version": "2.0.0"}
    elif case == "tool.remove":
        path, method, body = "tools/1", "DELETE", None
    elif case == "tool.converge":
        path, method, body = f"nodes/{node}/tools/converge", "POST", {"tool_ids": [1, 2]}
    elif case == "tool.release":
        require(not before["link_present"], "Expected an absent release link")
        path, method = "tools", "POST"
        body = {"node_id": node, "manager": "release", "package": config["package"]}
    else:
        require(before["repository_id"] == int(config["repository_id"])
                and before["fixtures_present"] == ["key", "preferences", "source"],
                "Expected an existing repository record and three files")
        path = f'apt-repositories/{int(config["repository_id"])}'
        method, body = "DELETE", None

    started = time.monotonic()
    admitted = api(path, 202, method, body, key)
    identifier = int(admitted["id"])
    require(admitted["kind"] == case, "Unexpected Operation kind")
    if owner == "rust" and case in ("tool.install", "tool.remove", "tool.update", "tool.converge") and not oversized:
        require(adapter(fixture, "observe")["operation_owner"] == "rust", "Rust admission did not bind the Tool plan")
    if interruption:
        gate_deadline = time.monotonic() + 180
        while not (fixture / "publication/reached").exists():
            require(time.monotonic() < gate_deadline, "Publication gate was not reached")
            time.sleep(.2)
        try:
            for _ in range(2):
                at_gate = adapter(fixture, "observe")
                require(at_gate["status"] == "running" and at_gate["held"],
                        "Release did not hold the manager during publication")
                require(at_gate["publication_sent"] == (owner == "rust"),
                        "Expected an unsettled Rust publication order")
                require(at_gate["prepared_trees"] == 1 and at_gate["archives"] == 1
                        and at_gate["link_present"] == retained,
                        "Fixture did not stop on the requested side of publication")
                time.sleep(1)
        finally:
            (fixture / "publication/resume").touch()
    deadline = started + 300
    while time.monotonic() < deadline:
        if owner == "php" or oversized:
            adapter(fixture, "reconcile")
        operation = api(f"operations/{identifier}", 200)
        if operation["status"] == terminal:
            break
        require(operation["status"] not in {"succeeded", "failed", "cancelled", "interrupted"},
                f"Operation reached {operation['status']}: {operation.get('error_code')}")
        time.sleep(2)
    else:
        raise BaselineError("Operation polling deadline elapsed")

    replay = api(path, 202, method, body, key)
    require(replay["id"] == identifier and replay["kind"] == case,
            "Keyed replay selected a different Operation")
    if case == "tool.apt_repository_remove":
        # The public Gateway tool dispatches the same DELETE with the same retry key.
        body = json.dumps({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "tool-apt-repository-remove", "arguments": {
                "repository": int(config["repository_id"]), "Idempotency-Key": key,
            }},
        }).encode()
        call = urllib.request.Request("https://127.0.0.2/mcp", method="POST", data=body, headers={
            "Content-Type": "application/json", "Accept": "application/json, text/event-stream",
        })
        tls = ssl.create_default_context(cafile=str(fixture / "cert.pem"))
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), urllib.request.HTTPSHandler(context=tls))
        with opener.open(call, timeout=12) as response:
            tool = json.load(response)["result"]
        require(not tool.get("isError"), "MCP repository removal replay failed")
        operation_data = json.loads(tool["content"][0]["text"])["operation"]
        require(operation_data["id"] == identifier, "MCP replay selected a different Operation")
        if owner == "rust":
            trace = (fixture / "rust-ingress.log").read_text().splitlines()
            replies = [json.loads(line.split(" ", 1)[1]) for line in trace if line.startswith("family-ingress ")]
            require(sum(row[:2] == ["DELETE", "/api/v1/" + path] and row[-1] == 202 for row in replies) == 3,
                    "Expected the original and both replays at the Rust ingress")
    after = adapter(fixture, "observe")
    require(after["operation_owner"] == ("php" if oversized else execution_owner), "The requested worker did not own the Operation")
    require(after["neighbors_digest"] == before["neighbors_digest"], "Neighbor resources changed")
    result = operation["result"]
    if oversized:
        require(operation["error_code"] == "tool.removal_plan_unsafe", "Unexpected stock removal refusal")
        require(after["membership"] == ["failed", "1.0.0", 1]
                and after["package_state"] == before["package_state"] and after["conffile"] == before["conffile"],
                "Oversized plan changed package state or ownership")
        if owner == "rust":
            require(json.loads((fixture / "plan-limit.json").read_text()) == {"code": "apt.plan_too_large"},
                    "Executor did not report the reply limit")
    elif case == "cluster.router_set":
        require(all(result[field] is True for field in ("ready", "selected", "cleanup_complete")),
                "Incomplete Router projection")
        require(after["router_ids"] == [node] and after["packages_at_floor"]
                and after["artifact_digest"] == config["artifact_digest"]
                and after["apt_indexes"] == ["apt", "apt-extra"]
                and after["package_versions"] == dict.fromkeys(("caddy", "openssl"), "99.0+orbitproof2"),
                "Unexpected Router assignment, packages or artifact")
    elif case in ("tool.install", "tool.remove", "tool.update", "tool.converge"):
        want = "1.0.0" if case == "tool.install" else "2.0.0"
        require(after["held_neighbor"] and after["manager_active"] and after["staging_leftovers"] == 0,
                "Neighbor, manager, or staging changed")
        require(after["conffile"] == ("fixture default" if case == "tool.install" else "fixture local conffile"),
                "Conffile behavior differed")
        require(result.get("outcome") == "applied", "Unexpected package outcome")
        if case == "tool.remove":
            require(after["membership"] is None and after["package_state"] == "deinstall ok config-files 1.0.0",
                    "Physical removal did not retain the conffile")
        else:
            require(after["membership"] == ["installed", want, 1]
                    and after["package_state"] == f"install ok installed {want}", "Package or membership differed")
        if case == "tool.converge":
            require(result["changed"] == 1 and result["cleanup_complete"] is True
                    and result["release_operations"] == [] and result["tools"] == [
                        {"id": 1, "status": "installed", "installed_version": "2.0.0"},
                        {"id": 2, "status": "installed", "installed_version": "1.0.0"},
                    ], "Converge report differed")
    elif interruption:
        require(operation["error_code"] == "tool.release_failed" and
                result == {"outcome": "failed", "installed_version": None, "error_code": "tool.release_failed"},
                "Unexpected interrupted release projection")
        require(after["tool_status"] == "failed"
                and after["tool_failure"] == ["install", "tool.release_failed", None],
                "Interrupted release lost the failed install intent")
        require(not after["held"] and after["archives"] == 0 and after["staging_leftovers"] == 0,
                "Terminal interruption left a hold or unowned release files")
        require(after["prepared_trees"] == int(retained) and after["link_present"] == retained,
                "Interruption retired or retained the wrong version tree")
        if retained:
            require(after["link_matches"] and after["markers_match"]
                    and after["binary_digest"] == config["binary_digest"],
                    "Retained release link or binary did not match the admitted pin")
    elif case == "tool.release":
        require(result.get("outcome") == "installed" and result.get("installed_version") == config["version"]
                and result.get("error_code") is None, "Unexpected release projection")
        require(after["link_matches"] and after["markers_match"] and after["binary_digest"] == config["binary_digest"]
                and after["tool_status"] == "installed" and after["manager_status"] == "active"
                and after["staging_leftovers"] == 0, "Release effects were incomplete")
    else:
        require(after["dpkg_digest"] == before["dpkg_digest"], "Package state changed")
        if case == "tool.apt_repository_add":
            require(result["status"] == "ready" and after["repository_status"] == "ready"
                    and after["fixtures_present"] == ["key", "preferences", "source"]
                    and after["publication_matches"] is True and after["index_visible"] is True,
                    "Repository publication or index is incomplete")
        else:
            require(result["status"] == "removed" and after["repository_id"] is None
                    and after["fixtures_present"] == [] and after["index_digest"] == before["index_digest"],
                    "Repository withdrawal is incomplete or refreshed indexes")
        require(result["repository"] == config["name"] and result["error_code"] is None,
                "Unexpected repository projection")
    wire = json.loads(subprocess.check_output(
        [sys.executable, str(fixture / "check-wire.py"), "tool.remove-oversized" if oversized else interruption or case, execution_owner, str(identifier), str(fixture / "wire.log")],
        timeout=5,
    ))
    broadcasts = reverb_records(fixture, identifier, "tool:apt-repository-remove") if reverb else None
    return {"case": case, "owner": owner, "http": 202, "terminal": terminal,
            **({"broadcasts": broadcasts} if reverb else {}), "wire": wire,
            **({"scenario": "oversized-plan", "public_error": operation["error_code"],
                **({"executor_error": "apt.plan_too_large"} if owner == "rust" else {})} if oversized else {}),
            **({"scenario": interruption, "hold_verified": True, "tree_retained": retained,
                "archive_leftovers": after["archives"], "terminal_hold": after["held"],
                "public_error": operation["error_code"], "tool_status": after["tool_status"],
                "manager_status": after["manager_status"]} if interruption else {}),
            **({"package_versions_before": before["package_versions"], "package_versions_after": after["package_versions"],
                "apt_indexes": after["apt_indexes"]} if case == "cluster.router_set" else {}),
            "replay": True, "effects_verified": True, "result": result,
            "elapsed_seconds": round(time.monotonic() - started, 3)}


def fixture_path(name):
    require(re.fullmatch(r"slice-a-[a-z0-9][a-z0-9-]{0,32}", name), "Invalid fixture name")
    fixture = Path(__file__).resolve().parent / "fixtures" / name
    require(fixture.is_dir() and not fixture.is_symlink(), "Missing fixture directory")
    return fixture


def main():
    if sys.argv[1:] == ["request"]:
        config = json.loads(Path("config.json").read_text())
        try:
            print(json.dumps(request(config["url"], *json.load(sys.stdin))))
        except urllib.error.HTTPError as error:
            print(json.dumps({"http_error": error.code}))
        return
    if len(sys.argv) == 5 and sys.argv[1] == "leg":
        _, case, fixture, owner = sys.argv[1:]
        print(json.dumps(run(Path(fixture), case, owner)))
        return
    action, case, first, second, *scenario = sys.argv[1:]
    selected = scenario[0] if scenario and scenario[0] != "standard" else None
    require(first != second, "PHP and Rust require independent fixtures")
    if action == "cleanup":
        clean = True
        for name in (first, second):
            try:
                fixture = fixture_path(name)
                clean = (adapter(fixture, "cleanup") == {"leftovers": 0} and not fixture.exists()) and clean
            except (BaselineError, OSError, ValueError, subprocess.SubprocessError):
                clean = False
        require(clean, "Fixture cleanup left resources")
        print('{"leftovers":0}')
    else:
        require(action == "run", "Invalid action")
        legs = {}
        for owner, name in (("php", first), ("rust", second)):
            try:
                leg = adapter(fixture_path(name), "proof")
                require(leg["owner"] == owner and leg["case"] == case, "Wrong proof leg")
                require(case != "tool.release" or leg.get("scenario") == selected,
                        "Wrong release interruption scenario")
                legs[owner] = leg
                observation = {field: leg[field] for field in (
                    "case", "owner", "http", "terminal", "replay", "effects_verified", "wire", "elapsed_seconds"
                )}
                (Path(__file__).resolve().parent / f"observed-{owner}.json").write_text(json.dumps(observation))
            except subprocess.CalledProcessError:
                print(f"{owner} fixture did not pass", file=sys.stderr)
        require(len(legs) == 2, "Both Gateway legs must pass")
        php, rust = legs["php"], legs["rust"]
        require(php.pop("result") == rust.pop("result"), "The public results differed")
        require(php.get("broadcasts") == rust.get("broadcasts"), "Reverb events differed")
        if selected:
            require(php["manager_status"] == rust["manager_status"], "The Tool Manager states differed")
        print(json.dumps({"case": case, "paired": True, "php": php, "rust": rust}, separators=(",", ":")))


if __name__ == "__main__":
    try:
        main()
    except urllib.error.HTTPError as error:
        sys.exit(f"Baseline HTTP request failed with status {error.code}")
    except BaselineError as error:
        sys.exit(str(error))
    except subprocess.CalledProcessError as error:
        sys.exit(f"Fixture command {error.cmd[-1]} exited with status {error.returncode}")
    except (OSError, KeyError, TypeError, ValueError, subprocess.SubprocessError):
        sys.exit("Baseline transport, observation or fixture cleanup failed")
