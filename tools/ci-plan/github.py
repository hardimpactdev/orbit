"""Look up successful tree proofs and publish immutable main build assets."""

import argparse
import calendar
from collections import defaultdict
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time
from urllib.parse import quote, urlencode

import publishing
import surfaces

TAG = "builds-main"
# The isolated rehearsal release: its own fixed tag and its own publishing.json switch.
REHEARSAL_TAG = "builds-rehearsal"
CHECK = "Required checks"
WORKFLOW = ".github/workflows/ci.yml"
BRANCH = "main"


@dataclass(frozen=True)
class LinuxServerWorkflow:
    path: str
    build: str
    caller: str
    checks: tuple[str, ...]
    select: str
    verify: str


CONN_SERVER = LinuxServerWorkflow(
    ".github/workflows/conn-server-linux.yml", ".github/workflows/conn-server-linux-build.yml",
    "Linux Conn Server archive",
    ("Linux Conn Server archive / Linux Conn Server archive",
     "Linux Conn Server archive / Linux Conn Server archive (reproduce)",
     "Linux Conn Server archive / Linux Conn Server archive reproducibility",
     "Linux Conn Server archive / Release selection graphs"),
    "Select Linux Conn Server", "Verify Linux Conn Server archive",
)

# Every input that defines what a run checks and how Required checks judges it: the root
# workflow, each workflow it calls, the selector and gate (tools/ci-plan), the import record and
# its checks (monorepo/). A proof counts only when its run carried main's own copy of every one,
# so a change to any of them verifies clean.
TRUSTED = (
    WORKFLOW,
    ".github/workflows/apple-signing-inputs.yml",
    ".github/workflows/conn-server-checks.yml",
    ".github/workflows/conn-server-ci.yml",
    ".github/workflows/conn-gpui-checks.yml",
    ".github/workflows/conn-checks.yml",
    ".github/workflows/conn-ios-checks.yml",
    ".github/workflows/macos-ipc.yml",
    "tools/ci-plan",
    "monorepo",
)
# Prose-only files and unit-test suites inside a trusted folder that no check, build, or gate
# executes (derived from surfaces.TRUSTED_PROSE and surfaces.TRUSTED_TEST_PREFIXES so prose pin
# updates and test-only edits preserve proof reuse without duplicating paths).
def _trusted_excluded():
    grouped = defaultdict(set)
    for prose in surfaces.TRUSTED_PROSE:
        folder, sep, leaf = prose.rpartition("/")
        if sep and folder in TRUSTED:
            grouped[folder].add(leaf)
    return {folder: frozenset(leaves) for folder, leaves in grouped.items()}


def _trusted_excluded_test_prefixes():
    grouped = defaultdict(set)
    for prefix in surfaces.TRUSTED_TEST_PREFIXES:
        folder, sep, leaf_prefix = prefix.rpartition("/")
        if sep and folder in TRUSTED and leaf_prefix:
            grouped[folder].add(leaf_prefix)
    return {folder: tuple(sorted(prefixes)) for folder, prefixes in grouped.items()}


TRUSTED_EXCLUDED = _trusted_excluded()
TRUSTED_EXCLUDED_TEST_PREFIXES = _trusted_excluded_test_prefixes()
# Bumped whenever a proof's meaning changes, so proofs from older CI never match.
PROOF_VERSION = "v3"
# Only Linux x86_64 publishes a Hub, orbit-dns or orbit-bus.
# The agent builds for Linux x86_64, Linux ARM64 (both uploaded publicly to builds-main) and Apple
# silicon Macs, whose pre-signing `Orbit Agent.app` ZIP is validated as a release input and consumed
# by apple-signing-inputs.yml rather than uploaded publicly to builds-main (historical Darwin assets
# on builds-main stay within retention).
ASSET = re.compile(
    r"(?!orbit-(?:hub|dns|bus)-[0-9a-f]{40}-(?:linux-aarch64|darwin))"
    r"(?P<binary>orbit-hub|orbit-agent|orbit-dns|orbit-bus)-(?P<commit>[0-9a-f]{40})"
    r"-(?P<platform>linux-x86_64|linux-aarch64|darwin-arm64)(?:\.tar\.gz|\.zip)?(?:\.sha256)?"
)
PUBLIC_PLATFORMS = frozenset({"linux-x86_64", "linux-aarch64"})
KEEP_BUILDS = 20
ORPHAN_STARTER_SECONDS = 60 * 60
_UTC_STAMP = re.compile(r"[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z")


# A `gh` call that hangs must not hold its job until the job's own timeout.
API_SECONDS = 60
# One more look at a proof GitHub could not show yet, or could not answer for.
PROOF_RETRY_SECONDS = 2.5
# A 154 MB asset usually uploads in 5 to 30 seconds.
UPLOAD_SECONDS = 120
UPLOAD_ATTEMPTS = 3
UPLOAD_RETRY_SECONDS = 3
PUBLISH_WORKERS = 4
DELETE_SECONDS = 30
# No old build's deletion starts after this. The next pass prunes what is left.
PRUNE_SECONDS = 120
TRANSIENT = re.compile(
    r"HTTP (?:408|429|5[0-9]{2})\b|connection re(?:set|fused)|broken pipe|time(?:d )?out|\bEOF\b"
    r"|temporary failure|server closed", re.I)


def gh(*args, input_text=None, timeout=None):
    return subprocess.run(["gh", *args], check=True, text=True, capture_output=True, input=input_text,
                          timeout=timeout).stdout


def api(path, *args):
    return json.loads(gh("api", f"repos/{os.environ['GITHUB_REPOSITORY']}/{path}", *args, timeout=API_SECONDS))


def transient(error):
    """Whether a failed `gh` call may pass when repeated: a timeout, a server error or a lost connection."""
    return isinstance(error, subprocess.TimeoutExpired) or bool(TRANSIENT.search(getattr(error, "stderr", None) or ""))


def describe(error):
    if isinstance(error, subprocess.TimeoutExpired):
        return f"timed out after {error.timeout:g}s"
    return (getattr(error, "stderr", None) or str(error)).strip()


def pages(path):
    return api(path, "--paginate", "--slurp")


def proof_name(tree, base_tree, plan_digest):
    """The plan digest binds a proof to the exact selection it ran, so a run that checked less
    than the push would plan (an incomplete proof) never matches."""
    if not re.fullmatch(r"[0-9a-f]{16}", plan_digest or ""):
        raise ValueError("a proof needs the plan's digest")
    return f"ci-tree-{PROOF_VERSION}-{tree}-{base_tree}-{plan_digest}"


class Malformed(ValueError):
    """A GitHub answer in the proof lookup is not the shape GitHub documents: never a proof."""


def field(record, *keys):
    """The value at `keys` in a GitHub answer, or None when a level is missing, null or not an object.

    A missing value then fails the comparison it feeds, so it never proves a tree."""
    for key in keys:
        if not isinstance(record, dict):
            return None
        record = record.get(key)
    return record


def text(record, *keys):
    """The string at `keys` in a GitHub answer, or "" when it is missing or not a string."""
    value = field(record, *keys)
    return value if isinstance(value, str) else ""


def listed(value):
    """A list GitHub must answer with. Anything else ends the lookup unproved: a list read as
    empty could hide a pull request on the branch or an event that changed its base."""
    if not isinstance(value, list):
        raise Malformed(f"expected a list from GitHub, got {type(value).__name__}")
    return value


def nullable_list(record, key):
    """The list at `key`, which GitHub answers null when it has none. A missing key or any other
    value ends the lookup unproved, so it cannot hide what the list would disqualify."""
    if not isinstance(record, dict) or key not in record:
        raise Malformed(f"GitHub's answer has no {key}")
    value = record[key]
    return [] if value is None else listed(value)


def object_at(tree, path, entries=None):
    """The Git object id of `path` in `tree`, or None."""
    entries = {} if entries is None else entries
    sha = tree
    for part in path.split("/"):
        if sha not in entries:
            entries[sha] = {text(entry, "path"): text(entry, "sha") or None
                            for entry in listed(field(api(f"git/trees/{sha}"), "tree"))}
        sha = entries[sha].get(part)
        if sha is None:
            return None
    return sha


