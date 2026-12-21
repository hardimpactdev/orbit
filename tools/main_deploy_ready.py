"""Require the Linux pairs that fleet/runtime.rs would select for this main push."""

from functools import cache
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

from planner_layout import layouts_match

sys.path.insert(0, str(Path(__file__).resolve().parent / "ci-plan"))
import github
import publishing

DEPTH = 200
KEYED_LOOKUPS = 5
BINARIES = ("orbit-gateway", "orbit-agent")


def time_left(deadline, subject):
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise SystemExit(f"builds-main: timed out checking {subject}")
    return remaining


@cache
def releases(base, deadline):
    """Run the candidate's planner against HEAD, as runtime.rs::planner_command does."""
    flag = "--releases-only"
    declaration = ("RELEASES_ONLY_FLAG = " + json.dumps(flag)).encode()
    args = [base]
    with tempfile.TemporaryDirectory() as folder:
        for name in ("plan.py", "surfaces.py", "publishing.py", "publishing.json"):
            blob = f"{base}:tools/ci-plan/{name}"
            if name != "plan.py" and subprocess.run(
                ["git", "cat-file", "-e", blob], stderr=subprocess.DEVNULL,
                timeout=time_left(deadline, base),
            ).returncode:
                continue
            data = subprocess.check_output(["git", "show", blob], timeout=time_left(deadline, base))
            if name == "plan.py":
                try:
                    target = subprocess.check_output(
                        ["git", "show", "HEAD:tools/ci-plan/plan.py"],
                        timeout=time_left(deadline, base), stderr=subprocess.DEVNULL,
                    )
                except (subprocess.SubprocessError, OSError):
                    target = b""
                if not layouts_match(data, target):
                    print(f"{base}: incompatible or unreadable planner layout", file=sys.stderr)
                    return list(BINARIES)
            Path(folder, name).write_bytes(data)
            # Match runtime.rs::planner_command's exact declaration in the candidate's copy.
            if name == "plan.py" and declaration in data.splitlines():
                args.append(flag)
        try:
            output = subprocess.check_output(
                [sys.executable, "-I", "-B", "-c",
                 "import runpy, sys; sys.path.insert(0, sys.argv.pop(1)); "
                 "sys.argv[0] = sys.path[0] + '/plan.py'; runpy.run_path(sys.argv[0], run_name='__main__')",
                 folder, *args],
                env={k: v for k, v in os.environ.items() if k != "GH_TOKEN"},
                text=True, timeout=min(180, time_left(deadline, base)),
            )
        except subprocess.CalledProcessError as error:
            # As runtime.rs, a candidate whose own planner cannot judge HEAD is
            # incompatible: never an empty plan, never HEAD's planner instead.
            print(f"{base}: historical planner exited with {error.returncode}; "
                  "treating its pairs as incompatible", file=sys.stderr)
            return list(BINARIES)
        except subprocess.TimeoutExpired as error:
            print(f"{base}: historical planner timed out after {error.timeout}s; "
                  "treating its pairs as incompatible", file=sys.stderr)
            return list(BINARIES)
    for line in output.splitlines():
        if line.startswith("releases="):
            changed = json.loads(line.removeprefix("releases="))
            if not isinstance(changed, list) or not all(isinstance(name, str) for name in changed):
                raise ValueError(f"{base}: invalid releases list")
            # As runtime.rs, ignore unrelated packages so a DNS-only release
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


def is_active_run(run):
    """Any workflow run that has not reached `completed` can still publish assets."""
    return run.get("status") != "completed"


def recent_push_runs():
    """Fetch the latest unfiltered main push runs to avoid status-filter listing gaps."""
    page = github_read(
        github.api,
        "actions/workflows/ci.yml/runs?branch=main&event=push&per_page=100",
    )
    by_sha = {}
    for run in page.get("workflow_runs", []):
        by_sha.setdefault(run["head_sha"], []).append(run)
    return by_sha


def runs_for_sha(sha):
    """Look up push CI runs for one exact commit SHA without status filters."""
    page = github_read(
        github.api,
        f"actions/workflows/ci.yml/runs?head_sha={sha}&event=push&per_page=100",
    )
    return page.get("workflow_runs", [])


def has_active_ancestor(candidates, recent, keyed_cache):
    """Return True if any compatible ancestor has a non-completed main push CI run."""
    if any(any(is_active_run(run) for run in recent.get(sha, ())) for sha in candidates):
        return True
    # Before declaring a terminal failure, directly verify the closest compatible
    # ancestors by exact head_sha in case the branch listing lagged or omitted them.
    for sha in candidates[:KEYED_LOOKUPS]:
        if sha not in keyed_cache:
            keyed_cache[sha] = runs_for_sha(sha)
        if any(is_active_run(run) for run in keyed_cache[sha]):
            return True
    return False


def missing_pairs(chain, assets, deadline):
    sizes = {a["name"]: a["size"] for a in assets if a["state"] == "uploaded"}
    missing = {}
    for binary in BINARIES:
        suffix = ".tar.gz" if binary == "orbit-agent" else ""
        for index, sha in enumerate(chain):
            name = f"{binary}-{sha}-linux-x86_64{suffix}"
            if (0 < sizes.get(name, 0) <= 256 * 1024 * 1024
                    and 0 < sizes.get(name + ".sha256", 0) <= 512):
                # The runtime stops at the newest complete pair, even on a revert.
                if index and binary in releases(sha, deadline):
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
    missing = missing_pairs(chain, published_assets(), deadline)
    while missing:
        waiting = ", ".join(missing)
        time_left(deadline, waiting)
        recent = recent_push_runs()
        keyed_cache = {}
        blockers = []
        for binary, limit in missing.items():
            # Only a newer compatible first parent can supersede an unusable pair.
            candidates = []
            for sha in chain[1:limit]:
                time_left(deadline, binary)
                if binary not in releases(sha, deadline):
                    candidates.append(sha)
            time_left(deadline, binary)
            if not has_active_ancestor(candidates, recent, keyed_cache):
                blockers.append(binary)
        remaining = time_left(deadline, waiting)
        if blockers:
            # Publication may have finished between the assets and workflow queries.
            latest = missing_pairs(chain, published_assets(), deadline)
            if latest != missing:
                missing = latest
                continue
            reason = "no compatible ancestor CI run active"
            parent = chain[1] if len(chain) > 1 else "none"
            details = []
            for binary in blockers:
                limit = missing[binary]
                last = f"incompatible pair at {chain[limit]}" if limit < len(chain) else "no complete pair"
                details.append(f"{binary} at {chain[0]} (first parent {parent}, {last})")
            raise SystemExit(f"builds-main: {reason}: " + "; ".join(details))
        print(f"Waiting for builds-main: {waiting}", flush=True)
        time.sleep(min(15, remaining))
        time_left(deadline, waiting)
        missing = missing_pairs(chain, published_assets(), deadline)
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
