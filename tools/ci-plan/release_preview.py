"""Preview the next release of every shipped artifact as a dry run: nothing is built, allocated, signed,
installed or published.

    python3 tools/ci-plan/release_preview.py --manifest <previous.json> --evidence <evidence.json> \\
        --version 0.0.0-preview.<n> [--target today|phase7-simulated] [--nodes <nodes.json>] \\
        [--cargo dev/cargo.sh] [--candidate <commit>]

The checkout must be clean at the candidate commit (HEAD by default). The preview compares the candidate
with the source commit of the previous *successful* release manifest, never with a failed attempt or a
branch base, and reads every input from Git objects:

- the paths are the full `git diff --no-renames` from that source commit, so deletions and both ends of a
  rename count, and a retry after a failed attempt still carries the failed attempt's changes;
- `release_selection.select` maps them to affected artifacts and the checks they need; any uncertainty
  refuses the preview;
- the machine recipe (`crates/core-yaml/core.yaml`) is bound by revision, path and the SHA-256 of its Git
  blob. Unchanged bytes reuse the previous manifest's full reference, whose revision may be older than the
  diff base; changed bytes bind the candidate commit;
- the proposed manifest lists every artifact of every actual platform. Affected artifacts take the one
  shared, fictional version (`0.0.0-<label>`) and a synthetic digest derived from the candidate commit;
  every other artifact is the previous entry, byte for byte (version = the release it last changed in);
- the served document counts as unchanged only when its committed bytes match and, if an exporter input
  changed, the candidate's exporter reproduces them; a caller cannot assert it;
- the compatibility evidence must pass, bind that exact recipe and every proposed digest, carried ones
  included, and cover each required check on its platforms and roles. Digests alone are not evidence.

No recipe change and no shipped change gives an empty preview, which needs no evidence. Exit status: 0 with
the preview on stdout, 1 with the refusal on stderr.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys

if __name__ == "__main__":  # python3 -I leaves the script's folder off sys.path
    sys.path.insert(0, str(Path(__file__).resolve().parent))
import surfaces  # noqa: E402

RECIPE = "crates/core-yaml/core.yaml"
MANIFEST_SCHEMA = "orbit-release-manifest/1"
EVIDENCE_SCHEMA = "orbit-compatibility-evidence/1"
NODES_SCHEMA = "orbit-preview-nodes/1"
PREVIEW_SCHEMA = "orbit-release-preview/1"
# The generated document the Hub serves, and the exporter inputs it is generated from
# (surfaces.DOCUMENT_SOURCES). The exporter runs in the contracts workspace.
DOCUMENT = "docs/openapi.json"
EXPORTER_INPUTS = surfaces.DOCUMENT_SOURCES
EXPORTER = ("run", "--locked", "-q", "-p", "orbit-gateway-openapi", "--")
SHA = re.compile(r"[0-9a-f]{64}")
COMMIT = re.compile(r"[0-9a-f]{40}")
# Only fictional versions: a preview never allocates or claims a real release version.
FICTIONAL = re.compile(r"0\.0\.0-[a-z]+\.[1-9][0-9]*")


class PreviewError(Exception):
    """A missing, uncertain or mismatched input. The preview refuses rather than guessing."""


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def canonical(value) -> bytes:
    return (json.dumps(value, sort_keys=True, indent=2, ensure_ascii=False) + "\n").encode()


# Git: every identity is a full commit id and every byte comes from an object.

def git(root: Path, *args: str) -> bytes:
    result = subprocess.run(["git", *args], cwd=root, capture_output=True)
    if result.returncode:
        raise PreviewError(f"git {' '.join(args)}: {result.stderr.decode().strip()}")
    return result.stdout


def commit(root: Path, name: str) -> str:
    result = subprocess.run(["git", "rev-parse", "--verify", "--quiet", f"{name}^{{commit}}"],
                            cwd=root, capture_output=True)
    if result.returncode:
        raise PreviewError(f"{name!r} is not a commit in this repository")
    return result.stdout.decode().strip()


def shallow(root: Path) -> str:
    """A hint for a shallow clone, where an older commit is missing rather than unknown."""
    result = subprocess.run(["git", "rev-parse", "--is-shallow-repository"], cwd=root, capture_output=True)
    return (" (this clone is shallow: fetch the previous release's source commit and its history, "
            "for example with fetch-depth: 0)") if result.stdout.strip() == b"true" else ""


def is_commit(root: Path, revision: str) -> bool:
    try:
        return commit(root, revision) == revision
    except PreviewError:
        return False


def blob(root: Path, revision: str, path: str) -> bytes | None:
    result = subprocess.run(["git", "cat-file", "blob", f"{revision}:{path}"], cwd=root, capture_output=True)
    return result.stdout if result.returncode == 0 else None


def changed_paths(root: Path, base: str, candidate: str) -> list[str]:
    names = git(root, "diff", "--no-renames", "--name-only", "-z", base, candidate, "--")
    return sorted(set(names.decode().split("\0")) - {""})


def require_clean_checkout(root: Path, candidate: str) -> None:
    """Selection reads the checkout's files, so they must be exactly the candidate's."""
    if commit(root, "HEAD") != candidate:
        raise PreviewError(f"the checkout is not at the candidate {candidate}")
    if git(root, "status", "--porcelain", "--untracked-files=all"):
        raise PreviewError("the checkout has uncommitted or untracked files")


# Inputs.

def read_json(path: Path | None, what: str) -> tuple[dict, str]:
    if path is None:
        raise PreviewError(f"missing {what}")
    try:
        data = path.read_bytes()
        value = json.loads(data)
    except (OSError, ValueError) as error:
        raise PreviewError(f"{what} {path}: {error}") from error
    if not isinstance(value, dict):
        raise PreviewError(f"{what} {path}: expected a JSON object")
    return value, sha256(data)


def verified_recipe(root: Path, reference, what: str) -> dict:
    """A recipe reference whose revision is a commit in this repository and whose blob has that digest."""
    if not isinstance(reference, dict) or set(reference) != {"revision", "path", "sha256"}:
        raise PreviewError(f"{what}: recipe must be exactly revision, path and sha256")
    revision, path, digest = reference["revision"], reference["path"], reference["sha256"]
    if path != RECIPE:
        raise PreviewError(f"{what}: recipe path {path!r} is not {RECIPE}")
    if not (isinstance(revision, str) and COMMIT.fullmatch(revision)) or not is_commit(root, revision):
        raise PreviewError(f"{what}: recipe revision {revision!r} is not a full commit id here{shallow(root)}")
    data = blob(root, revision, RECIPE)
    if data is None:
        raise PreviewError(f"{what}: {RECIPE} does not exist at {revision}")
    if not (isinstance(digest, str) and SHA.fullmatch(digest)) or sha256(data) != digest:
        raise PreviewError(f"{what}: recipe bytes at {revision} do not have SHA-256 {digest}")
    return dict(reference)


def verified_manifest(root: Path, manifest: dict, components: dict) -> dict:
    """The previous successful release, complete for every artifact of every platform."""
    if manifest.get("schema") != MANIFEST_SCHEMA:
        raise PreviewError(f"manifest: schema is not {MANIFEST_SCHEMA}")
    if manifest.get("outcome") != "succeeded":
        raise PreviewError("manifest: not a successful release; compare with the last success")
    version = manifest.get("version")
    if not (isinstance(version, str) and FICTIONAL.fullmatch(version)):
        raise PreviewError(f"manifest: version {version!r} is not a fictional 0.0.0-<label>.<n>")
    source = manifest.get("source_commit")
    if not (isinstance(source, str) and COMMIT.fullmatch(source)) or not is_commit(root, source):
        raise PreviewError(f"manifest: source commit {source!r} is not a full commit id here{shallow(root)}")
    recipe = verified_recipe(root, manifest.get("recipe"), "manifest")
    shipped = blob(root, source, RECIPE)
    if shipped is None or sha256(shipped) != recipe["sha256"] or subprocess.run(
            ["git", "merge-base", "--is-ancestor", recipe["revision"], source], cwd=root).returncode:
        raise PreviewError("manifest: its recipe reference is not the recipe at its source commit")
    artifacts = manifest.get("artifacts")
    if not isinstance(artifacts, dict) or set(artifacts) != set(components):
        missing = sorted(set(components) - set(artifacts or {}))
        extra = sorted(set(artifacts or {}) - set(components))
        raise PreviewError(f"manifest: incomplete artifacts (missing {missing}, unknown {extra})")
    for name, entry in artifacts.items():
        expected = components[name]
        if not isinstance(entry, dict) or set(entry) != {"component", "platform", "version", "ref", "sha256"}:
            raise PreviewError(f"manifest: {name} must be exactly component, platform, version, ref, sha256")
        if (entry["component"], entry["platform"]) != (expected["component"], expected["platform"]):
            raise PreviewError(f"manifest: {name} is not {expected['component']} on {expected['platform']}")
        if not (isinstance(entry["version"], str) and FICTIONAL.fullmatch(entry["version"])):
            raise PreviewError(f"manifest: {name} version {entry['version']!r} is not fictional")
        if not (isinstance(entry["sha256"], str) and SHA.fullmatch(entry["sha256"])):
            raise PreviewError(f"manifest: {name} has no SHA-256")
        if not (isinstance(entry["ref"], str) and entry["ref"].endswith("@sha256:" + entry["sha256"])):
            raise PreviewError(f"manifest: {name} ref is not immutable (…@sha256:<its digest>)")
    return manifest


def verified_selection(selection, components: dict) -> dict:
    if not isinstance(selection, dict) or not {"checks", "artifacts", "uncertainties"} <= set(selection):
        raise PreviewError("selection: expected checks, artifacts and uncertainties")
    if selection["uncertainties"]:
        raise PreviewError(f"selection is uncertain: {selection['uncertainties']}")
    artifacts = selection["artifacts"]
    if not isinstance(artifacts, dict):
        raise PreviewError("selection: artifacts must map artifact IDs to reasons")
    for name, reasons in artifacts.items():
        if name not in components:
            raise PreviewError(f"selection: unknown artifact {name!r}")
        if not reasons or not isinstance(reasons, list):
            raise PreviewError(f"selection: {name} is affected without a reason")
    if not isinstance(selection["checks"], list):
        raise PreviewError("selection: checks must be a list")
    return selection


def required_checks(selection: dict) -> list[dict]:
    """Each check the selection requires, as {name, platforms, roles}."""
    checks = []
    for item in selection["checks"]:
        if isinstance(item, str):
            item = {"name": item}
        if not isinstance(item, dict) or not isinstance(item.get("name"), str):
            raise PreviewError(f"selection: unreadable check {item!r}")
        platforms = item.get("platforms", [item["platform"]] if "platform" in item else [])
        checks.append({"name": item["name"], "platforms": sorted(platforms),
                       "roles": sorted(item.get("roles", []))})
    return checks


# The release.

def synthetic_digest(artifact: str, candidate: str, version: str) -> str:
    """Stands in for a build's digest: this is a dry run, so nothing is built."""
    return sha256(f"orbit-release-preview/1\0{artifact}\0{candidate}\0{version}".encode())


