"""Look up successful tree proofs and publish immutable main build assets."""

import argparse
import calendar
from collections import defaultdict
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


STATION = LinuxServerWorkflow(
    ".github/workflows/station-linux.yml", ".github/workflows/station-linux-build.yml",
    "Linux Station archive",
    ("Linux Station archive / Linux Station archive",
     "Linux Station archive / Linux Station archive (reproduce)",
     "Linux Station archive / Linux Station reproducibility",
     "Linux Station archive / Release selection graphs"),
    "Select Linux Station", "Verify Linux Station archive",
)
CONN_SERVER = LinuxServerWorkflow(
    ".github/workflows/conn-server-linux.yml", ".github/workflows/conn-server-linux-build.yml",
    "Linux Conn Server archive",
    ("Linux Conn Server archive / Linux Conn Server archive",
     "Linux Conn Server archive / Linux Conn Server archive (reproduce)",
     "Linux Conn Server archive / Linux Conn Server archive reproducibility",
     "Linux Conn Server archive / Release selection graphs"),
    "Select Linux Conn Server", "Verify Linux Conn Server archive",
)
SERVER_WORKFLOWS = {spec.path: spec for spec in (STATION, CONN_SERVER)}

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
    STATION.build,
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
# Only Linux publishes a Gateway or orbit-dns. The agent also builds for Apple silicon Macs, whose pre-signing
# `Orbit Agent.app` ZIP is validated as a release input and consumed by apple-signing-inputs.yml
# rather than uploaded publicly to builds-main (historical Darwin assets on builds-main stay within retention).
ASSET = re.compile(
    r"(?!orbit-(?:gateway|dns)-[0-9a-f]{40}-darwin)"
    r"(?P<binary>orbit-gateway|orbit-agent|orbit-dns)-(?P<commit>[0-9a-f]{40})"
    r"-(?P<platform>linux-x86_64|darwin-arm64)(?:\.tar\.gz|\.zip)?(?:\.sha256)?"
)
PUBLIC_PLATFORMS = frozenset({"linux-x86_64"})
KEEP_BUILDS = 20
ORPHAN_STARTER_SECONDS = 60 * 60
_UTC_STAMP = re.compile(r"[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z")


def gh(*args, input_text=None):
    return subprocess.run(["gh", *args], check=True, text=True, capture_output=True, input=input_text).stdout


def api(path, *args):
    return json.loads(gh("api", f"repos/{os.environ['GITHUB_REPOSITORY']}/{path}", *args))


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
    if path == STATION.build:
        # One required input with two possible paths. Compare the path as well
        # as the blob so a rename always invalidates an earlier tree proof.
        builds = [(spec.build, oid) for spec in SERVER_WORKFLOWS.values()
                  if (oid := object_at(tree, spec.build, entries)) is not None]
        return builds[0] if len(builds) == 1 else None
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


def runs_mains_ci(run, trusted):
    """The run's commit carries main's CI definition, so its artifact name and Required checks are main's own."""
    return carries(commit_tree(text(run, "head_sha")), trusted)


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


def trusted_callees(build):
    return {path for path in TRUSTED if path.startswith(".github/workflows/")
            and path not in (WORKFLOW, STATION.build)} | {build}


def tested_merge(run, repo, build):
    """The pull request number and merge commit GitHub recorded for the exact run attempt, or None.

    For a pull_request run GitHub resolves ci.yml's local reusable workflows (`./.github/...`) at
    the commit the run checked out, refs/pull/N/merge, and records each call on the attempt."""
    attempt = api(f"actions/runs/{run['id']}/attempts/{run['run_attempt']}")
    if (field(attempt, "id") != run["id"] or field(attempt, "run_attempt") != run["run_attempt"]
            or field(attempt, "head_sha") != run["head_sha"] or field(attempt, "event") != "pull_request"
            or field(attempt, "path") != WORKFLOW):
        return None
    callees = trusted_callees(build)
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


def tested_for_main(run, tree, base_tree, repo, trusted):
    """Whether the run tested `tree` against `base_tree`, with main's CI, on a pull request that only ever targeted main."""
    event, branch, head = text(run, "event"), text(run, "head_branch"), text(run, "head_sha")
    if event == "merge_group":
        return tested_merge_group(branch, head, tree, base_tree)
    if (event != "pull_request" or field(run, "head_repository", "full_name") != repo or not branch
            or not COMMIT.fullmatch(head)):
        return False
    if not (recorded := tested_merge(run, repo, trusted[STATION.build][0])):
        return False
    number, merge = recorded
    if any(field(listing, "number") != number for listing in nullable_list(run, "pull_requests")):
        return False
    # The run's branch has exactly one pull request ever, and it is the one GitHub recorded.
    owner = repo.split("/")[0]
    pulls = [pull for page in listed(pages(f"pulls?state=all&head={quote(f'{owner}:{branch}', safe='')}&per_page=100"))
             for pull in listed(page)]
    if len(pulls) != 1 or field(pulls[0], "number") != number:
        return False
    pull = api(f"pulls/{number}")
    # A null or missing field (a base or head repository GitHub no longer has) matches nothing.
    landed = text(pull, "merge_commit_sha")
    if not (field(pull, "number") == number and field(pull, "base", "ref") == BRANCH
            and field(pull, "base", "repo", "full_name") == repo
            and field(pull, "head", "ref") == branch and field(pull, "head", "repo", "full_name") == repo
            and field(pull, "head", "sha") == head and landed and commit_tree(landed) == tree):
        return False
    # Its base never changed, so the merge the run tested was into main.
    if any(event_name(event) in RETARGETS
           for page in listed(pages(f"issues/{number}/events?per_page=100")) for event in listed(page)):
        return False
    # The recorded merge is main's base and this head, with exactly the tree, base tree and CI the proof names.
    commit = api(f"git/commits/{merge}")
    parents = [field(parent, "sha") for parent in listed(field(commit, "parents") or [])]
    return (field(commit, "tree", "sha") == tree and len(parents) == 2 and parents[1] == head
            and commit_tree(parents[0]) == base_tree and carries(tree, trusted))


