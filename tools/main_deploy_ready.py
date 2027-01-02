"""Admit one main build at a time, and require the Linux pairs that fleet/runtime.rs would select for this main push.

    python3 tools/main_deploy_ready.py --admit            # ci.yml's Admit main build: wait, then build or not
    python3 tools/main_deploy_ready.py --supplement-plan  # what an admitted push has to build
    python3 tools/main_deploy_ready.py --covered          # Linux deploy ready: every binary it needs is verified
    python3 tools/main_deploy_ready.py                    # Main deploy ready: a deployment of it finds its runtime

Two rules hold everywhere here.

- A push builds only while it holds the one main build lock, after a look at main that found nothing ahead of it. It
  ends without a build only once a newer commit passed Linux deploy ready, which covers it. What could not be read is
  neither: the push goes on waiting, and in the end fails.
- An existing pair spares a build only when releasable() says so: the exact commit's own accepted run built and
  published those very bytes, and the Hub would release them. Whatever is not known to be covered is built, and so is
  a binary whose newest pair a deployment of this commit would take and refuse.
"""

from dataclasses import dataclass
from functools import cache
import hashlib
import json
import os
from pathlib import Path
import re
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
PLAN_JOB = "Plan"
VERDICT_JOB = github.VERDICT
ADMISSION_JOB = "Admit main build"
LINUX_JOB = "Build Linux release binaries"
PUBLISH_JOB = "Publish main builds"
READY_JOB = "Linux deploy ready"
# Jobs in ci.yml that gate `Publish main builds` for Linux release binaries, and that job itself.
REQUIRED_RELEASE_JOBS = (PLAN_JOB, VERDICT_JOB, ADMISSION_JOB, LINUX_JOB, PUBLISH_JOB)
LINUX_ARM64_AGENT_JOB = "Build orbit-agent for Linux ARM64"
DARWIN_AGENT_JOB = "Build orbit-agent for macOS"
# The runners ci.yml gives the jobs that make a release, by the label GitHub records on the job.
RELEASE_RUNNERS = {
    LINUX_JOB: {"orbit-linux-release", "ubuntu-24.04"},
    LINUX_ARM64_AGENT_JOB: {"ubuntu-24.04-arm"},
    DARWIN_AGENT_JOB: {"orbit-studio", "xcode-27"},
    PUBLISH_JOB: {"ubuntu-24.04"},
}
# Only a workflow of this repository uploads as this account.
PUBLISHER = "github-actions[bot]"
# Almost as long as GitHub lets a hosted job run. After it the push fails without a build: waiting never turns into
# permission. A build stuck on a runner that is offline has to be cancelled, or its runner brought back.
ADMISSION_WAIT_SECONDS = 340 * 60
# The jobs of all runs share one hourly request budget, and every push that waits looks.
ADMISSION_POLL_SECONDS = 60
# Looks in a row that do not find the push on main before it is refused. GitHub can show a new tip a moment late.
ADMISSION_ATTEMPTS = 10
HISTORY_PAGES = 10


def released(tokens, binaries):
    """The `binaries` a planner's release tokens name, in `binaries` order."""
    return [binary for binary in binaries if binary in tokens]


def without_token():
    """The environment of a planner, which reads the checkout and never GitHub."""
    return {k: v for k, v in os.environ.items() if k != "GH_TOKEN"}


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
                env=without_token(),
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
        capture_output=True, text=True, timeout=remaining, env=without_token(),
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
    """Retry a transient error once without restarting the polling deadline."""
    try:
        return read(arg)
    except subprocess.SubprocessError as error:
        if not github.transient(error):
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


def uploaded_names(uploaded, binary, sha, platform):
    """The (asset, checksum) names of the complete pair of `binary` at `sha`, or None: present, finished and within
    bounds. It is what fleet/published.rs takes for one, whatever is in it."""
    for suffix in SUFFIXES[binary]:
        name = f"{binary}-{sha}-{platform}{suffix}"
        asset, checksum = uploaded.get(name), uploaded.get(name + ".sha256")
        if asset and checksum and 0 < asset["size"] <= 256 * 1024 * 1024 and 0 < checksum["size"] <= 512:
            return name, name + ".sha256"
    return None