def commit_tree(sha):
    """The tree of commit `sha`, or "" when GitHub's answer names no commit to read or no tree."""
    if not (isinstance(sha, str) and sha):
        return ""
    return text(api(f"git/commits/{sha}"), "tree", "sha")


def trusted_value(tree, path, entries=None):
    """Git identity of trusted input `path` in `tree`, excluding regular-file prose in
    TRUSTED_EXCLUDED and regular `test_*.py` suites in TRUSTED_EXCLUDED_TEST_PREFIXES."""
    entries = {} if entries is None else entries
    sha = object_at(tree, path, entries)
    if sha is None:
        return None
    excluded = TRUSTED_EXCLUDED.get(path)
    test_prefixes = TRUSTED_EXCLUDED_TEST_PREFIXES.get(path)
    if not excluded and not test_prefixes:
        return sha
    tree_key = ("full", sha)
    if tree_key not in entries:
        raw_tree = listed(field(api(f"git/trees/{sha}"), "tree"))
        entries[tree_key] = [
            (text(e, "path"), text(e, "sha") or None, text(e, "mode") or "100644", text(e, "type") or "blob")
            for e in raw_tree
        ]
    items = []
    for name, entry_sha, mode, kind in entries[tree_key]:
        if not name or entry_sha is None:
            return None
        is_excluded = (
            (excluded and name in excluded)
            or (test_prefixes and name.startswith(test_prefixes) and name.endswith(".py"))
        )
        if is_excluded:
            # Exempt content edits to a regular file only; mode/type changes (symlink, submodule, dir) fail closed.
            if mode != "100644" or kind != "blob":
                return None
            continue
        items.append((name, mode, kind, entry_sha))
    items.sort()
    return tuple(items) if items else None


def carries(tree, trusted):
    """`tree` holds main's own copy of every trusted input."""
    entries = {}
    return bool(tree) and all(trusted_value(tree, path, entries) == expected for path, expected in trusted.items())


def drifted(tree, trusted):
    """The trusted inputs of which `tree` does not hold main's own copy."""
    entries = {}
    return [path for path, expected in trusted.items() if trusted_value(tree, path, entries) != expected]


def refused(reason, **detail):
    """One log line per rejected proof: `proof refused: {"reason": ..., "run": ...}`, on stderr."""
    print(f"proof refused: {json.dumps({'reason': reason, **detail})}", file=sys.stderr)


# Events that move a pull request to another base (issue events API; the timeline API omits them).
RETARGETS = {"base_ref_changed", "automatic_base_change_succeeded", "automatic_base_change_failed"}
# GitHub names every issue event in lower snake case (`labeled`, `added_to_project_v2`).
EVENT_NAME = re.compile(r"[a-z]+(?:_[a-z0-9]+)*")


def event_name(event):
    """The name of an issue event. An event without a valid one could be a base change, so it
    ends the lookup unproved rather than counting as some other event."""
    name = field(event, "event")
    if not (isinstance(name, str) and EVENT_NAME.fullmatch(name)):
        raise Malformed("an issue event has no valid name")
    return name


COMMIT = re.compile(r"[0-9a-f]{40}")


def trusted_callees():
    return {path for path in TRUSTED if path.startswith(".github/workflows/") and path != WORKFLOW}


def tested_merge(run, repo):
    """The pull request number and merge commit GitHub recorded for the exact run attempt, or None.

    For a pull_request run GitHub resolves ci.yml's local reusable workflows (`./.github/...`) at
    the commit the run checked out, refs/pull/N/merge, and records each call on the attempt."""
    attempt = api(f"actions/runs/{run['id']}/attempts/{run['run_attempt']}")
    if (field(attempt, "id") != run["id"] or field(attempt, "run_attempt") != run["run_attempt"]
            or field(attempt, "head_sha") != run["head_sha"] or field(attempt, "event") != "pull_request"
            or field(attempt, "path") != WORKFLOW):
        return None
    callees = trusted_callees()
    found = set()
    for call in listed(field(attempt, "referenced_workflows") or []):
        ref, sha = text(call, "ref"), text(call, "sha")
        number = re.fullmatch(r"refs/pull/([1-9][0-9]*)/merge", ref)
        prefix = f"{repo}/"
        path = text(call, "path")
        callee = path[len(prefix):-len(f"@{sha}")] if path.startswith(prefix) and path.endswith(f"@{sha}") else None
        # Every call is a local one of main's, recorded at the merge commit: one pull request, one commit.
        if not (number and COMMIT.fullmatch(sha) and callee in callees):
            return None
        found.add((int(number[1]), sha))
    return found.pop() if len(found) == 1 else None


def tested_merge_group(branch, head, tree, base_tree):
    """Whether a merge group run on `branch` at commit `head` tested `tree` against `base_tree`.

    GitHub names a merge group's branch gh-readonly-queue/<base>/... and builds its commit on the
    queue's base: the commit is the tree it tested and its first parent is the base it tested
    against. A branch, commit or parent GitHub does not answer in that shape proves nothing."""
    if not (branch.startswith(f"gh-readonly-queue/{BRANCH}/") and COMMIT.fullmatch(head)):
        return False
    commit = api(f"git/commits/{head}")
    if field(commit, "sha") != head or field(commit, "tree", "sha") != tree:
        return False
    parents = field(commit, "parents")
    if not (isinstance(parents, list) and parents):
        return False
    first = field(parents[0], "sha")
    if not (isinstance(first, str) and COMMIT.fullmatch(first)
            and all(isinstance(sha := field(parent, "sha"), str) and COMMIT.fullmatch(sha) for parent in parents)):
        return False
    parent = api(f"git/commits/{first}")
    return field(parent, "sha") == first and field(parent, "tree", "sha") == base_tree


def main_refusal(run, tree, base_tree, repo):
    """Why the run is no test of `tree` against `base_tree` for main, or None when it is one."""
    event, branch, head = text(run, "event"), text(run, "head_branch"), text(run, "head_sha")
    if event == "merge_group":
        return None if tested_merge_group(branch, head, tree, base_tree) else "merge-group-tested-other-trees"
    if event != "pull_request":
        return "event-proves-nothing"
    if field(run, "head_repository", "full_name") != repo:
        return "head-in-another-repository"
    if not branch or not COMMIT.fullmatch(head):
        return "run-names-no-branch-or-head"
    if not (recorded := tested_merge(run, repo)):
        return "no-single-recorded-merge"
    number, merge = recorded
    if any(field(listing, "number") != number for listing in nullable_list(run, "pull_requests")):
        return "run-lists-another-pull-request"
    # The run's branch has exactly one pull request ever, and it is the one GitHub recorded.
    owner = repo.split("/")[0]
    pulls = [pull for page in listed(pages(f"pulls?state=all&head={quote(f'{owner}:{branch}', safe='')}&per_page=100"))
             for pull in listed(page)]
    if len(pulls) != 1 or field(pulls[0], "number") != number:
        return "branch-has-other-pull-requests"
    pull = api(f"pulls/{number}")
    # A null or missing field (a base or head repository GitHub no longer has) matches nothing.
    if not (field(pull, "number") == number and field(pull, "base", "ref") == BRANCH
            and field(pull, "base", "repo", "full_name") == repo
            and field(pull, "head", "ref") == branch and field(pull, "head", "repo", "full_name") == repo):
        return "pull-request-not-from-this-branch-into-main"
    if field(pull, "head", "sha") != head:
        return "pull-request-head-moved"
    landed = text(pull, "merge_commit_sha")
    if not (landed and commit_tree(landed) == tree):
        return "pull-request-merges-to-another-tree"
    # Its base never changed, so the merge the run tested was into main.
    if any(event_name(event) in RETARGETS
           for page in listed(pages(f"issues/{number}/events?per_page=100")) for event in listed(page)):
        return "pull-request-was-retargeted"
    # The recorded merge is main's base and this head, with exactly the tree and base tree the proof names.
    commit = api(f"git/commits/{merge}")
    parents = [field(parent, "sha") for parent in listed(field(commit, "parents") or [])]
    if field(commit, "tree", "sha") != tree:
        return "recorded-merge-has-another-tree"
    if not (len(parents) == 2 and parents[1] == head and commit_tree(parents[0]) == base_tree):
        return "recorded-merge-has-other-parents"
    return None


