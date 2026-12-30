"""Admit one main build at a time, and require the Linux pairs that fleet/runtime.rs would select for this main push.

    python3 tools/main_deploy_ready.py --admit            # ci.yml's Admit main build: wait, then build or not
    python3 tools/main_deploy_ready.py --supplement-plan  # what an admitted push has to build
    python3 tools/main_deploy_ready.py                    # the readiness check of a push that was not superseded

A main push builds only after every build admitted before it has ended, and not at all once a newer main commit
passed its checks: that commit's build covers it. What an admitted push builds is decided last, from the pairs
builds-main holds then, so it includes whatever superseded, failed or cancelled pushes left unpublished.
"""

from dataclasses import dataclass
from functools import cache
import hashlib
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
# The runtime binaries fleet/runtime.rs selects, then every binary this checkout publishes.
BINARIES = ("orbit-hub", "orbit-agent")
SUPPLEMENT_BINARIES = (*BINARIES, "orbit-dns", "orbit-bus")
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
PLAN_JOB = "Plan"
VERDICT_JOB = github.VERDICT
ADMISSION_JOB = "Admit main build"
LINUX_JOB = "Build Linux release binaries"
PUBLISH_JOB = "Publish main builds"
# Jobs in ci.yml that gate `Publish main builds` for Linux release binaries, and that job itself.
REQUIRED_RELEASE_JOBS = (PLAN_JOB, VERDICT_JOB, ADMISSION_JOB, LINUX_JOB, PUBLISH_JOB)
LINUX_ARM64_AGENT_JOB = "Build orbit-agent for Linux ARM64"
DARWIN_AGENT_JOB = "Build orbit-agent for macOS"
# How long a push waits for the builds before it. Longer than a build and its publication may take together (60 + 15
# minutes in ci.yml). A build stuck past this, such as on a runner that is offline, holds nobody back any longer: every
# asset is keyed by its commit, so building beside it is safe.
ADMISSION_WAIT_SECONDS = 100 * 60
# The jobs of all runs share one hourly request budget, so this looks less often than wait_for_builds().
ADMISSION_POLL_SECONDS = 30
# Failed looks in a row before a push stops waiting for an answer about the others.
ADMISSION_ATTEMPTS = 10
HISTORY_PAGES = 10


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
            # cannot invalidate both runtime builds until both are republished.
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


def has_active_ancestor(binary, candidates, recent, keyed_cache):
    """Return True if a compatible ancestor's main push CI run can still publish `binary`.

    A superseded push stays active for its checks and never publishes, so nothing waits for its pair."""
    jobs_cache = {}

    def publishing_run(run):
        if not is_active_run(run):
            return False
        key = run_key(run)
        if key is None:
            return True
        if key not in jobs_cache:
            try:
                jobs_cache[key] = github_read(lambda target: github.attempt_jobs(*target), key)
            except (github.Malformed, subprocess.SubprocessError) as error:
                print(f"builds-main: could not read the jobs of run {key[0]}: {error}", file=sys.stderr)
                jobs_cache[key] = {}
        return run_will_publish(jobs_cache[key], binary)

    if any(any(publishing_run(run) for run in recent.get(sha, ())) for sha in candidates):
        return True
    # Before declaring a terminal failure, directly verify the closest compatible
    # ancestors by exact head_sha in case the branch listing lagged or omitted them.
    for sha in candidates[:KEYED_LOOKUPS]:
        if sha not in keyed_cache:
            keyed_cache[sha] = runs_for_sha(sha)
        if any(publishing_run(run) for run in keyed_cache[sha]):
            return True
    return False


def run_key(run):
    """The (id, attempt) of a run object, or None when GitHub gave no usable one."""
    run_id, attempt = run.get("id"), run.get("run_attempt")
    if type(run_id) is not int or run_id < 1 or type(attempt) is not int or attempt < 1:
        return None
    return run_id, attempt