def proposed_manifest(prior: dict, affected: dict, candidate: str, version: str, recipe: dict) -> dict:
    artifacts = {}
    for name, entry in sorted(prior["artifacts"].items()):
        if name in affected:
            digest = synthetic_digest(name, candidate, version)
            artifacts[name] = {
                "component": entry["component"], "platform": entry["platform"], "version": version,
                "ref": f"preview:{entry['component']}/{entry['platform']}/{version}@sha256:{digest}",
                "sha256": digest,
            }
        else:
            artifacts[name] = dict(entry)  # exact reuse: same version, ref and digest
    return {"schema": MANIFEST_SCHEMA, "outcome": "proposed", "version": version,
            "source_commit": candidate, "recipe": recipe, "artifacts": artifacts}


def verify_evidence(root: Path, evidence: dict, proposed: dict, checks: list[dict]) -> None:
    """Passing compatibility evidence for exactly this recipe and every proposed artifact."""
    if evidence.get("schema") != EVIDENCE_SCHEMA:
        raise PreviewError(f"evidence: schema is not {EVIDENCE_SCHEMA}")
    if evidence.get("result") != "pass":
        raise PreviewError(f"evidence: result is {evidence.get('result')!r}, not pass")
    recipe = verified_recipe(root, evidence.get("recipe"), "evidence")
    if recipe != proposed["recipe"]:
        raise PreviewError("evidence: tested a different recipe than the proposed release binds")
    tested = evidence.get("artifacts")
    artifacts = proposed["artifacts"]
    if not isinstance(tested, dict) or set(tested) != set(artifacts):
        missing = sorted(set(artifacts) - set(tested or {}))
        raise PreviewError(f"evidence: does not cover every proposed artifact (missing {missing})")
    for name, entry in artifacts.items():
        seen = tested[name]
        if not isinstance(seen, dict) or seen.get("sha256") != entry["sha256"]:
            raise PreviewError(f"evidence: {name} was tested with a different digest")
        if seen.get("platform") != entry["platform"]:
            raise PreviewError(f"evidence: {name} was tested on {seen.get('platform')!r}, "
                               f"not {entry['platform']}")
    ran = evidence.get("checks")
    if not isinstance(ran, list) or not ran:
        raise PreviewError("evidence: no compatibility checks ran; digests alone are not evidence")
    exercised = set()
    for check in ran:
        if not (isinstance(check, dict) and isinstance(check.get("name"), str)
                and isinstance(check.get("artifacts", []), list) and isinstance(check.get("roles", []), list)):
            raise PreviewError(f"evidence: unreadable check {check!r}")
        if check.get("result") != "pass":
            raise PreviewError(f"evidence: check {check['name']} is {check.get('result')!r}")
        platform = check.get("platform")
        for name in check.get("artifacts", []):
            if name not in artifacts:
                raise PreviewError(f"evidence: check {check['name']} names unknown artifact {name!r}")
            if artifacts[name]["platform"] != platform:
                raise PreviewError(f"evidence: check {check['name']} ran {name} on {platform!r}")
            exercised.add(name)
    unexercised = sorted(set(artifacts) - exercised)
    if unexercised:
        raise PreviewError(f"evidence: no passing check exercised {unexercised}")
    for need in checks:
        matching = [c for c in ran if c["name"] == need["name"]]
        if not matching:
            raise PreviewError(f"evidence: required check {need['name']} did not run")
        platforms = {c.get("platform") for c in matching}
        roles = {role for c in matching for role in c.get("roles", [])}
        if not set(need["platforms"]) <= platforms:
            missing = sorted(set(need["platforms"]) - platforms)
            raise PreviewError(f"evidence: {need['name']} did not run on {missing}")
        if not set(need["roles"]) <= roles:
            missing = sorted(set(need["roles"]) - roles)
            raise PreviewError(f"evidence: {need['name']} did not cover roles {missing}")