def proof_runs(tree, base_tree, plan_digest, *, merge_group_only=False):
    """Each (run id, its latest attempt) of a pull request or merge group run that recorded the proof
    of `tree` against `base_tree` with this plan, tested it for main and ran main's own CI definition."""
    repo = os.environ["GITHUB_REPOSITORY"]
    name = proof_name(tree, base_tree, plan_digest)
    trusted = None
    # Read every page before judging any run: a later page GitHub answers malformed ends the
    # lookup unproved instead of going unread behind an earlier proof.
    artifacts = [artifact for page in listed(pages(f"actions/artifacts?name={name}&per_page=100"))
                 for artifact in listed(field(page, "artifacts"))]
    for artifact in artifacts:
        if field(artifact, "expired") is not False or field(artifact, "name") != name:
            continue
        run_id = field(artifact, "workflow_run", "id")
        if type(run_id) is not int:
            continue
        run = api(f"actions/runs/{run_id}")
        attempt = field(run, "run_attempt")
        if field(run, "path") != WORKFLOW or field(run, "id") != run_id or type(attempt) is not int or attempt < 1:
            continue
        if merge_group_only and text(run, "event") != "merge_group":
            continue
        # A run whose commit changes the CI definition could name and pass any proof it likes.
        if trusted is None:
            entries = {}
            trusted = {path: trusted_value(base_tree, path, entries) for path in TRUSTED}
        if None in trusted.values():
            missing = [path for path, val in trusted.items() if val is None]
            print(f"proved: refused run {run_id} (missing trusted input at base_tree: {missing})", file=sys.stderr)
            continue
        if not tested_for_main(run, tree, base_tree, repo, trusted):
            print(
                f"proved: refused run {run_id} (event={text(run, 'event')} head_branch={text(run, 'head_branch')} "
                f"failed tested_for_main)",
                file=sys.stderr,
            )
            continue
        if not runs_mains_ci(run, trusted):
            head_tree = commit_tree(text(run, "head_sha"))
            diff_entries = {}
            drifted = [
                path for path, expected in trusted.items()
                if trusted_value(head_tree, path, diff_entries) != expected
            ]
            print(
                f"proved: refused run {run_id} (trusted CI inputs drifted from base_tree: {drifted})",
                file=sys.stderr,
            )
            continue
        yield run_id, attempt


def attempt_jobs(run_id, attempt):
    """{job name: [conclusions]} of one run attempt."""
    jobs = {}
    for page in listed(pages(f"actions/runs/{run_id}/attempts/{attempt}/jobs?per_page=100")):
        for job in listed(field(page, "jobs")):
            jobs.setdefault(text(job, "name"), []).append(field(job, "conclusion"))
    return jobs


def proved(tree, base_tree, plan_digest, *, merge_group_only=False):
    """Whether a run that tested `tree` against `base_tree` with the same plan passed Required checks with main's own CI definition."""
    for run_id, attempt in proof_runs(tree, base_tree, plan_digest, merge_group_only=merge_group_only):
        if "success" in attempt_jobs(run_id, attempt).get(CHECK, []):
            return True
    return False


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


NOTES = ("Commit-keyed Orbit Gateway, agent and DNS builds, and Linux Agent Station archives, from main. "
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
#
# Only a successful Hub promotion (7B-3) advances it: the Hub writes the promotion digest (the SHA-256 of
# the promoted candidate's exact bytes) to the repository variable PROMOTED_VARIABLE, and stores those
# bytes, content-addressed, as an asset of the PROMOTED_TAG release. CI only reads both. Release and
# signing selection (ci.yml's release plan, apple_signing_plan.py, station-linux.yml) diff from that
# manifest's source commit, never from the previous push's `before`: a push whose CI failed, or whose
# candidate was never promoted, stays in the diff, so none of its Apple signing, Darwin Technician or
# Station changes is dropped. Ordinary per-push test planning keeps the push base.
PROMOTED_TAG = "releases-promoted"
PROMOTED_VARIABLE = "ORBIT_PROMOTED_RELEASE_SHA256"
BASELINE_KINDS = ("promoted", "push", "all")
_SHA256 = re.compile(r"[0-9a-f]{64}")
_ZERO = re.compile(r"0+")


class BaselineError(Exception):
    """The trusted baseline is configured but cannot be trusted: selection must stop, not guess."""


def promoted_asset(digest):
    return f"orbit-release-manifest-{digest}.json"


def fetch_promoted(digest, destination, repository=None):
    """Download the promoted manifest by its digest and keep it only when its bytes have that digest."""
    repository = repository or os.environ["GITHUB_REPOSITORY"]
    name = promoted_asset(digest)
    with tempfile.TemporaryDirectory() as folder:
        gh("release", "download", PROMOTED_TAG, "--repo", repository, "--pattern", name, "--dir", folder)
        data = (Path(folder) / name).read_bytes()
    if hashlib.sha256(data).hexdigest() != digest:
        raise BaselineError(f"{name} on {PROMOTED_TAG} does not have the promotion digest {digest}")
    Path(destination).write_bytes(data)
    return data


def compare_status(base, head):
    """GitHub's comparison of `base...head`: identical, ahead, behind or diverged."""
    return api(f"compare/{base}...{head}").get("status")


def release_base(head, before, promoted_sha256, *, fetch, compare):
    """The commit release and signing selection diff from, and why.

    - A promotion digest is configured: the promoted manifest's source commit. Its bytes must have the
      digest, it must be a production candidate, and its source commit must be HEAD or an ancestor of it.
      Anything else refuses (BaselineError); there is no silent fallback once a promotion exists.
    - No promotion yet: the push's `before` (kind `push`), or every release (kind `all`) without one.
      CI never bootstraps a release on its own (release_manifest.py candidate --bootstrap is explicit).

    `fetch(digest) -> bytes` and `compare(base, head) -> status` reach GitHub; tests pass stand-ins."""
    if not (isinstance(head, str) and COMMIT.fullmatch(head)):
        raise BaselineError(f"head {head!r} is not a full commit id")
    promoted_sha256 = (promoted_sha256 or "").strip()
    if not promoted_sha256:
        if before and COMMIT.fullmatch(before) and not _ZERO.fullmatch(before):
            return {"base": before, "kind": "push", "promoted_sha256": ""}
        return {"base": "all", "kind": "all", "promoted_sha256": ""}
    if not _SHA256.fullmatch(promoted_sha256):
        raise BaselineError(f"{PROMOTED_VARIABLE} {promoted_sha256!r} is not a SHA-256")
    data = fetch(promoted_sha256)
    if hashlib.sha256(data).hexdigest() != promoted_sha256:
        raise BaselineError(f"the promoted manifest does not have the promotion digest {promoted_sha256}")
    try:
        manifest = json.loads(data)
    except ValueError as error:
        raise BaselineError(f"the promoted manifest is not JSON: {error}") from error
    if not isinstance(manifest, dict) or manifest.get("schema") != "orbit-release-manifest/1" \
            or manifest.get("outcome") != "candidate":
        raise BaselineError("the promoted manifest is not a production candidate (orbit-release-manifest/1)")
    source = manifest.get("source_commit")
    if not (isinstance(source, str) and COMMIT.fullmatch(source)):
        raise BaselineError(f"the promoted manifest's source commit {source!r} is not a full commit id")
    status = compare(source, head)
    if status not in ("ahead", "identical"):
        raise BaselineError(f"the promoted source commit {source} is not an ancestor of {head} "
                            f"(GitHub compares it as {status!r}); refusing to select from it")
    return {"base": source, "kind": "promoted", "promoted_sha256": promoted_sha256}


def upload(repo, file, old, channel=MAIN):
    if old is not None and old["state"] == "starter":
        gh("api", "--method", "DELETE", f"repos/{repo}/releases/assets/{old['id']}")
    gh("release", "upload", channel.tag, "--repo", repo, str(file))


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
                f"{package}-{sha}-darwin-arm64.zip",
            }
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

    # Only Linux Agent/Gateway/DNS binaries and checksums upload publicly to builds-main.
    # The pre-signing Darwin Agent archive is validated above and consumed by apple-signing-inputs.yml.
    public_binaries = sorted(
        binary for binary in binaries if ASSET.fullmatch(binary)["platform"] in PUBLIC_PLATFORMS
    )
    if not public_binaries:
        raise ValueError("the release needs at least one public Linux asset")

    release_id = rolling_release(repo, sha, channel=channel)
    existing = {asset["name"]: asset for asset in assets(release_id)}
    for binary in public_binaries:
        file = next(file for file in files if file.name == binary)
        checksum = next(file for file in files if file.name == f"{binary}.sha256")
        old = existing.get(binary)
        if old is not None and old["state"] == "uploaded":
            # A retry may produce different bytes. Finish the pair with the digest
            # of the published binary, which keeps the commit key immutable.
            digest = old.get("digest") or ""
            if not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
                raise ValueError(f"GitHub has no SHA-256 for the published asset: {binary}")
            checksum.write_text(f"{digest.removeprefix('sha256:')}  {binary}\n")
        else:
            upload(repo, file, old, channel=channel)
        old_checksum = existing.get(checksum.name)
        if old_checksum is not None and old_checksum["state"] == "uploaded":
            expected = hashlib.sha256(checksum.read_bytes()).hexdigest()
            if old_checksum.get("digest") != f"sha256:{expected}":
                raise ValueError(f"published checksum does not match the binary: {binary}")
        else:
            upload(repo, checksum, old_checksum, channel=channel)

    for group in prunable_builds(assets(release_id), sha):
        # Drop checksums first so an asset being pruned stops looking deployable.
        for asset in sorted(group, key=lambda a: not a["name"].endswith(".sha256")):
            try:
                # A DELETE has no response body.
                gh("api", "--method", "DELETE", f"repos/{repo}/releases/assets/{asset['id']}")
            except subprocess.CalledProcessError as error:
                if "(HTTP 404)" not in error.stderr:
                    raise