def tested_for_main(run, tree, base_tree, repo, trusted):
    """Whether the run tested `tree` against `base_tree`, with main's CI, on a merge group or a pull request
    that only ever targeted main.

    GitHub takes a run's workflow and checkout from the commit it tests: the merge group's own commit, or
    refs/pull/N/merge, never the branch tip. main_refusal ties that commit to `tree`, so `tree` is what must
    carry main's CI. A branch tip behind main's CI proves its merge; a merge that changes main's CI could name
    and pass any proof it likes, and proves nothing."""
    where = {"run": field(run, "id"), "event": text(run, "event"), "branch": text(run, "head_branch")}
    if reason := main_refusal(run, tree, base_tree, repo):
        refused(reason, **where)
        return False
    if not carries(tree, trusted):
        refused("tested-tree-changes-trusted-inputs", **where, paths=drifted(tree, trusted))
        return False
    return True


def proof_runs(tree, base_tree, plan_digest, *, merge_group_only=False, pending=None):
    """Each (run id, its latest attempt) of a pull request or merge group run that recorded the proof
    of `tree` against `base_tree` with this plan, tested it for main and ran main's own CI definition.

    `pending` collects why another look could find more: GitHub lists a new artifact with a delay."""
    repo = os.environ["GITHUB_REPOSITORY"]
    name = proof_name(tree, base_tree, plan_digest)
    trusted = None
    # Read every page before judging any run: a later page GitHub answers malformed ends the
    # lookup unproved instead of going unread behind an earlier proof.
    artifacts = [artifact for page in listed(pages(f"actions/artifacts?name={name}&per_page=100"))
                 for artifact in listed(field(page, "artifacts"))]
    if not artifacts:
        refused("no-artifact", name=name)
        if pending is not None:
            pending.append("no-artifact")
    for artifact in artifacts:
        run_id = field(artifact, "workflow_run", "id")
        if field(artifact, "expired") is not False or field(artifact, "name") != name:
            refused("artifact-expired-or-misnamed", run=run_id)
            continue
        if type(run_id) is not int:
            refused("artifact-names-no-run")
            continue
        run = api(f"actions/runs/{run_id}")
        attempt = field(run, "run_attempt")
        if field(run, "path") != WORKFLOW or field(run, "id") != run_id or type(attempt) is not int or attempt < 1:
            refused("not-a-run-of-ci", run=run_id)
            continue
        if merge_group_only and text(run, "event") != "merge_group":
            refused("not-a-merge-group-run", run=run_id, event=text(run, "event"))
            continue
        if trusted is None:
            entries = {}
            trusted = {path: trusted_value(base_tree, path, entries) for path in TRUSTED}
        if None in trusted.values():
            refused("base-lacks-trusted-inputs", run=run_id,
                    paths=[path for path, value in trusted.items() if value is None])
            continue
        if not tested_for_main(run, tree, base_tree, repo, trusted):
            continue
        yield run_id, attempt


def attempt_job_rows(run_id, attempt):
    """{job name: [job objects]} of one run attempt, each with a valid name and conclusion."""
    jobs = {}
    for page in listed(pages(f"actions/runs/{run_id}/attempts/{attempt}/jobs?per_page=100")):
        for job in listed(field(page, "jobs")):
            if not isinstance(job, dict):
                raise Malformed("a job entry is not an object")
            name = job.get("name")
            if not isinstance(name, str) or not name.strip():
                raise Malformed("a job entry has no valid name")
            if "conclusion" not in job:
                raise Malformed(f"job {name!r} has no conclusion")
            conclusion = job["conclusion"]
            if conclusion is not None and (not isinstance(conclusion, str) or not conclusion.strip()):
                raise Malformed(f"job {name!r} has invalid conclusion")
            jobs.setdefault(name, []).append(job)
    return jobs


def attempt_jobs(run_id, attempt):
    """{job name: [conclusions]} of one run attempt."""
    return {name: [row["conclusion"] for row in rows] for name, rows in attempt_job_rows(run_id, attempt).items()}


def proved(tree, base_tree, plan_digest, *, merge_group_only=False):
    """Whether a run that tested `tree` against `base_tree` with the same plan passed Required checks with main's own CI definition.

    Looks once more when GitHub failed in passing, lists no such artifact yet or has not concluded the run's
    Required checks. A refused proof is final."""
    for last in (False, True):
        pending = []
        try:
            for run_id, attempt in proof_runs(tree, base_tree, plan_digest, merge_group_only=merge_group_only,
                                              pending=pending):
                conclusions = attempt_jobs(run_id, attempt).get(CHECK, [])
                if "success" in conclusions:
                    return True
                refused("required-checks-not-passed", run=run_id, attempt=attempt, conclusions=conclusions)
                if None in conclusions:
                    pending.append("required-checks-pending")
        except subprocess.SubprocessError as error:
            if last or not transient(error):
                raise
            pending.append(describe(error))
        if last or not pending:
            return False
        print(f"proof lookup: looking again in {PROOF_RETRY_SECONDS}s ({'; '.join(pending)})", file=sys.stderr)
        time.sleep(PROOF_RETRY_SECONDS)


# Maximum number of batched merge-group commits chained on a single main push.
MAX_BATCH_STEPS = 8


def _git_out(root, *args):
    return subprocess.run(["git", *args], cwd=root, check=True, capture_output=True).stdout


def proved_batch(root, head_sha, base_sha, push_digest, *, max_steps=MAX_BATCH_STEPS):
    """Whether a batched main push `base_sha..head_sha` (2..=max_steps first-parent commits) is
    proved step-by-step by canonical merge-group runs, with every intermediate commit carrying the
    same trusted CI definition, never requiring a clean run, and the union of step selections
    covering every check required by the combined push plan."""
    if not (COMMIT.fullmatch(head_sha or "") and COMMIT.fullmatch(base_sha or "")):
        return False
    if not re.fullmatch(r"[0-9a-f]{16}", push_digest or ""):
        return False
    if head_sha == base_sha:
        return False
    try:
        commits = _git_out(root, "rev-list", "--first-parent", "--reverse", f"{base_sha}..{head_sha}").decode().splitlines()
        if not (2 <= len(commits) <= max_steps) or commits[-1] != head_sha:
            print(f"proved_batch: refused ({len(commits)} first-parent commits, expected 2..={max_steps})", file=sys.stderr)
            return False
        first_parent = _git_out(root, "rev-parse", f"{commits[0]}^1").decode().strip()
        if first_parent != base_sha:
            print("proved_batch: refused (first commit parent does not match base_sha)", file=sys.stderr)
            return False
        base_tree = _git_out(root, "rev-parse", f"{base_sha}^{{tree}}").decode().strip()
        push_raw = _git_out(root, "diff", "--no-renames", "--name-only", "-z", base_sha, head_sha, "--")
    except subprocess.CalledProcessError as error:
        print(f"proved_batch: refused (git failed: {error})", file=sys.stderr)
        return False

    entries = {}
    trusted = {path: trusted_value(base_tree, path, entries) for path in TRUSTED}
    if None in trusted.values():
        print("proved_batch: refused (missing trusted input at base_tree)", file=sys.stderr)
        return False

    import plan as ci_plan

    push_changed = set(push_raw.decode().split("\0")) - {""}
    push_orbit, push_selection = ci_plan.plan_paths(root, push_changed, base=base_sha)
    push_outputs = ci_plan.outputs(push_orbit, push_selection)
    if push_outputs["clean"] or push_outputs["plan_digest"] != push_digest:
        print(
            f"proved_batch: refused (combined push clean={push_outputs['clean']} "
            f"digest={push_outputs['plan_digest']} expected={push_digest})",
            file=sys.stderr,
        )
        return False
    push_selected = set(json.loads(push_outputs.get("selected", "[]")))

    parent = base_sha
    parent_tree = base_tree
    covered_selected = set()
    for commit in commits:
        try:
            step_tree = _git_out(root, "rev-parse", f"{commit}^{{tree}}").decode().strip()
            raw_changed = _git_out(root, "diff", "--no-renames", "--name-only", "-z", parent, commit, "--")
        except subprocess.CalledProcessError as error:
            print(f"proved_batch: refused (git failed at {commit[:12]}: {error})", file=sys.stderr)
            return False
        if not carries(step_tree, trusted):
            print(f"proved_batch: refused (trusted CI inputs drifted at {commit[:12]})", file=sys.stderr)
            return False
        changed = set(raw_changed.decode().split("\0")) - {""}
        orbit, selection = ci_plan.plan_paths(root, changed, base=parent)
        step_outputs = ci_plan.outputs(orbit, selection)
        if step_outputs["clean"]:
            print(f"proved_batch: refused (step {commit[:12]} requires clean run)", file=sys.stderr)
            return False
        if not proved(step_tree, parent_tree, step_outputs["plan_digest"], merge_group_only=True):
            print(
                f"proved_batch: refused (no canonical merge_group proof for {commit[:12]} "
                f"digest={step_outputs['plan_digest']})",
                file=sys.stderr,
            )
            return False
        covered_selected.update(json.loads(step_outputs.get("selected", "[]")))
        parent = commit
        parent_tree = step_tree
    missing = sorted(push_selected - covered_selected)
    if missing:
        print(f"proved_batch: refused (combined push checks not covered by batch steps: {missing})", file=sys.stderr)
        return False
    return True


