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
# The runtime binaries fleet/runtime.rs selects, then every binary this checkout publishes, in the order of the plan's flags.
BINARIES = ("orbit-hub", "orbit-agent", "orbit-bus")
SUPPLEMENT_BINARIES = ("orbit-hub", "orbit-agent", "orbit-dns", "orbit-bus")
# The archive suffixes each binary's asset may carry, preferred first. A bare name is the binary itself.
SUFFIXES = {"orbit-hub": (".tar.gz", ""), "orbit-agent": (".tar.gz",), "orbit-dns": ("",),
            "orbit-bus": ("",)}
# Public Linux target platforms required on builds-main before a binary's commit counts as complete.
PLATFORMS = {
    "orbit-hub": ("linux-x86_64",),
    "orbit-agent": ("linux-x86_64", "linux-aarch64"),
    "orbit-dns": ("linux-x86_64",),
    "orbit-bus": ("linux-x86_64",),
}
# GitHub workflow run statuses that mean a run has not finished yet.
ACTIVE_RUN_STATUSES = frozenset({"queued", "in_progress", "waiting", "requested", "pending"})
# Jobs in ci.yml that gate `Publish main builds` for Linux release binaries.
REQUIRED_RELEASE_JOBS = (
    "Plan",
    "Checks verdict",
    "Build Linux release binaries",
    "Publish main builds",
)
LINUX_ARM64_AGENT_JOB = "Build orbit-agent for Linux ARM64"
DARWIN_AGENT_JOB = "Build orbit-agent for macOS"


def released(tokens, binaries):
    """The `binaries` a planner's release tokens name, in `binaries` order."""
    return [binary for binary in binaries if binary in tokens]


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
            # cannot invalidate the runtime builds until all are republished.
            return released(changed, BINARIES)
    raise ValueError(f"{base}: planner returned no releases")


@cache
def current_releases(base, deadline):
    """Run the current planner against HEAD for all builds-main binaries, or None on error."""
    remaining = time_left(deadline, f"planner at {base}")
    completed = subprocess.run(
        [sys.executable, str(Path(__file__).resolve().parent / "ci-plan" / "plan.py"), "--releases-only", base],
        capture_output=True, text=True, timeout=remaining,
    )
    if completed.returncode != 0:
        return None
    for line in completed.stdout.splitlines():
        if line.startswith("releases="):
            try:
                changed = json.loads(line.removeprefix("releases="))
            except json.JSONDecodeError:
                return None
            if isinstance(changed, list) and all(isinstance(name, str) for name in changed):
                return released(changed, SUPPLEMENT_BINARIES)
    return None


def all_releases(base, deadline):
    """Run the current planner against HEAD for all builds-main binaries including orbit-dns and orbit-bus."""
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
    """Return True only for a run object with a recognized active GitHub workflow run status."""
    if not isinstance(run, dict):
        return False
    status = run.get("status")
    return isinstance(status, str) and status in ACTIVE_RUN_STATUSES


def recent_push_runs():
    """Fetch the latest unfiltered main push runs to avoid status-filter listing gaps."""
    page = github_read(
        github.api,
        "actions/workflows/ci.yml/runs?branch=main&event=push&per_page=100",
    )
    by_sha = {}
    for run in github.listed(github.field(page, "workflow_runs")):
        if not isinstance(run, dict):
            continue
        sha = run.get("head_sha")
        if isinstance(sha, str) and sha:
            by_sha.setdefault(sha, []).append(run)
    return by_sha


def runs_for_sha(sha):
    """Look up push CI runs for one exact commit SHA without status filters."""
    page = github_read(
        github.api,
        f"actions/workflows/ci.yml/runs?head_sha={sha}&event=push&per_page=100",
    )
    return [run for run in github.listed(github.field(page, "workflow_runs")) if isinstance(run, dict)]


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


