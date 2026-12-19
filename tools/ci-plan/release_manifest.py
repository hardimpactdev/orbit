"""Release manifests: the shared rules of `orbit-release-manifest/1` and the production candidate CI emits.

    python3 tools/ci-plan/release_manifest.py candidate --version <x.y.z> --builds <builds.json> \\
        --evidence <evidence.json> --run-id <id> --run-attempt <n> --repository <owner/name> \\
        --workflow <path> (--promoted <manifest.json> --promoted-sha256 <hex> | --bootstrap) \\
        [--cargo dev/cargo.sh] [--candidate <commit>] [--out <candidate.json>]

`release_preview.py` (the dry run) and the production candidate share one set of rules, defined here: the
diff from the trusted baseline's source commit, the recipe binding, complete per-platform artifact
entries with immutable references, carry-forward of every unaffected entry byte for byte, and
compatibility evidence that binds the exact recipe and every digest. The preview adds its own simulation
safeguards (fictional versions, synthetic digests); the candidate requires real versions and digests.

The trusted baseline of a candidate is the manifest of the last successful Hub promotion, never the
previous push's `before` commit: a push whose CI failed, or whose candidate the Hub never promoted, is
still in the diff, so none of its changes is dropped. CI emits a *candidate* only; only a successful Hub
promotion advances the baseline, and nothing here writes one. The Hub stores a promoted candidate's bytes
unchanged, so the promotion digest is the SHA-256 of exactly those bytes; CI passes it with
`--promoted-sha256` and the file must match it.

A candidate:

- binds its source commit and tree, the promotion digest, version and source commit of its predecessor,
  the recipe, the CI run and attempt that built it, and the digest of its compatibility evidence;
- lists every artifact of every platform. A selected artifact must have been built by this run's attempt
  at this commit, with the release version and a real digest; every other artifact is the promoted entry,
  byte for byte, including the build provenance of the release it last changed in;
- refuses a selected artifact that was not built, an unselected one that was (carry-forward is never a
  rebuild), builds or evidence from another run or attempt, a predecessor that is not an ancestor or does
  not match its promotion digest, and evidence that does not cover every artifact and required check.

First release (bootstrap): with no promoted release there is nothing to diff from or carry forward.
`--bootstrap` must then be explicit; every artifact is selected and must be built, the candidate records
`"bootstrap": true` and `"previous": null`, and the required checks are the recipe's baseline proofs on
every node role. The Hub (7B-3) accepts a bootstrap candidate only while it holds no promoted release, and
CI refuses `--bootstrap` when a promoted manifest is given.

No recipe change and no shipped change emits no candidate. Exit status: 0 with a summary on stdout (and
the candidate in `--out` when there is one), 1 with the refusal on stderr.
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
BUILDS_SCHEMA = "orbit-release-builds/1"
SUMMARY_SCHEMA = "orbit-release-candidate-summary/1"
# The generated document the Hub serves, and the exporter inputs it is generated from
# (surfaces.DOCUMENT_SOURCES). The exporter runs in the contracts workspace.
DOCUMENT = "docs/openapi.json"
EXPORTER_INPUTS = surfaces.DOCUMENT_SOURCES
EXPORTER = ("run", "--locked", "-q", "-p", "orbit-gateway-openapi", "--")
SHA = re.compile(r"[0-9a-f]{64}")
COMMIT = re.compile(r"[0-9a-f]{40}")
TARGETS = ("today", "phase7-simulated")

# Production versions are real SemVer releases. 0.0.0 is reserved for previews and fixtures, so a
# simulated manifest can never pass as a production one, and the reverse.
RELEASE = re.compile(r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-[0-9A-Za-z]+(\.[0-9A-Za-z]+)*)?")
# Reference namespaces that only previews and fixtures use.
SIMULATED_REFS = ("preview:", "fixture:")
IMMUTABLE_REF = re.compile(r"\S+@sha256:[0-9a-f]{64}")
ENTRY = ("component", "platform", "version", "ref", "sha256")
BUILD = ("source_commit", "run_id", "run_attempt")
PROVENANCE = ("repository", "workflow", "run_id", "run_attempt")
CANDIDATE_KEYS = {"schema", "outcome", "version", "source_commit", "source_tree", "bootstrap", "previous",
                  "recipe", "artifacts", "provenance", "evidence_sha256"}


class ManifestError(Exception):
    """A missing, uncertain or mismatched input. The manifest is refused rather than guessed."""


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def canonical(value) -> bytes:
    return (json.dumps(value, sort_keys=True, indent=2, ensure_ascii=False) + "\n").encode()


# Git: every identity is a full commit id and every byte comes from an object.

def git(root: Path, *args: str) -> bytes:
    result = subprocess.run(["git", *args], cwd=root, capture_output=True)
    if result.returncode:
        raise ManifestError(f"git {' '.join(args)}: {result.stderr.decode().strip()}")
    return result.stdout


def commit(root: Path, name: str) -> str:
    result = subprocess.run(["git", "rev-parse", "--verify", "--quiet", f"{name}^{{commit}}"],
                            cwd=root, capture_output=True)
    if result.returncode:
        raise ManifestError(f"{name!r} is not a commit in this repository")
    return result.stdout.decode().strip()


def tree(root: Path, revision: str) -> str:
    return git(root, "rev-parse", "--verify", f"{revision}^{{tree}}").decode().strip()


def shallow(root: Path) -> str:
    """A hint for a shallow clone, where an older commit is missing rather than unknown."""
    result = subprocess.run(["git", "rev-parse", "--is-shallow-repository"], cwd=root, capture_output=True)
    return (" (this clone is shallow: fetch the previous release's source commit and its history, "
            "for example with fetch-depth: 0)") if result.stdout.strip() == b"true" else ""


def is_commit(root: Path, revision: str) -> bool:
    try:
        return commit(root, revision) == revision
    except ManifestError:
        return False


def is_ancestor(root: Path, older: str, newer: str) -> bool:
    return subprocess.run(["git", "merge-base", "--is-ancestor", older, newer], cwd=root,
                          capture_output=True).returncode == 0


def blob(root: Path, revision: str, path: str) -> bytes | None:
    result = subprocess.run(["git", "cat-file", "blob", f"{revision}:{path}"], cwd=root, capture_output=True)
    return result.stdout if result.returncode == 0 else None


def changed_paths(root: Path, base: str, candidate: str) -> list[str]:
    names = git(root, "diff", "--no-renames", "--name-only", "-z", base, candidate, "--")
    return sorted(set(names.decode().split("\0")) - {""})


def require_clean_checkout(root: Path, candidate: str) -> None:
    """Selection reads the checkout's files, so they must be exactly the candidate's."""
    if commit(root, "HEAD") != candidate:
        raise ManifestError(f"the checkout is not at the candidate {candidate}")
    if git(root, "status", "--porcelain", "--untracked-files=all"):
        raise ManifestError("the checkout has uncommitted or untracked files")


# Inputs.

def read_json(path: Path | None, what: str) -> tuple[dict, str]:
    if path is None:
        raise ManifestError(f"missing {what}")
    try:
        data = Path(path).read_bytes()
        value = json.loads(data)
    except (OSError, ValueError) as error:
        raise ManifestError(f"{what} {path}: {error}") from error
    if not isinstance(value, dict):
        raise ManifestError(f"{what} {path}: expected a JSON object")
    return value, sha256(data)


def verified_recipe(root: Path, reference, what: str) -> dict:
    """A recipe reference whose revision is a commit in this repository and whose blob has that digest."""
    if not isinstance(reference, dict) or set(reference) != {"revision", "path", "sha256"}:
        raise ManifestError(f"{what}: recipe must be exactly revision, path and sha256")
    revision, path, digest = reference["revision"], reference["path"], reference["sha256"]
    if path != RECIPE:
        raise ManifestError(f"{what}: recipe path {path!r} is not {RECIPE}")
    if not (isinstance(revision, str) and COMMIT.fullmatch(revision)) or not is_commit(root, revision):
        raise ManifestError(f"{what}: recipe revision {revision!r} is not a full commit id here{shallow(root)}")
    data = blob(root, revision, RECIPE)
    if data is None:
        raise ManifestError(f"{what}: {RECIPE} does not exist at {revision}")
    if not (isinstance(digest, str) and SHA.fullmatch(digest)) or sha256(data) != digest:
        raise ManifestError(f"{what}: recipe bytes at {revision} do not have SHA-256 {digest}")
    return dict(reference)


def verified_source(root: Path, manifest: dict, what: str = "manifest") -> str:
    """The manifest's source commit, a full commit id here, whose recipe is the one the manifest binds."""
    source = manifest.get("source_commit")
    if not (isinstance(source, str) and COMMIT.fullmatch(source)) or not is_commit(root, source):
        raise ManifestError(f"{what}: source commit {source!r} is not a full commit id here{shallow(root)}")
    recipe = verified_recipe(root, manifest.get("recipe"), what)
    shipped = blob(root, source, RECIPE)
    if shipped is None or sha256(shipped) != recipe["sha256"] or not is_ancestor(root, recipe["revision"], source):
        raise ManifestError(f"{what}: its recipe reference is not the recipe at its source commit")
    return source