def assets(release_id):
    return [asset for page in pages(f"releases/{release_id}/assets?per_page=100") for asset in page]


def stale_starter(asset, now, *, max_age=ORPHAN_STARTER_SECONDS):
    """Whether `asset` is an orphaned unfinished upload (`state == 'starter'`) older than `max_age`.

    Fails closed (False) on missing, non-string, or non-strict `%Y-%m-%dT%H:%M:%SZ` timestamps."""
    if not isinstance(asset, dict) or asset.get("state") != "starter":
        return False
    stamp = asset_created_at(asset)
    return stamp is not None and now - stamp > max_age


def asset_created_at(asset):
    created = text(asset, "created_at")
    if not _UTC_STAMP.fullmatch(created):
        return None
    try:
        return datetime.strptime(created, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=timezone.utc).timestamp()
    except ValueError:
        return None


def prunable_builds(rows, published_commit, *, now=None):
    """Keep the newest complete binary and checksum pairs for each package and platform,
    and prune stale orphaned `starter` assets for other commits."""
    if now is None:
        now = time.time()
    builds = defaultdict(dict)
    stale_starters = []
    for asset in rows:
        match = ASSET.fullmatch(text(asset, "name"))
        if not match:
            continue
        if asset.get("state") == "uploaded":
            pair = builds[match["binary"], match["platform"]].setdefault(match["commit"], {})
            pair[asset["name"]] = asset
        elif match["commit"] != published_commit and stale_starter(asset, now):
            stale_starters.append(asset)
    for commits in builds.values():
        complete = []
        for commit, pair in commits.items():
            binaries = [name for name in pair if not name.endswith(".sha256")]
            if len(pair) == 2 and len(binaries) == 1 and f"{binaries[0]}.sha256" in pair:
                complete.append((commit, list(pair.values())))
        complete.sort(
            key=lambda build: (max(asset["created_at"] for asset in build[1]), build[0]),
            reverse=True,
        )
        for commit, pair in complete[KEEP_BUILDS:]:
            if commit != published_commit:
                yield pair
    for asset in stale_starters:
        yield [asset]


NOTES = ("Commit-keyed Orbit Hub, agent, DNS and message bus builds, and Linux Conn Server archives, from main. "
         "Not versioned releases.")
REHEARSAL_NOTES = ("Rehearsal builds only, isolated from builds-main. Nothing in production discovers, "
                   "pins or deploys these assets. Not versioned releases.")


@dataclass(frozen=True)
class Channel:
    """One rolling release and the publishing.json switch that alone authorizes writing to it.

    Only the two fixed channels below exist. Each publisher resolves its release ID, lists assets,
    verifies checksums, retries, prunes and builds download URLs through exactly one channel, so a
    rehearsal never reads, writes or prunes a builds-main asset, and its switch never stands in for
    builds-main's (or the reverse)."""

    tag: str
    switch: str
    title: str
    notes: str


MAIN = Channel(TAG, "builds-main", "Main builds", NOTES)
REHEARSAL = Channel(REHEARSAL_TAG, "builds-rehearsal", "Rehearsal builds", REHEARSAL_NOTES)
CHANNELS = (MAIN, REHEARSAL)


def channel_for(rehearsal):
    return REHEARSAL if rehearsal else MAIN


def require_channel(channel):
    """Refuse before any write unless `channel` is one of the fixed channels and its own switch is on."""
    if channel not in CHANNELS:
        raise publishing.PublishingError(f"unknown release channel {channel!r}")
    publishing.require(channel.switch)


def _release_id(channel):
    release = api(f"releases/tags/{quote(channel.tag)}")
    # GitHub resolves exactly this tag; anything else (a redirect, a renamed tag) is not this channel's.
    if release.get("tag_name", channel.tag) != channel.tag:
        raise ValueError(f"GitHub returned release {release.get('tag_name')!r} for tag {channel.tag}")
    return release["id"]


def rolling_release(repo, sha, channel=MAIN):
    try:
        return _release_id(channel)
    except subprocess.CalledProcessError as error:
        if "(HTTP 404)" not in error.stderr:
            raise

    # A different run may have created the release while this runner built.
    try:
        gh("release", "create", channel.tag, "--repo", repo, "--target", sha, "--prerelease",
           "--latest=false", "--title", channel.title,
           "--notes", channel.notes)
    except subprocess.CalledProcessError as error:
        try:
            return _release_id(channel)
        except subprocess.CalledProcessError:
            raise error from None
    return _release_id(channel)


# The trusted release baseline: the manifest of the last successful Hub promotion.
def delete_asset(repo, asset):
    """Delete one release asset. One that is already gone counts as deleted."""
    try:
        # A DELETE has no response body.
        gh("api", "--method", "DELETE", f"repos/{repo}/releases/assets/{asset['id']}", timeout=DELETE_SECONDS)
    except subprocess.CalledProcessError as error:
        if "(HTTP 404)" not in error.stderr:
            raise


def upload(repo, file, old, channel=MAIN):
    """Upload one asset, each attempt within UPLOAD_SECONDS, and repeat a timeout or transient failure.

    A repeat first reads what the failed attempt left: GitHub may have finished it. An uploaded asset is
    immutable, so it is accepted with these bytes and refused with others; only a `starter` is replaced."""
    for attempt in range(1, UPLOAD_ATTEMPTS + 1):
        try:
            if attempt > 1:
                old = next((asset for asset in assets(_release_id(channel)) if asset["name"] == file.name), None)
                if old is not None and old["state"] == "uploaded":
                    if old.get("digest") != f"sha256:{file_sha256(file)}":
                        raise ValueError(f"the interrupted upload left other bytes: {file.name}")
                    return
            if old is not None and old["state"] == "starter":
                delete_asset(repo, old)
            gh("release", "upload", channel.tag, "--repo", repo, str(file), timeout=UPLOAD_SECONDS)
            return
        except subprocess.SubprocessError as error:
            print(f"upload of {file.name} failed (attempt {attempt} of {UPLOAD_ATTEMPTS}): {describe(error)}",
                  file=sys.stderr)
            if attempt == UPLOAD_ATTEMPTS or not transient(error):
                raise
            time.sleep(UPLOAD_RETRY_SECONDS)