def missing_pairs(chain, assets, deadline, binaries=BINARIES):
    sizes = {a["name"]: a["size"] for a in assets if a["state"] == "uploaded"}
    missing = {}
    for binary in binaries:
        platforms = PLATFORMS[binary]
        for index, sha in enumerate(chain):
            if all(
                any(
                    0 < sizes.get(name, 0) <= 256 * 1024 * 1024
                    and 0 < sizes.get(name + ".sha256", 0) <= 512
                    for name in (f"{binary}-{sha}-{platform}{suffix}" for suffix in SUFFIXES[binary])
                )
                for platform in platforms
            ):
                # The runtime stops at the newest complete pair set, even on a revert.
                if index:
                    changed = releases(sha, deadline) if binary in BINARIES else all_releases(sha, deadline)
                    if binary in changed:
                        missing[binary] = index
                break
        else:
            missing[binary] = len(chain)
    return missing


def run_will_publish(jobs, binary):
    """Return True while no job gating `Publish main builds` for `binary` has failed, cancelled, or skipped."""
    for name in REQUIRED_RELEASE_JOBS:
        if any(conclusion not in (None, "success") for conclusion in jobs.get(name, ())):
            return False
    agent_allowed = (None, "success") if binary == "orbit-agent" else (None, "success", "skipped")
    return all(
        not any(conclusion not in agent_allowed for conclusion in jobs.get(job_name, ()))
        for job_name in (LINUX_ARM64_AGENT_JOB, DARWIN_AGENT_JOB)
    )


def active_ancestor_builds(chain, candidates, deadline):
    """Find missing binaries already being built by a healthy active compatible ancestor push run.

    `Build Linux release binaries` is one shared job for all Linux binaries, so an active ancestor only covers
    `binary` when it is both compatible with HEAD and the boundary commit that changed `binary` relative to its
    first parent (guaranteeing its own `plan.py` selected `binary`). That way an earlier failed commit cannot be
    masked by a newer active push that skipped `binary`.
    """
    if not candidates:
        return {}
    recent = recent_push_runs()
    keyed_cache = {}
    jobs_cache = {}

    def healthy_active_run(runs, binary):
        for run in runs:
            if not is_active_run(run):
                continue
            run_id = run.get("id")
            attempt = run.get("run_attempt")
            # Reruns (`run_attempt > 1`) may still list carried-over attempt-1 jobs while `Publish main builds`
            # rejects prior-attempt artifacts, so only first attempts may suppress supplementation.
            if type(run_id) is not int or run_id < 1 or type(attempt) is not int or attempt != 1:
                continue
            key = (run_id, attempt)
            if key not in jobs_cache:
                time_left(deadline, f"{binary} run {run_id}")
                try:
                    jobs_cache[key] = github_read(lambda target: github.attempt_jobs(*target), key)
                except github.Malformed as error:
                    print(
                        f"builds-main: ignoring active ancestor run {run_id} (attempt {attempt}): {error}",
                        file=sys.stderr,
                    )
                    jobs_cache[key] = None
            jobs = jobs_cache[key]
            if jobs is not None and run_will_publish(jobs, binary):
                return run_id
        return None

    covered = {}
    for binary, limit in candidates.items():
        # `index + 1 < len(chain)` is required so we can inspect the ancestor's first parent.
        for index in range(1, min(limit, len(chain) - 1)):
            time_left(deadline, binary)
            sha = chain[index]
            recent_runs = recent.get(sha, ())
            has_recent_active = any(is_active_run(run) for run in recent_runs)
            if not has_recent_active:
                if index > KEYED_LOOKUPS:
                    continue
                if sha not in keyed_cache:
                    keyed_cache[sha] = runs_for_sha(sha)
                if not any(is_active_run(run) for run in keyed_cache[sha]):
                    continue
            # Require compatibility with HEAD (using the runtime's own historical planner for BINARIES).
            if binary in BINARIES and binary in releases(sha, deadline):
                continue
            sha_current = current_releases(sha, deadline)
            if sha_current is None or binary in sha_current:
                continue
            parent_current = current_releases(chain[index + 1], deadline)
            if parent_current is None or binary not in parent_current:
                continue
            run_id = healthy_active_run(recent_runs, binary)
            if run_id is None and index <= KEYED_LOOKUPS:
                if sha not in keyed_cache:
                    keyed_cache[sha] = runs_for_sha(sha)
                run_id = healthy_active_run(keyed_cache[sha], binary)
            if run_id is not None:
                covered[binary] = (sha, run_id)
                break
    return covered


