"""Require the Linux pairs that fleet/runtime.rs would select for this main push."""

from functools import cache
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parent / "ci-plan"))
import github
import publishing

DEPTH = 200
BINARIES = ("orbit-gateway", "orbit-agent")


@cache
def releases(base):
    """Run the candidate's planner against HEAD, as runtime.rs::planner_command does."""
    with tempfile.TemporaryDirectory() as folder:
        for name in ("plan.py", "surfaces.py", "publishing.py", "publishing.json"):
            blob = f"{base}:tools/ci-plan/{name}"
            if name != "plan.py" and subprocess.run(
                ["git", "cat-file", "-e", blob], stderr=subprocess.DEVNULL
            ).returncode:
                continue
            Path(folder, name).write_bytes(subprocess.check_output(["git", "show", blob]))
        output = subprocess.check_output(
            [sys.executable, "-I", "-B", "-c",
             "import runpy, sys; sys.path.insert(0, sys.argv.pop(1)); "
             "sys.argv[0] = sys.path[0] + '/plan.py'; runpy.run_path(sys.argv[0], run_name='__main__')",
             folder, base],
            env={k: v for k, v in os.environ.items() if k != "GH_TOKEN"},
            text=True, timeout=180,
        )
    for line in output.splitlines():
        if line.startswith("releases="):
            changed = json.loads(line.removeprefix("releases="))
            if not isinstance(changed, list) or not all(isinstance(name, str) for name in changed):
                raise ValueError(f"{base}: invalid releases list")
            # Unlike runtime.rs, ignore unrelated packages so a DNS-only release
            # cannot invalidate both runtime builds until both are republished.
            return [name for name in changed if name in BINARIES]
    raise ValueError(f"{base}: planner returned no releases")


def github_read(read, arg):
    """Retry a transient server error once without restarting the polling deadline."""
    try:
        return read(arg)
    except subprocess.CalledProcessError as error:
        if "(HTTP 5" not in (error.stderr or ""):
            raise
        time.sleep(5)
        return read(arg)


def active_runs():
    active = set()
    for status in ("queued", "in_progress"):
        path = f"actions/workflows/ci.yml/runs?branch=main&event=push&status={status}&per_page=100"
        for page in github_read(github.pages, path):
            active.update(run["head_sha"] for run in page["workflow_runs"])
    return active


def missing_pairs(chain, assets):
    sizes = {a["name"]: a["size"] for a in assets if a["state"] == "uploaded"}
    missing = {}
    for binary in BINARIES:
        suffix = ".tar.gz" if binary == "orbit-agent" else ""
        for index, sha in enumerate(chain):
            name = f"{binary}-{sha}-linux-x86_64{suffix}"
            if (0 < sizes.get(name, 0) <= 256 * 1024 * 1024
                    and 0 < sizes.get(name + ".sha256", 0) <= 512):
                # The runtime stops at the newest complete pair, even on a revert.
                if index and binary in releases(sha):
                    missing[binary] = index
                break
        else:
            missing[binary] = len(chain)
    return missing


def published_assets():
    try:
        release_id = github_read(github.api, "releases/tags/builds-main")["id"]
    except subprocess.CalledProcessError as error:
        if "(HTTP 404)" in error.stderr:
            return []  # The first publisher may still be creating the release.
        raise
    return github_read(github.assets, release_id)


def wait_for_builds(chain):
    deadline = time.monotonic() + 900
    missing = missing_pairs(chain, published_assets())
    while missing:
        active = active_runs()
        blockers = []
        for binary, limit in missing.items():
            # Only a newer compatible first parent can supersede an unusable pair.
            if not any(sha in active and binary not in releases(sha) for sha in chain[1:limit]):
                blockers.append(binary)
        remaining = deadline - time.monotonic()
        if blockers or remaining <= 0:
            # Publication may have finished between the assets and workflow queries.
            latest = missing_pairs(chain, published_assets())
            if latest != missing:
                missing = latest
                continue
            reason = "no compatible ancestor CI run active" if blockers else "timed out"
            parent = chain[1] if len(chain) > 1 else "none"
            details = []
            for binary in blockers or missing:
                limit = missing[binary]
                last = f"incompatible pair at {chain[limit]}" if limit < len(chain) else "no complete pair"
                details.append(f"{binary} at {chain[0]} (first parent {parent}, {last})")
            raise SystemExit(f"builds-main: {reason}: " + "; ".join(details))
        print(f"Waiting for builds-main: {', '.join(missing)}", flush=True)
        time.sleep(min(15, remaining))
        missing = missing_pairs(chain, published_assets())
    print("builds-main has compatible Linux pairs for orbit-gateway and orbit-agent")


def main():
    if not publishing.enabled("builds-main"):
        print("builds-main publishing is disabled, skipping the runtime asset check")
        return
    chain = subprocess.check_output(
        ["git", "rev-list", "--first-parent", f"--max-count={DEPTH}", "HEAD"], text=True
    ).splitlines()
    if not chain or chain[0] != os.environ["GITHUB_SHA"]:
        raise SystemExit("Expected the main push commit at HEAD")
    wait_for_builds(chain)


if __name__ == "__main__":
    main()