def prune(repo, groups):
    """Delete each group of old assets, several at a time and within PRUNE_SECONDS. What a slow or passing failure
    leaves waits for the next pass."""
    deadline = time.monotonic() + PRUNE_SECONDS

    def remove(group):
        if time.monotonic() >= deadline:
            return [asset["name"] for asset in group]
        # Drop checksums first so an asset being pruned stops looking deployable.
        ordered = sorted(group, key=lambda asset: not asset["name"].endswith(".sha256"))
        for index, asset in enumerate(ordered):
            for last in (False, True):
                try:
                    delete_asset(repo, asset)
                    break
                except subprocess.SubprocessError as error:
                    if not transient(error):
                        raise
                    if last:
                        print(f"could not prune {asset['name']}: {describe(error)}", file=sys.stderr)
                        return [left["name"] for left in ordered[index:]]
        return []

    with ThreadPoolExecutor(max_workers=PUBLISH_WORKERS) as pool:
        left = [name for names in pool.map(remove, groups) for name in names]
    if left:
        print(f"::warning::{len(left)} old build assets were not pruned: {', '.join(left)}", file=sys.stderr)


# The title of the notice publish() leaves on its job: the exact bytes this attempt built for the commit.
BUILD_RECORD = "Main build"


def record_build(sha, files):
    """State which public files this attempt built, before any of them is written. Returns {asset name: digest}.

    Only what it built itself: a file that is already on the release stays there, whoever put it there, and this job
    says nothing about it. GITHUB_OUTPUT hands the same to the readiness checks of this run."""
    built = {file.name: f"sha256:{file_sha256(file)}" for file in files}
    record = json.dumps({"commit": sha, "assets": built}, separators=(",", ":"), sort_keys=True)
    print(f"::notice title={BUILD_RECORD}::{record}", flush=True)
    if output := os.environ.get("GITHUB_OUTPUT"):
        with open(output, "a", encoding="utf-8") as handle:
            handle.write(f"built={json.dumps(built, separators=(',', ':'), sort_keys=True)}\n")
    return built


def build_record(run_job, sha):
    """{asset name: "sha256:<hex>"} that the publish job `run_job` recorded for `sha`, or {}.

    GitHub keeps the notice with the job of that one run attempt, and only the job itself can write it. So unlike a
    name or a digest on the release, it says which run built exactly these bytes."""
    if type(field(run_job, "id")) is not int:
        return {}
    notices = [note for note in listed(api(f"check-runs/{run_job['id']}/annotations?per_page=100"))
               if text(note, "title") == BUILD_RECORD]
    try:
        [note] = notices
        record = json.loads(text(note, "message"))
    except ValueError:
        return {}  # None, several, or one that is no record: nothing is vouched for.
    built = field(record, "assets")
    if text(record, "commit") != sha or not isinstance(built, dict) or not all(
            isinstance(digest, str) and re.fullmatch(r"sha256:[0-9a-f]{64}", digest) for digest in built.values()):
        return {}
    return built


def publish(directory, sha, packages, *, channel=MAIN):
    # Reviewed opt-in before any write (publishing.py): refuses while this channel's own switch is
    # off (builds-main for production, builds-rehearsal for a rehearsal).
    require_channel(channel)
    repo = os.environ["GITHUB_REPOSITORY"]
    files = sorted(directory.rglob("orbit-*"))
    names = {file.name for file in files}
    binaries = {file.name for file in files if not file.name.endswith(".sha256")}
    expected = set()
    for package in packages:
        if package == "orbit-agent":
            expected |= {
                f"{package}-{sha}-linux-x86_64.tar.gz",
                f"{package}-{sha}-linux-aarch64.tar.gz",
                f"{package}-{sha}-darwin-arm64.zip",
            }
        elif package == "orbit-hub":
            # An archive of the one binary. The Hub and the nested-fleet agent unpack it; both still read the bare
            # binary of a commit published before this.
            expected.add(f"{package}-{sha}-linux-x86_64.tar.gz")
        else:
            expected.add(f"{package}-{sha}-linux-x86_64")
    if (not binaries or binaries != expected or len(names) != len(files)
            or names != binaries | {f"{name}.sha256" for name in binaries}):
        raise ValueError("the release needs one asset and checksum for every selected binary")
    for file in files:
        if not (match := ASSET.fullmatch(file.name)) or match["commit"] != sha:
            raise ValueError(f"unexpected release asset: {file.name}")
    for binary in sorted(binaries):
        checksum = next(file for file in files if file.name == f"{binary}.sha256")
        subprocess.run(["sha256sum", "--check", "--strict", checksum.name], cwd=checksum.parent, check=True)

    # Only Linux Agent/Hub/DNS/bus binaries and checksums upload publicly to builds-main.
    # The pre-signing Darwin Agent archive is validated above and consumed by apple-signing-inputs.yml.
    public_binaries = sorted(
        binary for binary in binaries if ASSET.fullmatch(binary)["platform"] in PUBLIC_PLATFORMS
    )
    if not public_binaries:
        raise ValueError("the release needs at least one public Linux asset")
    if channel == MAIN:
        record_build(sha, [file for file in files if file.name.removesuffix(".sha256") in public_binaries])

    release_id = rolling_release(repo, sha, channel=channel)
    existing = {asset["name"]: asset for asset in assets(release_id)}

    # Validate every already-published asset/checksum digest before starting any upload,
    # so a missing or mismatched digest on one platform fails closed before writing another.
    for binary in public_binaries:
        checksum = next(file for file in files if file.name == f"{binary}.sha256")
        old = existing.get(binary)
        checksum_bytes = checksum.read_bytes()
        if old is not None and old["state"] == "uploaded":
            digest = old.get("digest") or ""
            if not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
                raise ValueError(f"GitHub has no SHA-256 for the published asset: {binary}")
            checksum_bytes = f"{digest.removeprefix('sha256:')}  {binary}\n".encode()
        old_checksum = existing.get(checksum.name)
        if old_checksum is not None and old_checksum["state"] == "uploaded":
            expected = hashlib.sha256(checksum_bytes).hexdigest()
            if old_checksum.get("digest") != f"sha256:{expected}":
                raise ValueError(f"published checksum does not match the binary: {binary}")

    def publish_pair(binary):
        # The checksum goes last: with it, the pair looks deployable.
        file = next(file for file in files if file.name == binary)
        checksum = next(file for file in files if file.name == f"{binary}.sha256")
        old = existing.get(binary)
        if old is not None and old["state"] == "uploaded":
            # A retry may produce different bytes. Finish the pair with the digest
            # of the published binary, which keeps the commit key immutable. Linux deploy
            # ready then passes only when an accepted attempt for this commit built it.
            digest = old.get("digest") or ""
            checksum.write_text(f"{digest.removeprefix('sha256:')}  {binary}\n")
        else:
            upload(repo, file, old, channel=channel)
        old_checksum = existing.get(checksum.name)
        if old_checksum is None or old_checksum["state"] != "uploaded":
            upload(repo, checksum, old_checksum, channel=channel)

    with ThreadPoolExecutor(max_workers=PUBLISH_WORKERS) as pool:
        pairs = [pool.submit(publish_pair, binary) for binary in public_binaries]
    for pair in pairs:  # Every pair has ended; the first failure in name order is raised.
        pair.result()


def prune_builds(sha, *, channel=MAIN):
    """Retention, apart from publish(): prune-main-builds.yml runs it once the run that published `sha` has completed.

    `sha` is kept whatever its age, so anything but a full commit ID is refused before the first deletion."""
    require_channel(channel)
    if not COMMIT.fullmatch(sha or ""):
        raise ValueError(f"retention needs the full ID of the published commit it keeps, not {sha!r}")
    prune(os.environ["GITHUB_REPOSITORY"], prunable_builds(assets(_release_id(channel)), sha))


# ---------------------------------------------------------------- the Linux Conn Server
#
# conn-server-linux.yml publishes the Linux Conn Server to the same rolling release, through its own
# path: its own allowlist, pair validation, lock and retention. Nothing here touches a Hub or
# Agent asset, and publish()/prunable_builds() above never match a Conn Server name.

