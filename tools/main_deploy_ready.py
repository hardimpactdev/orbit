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
import plan
import publishing

DEPTH = 200
KEYED_LOOKUPS = 5
# Each binary this checkout publishes, with every name its assets and planner tokens may carry, preferred
# first. A Hub build from before its rename has only its orbit-gateway pair.
BINARIES = {"orbit-hub": ("orbit-hub", "orbit-gateway"), "orbit-agent": ("orbit-agent",)}
SUPPLEMENT_BINARIES = {**BINARIES, "orbit-dns": ("orbit-dns",)}
# The archive suffixes each binary's asset may carry, preferred first. A bare name is the binary itself.
SUFFIXES = {"orbit-hub": (".tar.gz", ""), "orbit-agent": (".tar.gz",), "orbit-dns": ("",)}
VERDICT_JOB = "Checks verdict"
BUILD_JOB = "Build Linux release binaries"
# These may not have started yet, but none may have failed. Only a run without a new Agent skips the macOS build.
LATER_JOBS = {"Build orbit-agent for macOS": (None, "success", "skipped"), "Publish main builds": (None, "success")}


def released(tokens, binaries):
    """The `binaries` a planner's release tokens name, in `binaries` order."""
    return [binary for binary, names in binaries.items() if not set(names).isdisjoint(tokens)]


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
            return released(changed, BINARIES)
    raise ValueError(f"{base}: planner returned no releases")


@cache
def current_releases(base, deadline):
    """What the current planner says changed since `base`, or None when it cannot tell."""
    remaining = time_left(deadline, f"planner at {base}")
    completed = subprocess.run(
        [sys.executable, str(Path(__file__).resolve().parent / "ci-plan" / "plan.py"), "--releases-only", base],
        capture_output=True, text=True, timeout=remaining,
    )
    if completed.returncode != 0:
        return None
    for line in completed.stdout.splitlines():
        if line.startswith("releases="):
            changed = json.loads(line.removeprefix("releases="))
            if isinstance(changed, list) and all(isinstance(name, str) for name in changed):
                return released(changed, SUPPLEMENT_BINARIES)
    return None


def all_releases(base, deadline):
    """`current_releases` for all builds-main binaries including orbit-dns: all of them when it cannot tell."""
    changed = current_releases(base, deadline)
    return list(SUPPLEMENT_BINARIES) if changed is None else changed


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


def will_publish(run):
    """Whether an active push run passed its checks and is building or publishing its release binaries."""
    jobs = github.attempt_jobs(run["id"], run["run_attempt"])
    return (jobs.get(VERDICT_JOB) == ["success"]
            and jobs.get(BUILD_JOB) in ([None], ["success"])
            and all(result in allowed for name, allowed in LATER_JOBS.items() for result in jobs.get(name, ())))


def upstream_builds(chain, missing, deadline):
    """The Hub and Agent of `missing` that an earlier push is already about to publish for this commit.

    Without this, every push that lands while a build runs would repeat that build. A push counts only when its own
    change needed the binary, so its plan always builds it and never left it to another push in turn; when nothing
    changed that binary since; and when its checks passed and no release job failed. Anything less, or anything that
    cannot be read, leaves the binary with this push, so the newest commit never waits for a build that may not come.
    """
    wanted = {binary: limit for binary, limit in missing.items() if binary in BINARIES}
    covered = set()
    recent = recent_push_runs() if any(limit > 1 for limit in wanted.values()) else {}
    for index, sha in enumerate(chain[:-1]):
        active = [run for run in recent.get(sha, ()) if index and is_active_run(run)]
        left = {binary for binary, limit in wanted.items() if index < limit} - covered
        if not active or not left:
            continue
        left &= set(current_releases(chain[index + 1], deadline) or ())
        if left:
            left -= set(releases(sha, deadline))
        if left and any(will_publish(run) for run in active):
            covered |= left
    return covered