# ---------------------------------------------------------------- the Linux Agent Station
#
# station-linux.yml publishes the Linux Agent Station to the same rolling release, through its own
# path: its own allowlist, pair validation, lock and retention. Nothing here touches a Gateway or
# Agent asset, and publish()/prunable_builds() above never match a Station name.

STATION_REPOSITORY = "hardimpactdev/orbit"
STATION_WORKFLOW = STATION.path
STATION_PLATFORM = "linux-x86_64"
STATION_ASSET = re.compile(
    rf"orbit-station-(?P<commit>[0-9a-f]{{40}})-{STATION_PLATFORM}\.tar\.gz(?P<sidecar>\.sha256)?")
# GitHub enforces uniqueness per filename. Check both names before and after creating
# the current lock, then bind the mutation and cleanup to the uploaded asset ID.
STATION_LOCK_NAMES = ("orbit-station-publish.lock", "conn-server-publish.lock")
STATION_LOCK = STATION_LOCK_NAMES[0]
LOCK_WAIT_SECONDS = 25 * 60
LOCK_POLL_SECONDS = 15
# Longer than every Station mutation job's timeout: a lock this old was left by a dead job.
LOCK_STALE_SECONDS = 60 * 60
HOLDER = re.compile(r"[1-9][0-9]*-[1-9][0-9]*-(?:publish|prune)")


def download_url(name, channel=MAIN, repository=STATION_REPOSITORY):
    """The public download URL of `name` on the channel's own release, never another channel's."""
    return f"https://github.com/{repository}/releases/download/{quote(channel.tag)}/{quote(name)}"


class StationError(ValueError):
    """The Station publication refused, before any write or leaving every existing file unchanged."""


def station_names(sha):
    archive = f"orbit-station-{sha}-{STATION_PLATFORM}.tar.gz"
    return archive, f"{archive}.sha256"


def station_sidecar(digest, name):
    """The sidecar's only accepted bytes: lowercase SHA-256, two spaces, the final basename, one LF."""
    return f"{digest}  {name}\n".encode()


def file_sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def station_trusted_run(sha, environ=None):
    """Refuse anything but a push to main of the canonical repository, from a trusted publisher, for `sha`."""
    environ = os.environ if environ is None else environ
    if not COMMIT.fullmatch(sha or ""):
        raise StationError(f"not a full lowercase commit: {sha!r}")
    wanted = {
        "GITHUB_REPOSITORY": STATION_REPOSITORY,
        "GITHUB_EVENT_NAME": "push",
        "GITHUB_REF": f"refs/heads/{BRANCH}",
        "GITHUB_SHA": sha,
    }
    for key, value in wanted.items():
        if environ.get(key) != value:
            raise StationError(f"{key} is {environ.get(key)!r}, not {value!r}: only a main push publishes the Station")
    for spec in SERVER_WORKFLOWS.values():
        if environ.get("GITHUB_WORKFLOW_REF") == f"{STATION_REPOSITORY}/{spec.path}@refs/heads/{BRANCH}":
            return spec
    raise StationError("GITHUB_WORKFLOW_REF is not a trusted Linux Conn Server publisher on main")