CONN_SERVER_REPOSITORY = "hardimpactdev/orbit"
CONN_SERVER_WORKFLOW = CONN_SERVER.path
CONN_SERVER_PLATFORM = "linux-x86_64"
CONN_SERVER_PLATFORMS = (CONN_SERVER_PLATFORM, "linux-aarch64")
CONN_SERVER_ASSET = re.compile(
    r"conn-server-(?P<commit>[0-9a-f]{40})-(?P<platform>linux-x86_64|linux-aarch64)\.tar\.gz(?P<sidecar>\.sha256)?")
# GitHub enforces uniqueness per filename. Check the lock before and after creating it, then
# bind the mutation and cleanup to the uploaded asset ID.
CONN_SERVER_LOCK = "conn-server-publish.lock"
LOCK_WAIT_SECONDS = 25 * 60
LOCK_POLL_SECONDS = 15
# Longer than every Conn Server mutation job's timeout: a lock this old was left by a dead job.
LOCK_STALE_SECONDS = 60 * 60
HOLDER = re.compile(r"[1-9][0-9]*-[1-9][0-9]*-(?:publish|prune)")


def download_url(name, channel=MAIN, repository=CONN_SERVER_REPOSITORY):
    """The public download URL of `name` on the channel's own release, never another channel's."""
    return f"https://github.com/{repository}/releases/download/{quote(channel.tag)}/{quote(name)}"


class ConnServerError(ValueError):
    """The Conn Server publication refused, before any write or leaving every existing file unchanged."""


def conn_server_names(sha, platform=CONN_SERVER_PLATFORM):
    """The published (archive, sidecar) pair of a commit."""
    if platform not in CONN_SERVER_PLATFORMS:
        raise ConnServerError(f"unsupported Linux Conn Server platform: {platform!r}")
    archive = f"conn-server-{sha}-{platform}.tar.gz"
    return archive, f"{archive}.sha256"


def conn_server_sidecar(digest, name):
    """The sidecar's only accepted bytes: lowercase SHA-256, two spaces, the final basename, one LF."""
    return f"{digest}  {name}\n".encode()


def file_sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def conn_server_trusted_run(sha, environ=None):
    """Refuse anything but a push to main of the canonical repository, from the trusted publisher, for `sha`."""
    environ = os.environ if environ is None else environ
    if not COMMIT.fullmatch(sha or ""):
        raise ConnServerError(f"not a full lowercase commit: {sha!r}")
    wanted = {
        "GITHUB_REPOSITORY": CONN_SERVER_REPOSITORY,
        "GITHUB_EVENT_NAME": "push",
        "GITHUB_REF": f"refs/heads/{BRANCH}",
        "GITHUB_SHA": sha,
    }
    for key, value in wanted.items():
        if environ.get(key) != value:
            raise ConnServerError(f"{key} is {environ.get(key)!r}, not {value!r}: only a main push publishes the Conn Server")
    if environ.get("GITHUB_WORKFLOW_REF") != f"{CONN_SERVER_REPOSITORY}/{CONN_SERVER.path}@refs/heads/{BRANCH}":
        raise ConnServerError("GITHUB_WORKFLOW_REF is not the trusted Linux Conn Server publisher on main")


VERDICT = "Checks verdict"
CONN_SERVER_CHECKS = CONN_SERVER.checks
# How long the guard waits for ci.yml's own main push run of the commit to finish. Past this the
# Conn Server run fails at stage selection; a full rerun after ci.yml finished publishes it.
CHECKS_WAIT_SECONDS = 5 * 60 * 60
CHECKS_POLL_SECONDS = 15


def one_success(jobs, names):
    for name in names:
        if jobs.get(name) != ["success"]:
            return f"{name} is {jobs.get(name) or 'absent'}, not one success"
    return None


def main_push_checks(sha, *, wait=CHECKS_WAIT_SECONDS, sleep=None, now=None):
    """ci.yml's own run for the push of `sha` to main: its latest run and attempt must pass
    Checks verdict (every selected check job succeeded or was proved). Returns as soon as Checks
    verdict succeeds without waiting on unrelated downstream release/signing builds (such as
    Conn unsigned), and fails closed if Checks verdict fails/skips or the run concludes
    non-success without a passing Checks verdict."""
    sleep, now = sleep or time.sleep, now or time.time
    workflow = WORKFLOW.rsplit("/", 1)[1]
    deadline = now() + wait

    def canonical(run):
        return (field(run, "path") == WORKFLOW and field(run, "event") == "push" and field(run, "head_sha") == sha
                and field(run, "head_branch") == BRANCH
                and field(run, "repository", "full_name") == CONN_SERVER_REPOSITORY
                and field(run, "head_repository", "full_name") == CONN_SERVER_REPOSITORY
                and type(field(run, "id")) is int and type(field(run, "run_number")) is int)

    while True:
        runs = [run for page in listed(pages(f"actions/workflows/{workflow}/runs?head_sha={sha}&event=push&per_page=100"))
                for run in listed(field(page, "workflow_runs")) if canonical(run)]
        if runs:
            listed_run = max(runs, key=lambda run: run["run_number"])
            run = api(f"actions/runs/{listed_run['id']}")
            attempt = field(run, "run_attempt")
            if not (canonical(run) and run["id"] == listed_run["id"] and type(attempt) is int and attempt >= 1):
                raise ConnServerError(f"{WORKFLOW} run {listed_run['id']} is not the main push run it was listed as")
            jobs = attempt_jobs(run["id"], attempt)
            verdict = jobs.get(VERDICT)
            if verdict == ["success"]:
                return {"run_id": run["id"], "run_attempt": attempt}
            if verdict and (any(c is not None and c != "success" for c in verdict)
                            or (len(verdict) > 1 and all(c is not None for c in verdict))):
                raise ConnServerError(f"{WORKFLOW} run {run['id']} attempt {attempt}: {VERDICT} is {verdict}, not one success")
            if field(run, "status") == "completed":
                if field(run, "conclusion") != "success":
                    raise ConnServerError(f"{WORKFLOW} run {run['id']} attempt {attempt} for main push {sha} concluded "
                                       f"{field(run, 'conclusion')}; rerun this workflow after it succeeds")
                problem = one_success(jobs, (VERDICT,))
                if problem:
                    raise ConnServerError(f"{WORKFLOW} run {run['id']} attempt {attempt}: {problem}")
                return {"run_id": run["id"], "run_attempt": attempt}
        if now() >= deadline:
            raise ConnServerError(f"{WORKFLOW}'s main push run for {sha} has not passed {VERDICT} after {wait} seconds; "
                               "rerun this workflow ('Re-run all jobs') once it has")
        sleep(CHECKS_POLL_SECONDS)


def conn_server_protected_checks(sha, *, environ=None, wait=CHECKS_WAIT_SECONDS, sleep=None, now=None):
    """Protected result for the Conn Server of main commit `sha`, or a ConnServerError: ci.yml's own main
    push run of `sha` must pass Checks verdict (which itself proved or executed every selected
    check). Read only: `actions: read`."""
    conn_server_trusted_run(sha, environ)
    main_run = main_push_checks(sha, wait=wait, sleep=sleep, now=now)
    return {"main": main_run}


def conn_server_files(directory, sha, platform=CONN_SERVER_PLATFORM):
    """The archive, sidecar and digest in a staging folder that holds exactly this commit's pair.

    Any other name (another commit, platform or product, a duplicate, a nested or hidden file), a
    link, a missing member or a sidecar that is not exactly the archive's line is refused."""
    if not COMMIT.fullmatch(sha or ""):
        raise ConnServerError(f"not a full lowercase commit: {sha!r}")
    directory = Path(directory)
    if directory.is_symlink() or not directory.is_dir():
        raise ConnServerError(f"{directory}: not a folder")
    archive, sidecar = conn_server_names(sha, platform)
    found = sorted(path.relative_to(directory).as_posix() for path in directory.rglob("*"))
    if found != sorted([archive, sidecar]):
        raise ConnServerError(f"the staging folder must hold exactly {archive} and {sidecar}, not {found}")
    for name in (archive, sidecar):
        path = directory / name
        if path.is_symlink() or not path.is_file():
            raise ConnServerError(f"{name}: not a regular file")
    digest = file_sha256(directory / archive)
    if (directory / sidecar).read_bytes() != conn_server_sidecar(digest, archive):
        raise ConnServerError(f"{sidecar} is not exactly '<sha256>  {archive}' and one LF for the archive's bytes")
    return directory / archive, directory / sidecar, digest