def published_pair(uploaded, binary, sha):
    """Whether builds-main holds the whole pair of `binary` at `sha` for every platform: True, None when a member is
    missing or partial, or False when a checksum file is provably not the one of its binary."""
    sound = True
    for platform in PLATFORMS[binary]:
        for suffix in SUFFIXES[binary]:
            name = f"{binary}-{sha}-{platform}{suffix}"
            asset, checksum = uploaded.get(name), uploaded.get(name + ".sha256")
            if (asset and checksum and 0 < asset["size"] <= 256 * 1024 * 1024 and 0 < checksum["size"] <= 512):
                break
        else:
            return None
        # github.py publish writes exactly this line, and GitHub reports the digest of what it stores.
        digest, recorded = asset.get("digest"), checksum.get("digest")
        if digest and recorded:
            line = f"{digest.removeprefix('sha256:')}  {name}\n".encode()
            sound = sound and recorded == f"sha256:{hashlib.sha256(line).hexdigest()}"
    return sound


def missing_pairs(chain, assets, deadline, binaries=BINARIES):
    """{binary: how far back its newest pair is} for each binary that HEAD has no usable pair of."""
    uploaded = {a["name"]: a for a in assets if a["state"] == "uploaded"}
    missing = {}
    for binary in binaries:
        for index, sha in enumerate(chain):
            pair = published_pair(uploaded, binary, sha)
            if pair is None:
                continue
            # The runtime stops at the newest complete pair set, even on a revert, and refuses one with another
            # checksum. An older sound pair behind it helps nobody.
            if not pair:
                missing[binary] = index
            elif index:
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


@dataclass(frozen=True)
class Push:
    """How far one main push run is with its release build, read from its jobs."""

    sha: str
    run_id: int
    active: bool
    jobs: dict

    def _is(self, job, conclusion):
        return self.jobs.get(job) == [conclusion]

    @property
    def planned(self):
        return self._is(PLAN_JOB, "success")

    @property
    def failed(self):
        """It never publishes: a job on the way there ended without success. A skipped build is no failure."""
        return any(conclusion not in (None, "success") for job in (PLAN_JOB, VERDICT_JOB, ADMISSION_JOB)
                   for conclusion in self.jobs.get(job, ())) or any(
            conclusion not in (None, "success", "skipped")
            for job in (LINUX_JOB, LINUX_ARM64_AGENT_JOB, DARWIN_AGENT_JOB, PUBLISH_JOB)
            for conclusion in self.jobs.get(job, ()))

    @property
    def settled(self):
        """Its build is over: published, failed, or never needed."""
        return (not self.active or self.failed or self._is(PUBLISH_JOB, "success")
                or (self._is(ADMISSION_JOB, "success") and self._is(LINUX_JOB, "skipped")))

    @property
    def building(self):
        """Admitted, or superseded a moment ago: until GitHub lists the skipped build the two look the same."""
        return not self.settled and self._is(ADMISSION_JOB, "success")

    @property
    def eligible(self):
        """Its checks passed and its build has not failed, so it covers every commit before it."""
        return self._is(VERDICT_JOB, "success") and not self.failed and (
            self.active or self._is(PUBLISH_JOB, "success") or self._is(LINUX_JOB, "skipped"))


def decide(me, others, newer):
    """What the push `me` does now: ("refused" | "superseded" | "wait" | "admitted", detail).

    `newer` is main's first parents after `me`, newest first, and `others` every other main push run. A push waits only
    for builds and for pushes before it, and a push before it that finds it eligible gives way, so no two ever wait for
    each other and an event that arrives late never takes the place of a newer one."""
    if me.failed:
        return "refused", "its checks failed"
    for sha in newer:
        if any(push.sha == sha and push.eligible for push in others):
            return "superseded", sha
    after = set(newer)
    waiting = []
    for push in others:
        if push.settled:
            continue
        before = push.sha not in after and (push.sha != me.sha or push.run_id < me.run_id)
        # One that is still planning looks at main only later. By then it finds an eligible newer push.
        if push.building or (before and (push.planned or not me.eligible)):
            waiting.append(f"run {push.run_id} at {push.sha}")
    if waiting:
        return "wait", ", ".join(waiting)
    return "admitted", ""


