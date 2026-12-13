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


def runs_mains_ci(run, trusted):
    """The run's commit carries main's CI definition, so its artifact name and Required checks are main's own."""
    head_tree = commit_tree(run["head_sha"])
    entries = {}
    return all(object_at(head_tree, path, entries) == sha for path, sha in trusted.items())


def tested_for_main(run, tree, repo):
    """Whether the run tested `tree` on its way into main."""
    if run["event"] == "merge_group":
        # GitHub names a merge group's branch gh-readonly-queue/<base>/...; its commit is the tree it tested.
        return (run.get("head_branch") or "").startswith(f"gh-readonly-queue/{BRANCH}/") and commit_tree(run["head_sha"]) == tree
    head_repository = (run.get("head_repository") or {}).get("full_name")
    if run["event"] != "pull_request" or head_repository != repo:
        return False
    for listed in run.get("pull_requests") or []:
        pull = api(f"pulls/{listed['number']}")
        # The pull request's merge commit is the tree the run tested (refs/pull/N/merge), and after the merge main's commit.
        merge = pull.get("merge_commit_sha")
        if (pull["base"]["ref"] == BRANCH and pull["base"]["repo"]["full_name"] == repo
                and pull["head"]["sha"] == run["head_sha"] and merge and commit_tree(merge) == tree):
            return True
    return False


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
            if run["path"] != WORKFLOW or not tested_for_main(run, tree, repo):
                continue
            # A run whose commit changes the CI definition could name and pass any proof it likes.
            if trusted is None:
                entries = {}
                trusted = {path: object_at(base_tree, path, entries) for path in TRUSTED}
            if None in trusted.values() or not runs_mains_ci(run, trusted):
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