def published_digest(asset):
    digest = asset.get("digest") or ""
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
        raise ConnServerError(f"GitHub has no SHA-256 for the published asset {asset.get('name')}")
    return digest.removeprefix("sha256:")


def conn_server_actions(rows, sha, digests, channel=MAIN, platform=CONN_SERVER_PLATFORM):
    """What to write for this commit's pair, given the release's assets: [("delete", asset) |
    ("upload", name)], archive before sidecar. `digests` maps each name to its verified SHA-256.

    A published (uploaded) member must equal the verified rebuild byte for byte, so verified bytes
    stay immutable: a mismatch refuses everything before any write. A member GitHub never finished
    (`starter`) is deleted and uploaded again; a missing one is uploaded. A complete matching pair
    needs nothing."""
    names = conn_server_names(sha, platform)
    existing = {}
    for asset in rows:
        if asset.get("name") in names:
            if asset["name"] in existing:
                raise ConnServerError(f"{asset['name']} is listed twice on {channel.tag}")
            existing[asset["name"]] = asset
    actions = []
    for name in names:
        old = existing.get(name)
        if old is None:
            actions.append(("upload", name))
        elif old.get("state") == "uploaded":
            if published_digest(old) != digests[name]:
                raise ConnServerError(f"{name} is already published with other bytes; verified bytes are immutable, "
                                   "so nothing was changed. Investigate the non-reproducible rebuild.")
        elif old.get("state") == "starter":
            actions += [("delete", old), ("upload", name)]
        else:
            raise ConnServerError(f"{name} is in state {old.get('state')!r} on {channel.tag}")
    return actions


def gh_delete_asset(repo, asset):
    try:
        gh("api", "--method", "DELETE", f"repos/{repo}/releases/assets/{asset['id']}")
    except subprocess.CalledProcessError as error:
        if "(HTTP 404)" not in error.stderr:
            raise


def upload_url(release_id, name, label):
    release = api(f"releases/{release_id}")
    base = text(release, "upload_url").split("{", 1)[0]
    if not base.startswith("https://uploads.github.com/"):
        raise ConnServerError("GitHub gave no upload URL for the release")
    return f"{base}?{urlencode({'name': name, 'label': label})}"


def conn_server_lock_payload(holder):
    if not isinstance(holder, str) or not HOLDER.fullmatch(holder):
        raise ConnServerError("invalid Conn Server lock holder")
    return f"{holder}\n".encode("ascii")


def conn_server_lock(rows):
    """The validated lock and its creation time, or None. Only a single lock can authorize a mutation."""
    locks = [a for a in rows if a.get("name") == CONN_SERVER_LOCK]
    if len(locks) > 1:
        raise ConnServerError("ambiguous Conn Server publication locks")
    return (locks[0], conn_server_lock_timestamp(locks[0])) if locks else None


def conn_server_lock_timestamp(lock):
    # GitHub's digest binds the exact uploaded bytes to the label. An unfinished
    # starter cannot establish ownership, even if its label matches this job.
    payload = conn_server_lock_payload(lock.get("label"))
    if (lock.get("state") != "uploaded" or type(lock.get("id")) is not int or lock["id"] <= 0
            or ("size" in lock and lock["size"] != len(payload))
            or lock.get("digest") != "sha256:" + hashlib.sha256(payload).hexdigest()):
        raise ConnServerError("invalid Conn Server publication lock")
    stamp = asset_created_at(lock)
    if stamp is None:
        raise ConnServerError("invalid Conn Server lock timestamp")
    return stamp


def owns_conn_server_lock(lock, holder, asset_id=None):
    return lock["label"] == holder and (asset_id is None or lock["id"] == asset_id)


def conn_server_locked_assets(release_id, holder, asset_id=None):
    rows = assets(release_id)
    current = conn_server_lock(rows)
    if current is None or not owns_conn_server_lock(current[0], holder, asset_id):
        raise ConnServerError("Conn Server publication lock lost")
    return rows


def upload_lock(release_id, name, holder, body):
    """Create the lock asset `name`. GitHub's answer, or None when it already exists: only one job can create it."""
    try:
        with tempfile.TemporaryDirectory() as tmp:
            payload = Path(tmp) / name
            payload.write_bytes(body)
            # uploads.github.com rejects chunked stdin (--input -) with HTTP 400 Bad Content-Length;
            # passing a real file path makes `gh api` send an exact Content-Length header.
            return json.loads(gh("api", "--method", "POST", "-H", "Content-Type: text/plain",
                                 upload_url(release_id, name, holder), "--input", str(payload)))
    except subprocess.CalledProcessError as error:
        if "(HTTP 422)" not in (error.stderr or ""):
            raise
        return None


# The one main build that ci.yml's Admit main build let in (tools/main_deploy_ready.py). It stays until that run's
# build is over, and the next push to build removes it.
MAIN_BUILD_LOCK = "main-build.lock"
MAIN_BUILD_HOLDER = re.compile(r"([1-9][0-9]*)-([1-9][0-9]*)-build")
# An upload that broke off names no holder. No job takes this long to finish one.
BROKEN_LOCK_SECONDS = 10 * 60


def main_build_holder(lock):
    """The (run id, attempt) that holds `lock`, or None when it was never written whole."""
    label = text(lock, "label")
    match = MAIN_BUILD_HOLDER.fullmatch(label)
    digest = hashlib.sha256(f"{label}\n".encode()).hexdigest()
    if not match or lock.get("state") != "uploaded" or lock.get("digest") != f"sha256:{digest}":
        return None
    return int(match[1]), int(match[2])


def main_build_lock(rows):
    locks = [asset for asset in rows if asset.get("name") == MAIN_BUILD_LOCK]
    if len(locks) > 1:
        raise Malformed("more than one main build lock")
    return locks[0] if locks else None


def claim_main_build(sha, run_id, attempt):
    """Take the lock for this run attempt of `sha`: the lock asset, or None when another one holds it."""
    require_channel(MAIN)
    release_id = rolling_release(os.environ["GITHUB_REPOSITORY"], sha)
    holder = f"{run_id}-{attempt}-build"
    lock = upload_lock(release_id, MAIN_BUILD_LOCK, holder, f"{holder}\n".encode())
    if lock is not None and (type(field(lock, "id")) is not int or lock["id"] <= 0):
        raise Malformed("GitHub gave the main build lock no valid ID")
    return lock


def acquire_conn_server_lock(repo, release_id, holder, *, wait=LOCK_WAIT_SECONDS, sleep=None, now=None):
    """Acquire the Conn Server mutation lock and return its verified GitHub asset ID."""
    sleep, now = sleep or time.sleep, now or time.time
    body = conn_server_lock_payload(holder)
    deadline = now() + wait
    while True:
        current = conn_server_lock(assets(release_id))
        if current is None:
            uploaded = upload_lock(release_id, CONN_SERVER_LOCK, holder, body)
            if uploaded is None:
                continue  # another job created it first
            # Bind cleanup to this POST's asset ID even if the listing fails or lags.
            asset_id = field(uploaded, "id")
            if type(asset_id) is not int or asset_id <= 0:
                raise ConnServerError("invalid Conn Server lock upload ID")
            try:
                conn_server_locked_assets(release_id, holder, asset_id)
            except BaseException:
                gh_delete_asset(repo, uploaded)
                raise
            return asset_id
        lock, stamp = current
        if now() - stamp > LOCK_STALE_SECONDS or owns_conn_server_lock(lock, holder):
            gh_delete_asset(repo, lock)
            continue
        if now() >= deadline:
            raise ConnServerError(f"another Conn Server publication ({lock.get('label')}) held the lock for {wait} seconds")
        sleep(LOCK_POLL_SECONDS)


def release_conn_server_lock(repo, release_id, holder, asset_id=None):
    current = conn_server_lock(assets(release_id))
    if current is not None and owns_conn_server_lock(current[0], holder, asset_id):
        gh_delete_asset(repo, current[0])