def main_history(sha):
    """main's first parents now, newest first: those after `sha`, then `sha` and the few before it."""
    start, at, newer, seen = f"refs/heads/{github.BRANCH}", None, [], []
    for _ in range(HISTORY_PAGES):
        rows = github.listed(github.api(f"commits?sha={start}&per_page=100"))
        parents = {}
        for row in rows:
            first = next(iter(github.listed(github.field(row, "parents"))), None)
            parents[github.text(row, "sha")] = github.text(first, "sha") or None
        at = at or github.text(rows[0] if rows else None, "sha")
        if at not in parents:
            raise github.Malformed("a commit listing does not start at the commit it was asked for")
        while at in parents:
            if at == sha or seen:
                seen.append(at)
            else:
                newer.append(at)
            at = parents.pop(at)
            if at is None or len(seen) > KEYED_LOOKUPS:
                break
        if seen:
            return newer, seen
        if at is None:
            break
        start = at
    raise LookupError(f"{sha} is not on main")


class Admission:
    """Reads the main push runs. What is over stays over, so a settled run is read once."""

    def __init__(self, sha, run_id, attempt):
        self.sha, self.run_id, self.attempt = sha, run_id, attempt
        self.over = {}

    def push(self, sha, key, active):
        if (key, active) in self.over:
            return self.over[key, active]
        push = Push(sha, key[0], active, github.attempt_jobs(*key))
        # A push with nothing to build can settle before its own checks do, and only those make it eligible.
        if push.settled and push.jobs.get(VERDICT_JOB, [None]) != [None]:
            self.over[key, active] = push
        return push

    def look(self, *, thorough=False):
        newer, seen = main_history(self.sha)
        recent = recent_push_runs()
        if thorough:
            # The branch listing can lag or leave out an active run. Ask for the closest commits by their exact SHA.
            for sha in (*newer[:KEYED_LOOKUPS], *seen):
                known = {run_key(run) for run in recent.get(sha, ())}
                recent.setdefault(sha, []).extend(run for run in runs_for_sha(sha) if run_key(run) not in known)
        after = set(newer)
        others = []
        for sha, runs in recent.items():
            for run in runs:
                key, active = run_key(run), is_active_run(run)
                # Only a newer run still matters once it is over.
                if key is None or key[0] == self.run_id or not (active or sha in after):
                    continue
                others.append(self.push(sha, key, active))
        me = Push(self.sha, self.run_id, True, github.attempt_jobs(self.run_id, self.attempt))
        return decide(me, others, newer)


def admit(sha, run_id, attempt):
    """Wait until this push may build, and say so, or that it never will: (decision, the newer commit that covers it)."""
    admission, deadline, errors = Admission(sha, run_id, attempt), time.monotonic() + ADMISSION_WAIT_SECONDS, 0
    while True:
        try:
            decision, detail = admission.look()
            if decision == "admitted":
                decision, detail = admission.look(thorough=True)
            errors = 0
        except LookupError as error:
            errors += 1
            if errors >= ADMISSION_ATTEMPTS:
                raise SystemExit(f"builds-main: {error}; it is never built") from None
            decision, detail = "wait", str(error)
        except (subprocess.SubprocessError, ValueError) as error:
            errors += 1
            if errors >= ADMISSION_ATTEMPTS:
                print(f"::warning::builds-main: could not read the other main pushes ({github.describe(error)}); "
                      "building without waiting for them", file=sys.stderr)
                return "admitted", ""
            decision, detail = "wait", f"could not read the other main pushes: {github.describe(error)}"
        if decision == "superseded":
            print(f"builds-main: superseded by {detail}, whose build covers {sha}", file=sys.stderr)
            return decision, detail
        if decision != "wait":
            print(f"builds-main: {sha} {decision} {detail}".rstrip(), file=sys.stderr)
            return decision, ""
        if time.monotonic() >= deadline:
            print(f"::warning::builds-main: still waiting after {ADMISSION_WAIT_SECONDS} seconds ({detail}); "
                  "building beside it", file=sys.stderr)
            return "admitted", ""
        print(f"Waiting to build: {detail}", file=sys.stderr, flush=True)
        time.sleep(ADMISSION_POLL_SECONDS)