def verify_entries(artifacts, components: dict, what: str, *, keys=ENTRY, version=None, ref=None) -> None:
    """Every artifact of every platform, each exactly `keys`, with an immutable reference to its digest.

    `version(value) -> str | None` and `ref(value) -> str | None` return a refusal for a version or
    reference the caller's policy does not accept."""
    if not isinstance(artifacts, dict) or set(artifacts) != set(components):
        missing = sorted(set(components) - set(artifacts or {}))
        extra = sorted(set(artifacts or {}) - set(components))
        raise ManifestError(f"{what}: incomplete artifacts (missing {missing}, unknown {extra})")
    for name, entry in artifacts.items():
        expected = components[name]
        if not isinstance(entry, dict) or set(entry) != set(keys):
            raise ManifestError(f"{what}: {name} must be exactly {', '.join(keys)}")
        if (entry["component"], entry["platform"]) != (expected["component"], expected["platform"]):
            raise ManifestError(f"{what}: {name} is not {expected['component']} on {expected['platform']}")
        refusal = version(entry["version"]) if version else None
        if refusal:
            raise ManifestError(f"{what}: {name} version {entry['version']!r} {refusal}")
        if not (isinstance(entry["sha256"], str) and SHA.fullmatch(entry["sha256"])):
            raise ManifestError(f"{what}: {name} has no SHA-256")
        if not (isinstance(entry["ref"], str) and entry["ref"].endswith("@sha256:" + entry["sha256"])):
            raise ManifestError(f"{what}: {name} ref is not immutable (…@sha256:<its digest>)")
        refusal = ref(entry["ref"]) if ref else None
        if refusal:
            raise ManifestError(f"{what}: {name} ref {entry['ref']!r} {refusal}")