def lock_holder(job, environ=None):
    environ = os.environ if environ is None else environ
    return f"{environ.get('GITHUB_RUN_ID', '')}-{environ.get('GITHUB_RUN_ATTEMPT', '')}-{job}"


def conn_server_publish(directory, sha, *, platform=CONN_SERVER_PLATFORM, expected=None, environ=None, channel=MAIN):
    """Upload this commit's verified Conn Server bytes to the channel's release (builds-main by
    default) in one locked pass; return the accepted SHA-256."""
    # Reviewed opt-in before any write (publishing.py): refuses while the channel's switch is off.
    require_channel(channel)
    conn_server_trusted_run(sha, environ)
    archive, sidecar, digest = conn_server_files(directory, sha, platform)
    if expected is not None and expected != digest:
        raise ConnServerError(f"{archive.name}: the staged archive is not the one the build verified "
                           f"({digest} against {expected})")
    repo = os.environ["GITHUB_REPOSITORY"]
    files = {archive.name: archive, sidecar.name: sidecar}
    digests = {archive.name: digest, sidecar.name: file_sha256(sidecar)}
    release_id = rolling_release(repo, sha, channel=channel)
    holder = lock_holder("publish", environ)
    lock_id = acquire_conn_server_lock(repo, release_id, holder)
    try:
        rows = conn_server_locked_assets(release_id, holder, lock_id)
        for action, target in conn_server_actions(rows, sha, digests, channel, platform):
            if action == "delete":
                gh_delete_asset(repo, target)
            else:
                gh("release", "upload", channel.tag, "--repo", repo, str(files[target]))
        # Read back: every member uploaded with exactly the verified digests.
        if conn_server_actions(conn_server_locked_assets(release_id, holder, lock_id), sha, digests, channel, platform):
            raise ConnServerError(f"{archive.name}: the pair is still incomplete on {channel.tag} after the upload")
    finally:
        release_conn_server_lock(repo, release_id, holder, lock_id)
    return digest


def conn_server_prunable(rows, history, protected, *, now=None):
    """The complete Conn Server pairs outside the window, sidecar first, plus stale orphaned `starter`
    Conn Server assets for unprotected commits.

    `history` is main's first-parent history, newest first. The window is the newest KEEP_BUILDS
    complete pairs by that history. A commit not in `history` (a later push, or history this run
    cannot see) and every `protected` commit is never pruned as a complete pair."""
    if now is None:
        now = time.time()
    published = {p: defaultdict(dict) for p in CONN_SERVER_PLATFORMS}
    stale_starters = []
    for asset in rows:
        match = CONN_SERVER_ASSET.fullmatch(text(asset, "name"))
        if not match:
            continue
        if asset.get("state") == "uploaded":
            published[match["platform"]][match["commit"]][asset["name"]] = asset
        elif match["commit"] not in protected and stale_starter(asset, now):
            stale_starters.append(asset)
    rank = {commit: index for index, commit in enumerate(history)}
    for platform, pairs in published.items():
        complete = sorted((commit for commit, found in pairs.items() if commit in rank and len(found) == 2),
                          key=rank.get)
        for commit in complete[KEEP_BUILDS:]:
            if commit not in protected:
                archive, sidecar = conn_server_names(commit, platform)
                yield [pairs[commit][sidecar], pairs[commit][archive]]
    for asset in stale_starters:
        yield [asset]


def first_parent_history(sha):
    out = subprocess.run(["git", "rev-list", "--first-parent", sha], check=True, text=True,
                         capture_output=True).stdout.split()
    if not out or out[0] != sha:
        raise ConnServerError(f"no first-parent history for {sha}; fetch the whole history first")
    return out


def conn_server_prune(sha, *, environ=None, channel=MAIN):
    """Retention after the verified download: keep KEEP_BUILDS complete pairs on the
    channel's own release."""
    require_channel(channel)
    conn_server_trusted_run(sha, environ)
    history = first_parent_history(sha)
    repo = os.environ["GITHUB_REPOSITORY"]
    release_id = rolling_release(repo, sha, channel=channel)
    holder = lock_holder("prune", environ)
    lock_id = acquire_conn_server_lock(repo, release_id, holder)
    removed = []
    try:
        for pair in conn_server_prunable(conn_server_locked_assets(release_id, holder, lock_id), history, {sha}):
            for asset in pair:  # sidecar first, so the pair stops looking deployable
                gh_delete_asset(repo, asset)
                removed.append(asset["name"])
    finally:
        release_conn_server_lock(repo, release_id, holder, lock_id)
    return removed


def main():
    parser = argparse.ArgumentParser()
    commands = parser.add_subparsers(dest="command", required=True)
    lookup = commands.add_parser("proof")
    lookup.add_argument("tree")
    lookup.add_argument("base_tree")
    lookup.add_argument("plan_digest")
    lookup.add_argument("--head")
    lookup.add_argument("--base")
    lookup.add_argument("--root", type=Path, default=Path("."))
    delivery = commands.add_parser("publish")
    delivery.add_argument("directory", type=Path)
    delivery.add_argument("sha")
    delivery.add_argument("packages", type=json.loads)
    builds = commands.add_parser("prune")
    builds.add_argument("sha")
    conn_server = commands.add_parser("conn-server-publish")
    conn_server.add_argument("directory", type=Path)
    conn_server.add_argument("sha")
    conn_server.add_argument("--sha256")
    conn_server.add_argument("--platform", choices=CONN_SERVER_PLATFORMS, default=CONN_SERVER_PLATFORM)
    retention = commands.add_parser("conn-server-prune")
    retention.add_argument("sha")
    for writer in (delivery, builds, conn_server, retention):
        # Off by default: production keeps builds-main. A rehearsal writes only builds-rehearsal,
        # behind its own builds-rehearsal switch.
        writer.add_argument("--rehearsal", action="store_true")
    guard = commands.add_parser("conn-server-checks")
    guard.add_argument("sha")
    args = parser.parse_args()
    if args.command.startswith("conn-server-"):
        try:
            if args.command == "conn-server-checks":
                found = conn_server_protected_checks(args.sha)
                print(f"main_run={found['main']['run_id']}")
                print(f"main_attempt={found['main']['run_attempt']}")
            elif args.command == "conn-server-publish":
                digest = conn_server_publish(args.directory.resolve(), args.sha, platform=args.platform, expected=args.sha256,
                                         channel=channel_for(args.rehearsal))
                print(f"sha256={digest}")
            else:
                for name in conn_server_prune(args.sha, channel=channel_for(args.rehearsal)):
                    print(f"pruned {name}", file=sys.stderr)
        except (publishing.PublishingError, ConnServerError, Malformed, ValueError) as error:
            print(f"::error::{error}", file=sys.stderr)
            sys.exit(1)
        except subprocess.CalledProcessError as error:
            print(error.stderr, file=sys.stderr)
            raise
        return
    if args.command == "proof":
        try:
            result = proved(args.tree, args.base_tree, args.plan_digest)
        except (subprocess.SubprocessError, KeyError, ValueError) as error:
            print(f"Could not verify an earlier Required checks result: {error}", file=sys.stderr)
            result = False
        if not result and args.head and args.base:
            try:
                result = proved_batch(args.root.resolve(), args.head, args.base, args.plan_digest)
            except Exception as error:  # noqa: BLE001 — batch fallback must never fail main Plan
                print(f"Could not verify batched merge-group proofs: {error}", file=sys.stderr)
                result = False
        print(f"proved={json.dumps(result)}")
    else:
        try:
            if args.command == "prune":
                prune_builds(args.sha, channel=channel_for(args.rehearsal))
            else:
                publish(args.directory.resolve(), args.sha, args.packages, channel=channel_for(args.rehearsal))
        except publishing.PublishingError as error:
            print(f"::error::{error}", file=sys.stderr)
            sys.exit(1)
        except subprocess.SubprocessError as error:
            print(describe(error), file=sys.stderr)
            raise


if __name__ == "__main__":
    main()