def intact(uploaded, names):
    """Whether GitHub's digests prove that the checksum file is the one of its asset, and a workflow uploaded both."""
    name, checksum = names
    digest = re.fullmatch(r"sha256:([0-9a-f]{64})", github.text(uploaded[name], "digest"))
    # github.py publish writes exactly this line.
    line = f"{digest[1]}  {name}\n".encode() if digest else b""
    return (digest is not None and github.text(uploaded[checksum], "digest") == f"sha256:{hashlib.sha256(line).hexdigest()}"
            and all(github.text(uploaded[member], "uploader", "login") == PUBLISHER for member in names))


def published_pair(uploaded, binary, sha):
    """The names of the whole intact pair of `binary` at `sha` for every platform, or None. They say nothing yet about
    the run that made them: releasable() does."""
    pairs = [uploaded_names(uploaded, binary, sha, platform) for platform in PLATFORMS[binary]]
    if not all(pairs) or not all(intact(uploaded, names) for names in pairs):
        return None
    return [name for names in pairs for name in names]


def commit_runs(sha):
    """[(run id, latest attempt, {attempt: its jobs by name})] of every ci.yml push run of main for exactly `sha`."""
    repository = os.environ["GITHUB_REPOSITORY"]
    found = []
    for run in runs_for_sha(sha):
        key = run_key(run)
        if key is None or (github.field(run, "path"), github.field(run, "event"), github.field(run, "head_branch"),
                           github.field(run, "head_sha"), github.field(run, "repository", "full_name"),
                           github.field(run, "head_repository", "full_name")) != (
                github.WORKFLOW, "push", github.BRANCH, sha, repository, repository):
            continue
        attempts = {number: github_read(lambda target: github.attempt_job_rows(*target), (key[0], number))
                    for number in range(1, key[1] + 1)}
        found.append((*key, attempts))
    return found


def passed(jobs, name):
    rows = jobs.get(name, [])
    return len(rows) == 1 and rows[0]["conclusion"] == "success" and (
        name not in RELEASE_RUNNERS or rows[0].get("labels") in [[label] for label in RELEASE_RUNNERS[name]])


def built_bytes(runs, sha):
    """{asset name: digests} of the files that an accepted build of `sha` made, whatever is on the release.

    One attempt passed its checks and built the binaries on allowed runners, where the Hub, orbit-dns and orbit-bus had
    to name that commit. Its publish job, in the same attempt, checked every digest and recorded the files before it
    wrote any (github.py record_build()). How the publication went does not matter here: what it left behind can be
    finished by a later attempt, and stays what this one built."""
    built = {}
    for _, _, attempts in runs:
        for number, jobs in attempts.items():
            def made(name):
                return passed(jobs, name) and jobs[name][0].get("run_attempt") == number
            rows = jobs.get(PUBLISH_JOB, [])
            if (len(rows) != 1 or rows[0].get("run_attempt") != number
                    or rows[0].get("labels") not in [[label] for label in RELEASE_RUNNERS[PUBLISH_JOB]]
                    or not passed(jobs, VERDICT_JOB) or not made(LINUX_JOB)):
                continue
            agent = made(LINUX_ARM64_AGENT_JOB) and made(DARWIN_AGENT_JOB)
            for name, digest in github_read(lambda row: github.build_record(row, sha), rows[0]).items():
                if agent or not name.startswith("orbit-agent-"):
                    built.setdefault(name, set()).add(digest)
    return built


def origin(sha):
    """{asset name: digests} of the files that accepted builds of `sha` made, whether the Hub would release it or not."""
    return built_bytes(commit_runs(sha), sha)