def carry_forward(prior: dict, rebuilt: dict) -> dict:
    """Every artifact of `prior`: a rebuilt one takes its new entry, every other is the prior entry byte for
    byte (same version, reference, digest and provenance: the release it last changed in)."""
    unknown = sorted(set(rebuilt) - set(prior))
    if unknown:
        raise ManifestError(f"rebuilt artifacts {unknown} are not in the previous manifest")
    return {name: dict(rebuilt[name]) if name in rebuilt else json.loads(json.dumps(entry))
            for name, entry in sorted(prior.items())}


def verified_selection(selection, components: dict) -> dict:
    if not isinstance(selection, dict) or not {"checks", "artifacts", "uncertainties"} <= set(selection):
        raise ManifestError("selection: expected checks, artifacts and uncertainties")
    if selection["uncertainties"]:
        raise ManifestError(f"selection is uncertain: {selection['uncertainties']}")
    artifacts = selection["artifacts"]
    if not isinstance(artifacts, dict):
        raise ManifestError("selection: artifacts must map artifact IDs to reasons")
    for name, reasons in artifacts.items():
        if name not in components:
            raise ManifestError(f"selection: unknown artifact {name!r}")
        if not reasons or not isinstance(reasons, list):
            raise ManifestError(f"selection: {name} is affected without a reason")
    if not isinstance(selection["checks"], list):
        raise ManifestError("selection: checks must be a list")
    return selection


def required_checks(selection: dict) -> list[dict]:
    """Each check the selection requires, as {name, platforms, roles}."""
    checks = []
    for item in selection["checks"]:
        if isinstance(item, str):
            item = {"name": item}
        if not isinstance(item, dict) or not isinstance(item.get("name"), str):
            raise ManifestError(f"selection: unreadable check {item!r}")
        platforms = item.get("platforms", [item["platform"]] if "platform" in item else [])
        checks.append({"name": item["name"], "platforms": sorted(platforms),
                       "roles": sorted(item.get("roles", []))})
    return checks