VERDICT = "Checks verdict"
STATION_CHECKS = STATION.checks
# How long the guard waits for ci.yml's own main push run of the commit to finish. Past this the
# Station run fails at stage selection; a full rerun after ci.yml finished publishes it.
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
    Commander unsigned), and fails closed if Checks verdict fails/skips or the run concludes
    non-success without a passing Checks verdict."""
    sleep, now = sleep or time.sleep, now or time.time
    workflow = WORKFLOW.rsplit("/", 1)[1]
    deadline = now() + wait

    def canonical(run):
        return (field(run, "path") == WORKFLOW and field(run, "event") == "push" and field(run, "head_sha") == sha
                and field(run, "head_branch") == BRANCH
                and field(run, "repository", "full_name") == STATION_REPOSITORY
                and field(run, "head_repository", "full_name") == STATION_REPOSITORY
                and type(field(run, "id")) is int and type(field(run, "run_number")) is int)

    while True:
        runs = [run for page in listed(pages(f"actions/workflows/{workflow}/runs?head_sha={sha}&event=push&per_page=100"))
                for run in listed(field(page, "workflow_runs")) if canonical(run)]
        if runs:
            listed_run = max(runs, key=lambda run: run["run_number"])
            run = api(f"actions/runs/{listed_run['id']}")
            attempt = field(run, "run_attempt")
            if not (canonical(run) and run["id"] == listed_run["id"] and type(attempt) is int and attempt >= 1):
                raise StationError(f"{WORKFLOW} run {listed_run['id']} is not the main push run it was listed as")
            jobs = attempt_jobs(run["id"], attempt)
            verdict = jobs.get(VERDICT)
            if verdict == ["success"]:
                return {"run_id": run["id"], "run_attempt": attempt}
            if verdict and (any(c is not None and c != "success" for c in verdict)
                            or (len(verdict) > 1 and all(c is not None for c in verdict))):
                raise StationError(f"{WORKFLOW} run {run['id']} attempt {attempt}: {VERDICT} is {verdict}, not one success")
            if field(run, "status") == "completed":
                if field(run, "conclusion") != "success":
                    raise StationError(f"{WORKFLOW} run {run['id']} attempt {attempt} for main push {sha} concluded "
                                       f"{field(run, 'conclusion')}; rerun this workflow after it succeeds")
                problem = one_success(jobs, (VERDICT,))
                if problem:
                    raise StationError(f"{WORKFLOW} run {run['id']} attempt {attempt}: {problem}")
                return {"run_id": run["id"], "run_attempt": attempt}
        if now() >= deadline:
            raise StationError(f"{WORKFLOW}'s main push run for {sha} has not passed {VERDICT} after {wait} seconds; "
                               "rerun this workflow ('Re-run all jobs') once it has")
        sleep(CHECKS_POLL_SECONDS)


# The Linux Station's producer for a release candidate (ci.yml's Release candidate job). station-linux.yml
# builds and publishes it in its own run for the same push, so the candidate binds that run's id, attempt
# and verified digest instead of ci.yml's (release_manifest.py EXTERNAL_PRODUCERS).
STATION_BUILD_WAIT_SECONDS = 2 * 60 * 60


def station_build(sha, *, wait=STATION_BUILD_WAIT_SECONDS, sleep=None, now=None, download=None):
    """The Linux Conn Server publisher's latest run and attempt for the main push of `sha`, once it has completed.

    Returns {"selected": False, ...} when that attempt published nothing (the Station was not selected,
    or publishing is off), and {"selected": True, "sha256", "asset", "run_id", "run_attempt"} only when
    its Verify Linux Station archive job succeeded in that same attempt and the published archive's bytes
    have the digest its sidecar states. Refuses (StationError) a failed selection, a run that never
    completes in `wait`, and published bytes that disagree. `download(name) -> bytes` reads builds-main."""
    if not COMMIT.fullmatch(sha or ""):
        raise StationError(f"not a full lowercase commit: {sha!r}")
    sleep, now = sleep or time.sleep, now or time.time
    deadline = now() + wait

    def canonical(run):
        return (text(run, "path") in SERVER_WORKFLOWS and field(run, "event") == "push"
                and field(run, "head_sha") == sha and field(run, "head_branch") == BRANCH
                and field(run, "repository", "full_name") == STATION_REPOSITORY
                and field(run, "head_repository", "full_name") == STATION_REPOSITORY
                and type(field(run, "id")) is int and type(field(run, "run_number")) is int)

    while True:
        # Query by commit: the other generation's workflow may not exist on main.
        runs = [run for page in listed(pages(f"actions/runs?head_sha={sha}&event=push&per_page=100"))
                for run in listed(field(page, "workflow_runs")) if canonical(run)]
        if runs:
            if len({run["path"] for run in runs}) != 1:
                raise StationError("ambiguous Linux Conn Server publishers for the same commit")
            listed_run = max(runs, key=lambda run: run["run_number"])
            spec = SERVER_WORKFLOWS[listed_run["path"]]
            run = api(f"actions/runs/{listed_run['id']}")
            attempt = field(run, "run_attempt")
            if not (canonical(run) and run["id"] == listed_run["id"] and run["path"] == spec.path
                    and type(attempt) is int and attempt >= 1):
                raise StationError(f"{spec.path} run {listed_run['id']} is not the main push run it was listed as")
            if field(run, "status") == "completed":
                jobs = attempt_jobs(run["id"], attempt)
                if any(other.select in jobs or other.verify in jobs
                       for other in SERVER_WORKFLOWS.values() if other != spec):
                    raise StationError(f"{spec.path} has jobs from another Linux Conn Server workflow")
                problem = one_success(jobs, (spec.select,))
                if problem:
                    raise StationError(f"{spec.path} run {run['id']} attempt {attempt}: {problem}")
                found = {"run_id": run["id"], "run_attempt": attempt, "workflow": spec.path}
                if jobs.get(spec.verify) != ["success"]:
                    return found | {"selected": False, "verify": jobs.get(spec.verify) or "absent"}
                archive, sidecar = station_names(sha)
                download = download or (lambda name: release_asset(MAIN, name))
                recorded = download(sidecar)
                data = download(archive)
                digest = hashlib.sha256(data).hexdigest()
                if recorded != station_sidecar(digest, archive):
                    raise StationError(f"{sidecar} on {MAIN.tag} does not state the published archive's SHA-256 {digest}")
                return found | {"selected": True, "sha256": digest, "asset": archive}
        if now() >= deadline:
            raise StationError(f"the Linux Conn Server main push run for {sha} has not completed after {wait} seconds")
        sleep(CHECKS_POLL_SECONDS)


def release_asset(channel, name, repository=None):
    """The bytes of one asset of the channel's own release (read only)."""
    repository = repository or os.environ["GITHUB_REPOSITORY"]
    with tempfile.TemporaryDirectory() as folder:
        gh("release", "download", channel.tag, "--repo", repository, "--pattern", name, "--dir", folder)
        return (Path(folder) / name).read_bytes()