# The generated document.

def exporter_check(root: Path, cargo: str = "cargo", env: dict | None = None) -> bool:
    """Whether the candidate's exporter assembles exactly the committed document (CI's Gateway API step 0
    compares the same bytes). Any failure, including a missing toolchain, is a no."""
    try:
        # Named explicitly: the exporter's built-in default path is fixed when it is compiled.
        files = ["--base", str(root / DOCUMENT), "--fixtures", str(root / "contracts"), "--check"]
        result = subprocess.run([cargo, *EXPORTER, *files], cwd=root / "contracts", capture_output=True,
                                env={**os.environ, **(env or {})})
    except OSError:
        return False
    return result.returncode == 0


def generated_document(root: Path, base: str, candidate: str, paths: list[str], export) -> dict:
    """Whether the served document is unchanged, proven here and never taken from the caller: its committed
    bytes are identical at both commits, and when an exporter input changed, the candidate's exporter
    reproduces those bytes. Anything less is `unchanged: false`, which the selector treats as uncertain
    for exporter inputs."""
    before, after = blob(root, base, DOCUMENT), blob(root, candidate, DOCUMENT)
    inputs = [path for path in paths if path.startswith(EXPORTER_INPUTS)]
    if before is None or before != after:
        return {"unchanged": False, "document": DOCUMENT, "proof": "the committed bytes differ"}
    if not inputs:
        return {"unchanged": True, "document": DOCUMENT, "proof": "no exporter input changed"}
    if not export(root):
        return {"unchanged": False, "document": DOCUMENT, "proof": "the exporter check failed or did not run"}
    return {"unchanged": True, "document": DOCUMENT, "proof": "exporter --check passed at the candidate"}