def releasable(sha, own_run=0):
    """{asset name: digests} of the files at `sha` that an accepted run built, and that the Hub would release.

    This is the Linux release policy: a ci.yml push run of main in this repository, for that exact commit, built and
    published them (built_bytes()) and passed Linux deploy ready. As the Hub does, this refuses a commit on which any
    run of the check did not pass. A tree proof is no such run, and Linux builds have no attestation. `own_run` is the
    run that asks: it has not finished, so it does not accept anything."""
    runs = commit_runs(sha)
    accepted = False
    for run_id, latest, attempts in runs:
        jobs = attempts[latest]
        if run_id == own_run:
            continue
        if not passed(jobs, READY_JOB):
            if READY_JOB in jobs:
                return {}
            continue
        accepted = accepted or all(passed(jobs, name) for name in (PLAN_JOB, VERDICT_JOB, LINUX_JOB, PUBLISH_JOB))
    return built_bytes(runs, sha) if accepted else {}


def vouched(digests, built):
    """Whether every file is, byte for byte, one that `built` ({asset name: digests}) names."""
    return all(digest in built.get(name, ()) for name, digest in digests.items())


def changed_since(sha, binary, deadline):
    """Whether HEAD needs another build of `binary` than the one of `sha`."""
    return binary in (releases(sha, deadline) if binary in BINARIES else all_releases(sha, deadline))


def newest_serves(chain, uploaded, binary, changed, made):
    """Whether HEAD can use the newest complete pair of `binary`, on each platform, and an accepted build made it.

    A main deployment takes that pair and no other: fleet/runtime.rs stops at it even when its commit is red, half
    published or reverted since, and refuses when it does not fit. The Hub releases a pair at HEAD as soon as HEAD is
    ready. Neither can tell who put it there, so this has to."""
    for platform in PLATFORMS[binary]:
        for index, sha in enumerate(chain):
            if names := uploaded_names(uploaded, binary, sha, platform):
                if (not intact(uploaded, names) or (index and changed(sha, binary))
                        or not vouched({name: uploaded[name]["digest"] for name in names}, made(sha))):
                    return False
                break
    return True


def missing_pairs(chain, assets, deadline, binaries=BINARIES, *, own_run=0, own=(), built=None):
    """{binary: how far back its last verified coverage is} for each binary that HEAD is not covered for.

    HEAD is covered when nothing changed since the newest pair that is intact and releasable(), byte for byte, and when
    no other pair in front of it would be taken instead. `own` names what the run that asks, which cannot have passed
    Linux deploy ready yet, published at HEAD itself, and `built` the bytes it made: a publication never replaces a
    file, so what is there can be another's. It counts only when this run or an accepted build of HEAD made it."""
    uploaded = {a["name"]: a for a in assets if a["state"] == "uploaded"}
    missing = {}

    @cache
    def changed(sha, binary):
        return changed_since(sha, binary, deadline)

    @cache
    def verified(sha):
        time_left(deadline, f"the runs of {sha}")
        return releasable(sha, own_run)

    @cache
    def made(sha):
        time_left(deadline, f"the builds of {sha}")
        found = {name: set(digests) for name, digests in origin(sha).items()}
        for name, digest in (built or {}).items():  # Every name holds its commit.
            found.setdefault(name, set()).add(digest)
        return found
    for binary in binaries:
        for index, sha in enumerate(chain):
            names = published_pair(uploaded, binary, sha)
            if names is None:
                continue
            accepted = made(sha) if index == 0 and binary in own else verified(sha)
            if not vouched({name: uploaded[name]["digest"] for name in names}, accepted):
                continue
            if (index and changed(sha, binary)) or not newest_serves(chain, uploaded, binary, changed, made):
                missing[binary] = index
            break
        else:
            missing[binary] = len(chain)
    return missing