def verify_evidence(root: Path, evidence: dict, proposed: dict, checks: list[dict]) -> None:
    """Passing compatibility evidence for exactly this recipe and every proposed artifact."""
    if evidence.get("schema") != EVIDENCE_SCHEMA:
        raise ManifestError(f"evidence: schema is not {EVIDENCE_SCHEMA}")
    if evidence.get("result") != "pass":
        raise ManifestError(f"evidence: result is {evidence.get('result')!r}, not pass")
    recipe = verified_recipe(root, evidence.get("recipe"), "evidence")
    if recipe != proposed["recipe"]:
        raise ManifestError("evidence: tested a different recipe than the proposed release binds")
    tested = evidence.get("artifacts")
    artifacts = proposed["artifacts"]
    if not isinstance(tested, dict) or set(tested) != set(artifacts):
        missing = sorted(set(artifacts) - set(tested or {}))
        raise ManifestError(f"evidence: does not cover every proposed artifact (missing {missing})")
    for name, entry in artifacts.items():
        seen = tested[name]
        if not isinstance(seen, dict) or seen.get("sha256") != entry["sha256"]:
            raise ManifestError(f"evidence: {name} was tested with a different digest")
        if seen.get("platform") != entry["platform"]:
            raise ManifestError(f"evidence: {name} was tested on {seen.get('platform')!r}, "
                                f"not {entry['platform']}")
    ran = evidence.get("checks")
    if not isinstance(ran, list) or not ran:
        raise ManifestError("evidence: no compatibility checks ran; digests alone are not evidence")
    exercised = set()
    for check in ran:
        if not (isinstance(check, dict) and isinstance(check.get("name"), str)
                and isinstance(check.get("artifacts", []), list) and isinstance(check.get("roles", []), list)):
            raise ManifestError(f"evidence: unreadable check {check!r}")
        if check.get("result") != "pass":
            raise ManifestError(f"evidence: check {check['name']} is {check.get('result')!r}")
        platform = check.get("platform")
        for name in check.get("artifacts", []):
            if name not in artifacts:
                raise ManifestError(f"evidence: check {check['name']} names unknown artifact {name!r}")
            if artifacts[name]["platform"] != platform:
                raise ManifestError(f"evidence: check {check['name']} ran {name} on {platform!r}")
            exercised.add(name)
    unexercised = sorted(set(artifacts) - exercised)
    if unexercised:
        raise ManifestError(f"evidence: no passing check exercised {unexercised}")
    for need in checks:
        matching = [c for c in ran if c["name"] == need["name"]]
        if not matching:
            raise ManifestError(f"evidence: required check {need['name']} did not run")
        platforms = {c.get("platform") for c in matching}
        roles = {role for c in matching for role in c.get("roles", [])}
        if not set(need["platforms"]) <= platforms:
            missing = sorted(set(need["platforms"]) - platforms)
            raise ManifestError(f"evidence: {need['name']} did not run on {missing}")
        if not set(need["roles"]) <= roles:
            missing = sorted(set(need["roles"]) - roles)
            raise ManifestError(f"evidence: {need['name']} did not cover roles {missing}")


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


# The recipe's packages, the roles that install them, and the checks a pin change needs.

def recipe_packages(data: bytes) -> dict[str, str]:
    """Each package's block, comments dropped, from the recipe's fixed `packages:` layout."""
    lines = data.decode().splitlines()
    blocks: dict[str, list[str]] = {}
    name = None
    if not lines or lines[0] != "packages:":
        raise ManifestError(f"{RECIPE}: expected a top-level packages: map")
    for line in lines[1:]:
        if not line.strip() or line.strip().startswith("#"):
            continue
        header = re.fullmatch(r"  ([a-z0-9][a-z0-9-]*):", line)
        if header:
            if header[1] in blocks:
                raise ManifestError(f"{RECIPE}: package {header[1]} appears twice")
            name = header[1]
            blocks[name] = []
        elif name and line.startswith("    "):
            blocks[name].append(line)
        else:
            raise ManifestError(f"{RECIPE}: unexpected line {line!r}")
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
            raise ManifestError(f"{RECIPE}: package {name} names no proofs")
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
        raise ManifestError(f"cannot read node roles from {ROLES_SOURCE} and {PARTS_SOURCE}")
    every = sorted(re.findall(r'"([a-z-]+)"', roles[1]))
    by_part: dict[str, set[str]] = {}
    for role, used in re.findall(r'"([a-z-]+)" => &\[([^\]]*)\]', parts[1]):
        for part in re.findall(r"Part::(\w+)", used):
            by_part.setdefault(part, set()).add(role)
    mapped = {}
    for package, names in PACKAGE_PARTS.items():
        reached = sorted(set().union(*(by_part.get(part, set()) for part in names)))
        if not reached:
            raise ManifestError(f"no role installs {package} through {names}; update PACKAGE_PARTS")
        mapped[package] = reached
    return every, mapped