def missing_pairs(chain, assets, deadline, binaries=BINARIES):
    sizes = {a["name"]: a["size"] for a in assets if a["state"] == "uploaded"}
    missing = {}
    for binary in binaries:
        for index, sha in enumerate(chain):
            names = [f"{name}-{sha}-linux-x86_64{suffix}"
                     for name in SUPPLEMENT_BINARIES[binary] for suffix in SUFFIXES[binary]]
            if any(0 < sizes.get(name, 0) <= 256 * 1024 * 1024
                   and 0 < sizes.get(name + ".sha256", 0) <= 512 for name in names):
                # The runtime stops at the newest complete pair, even on a revert.
                if index:
                    changed = releases(sha, deadline) if binary in BINARIES else all_releases(sha, deadline)
                    if binary in changed:
                        missing[binary] = index
                break
        else:
            missing[binary] = len(chain)
    return missing


def supplement_plan(chain, assets, plan_releases, plan_packages,
                    hub_changed, agent_changed, dns_changed, deadline, upstream=None):
    """Supplement an unpromoted main push plan with any builds-main binary that is missing or stale, except those
    `upstream` (see `upstream_builds`) finds on their way. What this push changed itself is always built."""
    missing = missing_pairs(chain, assets, deadline, binaries=SUPPLEMENT_BINARIES)
    if upstream and set(missing) - set(plan_releases):
        try:
            covered = upstream(chain, missing, deadline)
        except (Exception, SystemExit) as error:
            print(f"builds-main: could not read earlier builds ({error}); building every missing binary",
                  file=sys.stderr)
        else:
            for binary in sorted(covered - set(plan_releases)):
                print(f"builds-main: an earlier push is publishing {binary}", file=sys.stderr)
                del missing[binary]
    selected = set(plan_releases) | set(missing)
    ordered = [b for b in SUPPLEMENT_BINARIES if b in selected]
    packages = dict(plan_packages)
    for binary in ordered:
        packages.setdefault(binary, plan.RELEASE_PACKAGES[binary])
    new_hub = hub_changed or ("orbit-hub" in missing)
    new_agent = agent_changed or ("orbit-agent" in missing)
    new_dns = dns_changed or ("orbit-dns" in missing)
    supplement_agent_base = ""
    if "orbit-agent" in missing and not agent_changed:
        idx = missing["orbit-agent"]
        if 0 < idx < len(chain):
            supplement_agent_base = chain[idx]
    return ordered, packages, new_hub, new_agent, new_dns, supplement_agent_base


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
    print("builds-main has compatible Linux pairs for orbit-hub and orbit-agent")


def emit_supplement_plan():
    plan_releases = json.loads(os.environ.get("PLAN_RELEASES", "[]"))
    plan_packages = json.loads(os.environ.get("PLAN_RELEASE_PACKAGES", "{}"))
    gw = os.environ.get("PLAN_HUB_CHANGED", "false") == "true"
    ag = os.environ.get("PLAN_AGENT_CHANGED", "false") == "true"
    dns = os.environ.get("PLAN_DNS_CHANGED", "false") == "true"
    agent_base = ""
    if publishing.enabled("builds-main"):
        chain = subprocess.check_output(
            ["git", "rev-list", "--first-parent", f"--max-count={DEPTH}", "HEAD"], text=True
        ).splitlines()
        if not chain or chain[0] != os.environ["GITHUB_SHA"]:
            raise SystemExit("Expected the main push commit at HEAD")
        try:
            assets = published_assets()
        except Exception as error:
            print(
                f"builds-main: could not read published assets ({error}); rebuilding runtime binaries",
                file=sys.stderr,
            )
            ordered = [b for b in SUPPLEMENT_BINARIES if b in (set(plan_releases) | set(BINARIES))]
            packages = dict(plan_packages)
            for b in ordered:
                packages.setdefault(b, plan.RELEASE_PACKAGES[b])
            gw, ag = True, True
        else:
            ordered, packages, gw, ag, dns, agent_base = supplement_plan(
                chain, assets, plan_releases, plan_packages, gw, ag, dns, time.monotonic() + 180,
                upstream=upstream_builds,
            )
    else:
        ordered, packages = plan_releases, plan_packages
    print(f"releases={json.dumps(ordered, separators=(',', ':'))}")
    print(f"release_packages={json.dumps(packages, separators=(',', ':'))}")
    print(f"hub_changed={'true' if gw else 'false'}")
    print(f"agent_changed={'true' if ag else 'false'}")
    print(f"dns_changed={'true' if dns else 'false'}")
    print(f"supplement_agent_base={agent_base}")


def main():
    if sys.argv[1:] == ["--supplement-plan"]:
        emit_supplement_plan()
        return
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