# The recipe's packages, the roles that install them, and the nodes a pin change reaches.

def recipe_packages(data: bytes) -> dict[str, str]:
    """Each package's block, comments dropped, from the recipe's fixed `packages:` layout."""
    lines = data.decode().splitlines()
    blocks: dict[str, list[str]] = {}
    name = None
    if not lines or lines[0] != "packages:":
        raise PreviewError(f"{RECIPE}: expected a top-level packages: map")
    for line in lines[1:]:
        if not line.strip() or line.strip().startswith("#"):
            continue
        header = re.fullmatch(r"  ([a-z0-9][a-z0-9-]*):", line)
        if header:
            if header[1] in blocks:
                raise PreviewError(f"{RECIPE}: package {header[1]} appears twice")
            name = header[1]
            blocks[name] = []
        elif name and line.startswith("    "):
            blocks[name].append(line)
        else:
            raise PreviewError(f"{RECIPE}: unexpected line {line!r}")
    return {key: "\n".join(value) for key, value in blocks.items()}


def field(block: str, key: str) -> str | None:
    match = re.search(rf'^    {key}: "?([^"\n]*?)"?$', block, re.M)
    return match[1] if match else None


def recipe_changes(previous: bytes, proposed: bytes) -> list[dict]:
    """Every package whose pinned block differs, with its pinned version on each side and its proofs."""
    before, after = recipe_packages(previous), recipe_packages(proposed)
    changes = []
    for name in sorted(set(before) | set(after)):
        if before.get(name) == after.get(name):
            continue
        block = after.get(name, before.get(name))
        proofs = re.search(r"^    proofs: \[([^\]]*)\]$", block, re.M)
        if not proofs or not proofs[1].strip():
            raise PreviewError(f"{RECIPE}: package {name} names no proofs")
        changes.append({
            "package": name,
            "previous": field(before.get(name, ""), "version"),
            "proposed": field(after.get(name, ""), "version"),
            "proofs": [proof.strip() for proof in proofs[1].split(",")],
        })
    return changes