def run_will_publish(jobs, binary):
    """Return True while no job that `binary` needs to become releasable has failed, cancelled, or skipped."""
    for name in (*REQUIRED_RELEASE_JOBS, READY_JOB):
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
    def failed(self):
        """It never releases: a job on the way there ended without success. A skipped build is no failure."""
        return any(conclusion not in (None, "success") for job in (PLAN_JOB, VERDICT_JOB, ADMISSION_JOB, READY_JOB)
                   for conclusion in self.jobs.get(job, ())) or any(
            conclusion not in (None, "success", "skipped")
            for job in (LINUX_JOB, LINUX_ARM64_AGENT_JOB, DARWIN_AGENT_JOB, PUBLISH_JOB)
            for conclusion in self.jobs.get(job, ()))

    @property
    def final(self):
        """Nothing it does later changes what it means for another push. Linux deploy ready is the last of its release
        jobs: it runs whatever happens, but only after the builds and the publication have ended."""
        return not self.active or self.jobs.get(READY_JOB, [None]) != [None]

    @property
    def settled(self):
        """Its build is over: released, given up, or never needed. One that cannot succeed any more still runs until
        its last job ends."""
        return self.final or (self._is(ADMISSION_JOB, "success") and self._is(LINUX_JOB, "skipped"))

    @property
    def building(self):
        """Admitted, or superseded a moment ago: until GitHub lists the skipped build the two look the same."""
        return not self.settled and self._is(ADMISSION_JOB, "success")

    @property
    def eligible(self):
        """Its checks passed and nothing it needs has failed."""
        return self._is(VERDICT_JOB, "success") and not self.failed

    @property
    def covers(self):
        """builds-main verifiably has what its commit needs, and so what every commit before it needs."""
        return self.eligible and self._is(READY_JOB, "success")


class NotOnMain(Exception):
    pass


def main_history(sha):
    """main's first parents now, newest first: those after `sha`, then `sha` and those before it that are at hand."""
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
            if at is None:
                break
        if seen:
            return newer, seen
        if at is None:
            break
        start = at
    raise NotOnMain(f"{sha} is not on main")