# How far before the released commit's time a merge group run may have started (a busy queue).
GROUP_WINDOW_DAYS = 7
# Exact repository paths whose bytes define the Linux Station archive (the Conn Server and the
# two contracts station-linux-build.yml builds from, plus the build workflow itself).
SERVER_SOURCE_PATHS = ("conn/apps/server", "contracts/gateway-operations", "contracts/github-pr")
STATION_INPUT_PATHS = (*SERVER_SOURCE_PATHS, STATION.build)


def _station_inputs_match(tree, expected, entries):
    return all(object_at(tree, path, entries) == sha for path, sha in expected.items())


def _verify_station_merge_group(sha, *, spec, deadline=None, sleep=None, now=None):
    """Inspect the latest canonical merge-group ci.yml run for commit `sha` (or its tree).

    Always requires a completed, successful canonical merge-group run that called only trusted
    workflows at its own commit and passed `Required checks` and `Checks verdict`. When the
    latest canonical run is still queued/in-progress (for example, a batched Station ancestor PR
    finishing right after a faster downstream PR landed), polls until `deadline` before failing
    closed. Raises `StationError` immediately if a completed run failed/cancelled or if any
    Station check ran and failed/cancelled. Returns whether all `STATION_CHECKS` also passed on
    this commit (with `station_error` if they were omitted)."""
    sleep, now = sleep or time.sleep, now or time.time
    repo = STATION_REPOSITORY
    workflow = WORKFLOW.rsplit("/", 1)[1]
    released = api(f"git/commits/{sha}")
    tree = text(released, "tree", "sha")
    if not COMMIT.fullmatch(tree):
        raise StationError(f"GitHub gave no tree for {sha}")
    parents = [field(parent, "sha") for parent in listed(field(released, "parents") or [])]
    first_parent = parents[0] if parents and COMMIT.fullmatch(parents[0] or "") else None

    def canonical(run):
        return (field(run, "path") == WORKFLOW and field(run, "event") == "merge_group"
                and COMMIT.fullmatch(text(run, "head_sha"))
                and text(run, "head_branch").startswith(f"gh-readonly-queue/{BRANCH}/")
                and field(run, "repository", "full_name") == repo
                and field(run, "head_repository", "full_name") == repo
                and type(field(run, "id")) is int and type(field(run, "run_number")) is int)

    exact = [run for page in listed(pages(f"actions/workflows/{workflow}/runs?head_sha={sha}&event=merge_group&per_page=100"))
             for run in listed(field(page, "workflow_runs")) if canonical(run) and run["head_sha"] == sha]
    candidates = exact
    if not candidates:
        stamp = text(released, "committer", "date")
        try:
            since = time.strftime("%Y-%m-%d", time.gmtime(calendar.timegm(time.strptime(stamp, "%Y-%m-%dT%H:%M:%SZ"))
                                                             - GROUP_WINDOW_DAYS * 86400))
        except ValueError:
            raise StationError(f"GitHub gave no commit time for {sha}") from None
        trees = {}
        for page in listed(pages(f"actions/workflows/{workflow}/runs?event=merge_group&created=%3E%3D{since}&per_page=100")):
            for run in listed(field(page, "workflow_runs")):
                if not canonical(run):
                    continue
                if run["head_sha"] not in trees:
                    trees[run["head_sha"]] = commit_tree(run["head_sha"])
                if trees[run["head_sha"]] == tree:
                    candidates.append(run)
    if not candidates:
        raise StationError(f"no merge-group {WORKFLOW} run tested {sha} or its tree {tree}; a commit that bypassed "
                           "the merge queue is not published")
    listed_run = max(candidates, key=lambda run: run["run_number"])
    head = listed_run["head_sha"]
    while True:
        run = api(f"actions/runs/{listed_run['id']}")
        attempt = field(run, "run_attempt")
        if not (canonical(run) and run["id"] == listed_run["id"] and run["head_sha"] == head
                and type(attempt) is int and attempt >= 1):
            raise StationError(f"{WORKFLOW} run {listed_run['id']} is not the merge-group run it was listed as")
        if head != sha and commit_tree(head) != tree:
            raise StationError(f"merge group commit {head} does not have {sha}'s tree {tree}")
        if field(run, "status") == "completed" or deadline is None or now() >= deadline:
            break
        sleep(CHECKS_POLL_SECONDS)
    if field(run, "status") != "completed" or field(run, "conclusion") != "success":
        raise StationError(f"the latest merge-group {WORKFLOW} run {run['id']} attempt {attempt} for {sha} is "
                           f"{field(run, 'status')}/{field(run, 'conclusion')}, not completed/success")
    recorded = api(f"actions/runs/{run['id']}/attempts/{attempt}")
    if (field(recorded, "id") != run["id"] or field(recorded, "run_attempt") != attempt
            or field(recorded, "head_sha") != head or field(recorded, "event") != "merge_group"
            or field(recorded, "path") != WORKFLOW):
        raise StationError(f"{WORKFLOW} run {run['id']} attempt {attempt} is not the merge group of {head}")
    callees = trusted_callees(spec.build)
    called = set()
    for call in listed(field(recorded, "referenced_workflows") or []):
        path, ref = text(call, "path"), text(call, "sha")
        callee = path[len(repo) + 1:-len(f"@{head}")] if path.startswith(f"{repo}/") and path.endswith(f"@{head}") else None
        if ref != head or callee not in callees:
            raise StationError(f"{WORKFLOW} run {run['id']} called an untrusted workflow or revision at {head}")
        called.add(callee)
    jobs = attempt_jobs(run["id"], attempt)
    gate_problem = one_success(jobs, (CHECK, VERDICT))
    if gate_problem:
        raise StationError(f"{WORKFLOW} merge-group run {run['id']} attempt {attempt}: {gate_problem}")
    if any(name in jobs for other in SERVER_WORKFLOWS.values() if other != spec
           for name in (other.caller, *other.checks)):
        raise StationError(f"{spec.path} has merge-group jobs from another Linux Conn Server workflow")
    station_problem = one_success(jobs, spec.checks)
    # A skipped caller may still appear in referenced_workflows without child jobs.
    station_caller_skipped = jobs.get(spec.caller) == ["skipped"] and all(name not in jobs for name in spec.checks)
    if spec.build in called and not station_caller_skipped:
        if station_problem is not None:
            raise StationError(f"{WORKFLOW} merge-group run {run['id']} attempt {attempt}: {station_problem}")
        return {"run_id": run["id"], "run_attempt": attempt, "head_sha": head,
                "tree": tree, "first_parent": first_parent, "station_verified": True, "station_error": None}
    # Never walk past a Station caller or check job that ran and failed/cancelled on this commit.
    for name in (spec.caller, *spec.checks):
        conclusions = jobs.get(name)
        if conclusions and any(c not in ("skipped", "success") for c in conclusions):
            raise StationError(f"{WORKFLOW} merge-group run {run['id']} attempt {attempt}: "
                               f"{name} is {conclusions}, not one success")
    err = f"{WORKFLOW} run {run['id']} did not run the Station build at {head}"
    return {"run_id": run["id"], "run_attempt": attempt, "head_sha": head,
            "tree": tree, "first_parent": first_parent, "station_verified": False, "station_error": err}