def supplement_plan(chain, assets, plan_releases, plan_packages,
                    hub_changed, agent_changed, dns_changed, bus_changed, deadline,
                    active_builds=None):
    """Supplement an unpromoted main push plan with any builds-main binary that is missing or stale.

    Skips supplementing a binary that this push did not change when a healthy active compatible ancestor push
    run is already building it; `wait_for_builds()` still enforces fail-closed publication on `builds-main`,
    and subsequent pushes self-heal if that ancestor fails."""
    missing = missing_pairs(chain, assets, deadline, binaries=SUPPLEMENT_BINARIES)
    own_changed = set(plan_releases) | {
        binary
        for binary, changed in zip(SUPPLEMENT_BINARIES, (hub_changed, agent_changed, dns_changed, bus_changed))
        if changed
    }
    candidates = {
        binary: limit
        for binary, limit in missing.items()
        if binary not in own_changed and limit > 1
    }
    if active_builds is not None and candidates:
        try:
            covered = active_builds(chain, candidates, deadline)
        except (Exception, SystemExit) as error:
            print(
                f"builds-main: could not check active ancestor runs ({error}); "
                "supplementing every missing binary",
                file=sys.stderr,
            )
        else:
            for binary, (sha, run_id) in covered.items():
                if binary in candidates:
                    missing.pop(binary, None)
                    print(
                        f"builds-main: skipping {binary} supplement; active ancestor run {run_id} "
                        f"at {sha} is building it",
                        file=sys.stderr,
                    )
    selected = set(plan_releases) | set(missing)
    ordered = [b for b in SUPPLEMENT_BINARIES if b in selected]
    packages = dict(plan_packages)
    for binary in ordered:
        packages.setdefault(binary, plan.RELEASE_PACKAGES[binary])
    new_hub = hub_changed or ("orbit-hub" in missing)
    new_agent = agent_changed or ("orbit-agent" in missing)
    new_dns = dns_changed or ("orbit-dns" in missing)
    new_bus = bus_changed or ("orbit-bus" in missing)
    supplement_agent_base = ""
    if "orbit-agent" in missing and not agent_changed:
        idx = missing["orbit-agent"]
        if 0 < idx < len(chain):
            supplement_agent_base = chain[idx]
    return ordered, packages, new_hub, new_agent, new_dns, new_bus, supplement_agent_base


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
    print(f"builds-main has compatible Linux pairs for {', '.join(BINARIES)}")


def emit_supplement_plan():
    plan_releases = json.loads(os.environ.get("PLAN_RELEASES", "[]"))
    plan_packages = json.loads(os.environ.get("PLAN_RELEASE_PACKAGES", "{}"))
    gw = os.environ.get("PLAN_HUB_CHANGED", "false") == "true"
    ag = os.environ.get("PLAN_AGENT_CHANGED", "false") == "true"
    dns = os.environ.get("PLAN_DNS_CHANGED", "false") == "true"
    bus = os.environ.get("PLAN_BUS_CHANGED", "false") == "true"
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
            gw, ag, bus = True, True, True
        else:
            ordered, packages, gw, ag, dns, bus, agent_base = supplement_plan(
                chain, assets, plan_releases, plan_packages, gw, ag, dns, bus, time.monotonic() + 180,
                active_builds=active_ancestor_builds,
            )
    else:
        ordered, packages = plan_releases, plan_packages
    print(f"releases={json.dumps(ordered, separators=(',', ':'))}")
    print(f"release_packages={json.dumps(packages, separators=(',', ':'))}")
    print(f"hub_changed={'true' if gw else 'false'}")
    print(f"agent_changed={'true' if ag else 'false'}")
    print(f"dns_changed={'true' if dns else 'false'}")
    print(f"bus_changed={'true' if bus else 'false'}")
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