class Admission:
    """One push that wants to build. It reads the other main push runs, and what is final is read once."""

    def __init__(self, sha, run_id, attempt):
        self.sha, self.run_id, self.attempt = sha, run_id, attempt
        self.finals = {}
        self.ancestors = set()
        self.release_id = None
        self.lock = None  # The lock asset while this push holds it.
        self.unsure = False  # A request for the lock went out, and what became of it is not known.

    def push(self, sha, key, active):
        if (key, active) in self.finals:
            return self.finals[key, active]
        push = Push(sha, key[0], active, github.attempt_jobs(*key))
        if push.final:
            self.finals[key, active] = push
        return push

    def look(self, *, thorough=False):
        """What this push does now: ("refused" | "superseded" | "wait" | "free", detail).

        A newer eligible push builds before it, and covers it only once that build is verified. Until then this one
        stays, so when the newer one is cancelled or fails, it is still here to build."""
        newer, seen = main_history(self.sha)
        recent = recent_push_runs()
        if thorough:
            # The branch listing can lag or leave out an active run. Ask for the closest commits by their exact SHA.
            for sha in (*newer[:KEYED_LOOKUPS], *seen[:KEYED_LOOKUPS + 1]):
                known = {run_key(run) for run in recent.get(sha, ())}
                recent.setdefault(sha, []).extend(run for run in runs_for_sha(sha) if run_key(run) not in known)
        me = self.push(self.sha, (self.run_id, self.attempt), True)
        if me.failed:
            return "refused", "its checks failed"
        first = None
        for sha in newer:
            for run in recent.get(sha, ()):
                if (key := run_key(run)) is None:
                    continue
                push = self.push(sha, key, is_active_run(run))
                if push.covers:
                    return "superseded", sha
                if first is None and push.active and push.eligible:
                    first = push
        if first:
            return "wait", f"run {first.run_id} at {first.sha} is newer and builds first"
        if blocker := self.lock_holder():
            return "wait", blocker
        after, before = set(newer), set(seen)
        for sha, runs in recent.items():
            for run in runs:
                key = run_key(run)
                if key is None or key[0] == self.run_id or not is_active_run(run):
                    continue
                push = self.push(sha, key, True)
                if sha not in after and sha not in before and not push.settled and not self.follows(sha):
                    # GitHub can list a push before it shows the new tip. Until its place is known, nobody goes first.
                    return "wait", f"run {push.run_id} at {sha} has no known place on main"
                if push.building:
                    return "wait", f"run {push.run_id} at {sha} builds"
                # A build can start beside its own checks, but not in the place of one whose checks have passed.
                if sha not in after and push.eligible and not push.settled and not me.eligible:
                    return "wait", f"run {push.run_id} at {sha} already passed its checks"
        return "free", ""

    def follows(self, sha):
        """Whether this push's commit comes after `sha`, which main_history() did not reach."""
        if sha not in self.ancestors:
            answer = github.api(f"compare/{sha}...{self.sha}?per_page=1")
            if (github.field(answer, "status"), github.field(answer, "merge_base_commit", "sha")) != ("ahead", sha):
                return False
            self.ancestors.add(sha)
        return True

    def lock_holder(self):
        """Why another push still holds the main build lock, or None. A lock whose build is over is removed.

        It is read each time: a push can give it back and go on waiting, for this one."""
        if self.lock:
            return None
        if self.release_id is None:
            try:
                self.release_id = github.api(f"releases/tags/{github.TAG}")["id"]
            except subprocess.CalledProcessError as error:
                if "(HTTP 404)" in (error.stderr or ""):
                    return None  # Nothing was ever published.
                raise
        lock = github.main_build_lock(github.assets(self.release_id))
        if lock is None:
            return None
        holder = github.main_build_holder(lock)
        created = github.asset_created_at(lock)
        fresh = created is None or time.time() - created < github.BROKEN_LOCK_SECONDS
        if holder == (self.run_id, self.attempt):
            self.lock = lock
            return None
        if holder is None:
            if fresh:
                return "the main build lock names no run yet"
        elif busy := self.busy(holder, fresh):
            return busy
        # By its ID: when another push replaced it meanwhile, this removes nothing.
        github.delete_asset(os.environ["GITHUB_REPOSITORY"], lock)
        return None

    def busy(self, holder, fresh):
        """What the lock's holder still does, or None once its build is over."""
        run_id, attempt = holder
        try:
            run = github.api(f"actions/runs/{run_id}")
        except subprocess.CalledProcessError as error:
            if "(HTTP 404)" in (error.stderr or "") and not fresh:
                return None  # Somebody deleted the run.
            raise
        # A later attempt starts only after this one ended, and has to take the lock itself. An earlier one is an old
        # answer, which says nothing.
        now = github.field(run, "run_attempt")
        if github.field(run, "id") != run_id or type(now) is not int or now < attempt:
            raise github.Malformed(f"GitHub's answer is not run {run_id}, attempt {attempt}")
        if now > attempt:
            return None
        push = self.push(github.text(run, "head_sha"), holder, github.field(run, "status") != "completed")
        return None if push.settled else f"run {run_id} at {push.sha} builds"

    def claim(self):
        if not self.lock:
            self.unsure = True
            self.lock = github.claim_main_build(self.sha, self.run_id, self.attempt)
            self.unsure = self.lock is None  # Refused, perhaps by this push's own earlier request.
        return bool(self.lock)

    def reconcile(self):
        """Find the lock of a request whose answer got lost, before anything else is decided. Otherwise this push could
        wait for a newer one that waits for this very lock. The listing can be late as well, so this goes on until it
        shows some lock."""
        if not self.unsure:
            return
        if self.release_id is None:
            self.release_id = github.rolling_release(os.environ["GITHUB_REPOSITORY"], self.sha)
        lock = github.main_build_lock(github.assets(self.release_id))
        if lock is None:
            return
        if github.text(lock, "label") == f"{self.run_id}-{self.attempt}-build":
            if github.main_build_holder(lock):
                self.lock = lock
            else:
                github.delete_asset(os.environ["GITHUB_REPOSITORY"], lock)  # Its upload broke off.
        self.unsure = False

    def give_back(self):
        if self.lock:
            github.delete_asset(os.environ["GITHUB_REPOSITORY"], self.lock)
            self.lock = None

    def step(self):
        """One round: what this push does now. "admitted" takes the lock, and then a complete look that still finds
        nothing ahead. When an answer is missing it raises, and a lock it holds stays: nobody else may build on what
        this push could not read."""
        self.reconcile()
        decision, detail = self.look()
        if decision == "free":
            if self.claim():
                decision, detail = self.look(thorough=True)
                if decision == "free":
                    return "admitted", ""
            else:
                decision, detail = "wait", "another push took the main build lock first"
        self.give_back()
        return decision, detail