def recipe_checks(changes: list[dict], roles_of: dict[str, list[str]]) -> list[dict]:
    """The recipe proofs a pin change needs, on the node platform, over the roles that install it."""
    needs: dict[str, set[str]] = {}
    for change in changes:
        reach = set(roles_of.get(change["package"], roles_of["*"]))
        for proof in (*BASELINE_PROOFS, *change["proofs"]):
            needs.setdefault(proof, set()).update(reach)
    return [{"name": proof, "platforms": [NODE_PLATFORM], "roles": sorted(roles)}
            for proof, roles in sorted(needs.items())]


# The release plan: what changed since the baseline, what it affects and what it must prove.

def default_selector(select, components):
    if select is None or components is None:
        import release_selection  # the selector; tests may inject a stand-in

        select = select or release_selection.select
        components = components or release_selection.COMPONENTS
    return select, components


def plan_release(root: Path, candidate: str, prior: dict, components: dict, select, export,
                 target: str = "today") -> dict:
    """The diff from the baseline's source commit to the candidate, its selection, the affected artifacts,
    the recipe reference the release binds and the checks it must pass. `prior` is a verified manifest."""
    base = prior["source_commit"]
    if not is_ancestor(root, base, candidate):
        raise ManifestError(f"the manifest's source commit {base} is not an ancestor of the candidate"
                            f"{shallow(root)}")
    paths = changed_paths(root, base, candidate)
    generated = generated_document(root, base, candidate, paths, export)
    candidate_recipe = blob(root, candidate, RECIPE)
    if candidate_recipe is None:
        raise ManifestError(f"the candidate has no {RECIPE}")
    try:
        selected = select(root, list(paths), generated_unchanged=generated["unchanged"], base=base)
    except (ValueError, OSError, subprocess.CalledProcessError) as error:
        raise ManifestError(f"selection failed: {error}") from error
    selection = verified_selection(selected, components)
    if target == "today":
        affected = selection["artifacts"]
    else:
        simulated = selection.get("manifest_simulation")
        if not isinstance(simulated, dict) or not isinstance(simulated.get("artifacts"), dict):
            raise ManifestError("selection: no manifest simulation for the phase 7 target")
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
    return {"base": base, "paths": paths, "generated": generated, "selection": selection,
            "affected": affected, "recipe_changed": recipe_changed, "recipe": recipe, "changes": changes,
            "roles_of": roles_of,
            "required": required_checks(selection) + recipe_checks(changes, roles_of)}


# The production candidate.

def release_version(value) -> str | None:
    """None for a real release version; otherwise why it is not one."""
    if not (isinstance(value, str) and RELEASE.fullmatch(value)):
        return "is not a release version (MAJOR.MINOR.PATCH[-pre])"
    if value.split("-")[0] == "0.0.0":
        return "is a preview or fixture version (0.0.0-*), not a release"
    return None


def production_ref(value: str) -> str | None:
    if value.startswith(SIMULATED_REFS):
        return "is a preview or fixture reference"
    if not IMMUTABLE_REF.fullmatch(value):
        return "is not an immutable reference"
    return None


def verify_run(run, what: str) -> dict:
    """A CI run: the repository, the workflow file, and the positive run id and attempt."""
    if not isinstance(run, dict) or set(run) != set(PROVENANCE):
        raise ManifestError(f"{what}: run must be exactly {', '.join(PROVENANCE)}")
    for key in ("repository", "workflow"):
        if not (isinstance(run[key], str) and run[key] and not re.search(r"\s", run[key])):
            raise ManifestError(f"{what}: run {key} {run[key]!r} is not a name")
    for key in ("run_id", "run_attempt"):
        if not (type(run[key]) is int and run[key] >= 1):
            raise ManifestError(f"{what}: run {key} {run[key]!r} is not a positive integer")
    return dict(run)


