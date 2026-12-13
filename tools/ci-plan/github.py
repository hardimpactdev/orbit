"""Look up successful tree proofs and publish immutable main build assets."""

import argparse
from collections import defaultdict
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from urllib.parse import quote

import publishing

TAG = "builds-main"
CHECK = "Required checks"
WORKFLOW = ".github/workflows/ci.yml"
BRANCH = "main"
# Every input that defines what a run checks and how Required checks judges it: the root
# workflow, each workflow it calls, the selector and gate (tools/ci-plan), the import record and
# its checks (monorepo/), and the bundled panel list the selector reads. A proof counts only when
# its run carried main's own copy of every one, so a change to any of them verifies clean.
TRUSTED = (
    WORKFLOW,
    ".github/workflows/conn-server-checks.yml",
    ".github/workflows/conn-server-ci.yml",
    ".github/workflows/conn-gpui-checks.yml",
    ".github/workflows/conn-checks.yml",
    ".github/workflows/conn-ios-checks.yml",
    ".github/workflows/macos-ipc.yml",
    "tools/ci-plan",
    "monorepo",
    "conn/apps/gpui/panels/bundled-panels.txt",
)
# Bumped whenever a proof's meaning changes, so proofs from older CI never match.
PROOF_VERSION = "v2"
# Only Linux publishes a Gateway. The agent also publishes for Apple silicon Macs.
ASSET = re.compile(
    r"(?!orbit-gateway-[0-9a-f]{40}-darwin)"
    r"(?P<binary>orbit-gateway|orbit-agent)-(?P<commit>[0-9a-f]{40})"
    r"-(?P<platform>linux-x86_64|darwin-arm64)(?:\.tar\.gz)?(?:\.sha256)?"
)
KEEP_BUILDS = 20


def gh(*args):
    return subprocess.run(["gh", *args], check=True, text=True, capture_output=True).stdout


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


def object_at(tree, path, entries=None):
    """The Git object id of `path` in `tree`, or None."""
    entries = {} if entries is None else entries
    sha = tree
    for part in path.split("/"):
        if sha not in entries:
            entries[sha] = {entry["path"]: entry["sha"] for entry in api(f"git/trees/{sha}")["tree"]}
        sha = entries[sha].get(part)
        if sha is None:
            return None
    return sha


def commit_tree(sha):
    return api(f"git/commits/{sha}")["tree"]["sha"]


def carries(tree, trusted):
    """`tree` holds main's own copy of every trusted input."""
    entries = {}
    return all(object_at(tree, path, entries) == sha for path, sha in trusted.items())


def runs_mains_ci(run, trusted):
    """The run's commit carries main's CI definition, so its artifact name and Required checks are main's own."""
    return carries(commit_tree(run["head_sha"]), trusted)


# Events that move a pull request to another base (issue events API; the timeline API omits them).
RETARGETS = {"base_ref_changed", "automatic_base_change_succeeded", "automatic_base_change_failed"}
COMMIT = re.compile(r"[0-9a-f]{40}")


def tested_merge(run, repo):
    """The pull request number and merge commit GitHub recorded for the exact run attempt, or None.

    For a pull_request run GitHub resolves ci.yml's local reusable workflows (`./.github/...`) at
    the commit the run checked out, refs/pull/N/merge, and records each call on the attempt."""
    attempt = api(f"actions/runs/{run['id']}/attempts/{run['run_attempt']}")
    if (attempt.get("id") != run["id"] or attempt.get("run_attempt") != run["run_attempt"]
            or attempt.get("head_sha") != run["head_sha"] or attempt.get("event") != "pull_request"
            or attempt.get("path") != WORKFLOW):
        return None
    callees = {path for path in TRUSTED if path.startswith(".github/workflows/") and path != WORKFLOW}
    found = set()
    for call in attempt.get("referenced_workflows") or []:
        ref, sha = call.get("ref") or "", call.get("sha") or ""
        number = re.fullmatch(r"refs/pull/([1-9][0-9]*)/merge", ref)
        prefix = f"{repo}/"
        path = call.get("path") or ""
        callee = path[len(prefix):-len(f"@{sha}")] if path.startswith(prefix) and path.endswith(f"@{sha}") else None
        # Every call is a local one of main's, recorded at the merge commit: one pull request, one commit.
        if not (number and COMMIT.fullmatch(sha) and callee in callees):
            return None
        found.add((int(number[1]), sha))
    return found.pop() if len(found) == 1 else None