# Shared node parts each package is installed through (crates/agent/src/executor/roles/mod.rs, `Part`).
# A package not named here is taken to reach every role.
PACKAGE_PARTS = {"caddy": ("Caddy",), "mailpit": ("Mailpit",)}
ROLES_SOURCE = "crates/proto/src/lib.rs"
PARTS_SOURCE = "crates/agent/src/executor/roles/mod.rs"
BASELINE_PROOFS = ("node-convergence", "doctor")  # orbit_core_yaml::Recipe::proofs_for
NODE_PLATFORM = "linux-x86_64"


def package_roles(root: Path, candidate: str) -> tuple[list[str], dict[str, list[str]]]:
    """Every node role, and the roles that install each mapped package, read from the candidate."""
    roles_text = (blob(root, candidate, ROLES_SOURCE) or b"").decode()
    roles = re.search(r"pub const ROLES: &\[&str\] = &\[(.*?)\];", roles_text, re.S)
    parts_text = (blob(root, candidate, PARTS_SOURCE) or b"").decode()
    parts = re.search(r"pub fn parts\(role: &str\) -> &'static \[Part\] \{(.*?)\n\}", parts_text, re.S)
    if not roles or not parts:
        raise PreviewError(f"cannot read node roles from {ROLES_SOURCE} and {PARTS_SOURCE}")
    every = sorted(re.findall(r'"([a-z-]+)"', roles[1]))
    by_part: dict[str, set[str]] = {}
    for role, used in re.findall(r'"([a-z-]+)" => &\[([^\]]*)\]', parts[1]):
        for part in re.findall(r"Part::(\w+)", used):
            by_part.setdefault(part, set()).add(role)
    mapped = {}
    for package, names in PACKAGE_PARTS.items():
        reached = sorted(set().union(*(by_part.get(part, set()) for part in names)))
        if not reached:
            raise PreviewError(f"no role installs {package} through {names}; update PACKAGE_PARTS")
        mapped[package] = reached
    return every, mapped