def station_merge_group(sha, *, spec=STATION, wait=CHECKS_WAIT_SECONDS, sleep=None, now=None):
    """The protected merge-group ci.yml run that validated the Linux Station bytes of main commit `sha`.

    Checks `sha`'s own canonical merge-group run first. When a mixed merge-queue batch landed a
    non-Station PR after a Station PR (so `sha`'s own merge-group diff omitted Station), walks at
    most `MAX_BATCH_STEPS` first-parent batch commits, requiring every step along the chain to pass
    a canonical merge-group run and carry bit-for-bit identical `STATION_INPUT_PATHS` trees until
    reaching the ancestor whose canonical merge-group run passed all `STATION_CHECKS`."""
    sleep, now = sleep or time.sleep, now or time.time
    deadline = now() + wait
    current = _verify_station_merge_group(sha, spec=spec, deadline=deadline, sleep=sleep, now=now)
    if current["station_verified"]:
        return {"run_id": current["run_id"], "run_attempt": current["run_attempt"], "head_sha": current["head_sha"]}
    first_parent = current["first_parent"]
    if not first_parent:
        raise StationError(current["station_error"])
    entries = {}
    paths = (*SERVER_SOURCE_PATHS, spec.build)
    expected_inputs = {path: object_at(current["tree"], path, entries) for path in paths}
    if None in expected_inputs.values():
        raise StationError(current["station_error"])
    step_sha = first_parent
    for _ in range(MAX_BATCH_STEPS - 1):
        step = _verify_station_merge_group(step_sha, spec=spec, deadline=deadline, sleep=sleep, now=now)
        if not _station_inputs_match(step["tree"], expected_inputs, entries):
            raise StationError(f"{current['station_error']} (Station inputs changed between {step_sha} and {sha})")
        if step["station_verified"]:
            return {"run_id": step["run_id"], "run_attempt": step["run_attempt"], "head_sha": step["head_sha"]}
        if not step["first_parent"]:
            break
        step_sha = step["first_parent"]
    raise StationError(current["station_error"])


def station_protected_checks(sha, *, environ=None, wait=CHECKS_WAIT_SECONDS, sleep=None, now=None):
    """Both protected results for the Station of main commit `sha`, or a StationError: the merge
    group that validated exactly `sha` (station_merge_group) and ci.yml's own main push run of `sha`
    (main_push_checks). Read only: `actions: read`."""
    spec = station_trusted_run(sha, environ)
    group = station_merge_group(sha, spec=spec, wait=wait, sleep=sleep, now=now)
    main_run = main_push_checks(sha, wait=wait, sleep=sleep, now=now)
    return {"main": main_run, "merge_group": group}


def station_files(directory, sha):
    """The archive, sidecar and digest in a staging folder that holds exactly this commit's pair.

    Any other name (another commit, platform or product, a duplicate, a nested or hidden file), a
    link, a missing member or a sidecar that is not exactly the archive's line is refused."""
    if not COMMIT.fullmatch(sha or ""):
        raise StationError(f"not a full lowercase commit: {sha!r}")
    directory = Path(directory)
    if directory.is_symlink() or not directory.is_dir():
        raise StationError(f"{directory}: not a folder")
    archive, sidecar = station_names(sha)
    found = sorted(path.relative_to(directory).as_posix() for path in directory.rglob("*"))
    if found != sorted([archive, sidecar]):
        raise StationError(f"the staging folder must hold exactly {archive} and {sidecar}, not {found}")
    for name in (archive, sidecar):
        path = directory / name
        if path.is_symlink() or not path.is_file():
            raise StationError(f"{name}: not a regular file")
    digest = file_sha256(directory / archive)
    if (directory / sidecar).read_bytes() != station_sidecar(digest, archive):
        raise StationError(f"{sidecar} is not exactly '<sha256>  {archive}' and one LF for the archive's bytes")
    return directory / archive, directory / sidecar, digest


def published_digest(asset):
    digest = asset.get("digest") or ""
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
        raise StationError(f"GitHub has no SHA-256 for the published asset {asset.get('name')}")
    return digest.removeprefix("sha256:")


def station_actions(rows, sha, digests, channel=MAIN):
    """What to write for this commit's pair, given the release's assets: [("delete", asset) |
    ("upload", name)], archive before sidecar. `digests` maps each name to its verified SHA-256.

    A published (uploaded) member must equal the verified rebuild byte for byte, so verified bytes
    stay immutable: a mismatch refuses everything before any write. A member GitHub never finished
    (`starter`) is deleted and uploaded again; a missing one is uploaded. A complete matching pair
    needs nothing."""
    archive, sidecar = station_names(sha)
    existing = {}
    for asset in rows:
        if asset.get("name") in (archive, sidecar):
            if asset["name"] in existing:
                raise StationError(f"{asset['name']} is listed twice on {channel.tag}")
            existing[asset["name"]] = asset
    actions = []
    for name in (archive, sidecar):
        old = existing.get(name)
        if old is None:
            actions.append(("upload", name))
        elif old.get("state") == "uploaded":
            if published_digest(old) != digests[name]:
                raise StationError(f"{name} is already published with other bytes; verified bytes are immutable, "
                                   "so nothing was changed. Investigate the non-reproducible rebuild.")
        elif old.get("state") == "starter":
            actions += [("delete", old), ("upload", name)]
        else:
            raise StationError(f"{name} is in state {old.get('state')!r} on {channel.tag}")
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
        raise StationError("GitHub gave no upload URL for the release")
    return f"{base}?{urlencode({'name': name, 'label': label})}"