def tested_for_main(run, tree, base_tree, repo, trusted):
    """Whether the run tested `tree` against `base_tree`, with main's CI, on a pull request that only ever targeted main."""
    if run["event"] == "merge_group":
        # GitHub names a merge group's branch gh-readonly-queue/<base>/...; its commit is the tree it tested.
        return (run.get("head_branch") or "").startswith(f"gh-readonly-queue/{BRANCH}/") and commit_tree(run["head_sha"]) == tree
    head_repository = (run.get("head_repository") or {}).get("full_name")
    branch, head = run.get("head_branch") or "", run["head_sha"]
    if run["event"] != "pull_request" or head_repository != repo or not branch or not COMMIT.fullmatch(head):
        return False
    if not (recorded := tested_merge(run, repo)):
        return False
    number, merge = recorded
    if any(listed["number"] != number for listed in run.get("pull_requests") or []):
        return False
    # The run's branch has exactly one pull request ever, and it is the one GitHub recorded.
    owner = repo.split("/")[0]
    pulls = [pull for page in pages(f"pulls?state=all&head={quote(f'{owner}:{branch}', safe='')}&per_page=100")
             for pull in page]
    if len(pulls) != 1 or pulls[0]["number"] != number:
        return False
    pull = api(f"pulls/{number}")
    landed = pull.get("merge_commit_sha")
    if not (pull["number"] == number and pull["base"]["ref"] == BRANCH and pull["base"]["repo"]["full_name"] == repo
            and pull["head"]["ref"] == branch and (pull["head"].get("repo") or {}).get("full_name") == repo
            and pull["head"]["sha"] == head and landed and commit_tree(landed) == tree):
        return False
    # Its base never changed, so the merge the run tested was into main.
    if any(event.get("event") in RETARGETS for page in pages(f"issues/{number}/events?per_page=100") for event in page):
        return False
    # The recorded merge is main's base and this head, with exactly the tree, base tree and CI the proof names.
    commit = api(f"git/commits/{merge}")
    parents = [parent["sha"] for parent in commit.get("parents") or []]
    return (commit["tree"]["sha"] == tree and len(parents) == 2 and parents[1] == head
            and commit_tree(parents[0]) == base_tree and carries(tree, trusted))


def proved(tree, base_tree, plan_digest):
    """Whether a run that tested `tree` against `base_tree` with the same plan passed Required checks with main's own CI definition."""
    repo = os.environ["GITHUB_REPOSITORY"]
    name = proof_name(tree, base_tree, plan_digest)
    trusted = None
    for page in pages(f"actions/artifacts?name={name}&per_page=100"):
        for artifact in page["artifacts"]:
            if artifact["expired"] or artifact["name"] != name:
                continue
            run_id = artifact["workflow_run"]["id"]
            run = api(f"actions/runs/{run_id}")
            if run["path"] != WORKFLOW or run.get("id") != run_id:
                continue
            # A run whose commit changes the CI definition could name and pass any proof it likes.
            if trusted is None:
                entries = {}
                trusted = {path: object_at(base_tree, path, entries) for path in TRUSTED}
            if (None in trusted.values() or not tested_for_main(run, tree, base_tree, repo, trusted)
                    or not runs_mains_ci(run, trusted)):
                continue
            attempt = run["run_attempt"]
            for jobs in pages(f"actions/runs/{run_id}/attempts/{attempt}/jobs?per_page=100"):
                if any(job["name"] == CHECK and job["conclusion"] == "success" for job in jobs["jobs"]):
                    return True
    return False


def assets(release_id):
    return [asset for page in pages(f"releases/{release_id}/assets?per_page=100") for asset in page]


def prunable_builds(rows, published_commit):
    """Keep the newest complete binary and checksum pairs for each package and platform."""
    builds = defaultdict(dict)
    for asset in rows:
        match = ASSET.fullmatch(asset["name"])
        if match and asset["state"] == "uploaded":
            pair = builds[match["binary"], match["platform"]].setdefault(match["commit"], {})
            pair[asset["name"]] = asset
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