def admit(sha, run_id, attempt):
    """Wait until this push may build or never has to: (decision, the newer commit that covers it)."""
    admission, deadline, absent = Admission(sha, run_id, attempt), time.monotonic() + ADMISSION_WAIT_SECONDS, 0
    while True:
        try:
            decision, detail = admission.step()
            absent = 0
        except NotOnMain as error:
            absent += 1
            if absent >= ADMISSION_ATTEMPTS:
                raise SystemExit(f"builds-main: {error}; it is never built") from None
            decision, detail = "wait", str(error)
        except (subprocess.SubprocessError, ValueError) as error:
            decision, detail = "wait", f"could not read the other main pushes: {github.describe(error)}"
        if decision == "superseded":
            print(f"builds-main: superseded by {detail}, whose verified build covers {sha}", file=sys.stderr)
            return decision, detail
        if decision != "wait":
            print(f"builds-main: {sha} {decision} {detail}".rstrip(), file=sys.stderr)
            return decision, ""
        if time.monotonic() >= deadline:
            raise SystemExit(f"builds-main: {sha} is not built: it still had to wait after {ADMISSION_WAIT_SECONDS} "
                             f"seconds ({detail}). The next main push builds what is missing.")
        print(f"Waiting to build: {detail}", file=sys.stderr, flush=True)
        time.sleep(ADMISSION_POLL_SECONDS)


def supplement_plan(chain, missing, plan_releases, plan_packages, hub_changed, agent_changed, dns_changed, bus_changed):
    """Add to an admitted main push's plan every binary that is `missing` verified coverage (missing_pairs()).

    No other build is running by then, so such a binary was superseded, failed, never verified or never built."""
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
    # Without any verified agent, compare from as far back as this history goes.
    if missing.get("orbit-agent"):
        supplement_agent_base = chain[min(missing["orbit-agent"], len(chain) - 1)]
        if supplement_agent_base == chain[0]:
            supplement_agent_base = ""
    return ordered, packages, new_hub, new_agent, new_dns, new_bus, supplement_agent_base