def node_report(changes: list[dict], roles_of: dict[str, list[str]], nodes: dict | None) -> list[dict]:
    """Where each changed pin lands on the given (synthetic) nodes. Informational: it gates nothing."""
    if nodes is None:
        return []
    if nodes.get("schema") != NODES_SCHEMA or not isinstance(nodes.get("nodes"), list):
        raise PreviewError(f"nodes: schema is not {NODES_SCHEMA}")
    report = []
    for node in sorted(nodes["nodes"], key=lambda item: item.get("name", "")):
        unknown = set(node.get("roles", [])) - set(roles_of["*"])
        if unknown:
            raise PreviewError(f"nodes: {node.get('name')} holds unknown roles {sorted(unknown)}")
        for change in changes:
            reach = roles_of.get(change["package"], roles_of["*"])
            installed = node.get("packages", {}).get(change["package"])
            if not set(node.get("roles", [])) & set(reach):
                status = "unrelated"
            elif installed is None:
                status = "absent"
            elif installed == change["proposed"]:
                status = "already-proposed"
            elif installed == change["previous"]:
                status = "current"
            else:
                status = "drift"
            report.append({"node": node["name"], "roles": sorted(node.get("roles", [])),
                           "package": change["package"], "installed": installed,
                           "previous": change["previous"], "proposed": change["proposed"], "status": status})
    return report


def recipe_checks(changes: list[dict], roles_of: dict[str, list[str]]) -> list[dict]:
    """The recipe proofs a pin change needs, on the node platform, over the roles that install it."""
    needs: dict[str, set[str]] = {}
    for change in changes:
        reach = set(roles_of.get(change["package"], roles_of["*"]))
        for proof in (*BASELINE_PROOFS, *change["proofs"]):
            needs.setdefault(proof, set()).update(reach)
    return [{"name": proof, "platforms": [NODE_PLATFORM], "roles": sorted(roles)}
            for proof, roles in sorted(needs.items())]


TARGETS = ("today", "phase7-simulated")


def preview(root: Path, manifest_path: Path | None, evidence_path: Path | None, version: str,
            candidate: str = "HEAD", **options) -> dict:
    """The preview as a JSON-safe dict, identical for identical Git objects and input files."""
    result = draft(root, manifest_path, version, candidate, **options)
    release = result["release"]
    if release is not None:
        evidence, digest = read_json(evidence_path, "compatibility evidence")
        verify_evidence(Path(root).resolve(), evidence, release["proposed"], release["required"])
        release["evidence_sha256"] = digest
    return result