def verify_build(build, what: str) -> None:
    if not isinstance(build, dict) or set(build) != set(BUILD):
        raise ManifestError(f"{what}: build must be exactly {', '.join(BUILD)}")
    if not (isinstance(build["source_commit"], str) and COMMIT.fullmatch(build["source_commit"])):
        raise ManifestError(f"{what}: build source commit {build['source_commit']!r} is not a full commit id")
    for key in ("run_id", "run_attempt"):
        if not (type(build[key]) is int and build[key] >= 1):
            raise ManifestError(f"{what}: build {key} {build[key]!r} is not a positive integer")


def verified_promoted(root: Path, manifest: dict, digest: str, expected: str | None, components: dict) -> dict:
    """The last promoted candidate: its bytes are the ones the Hub promoted, and it is a complete
    production manifest whose source commit and tree are this repository's."""
    if not (isinstance(expected, str) and SHA.fullmatch(expected)):
        raise ManifestError("promoted manifest: no promotion digest (--promoted-sha256) to verify it against")
    if digest != expected:
        raise ManifestError(f"promoted manifest: its bytes have SHA-256 {digest}, not the promotion digest "
                            f"{expected}")
    if manifest.get("schema") != MANIFEST_SCHEMA:
        raise ManifestError(f"promoted manifest: schema is not {MANIFEST_SCHEMA}")
    if manifest.get("outcome") != "candidate" or set(manifest) != CANDIDATE_KEYS:
        raise ManifestError("promoted manifest: not a production candidate manifest (a preview, fixture or "
                            "failed attempt is never a baseline)")
    refusal = release_version(manifest["version"])
    if refusal:
        raise ManifestError(f"promoted manifest: version {manifest['version']!r} {refusal}")
    source = verified_source(root, manifest, "promoted manifest")
    if manifest["source_tree"] != tree(root, source):
        raise ManifestError(f"promoted manifest: source tree {manifest['source_tree']!r} is not the tree of "
                            f"{source}")
    verify_run(manifest["provenance"], "promoted manifest")
    if manifest["bootstrap"] is not (manifest["previous"] is None):
        raise ManifestError("promoted manifest: bootstrap and previous disagree")
    previous = manifest["previous"]
    if previous is not None and not (
            isinstance(previous, dict) and set(previous) == {"manifest_sha256", "version", "source_commit"}
            and isinstance(previous["manifest_sha256"], str) and SHA.fullmatch(previous["manifest_sha256"])
            and release_version(previous["version"]) is None and isinstance(previous["source_commit"], str)
            and COMMIT.fullmatch(previous["source_commit"]) and is_commit(root, previous["source_commit"])
            and is_ancestor(root, previous["source_commit"], source)):
        raise ManifestError("promoted manifest: previous must be the promotion digest, version and source "
                            "commit of an ancestor release")
    verify_entries(manifest["artifacts"], components, "promoted manifest", keys=(*ENTRY, "build"),
                   version=release_version, ref=production_ref)
    for name, entry in manifest["artifacts"].items():
        verify_build(entry["build"], f"promoted manifest: {name}")
        if not is_ancestor(root, entry["build"]["source_commit"], source):
            raise ManifestError(f"promoted manifest: {name} was built at "
                                f"{entry['build']['source_commit']}, not an ancestor of its source commit")
    return manifest