def station_lock_payload(holder):
    if not isinstance(holder, str) or not HOLDER.fullmatch(holder):
        raise StationError("invalid Station lock holder")
    return f"{holder}\n".encode("ascii")


def station_locks(rows):
    """Validate all locks before recovering or releasing either spelling."""
    locks = [a for a in rows if a.get("name") in STATION_LOCK_NAMES]
    if len({lock["name"] for lock in locks}) != len(locks):
        raise StationError("ambiguous Station publication locks")
    checked = [(lock, station_lock_timestamp(lock)) for lock in locks]
    if len({lock["id"] for lock in locks}) != len(locks):
        raise StationError("ambiguous Station publication lock IDs")
    return checked


def station_lock_timestamp(lock):
    # GitHub's digest binds the exact uploaded bytes to the label. An unfinished
    # starter cannot establish ownership, even if its label matches this job.
    payload = station_lock_payload(lock.get("label"))
    if (lock.get("state") != "uploaded" or type(lock.get("id")) is not int or lock["id"] <= 0
            or ("size" in lock and lock["size"] != len(payload))
            or lock.get("digest") != "sha256:" + hashlib.sha256(payload).hexdigest()):
        raise StationError("invalid Station publication lock")
    stamp = asset_created_at(lock)
    if stamp is None:
        raise StationError("invalid Station lock timestamp")
    return stamp


def owns_station_lock(lock, holder, asset_id=None):
    return (lock["name"] == STATION_LOCK and lock["label"] == holder
            and (asset_id is None or lock["id"] == asset_id))


def station_lock(rows):
    """Only a single validated lock can authorize a mutation."""
    locks = station_locks(rows)
    if len(locks) > 1:
        raise StationError("ambiguous Station publication locks")
    return locks[0] if locks else None


def station_locked_assets(release_id, holder, asset_id=None):
    rows = assets(release_id)
    current = station_lock(rows)
    if current is None or not owns_station_lock(current[0], holder, asset_id):
        raise StationError("Station publication lock lost")
    return rows


def acquire_station_lock(repo, release_id, holder, *, wait=LOCK_WAIT_SECONDS, sleep=None, now=None):
    """Acquire the Station mutation lock and return its verified GitHub asset ID."""
    sleep, now = sleep or time.sleep, now or time.time
    body = station_lock_payload(holder)
    deadline = now() + wait
    while True:
        locks = station_locks(assets(release_id))
        if not locks:
            try:
                with tempfile.TemporaryDirectory() as tmp:
                    payload = Path(tmp) / STATION_LOCK
                    payload.write_bytes(body)
                    # uploads.github.com rejects chunked stdin (--input -) with HTTP 400 Bad Content-Length;
                    # passing a real file path makes `gh api` send an exact Content-Length header.
                    response = gh("api", "--method", "POST", "-H", "Content-Type: text/plain",
                                  upload_url(release_id, STATION_LOCK, holder), "--input", str(payload))
            except subprocess.CalledProcessError as error:
                if "(HTTP 422)" not in error.stderr:
                    raise
                continue  # another job created it first
            # GitHub arbitrates one filename at a time. Bind cleanup to this POST's
            # asset ID even if the listing fails, lags, or contains both spellings.
            uploaded = json.loads(response)
            asset_id = field(uploaded, "id")
            if type(asset_id) is not int or asset_id <= 0:
                raise StationError("invalid Station lock upload ID")
            try:
                station_locked_assets(release_id, holder, asset_id)
            except BaseException:
                gh_delete_asset(repo, uploaded)
                raise
            return asset_id
        # A crashed pair of publishers can leave both names behind. Recover one
        # verified stale asset at a time, then take a fresh snapshot.
        stale = next((lock for lock, stamp in locks if now() - stamp > LOCK_STALE_SECONDS), None)
        if stale is not None:
            gh_delete_asset(repo, stale)
            continue
        if len(locks) > 1:
            raise StationError("ambiguous Station publication locks")
        lock, _ = locks[0]
        if owns_station_lock(lock, holder):
            gh_delete_asset(repo, lock)
            continue
        if now() >= deadline:
            raise StationError(f"another Station publication ({lock.get('label')}) held the lock for {wait} seconds")
        sleep(LOCK_POLL_SECONDS)


def release_station_lock(repo, release_id, holder, asset_id=None):
    for lock, _ in station_locks(assets(release_id)):
        if owns_station_lock(lock, holder, asset_id):
            gh_delete_asset(repo, lock)


def lock_holder(job, environ=None):
    environ = os.environ if environ is None else environ
    return f"{environ.get('GITHUB_RUN_ID', '')}-{environ.get('GITHUB_RUN_ATTEMPT', '')}-{job}"


def station_publish(directory, sha, *, expected=None, environ=None, channel=MAIN):
    """Upload this commit's verified Station pair to the channel's release (builds-main by
    default); return the accepted SHA-256."""
    # Reviewed opt-in before any write (publishing.py): refuses while the channel's switch is off.
    require_channel(channel)
    station_trusted_run(sha, environ)
    archive, sidecar, digest = station_files(directory, sha)
    if expected is not None and expected != digest:
        raise StationError(f"{archive.name}: the staged archive is not the one the build verified "
                           f"({digest} against {expected})")
    digests = {archive.name: digest, sidecar.name: file_sha256(sidecar)}
    files = {archive.name: archive, sidecar.name: sidecar}
    repo = os.environ["GITHUB_REPOSITORY"]
    release_id = rolling_release(repo, sha, channel=channel)
    holder = lock_holder("publish", environ)
    lock_id = acquire_station_lock(repo, release_id, holder)
    try:
        rows = station_locked_assets(release_id, holder, lock_id)
        for action, target in station_actions(rows, sha, digests, channel):
            if action == "delete":
                gh_delete_asset(repo, target)
            else:
                gh("release", "upload", channel.tag, "--repo", repo, str(files[target]))
        # Read back: both members uploaded with exactly the verified digests.
        if station_actions(station_locked_assets(release_id, holder, lock_id), sha, digests, channel):
            raise StationError(f"{archive.name}: the pair is still incomplete on {channel.tag} after the upload")
    finally:
        release_station_lock(repo, release_id, holder, lock_id)
    return digest