def rolling_release(repo, sha):
    try:
        return api(f"releases/tags/{TAG}")["id"]
    except subprocess.CalledProcessError as error:
        if "(HTTP 404)" not in error.stderr:
            raise

    # A different main run may have created the release while this runner built.
    try:
        gh("release", "create", TAG, "--repo", repo, "--target", sha, "--prerelease",
           "--latest=false", "--title", "Main builds",
           "--notes", "Commit-keyed Orbit Gateway and agent builds from main.")
    except subprocess.CalledProcessError as error:
        try:
            return api(f"releases/tags/{TAG}")["id"]
        except subprocess.CalledProcessError:
            raise error from None
    return api(f"releases/tags/{TAG}")["id"]


def upload(repo, file, old):
    if old is not None and old["state"] == "starter":
        gh("api", "--method", "DELETE", f"repos/{repo}/releases/assets/{old['id']}")
    gh("release", "upload", TAG, "--repo", repo, str(file))


def publish(directory, sha, packages):
    # Reviewed opt-in before any write (publishing.py): refuses while builds-main is off.
    publishing.require("builds-main")
    repo = os.environ["GITHUB_REPOSITORY"]
    files = sorted(directory.rglob("orbit-*"))
    names = {file.name for file in files}
    binaries = {file.name for file in files if not file.name.endswith(".sha256")}
    expected = set()
    for package in packages:
        if package == "orbit-agent":
            expected |= {f"{package}-{sha}-{platform}.tar.gz" for platform in ("linux-x86_64", "darwin-arm64")}
        else:
            expected.add(f"{package}-{sha}-linux-x86_64")
    if (not binaries or binaries != expected or len(names) != len(files)
            or names != binaries | {f"{name}.sha256" for name in binaries}):
        raise ValueError("the release needs one asset and checksum for every selected binary")
    for file in files:
        if not (match := ASSET.fullmatch(file.name)) or match["commit"] != sha:
            raise ValueError(f"unexpected release asset: {file.name}")
    for binary in binaries:
        checksum = next(file for file in files if file.name == f"{binary}.sha256")
        subprocess.run(["sha256sum", "--check", "--strict", checksum.name], cwd=checksum.parent, check=True)

    release_id = rolling_release(repo, sha)
    existing = {asset["name"]: asset for asset in assets(release_id)}
    for binary in sorted(binaries):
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
            upload(repo, file, old)
        old_checksum = existing.get(checksum.name)
        if old_checksum is not None and old_checksum["state"] == "uploaded":
            expected = hashlib.sha256(checksum.read_bytes()).hexdigest()
            if old_checksum.get("digest") != f"sha256:{expected}":
                raise ValueError(f"published checksum does not match the binary: {binary}")
        else:
            upload(repo, checksum, old_checksum)

    for group in prunable_builds(assets(release_id), sha):
        # Drop checksums first so an asset being pruned stops looking deployable.
        for asset in sorted(group, key=lambda a: not a["name"].endswith(".sha256")):
            try:
                # A DELETE has no response body.
                gh("api", "--method", "DELETE", f"repos/{repo}/releases/assets/{asset['id']}")
            except subprocess.CalledProcessError as error:
                if "(HTTP 404)" not in error.stderr:
                    raise


def main():
    parser = argparse.ArgumentParser()
    commands = parser.add_subparsers(dest="command", required=True)
    lookup = commands.add_parser("proof")
    lookup.add_argument("tree")
    lookup.add_argument("base_tree")
    lookup.add_argument("plan_digest")
    delivery = commands.add_parser("publish")
    delivery.add_argument("directory", type=Path)
    delivery.add_argument("sha")
    delivery.add_argument("packages", type=json.loads)
    args = parser.parse_args()
    if args.command == "proof":
        try:
            result = proved(args.tree, args.base_tree, args.plan_digest)
        except (subprocess.CalledProcessError, KeyError, ValueError) as error:
            print(f"Could not verify an earlier Required checks result: {error}", file=sys.stderr)
            result = False
        print(f"proved={json.dumps(result)}")
    else:
        try:
            publish(args.directory.resolve(), args.sha, args.packages)
        except publishing.PublishingError as error:
            print(f"::error::{error}", file=sys.stderr)
            sys.exit(1)
        except subprocess.CalledProcessError as error:
            print(error.stderr, file=sys.stderr)
            raise


if __name__ == "__main__":
    main()
