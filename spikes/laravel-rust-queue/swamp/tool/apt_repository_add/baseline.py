#!/usr/bin/env python3
"""Exercise the ordinary PHP API from an isolated fixture's WireGuard peer."""
import json
import re
import subprocess
import sys
import time
import urllib.error
import urllib.request
import uuid
from pathlib import Path


class BaselineError(Exception):
    pass


def require(condition, message):
    if not condition:
        raise BaselineError(message)


def adapter(fixture, action):
    result = subprocess.run(
        [str(fixture / "fixture"), action],
        cwd=fixture, capture_output=True, timeout=90, check=True,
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
    with urllib.request.urlopen(req, timeout=12) as response:
        require(response.status == expected, "Unexpected HTTP status")
        return json.load(response)["data"]


def run(fixture, case):
    config = json.loads((fixture / "config.json").read_text())
    require(config["owner"] == "php", "Expected stock PHP")
    require(config["case"] == case, "Fixture case mismatch")
    before = adapter(fixture, "observe")
    require(before["qualified"] is True, "Fixture qualification failed")
    base = config["url"]
    key = str(uuid.uuid4())
    node = int(config["node_id"])
    if case == "cluster.router_set":
        require(before["router_ids"] == [], "Expected an empty Router assignment set")
        path = f'clusters/{int(config["cluster_id"])}/router/{node}'
        method, body = "PUT", None
    elif case == "tool.apt_repository_add":
        require(before["repository_id"] is None and before["fixtures_present"] == [],
                "Expected absent repository record and files")
        path, method = "apt-repositories", "POST"
        body = {"node_id": node, "name": config["name"], "definition": config["definition"]}
    else:
        require(before["repository_id"] == int(config["repository_id"])
                and before["fixtures_present"] == ["key", "preferences", "source"],
                "Expected an existing repository record and three files")
        path = f'apt-repositories/{int(config["repository_id"])}'
        method, body = "DELETE", None

    started = time.monotonic()
    admitted = request(base, path, 202, method, body, key)
    identifier = int(admitted["id"])
    require(admitted["kind"] == case, "Unexpected Operation kind")
    deadline = started + 300
    while time.monotonic() < deadline:
        operation = request(base, f"operations/{identifier}", 200)
        require(operation["status"] not in {"failed", "cancelled", "interrupted"},
                "Operation reached a failing terminal state")
        if operation["status"] == "succeeded":
            break
        time.sleep(2)
    else:
        raise BaselineError("Operation polling deadline elapsed")

    replay = request(base, path, 202, method, body, key)
    require(replay["id"] == identifier and replay["kind"] == case,
            "Keyed replay selected a different Operation")
    after = adapter(fixture, "observe")
    require(after["neighbors_digest"] == before["neighbors_digest"], "Neighbor resources changed")
    result = operation["result"]
    if case == "cluster.router_set":
        require(all(result[field] is True for field in ("ready", "selected", "cleanup_complete")),
                "Incomplete Router projection")
        require(after["router_ids"] == [node] and after["packages_at_floor"]
                and after["artifact_digest"] == config["artifact_digest"],
                "Unexpected Router assignment, packages or artifact")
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
    print(json.dumps({"case": case, "http": 202, "terminal": "succeeded",
                      "replay": True, "effects_verified": True,
                      "elapsed_seconds": round(time.monotonic() - started, 3)}, separators=(",", ":")))


def main():
    action, case, name = sys.argv[1:]
    require(re.fullmatch(r"slice-a-[a-z0-9][a-z0-9-]{0,40}", name), "Invalid fixture name")
    fixture = Path("/home/orbit/slice-a-fixtures") / name
    require(fixture.is_dir() and not fixture.is_symlink(), "Missing fixture directory")
    if action == "cleanup":
        require(adapter(fixture, "cleanup") == {"leftovers": 0}, "Fixture cleanup left resources")
        require(not fixture.exists(), "Fixture directory still exists")
        print('{"leftovers":0}')
    else:
        require(action == "run", "Invalid action")
        run(fixture, case)


if __name__ == "__main__":
    try:
        main()
    except urllib.error.HTTPError as error:
        sys.exit(f"Baseline HTTP request failed with status {error.code}")
    except BaselineError as error:
        sys.exit(str(error))
    except (OSError, KeyError, TypeError, ValueError, subprocess.SubprocessError):
        sys.exit("Baseline transport, observation or fixture cleanup failed")
