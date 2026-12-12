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

TAG = "builds-main"
CHECK = "Required checks"
WORKFLOW = ".github/workflows/ci.yml"
BRANCH = "main"
# The files that compute a run's tree proof name and decide its Required checks.
TRUSTED = (WORKFLOW, "tools/ci-plan")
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


def proof_name(tree, base_tree):
    return f"ci-tree-{tree}-{base_tree}"


def object_at(tree, path):
    """The Git object id of `path` in `tree`, or None."""
    sha = tree
    for part in path.split("/"):
        entries = api(f"git/trees/{sha}")["tree"]
        sha = next((entry["sha"] for entry in entries if entry["path"] == part), None)
        if sha is None:
            return None
    return sha


def commit_tree(sha):
    return api(f"git/commits/{sha}")["tree"]["sha"]


def runs_mains_ci(run, trusted):
    """The run's commit carries main's CI definition, so its artifact name and Required checks are main's own."""
    head_tree = commit_tree(run["head_sha"])
    return all(object_at(head_tree, path) == sha for path, sha in trusted.items())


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


def proved(tree, base_tree):
    """Whether a run that tested `tree` against `base_tree` passed Required checks with main's own CI definition."""
    repo = os.environ["GITHUB_REPOSITORY"]
    name = proof_name(tree, base_tree)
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
                trusted = {path: object_at(base_tree, path) for path in TRUSTED}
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
    delivery = commands.add_parser("publish")
    delivery.add_argument("directory", type=Path)
    delivery.add_argument("sha")
    delivery.add_argument("packages", type=json.loads)
    args = parser.parse_args()
    if args.command == "proof":
        try:
            result = proved(args.tree, args.base_tree)
        except (subprocess.CalledProcessError, KeyError, ValueError) as error:
            print(f"Could not verify an earlier Required checks result: {error}", file=sys.stderr)
            result = False
        print(f"proved={json.dumps(result)}")
    else:
        try:
            publish(args.directory.resolve(), args.sha, args.packages)
        except subprocess.CalledProcessError as error:
            print(error.stderr, file=sys.stderr)
            raise


if __name__ == "__main__":
    main()