def verified_builds(builds: dict, candidate: str, run: dict, affected: dict, version: str,
                    components: dict) -> dict:
    """The selected artifacts this run's attempt built at the candidate, exactly, as manifest entries."""
    if builds.get("schema") != BUILDS_SCHEMA:
        raise ManifestError(f"builds: schema is not {BUILDS_SCHEMA}")
    if builds.get("source_commit") != candidate:
        raise ManifestError(f"builds: built {builds.get('source_commit')!r}, not the candidate {candidate}")
    if verify_run(builds.get("run"), "builds") != run:
        raise ManifestError("builds: from another run or attempt than the one emitting the candidate "
                            "(mixed run attempts)")
    built = builds.get("artifacts")
    if not isinstance(built, dict):
        raise ManifestError("builds: artifacts must map artifact IDs to builds")
    missing = sorted(set(affected) - set(built))
    if missing:
        raise ManifestError(f"builds: selected artifacts {missing} were not built by this run's attempt")
    unselected = sorted(set(built) - set(affected))
    if unselected:
        raise ManifestError(f"builds: {unselected} were built but not selected; an unaffected artifact is "
                            "carried forward from the promoted release, never rebuilt")
    entries = {}
    for name, record in sorted(built.items()):
        keys = {"version", "ref", "sha256", "source_commit", "run_id", "run_attempt"}
        if not isinstance(record, dict) or set(record) != keys:
            raise ManifestError(f"builds: {name} must be exactly {', '.join(sorted(keys))}")
        if record["source_commit"] != candidate:
            raise ManifestError(f"builds: {name} was built at {record['source_commit']!r}, not the candidate")
        if (record["run_id"], record["run_attempt"]) != (run["run_id"], run["run_attempt"]):
            raise ManifestError(f"builds: {name} comes from run {record['run_id']} attempt "
                                f"{record['run_attempt']}, not run {run['run_id']} attempt "
                                f"{run['run_attempt']} (mixed run attempts)")
        if record["version"] != version:
            raise ManifestError(f"builds: {name} was built as {record['version']!r}, not {version}")
        entries[name] = {**components[name], "version": version, "ref": record["ref"],
                         "sha256": record["sha256"],
                         "build": {key: record[key] for key in BUILD}}
    verify_entries(entries, {name: components[name] for name in entries}, "builds",
                   keys=(*ENTRY, "build"), version=release_version, ref=production_ref)
    return entries


def bootstrap_plan(root: Path, candidate: str, components: dict) -> dict:
    """The first release: every artifact is built, the recipe binds the candidate, and the recipe's
    baseline proofs must run on every node role."""
    data = blob(root, candidate, RECIPE)
    if data is None:
        raise ManifestError(f"the candidate has no {RECIPE}")
    recipe_packages(data)  # the recipe must be readable
    every, _ = package_roles(root, candidate)
    reason = ["bootstrap: no promoted release to carry forward"]
    return {"base": None, "paths": [], "generated": None,
            "selection": {"checks": [], "artifacts": {}, "uncertainties": []},
            "affected": {name: list(reason) for name in sorted(components)}, "recipe_changed": True,
            "recipe": {"revision": candidate, "path": RECIPE, "sha256": sha256(data)}, "changes": [],
            "required": [{"name": proof, "platforms": [NODE_PLATFORM], "roles": every}
                         for proof in BASELINE_PROOFS]}