def supplement_plan(chain, assets, plan_releases, plan_packages,
                    hub_changed, agent_changed, dns_changed, bus_changed, deadline):
    """Supplement an admitted main push's plan with any builds-main binary that is missing or stale.

    No other build is running by then, so whatever has no usable pair now was superseded, failed or never built."""
    missing = missing_pairs(chain, assets, deadline, binaries=SUPPLEMENT_BINARIES)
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
    # Also when this push changed the agent itself: a push it covers may be the one that changed the macOS agent.
    if "orbit-agent" in missing:
        idx = missing["orbit-agent"]
        if 0 < idx < len(chain):
            supplement_agent_base = chain[idx]
    return ordered, packages, new_hub, new_agent, new_dns, new_bus, supplement_agent_base


def needs_clean_build(chain, assets, deadline):
    """Whether a commit since the pairs being replaced asked for a clean build. A superseded push never built its own,
    so the build that covers it starts cold in its place."""
    missing = missing_pairs(chain, assets, deadline, binaries=SUPPLEMENT_BINARIES)
    oldest = max(missing.values(), default=0)
    if oldest <= 1:
        return False  # This push's own plan already answers for its own change.
    if oldest >= len(chain):
        return True
    completed = subprocess.run(
        [sys.executable, str(Path(__file__).resolve().parent / "ci-plan" / "plan.py"), chain[oldest]],
        capture_output=True, text=True, timeout=time_left(deadline, f"planner at {chain[oldest]}"),
    )
    return completed.returncode != 0 or "clean=false" not in completed.stdout.splitlines()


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
            if not has_active_ancestor(binary, candidates, recent, keyed_cache):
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
    bus = os.environ.get("PLAN_BUS_CHANGED", "false") == "true"
    clean = os.environ.get("PLAN_CLEAN", "false") == "true"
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
            gw, ag, clean = True, True, True
        else:
            deadline = time.monotonic() + 300
            if os.environ.get("GITHUB_RUN_ATTEMPT", "1") == "1":
                # Another run of this very commit already published these. A rerun builds them again: its artifacts,
                # such as the macOS agent that is signed next, must all be its own.
                uploaded = {a["name"]: a for a in assets if a["state"] == "uploaded"}
                done = {b for b in SUPPLEMENT_BINARIES if published_pair(uploaded, b, chain[0])}
                plan_releases = [b for b in plan_releases if b not in done]
                plan_packages = {b: package for b, package in plan_packages.items() if b not in done}
                gw, ag = gw and "orbit-hub" not in done, ag and "orbit-agent" not in done
                dns, bus = dns and "orbit-dns" not in done, bus and "orbit-bus" not in done
            ordered, packages, gw, ag, dns, bus, agent_base = supplement_plan(
                chain, assets, plan_releases, plan_packages, gw, ag, dns, bus, deadline,
            )
            clean = clean or needs_clean_build(chain, assets, deadline)
    else:
        ordered, packages = plan_releases, plan_packages
    print(f"releases={json.dumps(ordered, separators=(',', ':'))}")
    print(f"release_packages={json.dumps(packages, separators=(',', ':'))}")
    print(f"hub_changed={'true' if gw else 'false'}")
    print(f"agent_changed={'true' if ag else 'false'}")
    print(f"dns_changed={'true' if dns else 'false'}")
    print(f"bus_changed={'true' if bus else 'false'}")
    print(f"supplement_agent_base={agent_base}")
    print(f"clean={'true' if clean else 'false'}")


def main():
    if sys.argv[1:] == ["--admit"]:
        decision, superseded_by = admit(os.environ["GITHUB_SHA"], int(os.environ["GITHUB_RUN_ID"]),
                                        int(os.environ["GITHUB_RUN_ATTEMPT"]))
        print(f"decision={decision}\nsuperseded_by={superseded_by}")
        return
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