def needs_clean_build(chain, missing, deadline):
    """Whether a commit since the last verified coverage asked for a clean build. A superseded push never built its
    own, so the build that covers it starts cold in its place."""
    oldest = max(missing.values(), default=0)
    if oldest <= 1:
        return False  # This push's own plan already answers for its own change.
    if oldest >= len(chain):
        return True
    completed = subprocess.run(
        [sys.executable, str(Path(__file__).resolve().parent / "ci-plan" / "plan.py"), chain[oldest]],
        capture_output=True, text=True, timeout=time_left(deadline, f"planner at {chain[oldest]}"), env=without_token(),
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


def wait_for_builds(chain, binaries=BINARIES, *, own_run=0, own=(), built=None):
    """Wait until each of `binaries` that HEAD needs is covered: by what this run built (`built`) and published
    (`own`), or by a verified pair.

    A deployment takes the fleet's own BINARIES, and orbit-dns holds none back. A push that covers older ones answers
    for all SUPPLEMENT_BINARIES, because those end without a build once it is ready."""
    deadline = time.monotonic() + 900
    uploaded = {}

    def uncovered():
        assets = published_assets()
        uploaded.clear()
        uploaded.update({a["name"]: a for a in assets if a["state"] == "uploaded"})
        return missing_pairs(chain, assets, deadline, binaries, own_run=own_run, own=own, built=built)
    missing = uncovered()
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
                if not changed_since(sha, binary, deadline):
                    candidates.append(sha)
            time_left(deadline, binary)
            # GitHub may still have to show what this run just published. A whole pair that is already there and does
            # not count never will.
            late = binary in own and published_pair(uploaded, binary, chain[0]) is None
            if not late and not has_active_ancestor(binary, candidates, recent, keyed_cache):
                blockers.append(binary)
        remaining = time_left(deadline, waiting)
        if blockers:
            # Publication may have finished between the assets and workflow queries.
            latest = uncovered()
            if latest != missing:
                missing = latest
                continue
            reason = "no compatible ancestor CI run active"
            parent = chain[1] if len(chain) > 1 else "none"
            details = []
            for binary in blockers:
                limit = missing[binary]
                last = f"incompatible pair at {chain[limit]}" if limit < len(chain) else "no complete pair that counts"
                details.append(f"{binary} at {chain[0]} (first parent {parent}, {last})")
            raise SystemExit(f"builds-main: {reason}: " + "; ".join(details))
        print(f"Waiting for builds-main: {waiting}", flush=True)
        time.sleep(min(15, remaining))
        time_left(deadline, waiting)
        missing = uncovered()
    print("builds-main has verified compatible Linux pairs for " + ", ".join(binaries))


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
        own_run, deadline = int(os.environ.get("GITHUB_RUN_ID", "0")), time.monotonic() + 300
        try:
            assets = published_assets()
            if os.environ.get("GITHUB_RUN_ATTEMPT", "1") == "1":
                # Another run of this very commit already released these. A rerun builds them again: its artifacts,
                # such as the macOS agent that is signed next, must all be its own.
                uploaded = {a["name"]: a for a in assets if a["state"] == "uploaded"}
                pairs = {b: names for b in plan_releases if (names := published_pair(uploaded, b, chain[0]))}
                accepted = releasable(chain[0], own_run) if pairs else {}
                done = {b for b, names in pairs.items() if vouched({n: uploaded[n]["digest"] for n in names}, accepted)}
                plan_releases = [b for b in plan_releases if b not in done]
                plan_packages = {b: package for b, package in plan_packages.items() if b not in done}
                gw, ag = gw and "orbit-hub" not in done, ag and "orbit-agent" not in done
                dns, bus = dns and "orbit-dns" not in done, bus and "orbit-bus" not in done
            missing = missing_pairs(chain, assets, deadline, SUPPLEMENT_BINARIES, own_run=own_run)
            clean = clean or needs_clean_build(chain, missing, deadline)
        except (Exception, SystemExit) as error:
            # Nothing is known to be covered, so every binary may be owed: whatever a superseded push left included.
            print(f"builds-main: could not verify what is covered ({type(error).__name__}: "
                  f"{github.describe(error)}); building every binary", file=sys.stderr)
            missing, clean = dict.fromkeys(SUPPLEMENT_BINARIES, len(chain)), True
        ordered, packages, gw, ag, dns, bus, agent_base = supplement_plan(
            chain, missing, plan_releases, plan_packages, gw, ag, dns, bus)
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
    binaries = SUPPLEMENT_BINARIES if sys.argv[1:] == ["--covered"] else BINARIES
    wait_for_builds(chain, binaries, own_run=int(os.environ["GITHUB_RUN_ID"]), own=json.loads(os.environ["PUBLISHED"]),
                    built=json.loads(os.environ["BUILT"]))


if __name__ == "__main__":
    main()