def draft(root: Path, manifest_path: Path | None, version: str, candidate: str = "HEAD", *,
          target: str = "today", nodes_path: Path | None = None, select=None, components=None,
          export=None) -> dict:
    """The proposed release before its evidence is checked (the preview without its evidence).

    `today` releases what the candidate genuinely compiles or packages (the recipe is compiled into the
    Hub and the Technician). `phase7-simulated` is the target where the recipe ships as its own pinned
    input: a recipe-only change then rebuilds nothing and carries every artifact."""
    if target not in TARGETS:
        raise PreviewError(f"unknown target {target!r}")
    if select is None or components is None:
        import release_selection  # the selector; tests may inject a stand-in

        select = select or release_selection.select
        components = components or release_selection.COMPONENTS
    root = Path(root).resolve()
    candidate = commit(root, candidate)
    require_clean_checkout(root, candidate)
    manifest, manifest_digest = read_json(manifest_path, "previous manifest")
    prior = verified_manifest(root, manifest, components)
    base = prior["source_commit"]
    if subprocess.run(["git", "merge-base", "--is-ancestor", base, candidate], cwd=root).returncode:
        raise PreviewError(f"the manifest's source commit {base} is not an ancestor of the candidate{shallow(root)}")
    paths = changed_paths(root, base, candidate)
    generated = generated_document(root, base, candidate, paths, export or exporter_check)
    generated_unchanged = generated["unchanged"]
    candidate_recipe = blob(root, candidate, RECIPE)
    if candidate_recipe is None:
        raise PreviewError(f"the candidate has no {RECIPE}")
    try:
        selected = select(root, list(paths), generated_unchanged=generated_unchanged, base=base)
    except (ValueError, OSError, subprocess.CalledProcessError) as error:
        raise PreviewError(f"selection failed: {error}") from error
    selection = verified_selection(selected, components)
    if target == "today":
        affected = selection["artifacts"]
    else:
        simulated = selection.get("manifest_simulation")
        if not isinstance(simulated, dict) or not isinstance(simulated.get("artifacts"), dict):
            raise PreviewError("selection: no manifest simulation for the phase 7 target")
        affected = verified_selection(
            {"checks": [], "artifacts": simulated["artifacts"],
             "uncertainties": simulated.get("uncertainties", [])}, components)["artifacts"]
    previous_recipe = blob(root, prior["recipe"]["revision"], RECIPE)
    recipe_changed = sha256(candidate_recipe) != prior["recipe"]["sha256"]
    recipe = ({"revision": candidate, "path": RECIPE, "sha256": sha256(candidate_recipe)}
              if recipe_changed else dict(prior["recipe"]))
    changes = recipe_changes(previous_recipe, candidate_recipe) if recipe_changed else []
    every, mapped = package_roles(root, candidate)
    roles_of = mapped | {"*": every}
    nodes = read_json(nodes_path, "nodes")[0] if nodes_path else None
    result = {
        "schema": PREVIEW_SCHEMA,
        "dry_run": True,
        "target": target,
        "candidate": candidate,
        "base": base,
        "previous_manifest_sha256": manifest_digest,
        "paths": paths,
        "generated": generated,
        "selection": selection,
        "recipe": {"changed": recipe_changed, "previous": prior["recipe"], "proposed": recipe,
                   "packages": changes},
        "nodes": node_report(changes, roles_of, nodes),
    }
    if not affected and not recipe_changed:
        return result | {"release": None, "reason": "no recipe change and no shipped change"}
    if not (isinstance(version, str) and FICTIONAL.fullmatch(version)):
        raise PreviewError(f"version {version!r} is not a fictional 0.0.0-<label>.<n>")
    used = {prior["version"], *(entry["version"] for entry in prior["artifacts"].values())}
    if version in used:
        raise PreviewError(f"version {version} was already used by the previous release")
    proposed = proposed_manifest(prior, affected, candidate, version, recipe)
    checks = required_checks(selection) + recipe_checks(changes, roles_of)
    rows = [{
        "artifact": name,
        "platform": entry["platform"],
        "previous": prior["artifacts"][name]["version"],
        "proposed": entry["version"],
        "action": "rebuild" if name in affected else "reuse",
        "reasons": affected.get(name, []),
    } for name, entry in proposed["artifacts"].items()]
    return result | {"release": {
        "kind": "artifacts" if affected else "recipe-only",
        "previous": prior,
        "proposed": proposed,
        "versions": rows,
        "required": checks,
    }}


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--manifest", type=Path, help="the previous successful release manifest")
    parser.add_argument("--evidence", type=Path, help="compatibility evidence for the proposed release")
    parser.add_argument("--version", default="", help="the shared fictional version, 0.0.0-<label>.<n>")
    parser.add_argument("--candidate", default="HEAD", help="the candidate commit (the clean checkout's HEAD)")
    parser.add_argument("--target", choices=TARGETS, default="today",
                        help="today's compiled inputs, or the simulated phase 7 recipe-as-input target")
    parser.add_argument("--nodes", type=Path, help="synthetic nodes to place a recipe pin change on")
    parser.add_argument("--cargo", default="cargo", help="cargo for the exporter check (e.g. dev/cargo.sh)")
    args = parser.parse_args(argv)
    try:
        root = Path(git(Path.cwd(), "rev-parse", "--show-toplevel").decode().strip())
        result = preview(root, args.manifest, args.evidence, args.version, args.candidate,
                         target=args.target, nodes_path=args.nodes,
                         export=lambda root: exporter_check(root, args.cargo))
    except PreviewError as error:
        print(f"release preview refused: {error}", file=sys.stderr)
        return 1
    sys.stdout.buffer.write(canonical(result))
    return 0


if __name__ == "__main__":
    sys.exit(main())