def candidate(root: Path, *, version: str, builds_path: Path | None, evidence_path: Path | None, run: dict,
              promoted_path: Path | None = None, promoted_sha256: str | None = None, bootstrap: bool = False,
              candidate_commit: str = "HEAD", select=None, components=None, export=None) -> dict:
    """The production candidate manifest and how it was derived, as a JSON-safe dict:
    `{"manifest": <candidate or None>, "summary": {...}}`. Identical inputs give identical bytes."""
    select, components = default_selector(select, components)
    root = Path(root).resolve()
    run = verify_run(run, "run")
    head = commit(root, candidate_commit)
    require_clean_checkout(root, head)
    if bootstrap and promoted_path is not None:
        raise ManifestError("--bootstrap is only for the first release; a promoted manifest was given")
    if not bootstrap and promoted_path is None:
        raise ManifestError("missing promoted manifest (pass --bootstrap only for the first release)")
    if bootstrap:
        prior, digest = None, None
        plan = bootstrap_plan(root, head, components)
    else:
        manifest, digest = read_json(promoted_path, "promoted manifest")
        prior = verified_promoted(root, manifest, digest, promoted_sha256, components)
        plan = plan_release(root, head, prior, components, select, export or exporter_check)
    affected = plan["affected"]
    summary = {"schema": SUMMARY_SCHEMA, "candidate": head, "base": plan["base"], "bootstrap": bootstrap,
               "previous_manifest_sha256": digest, "paths": plan["paths"], "generated": plan["generated"],
               "selection": plan["selection"], "recipe_changed": plan["recipe_changed"],
               "recipe_packages": plan["changes"], "required": plan["required"],
               "rebuild": sorted(affected), "carry": sorted(set(components) - set(affected))}
    if not affected and not plan["recipe_changed"]:
        return {"manifest": None,
                "summary": summary | {"kind": "none", "reason": "no recipe change and no shipped change"}}
    refusal = release_version(version)
    if refusal:
        raise ManifestError(f"version {version!r} {refusal}")
    if prior is not None:
        used = {prior["version"], *(entry["version"] for entry in prior["artifacts"].values())}
        if version in used:
            raise ManifestError(f"version {version} was already used by the promoted release")
    builds, _ = read_json(builds_path, "builds")
    rebuilt = verified_builds(builds, head, run, affected, version, components)
    artifacts = carry_forward(prior["artifacts"], rebuilt) if prior else rebuilt
    proposed = {"recipe": plan["recipe"], "artifacts": artifacts}
    evidence, evidence_digest = read_json(evidence_path, "compatibility evidence")
    if evidence.get("source_commit") != head:
        raise ManifestError(f"evidence: tested {evidence.get('source_commit')!r}, not the candidate {head}")
    if evidence.get("run") != run:
        raise ManifestError("evidence: from another run or attempt than the builds (mixed run attempts)")
    verify_evidence(root, evidence, proposed, plan["required"])
    manifest = {
        "schema": MANIFEST_SCHEMA,
        "outcome": "candidate",
        "version": version,
        "source_commit": head,
        "source_tree": tree(root, head),
        "bootstrap": bootstrap,
        "previous": None if prior is None else {
            "manifest_sha256": digest, "version": prior["version"], "source_commit": prior["source_commit"]},
        "recipe": plan["recipe"],
        "artifacts": artifacts,
        "provenance": run,
        "evidence_sha256": evidence_digest,
    }
    kind = "bootstrap" if bootstrap else "artifacts" if affected else "recipe-only"
    return {"manifest": manifest, "summary": summary | {"kind": kind, "version": version,
                                                         "manifest_sha256": sha256(canonical(manifest))}}


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    commands = parser.add_subparsers(dest="command", required=True)
    emit = commands.add_parser("candidate", help="emit the production candidate manifest")
    emit.add_argument("--version", default="", help="the release version, MAJOR.MINOR.PATCH[-pre]")
    emit.add_argument("--builds", type=Path, help=f"{BUILDS_SCHEMA}: what this run's attempt built")
    emit.add_argument("--evidence", type=Path, help=f"{EVIDENCE_SCHEMA} for the candidate")
    emit.add_argument("--promoted", type=Path, help="the manifest of the last successful Hub promotion")
    emit.add_argument("--promoted-sha256", help="the promotion digest the promoted manifest must match")
    emit.add_argument("--bootstrap", action="store_true", help="the first release: no promoted manifest yet")
    emit.add_argument("--repository", default="", help="owner/name of the repository CI runs in")
    emit.add_argument("--workflow", default="", help="the workflow file that builds the candidate")
    emit.add_argument("--run-id", type=int, default=0, help="the CI run id")
    emit.add_argument("--run-attempt", type=int, default=0, help="the CI run attempt")
    emit.add_argument("--candidate", default="HEAD", help="the candidate commit (the clean checkout's HEAD)")
    emit.add_argument("--cargo", default="cargo", help="cargo for the exporter check (e.g. dev/cargo.sh)")
    emit.add_argument("--out", type=Path, help="where to write the candidate manifest, when there is one")
    args = parser.parse_args(argv)
    run = {"repository": args.repository, "workflow": args.workflow, "run_id": args.run_id,
           "run_attempt": args.run_attempt}
    try:
        root = Path(git(Path.cwd(), "rev-parse", "--show-toplevel").decode().strip())
        result = candidate(root, version=args.version, builds_path=args.builds, evidence_path=args.evidence,
                           run=run, promoted_path=args.promoted, promoted_sha256=args.promoted_sha256,
                           bootstrap=args.bootstrap, candidate_commit=args.candidate,
                           export=lambda root: exporter_check(root, args.cargo))
    except ManifestError as error:
        print(f"release candidate refused: {error}", file=sys.stderr)
        return 1
    if result["manifest"] is not None and args.out:
        args.out.write_bytes(canonical(result["manifest"]))
    sys.stdout.buffer.write(canonical(result["summary"]))
    return 0


if __name__ == "__main__":
    sys.exit(main())