def station_prunable(rows, history, protected, *, now=None):
    """The Station pairs past the newest KEEP_BUILDS complete ones by main's first-parent history,
    sidecar first, plus stale orphaned `starter` Station assets for unprotected commits. `history`
    is newest first. A commit not in it (a later push, or history this run cannot see) and every
    `protected` commit is never pruned as a complete pair."""
    if now is None:
        now = time.time()
    pairs = defaultdict(dict)
    stale_starters = []
    for asset in rows:
        match = STATION_ASSET.fullmatch(text(asset, "name"))
        if not match:
            continue
        if asset.get("state") == "uploaded":
            pairs[match["commit"]][asset["name"]] = asset
        elif match["commit"] not in protected and stale_starter(asset, now):
            stale_starters.append(asset)
    rank = {commit: index for index, commit in enumerate(history)}
    complete = sorted((commit for commit, pair in pairs.items()
                       if set(pair) == set(station_names(commit)) and commit in rank), key=rank.get)
    for commit in complete[KEEP_BUILDS:]:
        if commit not in protected:
            archive, sidecar = station_names(commit)
            yield [pairs[commit][sidecar], pairs[commit][archive]]
    for asset in stale_starters:
        yield [asset]


def first_parent_history(sha):
    out = subprocess.run(["git", "rev-list", "--first-parent", sha], check=True, text=True,
                         capture_output=True).stdout.split()
    if not out or out[0] != sha:
        raise StationError(f"no first-parent history for {sha}; fetch the whole history first")
    return out


def station_prune(sha, *, environ=None, channel=MAIN):
    """Retention after the verified download: keep KEEP_BUILDS complete Station pairs on the
    channel's own release."""
    require_channel(channel)
    station_trusted_run(sha, environ)
    history = first_parent_history(sha)
    repo = os.environ["GITHUB_REPOSITORY"]
    release_id = rolling_release(repo, sha, channel=channel)
    holder = lock_holder("prune", environ)
    lock_id = acquire_station_lock(repo, release_id, holder)
    removed = []
    try:
        for pair in station_prunable(station_locked_assets(release_id, holder, lock_id), history, {sha}):
            for asset in pair:  # sidecar first, so the pair stops looking deployable
                gh_delete_asset(repo, asset)
                removed.append(asset["name"])
    finally:
        release_station_lock(repo, release_id, holder, lock_id)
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
    station = commands.add_parser("station-publish")
    station.add_argument("directory", type=Path)
    station.add_argument("sha")
    station.add_argument("--sha256")
    retention = commands.add_parser("station-prune")
    retention.add_argument("sha")
    for writer in (delivery, station, retention):
        # Off by default: production keeps builds-main. A rehearsal writes only builds-rehearsal,
        # behind its own builds-rehearsal switch.
        writer.add_argument("--rehearsal", action="store_true")
    guard = commands.add_parser("station-checks")
    guard.add_argument("sha")
    producer = commands.add_parser("station-build")
    producer.add_argument("sha")
    baseline = commands.add_parser("release-base")
    baseline.add_argument("head")
    baseline.add_argument("--before", default="")
    baseline.add_argument("--promoted-sha256", default="")
    baseline.add_argument("--manifest-out", type=Path)
    args = parser.parse_args()
    if args.command == "station-build":
        try:
            found = station_build(args.sha)
        except (StationError, Malformed, subprocess.CalledProcessError, OSError, KeyError) as error:
            detail = getattr(error, "stderr", None) or error
            print(f"::error::Linux Station producer: {detail}", file=sys.stderr)
            sys.exit(1)
        print(json.dumps(found, sort_keys=True))
        return
    if args.command == "release-base":
        def fetch(digest):
            if args.manifest_out is None:
                with tempfile.TemporaryDirectory() as folder:
                    return fetch_promoted(digest, Path(folder) / "promoted.json")
            return fetch_promoted(digest, args.manifest_out)
        try:
            found = release_base(args.head, args.before, args.promoted_sha256, fetch=fetch,
                                 compare=compare_status)
        except (BaselineError, subprocess.CalledProcessError, OSError, ValueError, KeyError) as error:
            detail = getattr(error, "stderr", None) or error
            print(f"::error::release baseline: {detail}", file=sys.stderr)
            sys.exit(1)
        if found["kind"] != "promoted":
            print(f"::notice::No Hub promotion recorded yet ({PROMOTED_VARIABLE} is unset): release and "
                  f"signing selection use the push base ({found['base']}). Only a successful Hub "
                  "promotion sets the trusted baseline.", file=sys.stderr)
        print(f"release_base={found['base']}")
        print(f"release_base_kind={found['kind']}")
        print(f"promoted_sha256={found['promoted_sha256']}")
        return
    if args.command.startswith("station-"):
        try:
            if args.command == "station-checks":
                found = station_protected_checks(args.sha)
                print(f"main_run={found['main']['run_id']}")
                print(f"main_attempt={found['main']['run_attempt']}")
                print(f"merge_group_run={found['merge_group']['run_id']}")
                print(f"merge_group_attempt={found['merge_group']['run_attempt']}")
                print(f"merge_group_sha={found['merge_group']['head_sha']}")
            elif args.command == "station-publish":
                digest = station_publish(args.directory.resolve(), args.sha, expected=args.sha256,
                                         channel=channel_for(args.rehearsal))
                print(f"sha256={digest}")
            else:
                for name in station_prune(args.sha, channel=channel_for(args.rehearsal)):
                    print(f"pruned {name}", file=sys.stderr)
        except (publishing.PublishingError, StationError, Malformed, ValueError) as error:
            print(f"::error::{error}", file=sys.stderr)
            sys.exit(1)
        except subprocess.CalledProcessError as error:
            print(error.stderr, file=sys.stderr)
            raise
        return
    if args.command == "proof":
        try:
            result = proved(args.tree, args.base_tree, args.plan_digest)
        except (subprocess.CalledProcessError, KeyError, ValueError) as error:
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
            publish(args.directory.resolve(), args.sha, args.packages, channel=channel_for(args.rehearsal))
        except publishing.PublishingError as error:
            print(f"::error::{error}", file=sys.stderr)
            sys.exit(1)
        except subprocess.CalledProcessError as error:
            print(error.stderr, file=sys.stderr)
            raise


if __name__ == "__main__":
    main()
