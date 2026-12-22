"""Release manifests: the shared rules of `orbit-release-manifest/1` and the production candidate CI emits.

    python3 tools/ci-plan/release_manifest.py candidate --version <x.y.z> --builds <builds.json> \\
        --evidence <evidence.json> --run-id <id> --run-attempt <n> --repository <owner/name> \\
        --workflow <path> (--promoted <manifest.json> --promoted-sha256 <hex> | --bootstrap) \\
        [--cargo dev/cargo.sh] [--candidate <commit>] [--out <candidate.json>]
    python3 tools/ci-plan/release_manifest.py prepare --promoted <manifest.json> --promoted-sha256 <hex> \\
        --assets <dir> [--signing-inputs <inputs.json>] [--version <x.y.z>] --run-id <id> --run-attempt <n> \\
        --repository <owner/name> --workflow <path> --out-dir <dir>

`prepare` is what ci.yml's Release candidate job runs after Required checks: it plans from the promoted
baseline, collects this attempt's verified producers into `orbit-release-builds/1` (Linux builds-main
assets with matching checksums, and unsigned Apple signing inputs whose references say so, never signed
distributables), refuses an incomplete candidate, and writes builds.json, draft.json (what compatibility
evidence must cover) and summary.json. `candidate` then emits the manifest once that evidence exists.

`release_preview.py` (the dry run) and the production candidate share one set of rules, defined here: the
diff from the trusted baseline's source commit, the recipe binding, complete per-platform artifact
entries with immutable references, carry-forward of every unaffected build, and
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
- lists every artifact of every platform. A selected artifact must have been built at this commit, with
  the release version and a real digest, by this run's attempt or (EXTERNAL_PRODUCERS: the Linux Station)
  by its own workflow's recorded run and attempt; every other artifact preserves the promoted entry
  except for the verified component rename, including its original build provenance;
- lists under `pending` each selected artifact PENDING_POLICY lets CI defer (the iPhone app, which has no
  CI producer, and an unpinned Commander bootstrap): its promoted entry is carried, and it stays pending
  across candidates and promotions until a candidate builds it;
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
import release_selection as rs  # noqa: E402
import surfaces  # noqa: E402

RECIPE = "crates/core-yaml/core.yaml"
MANIFEST_SCHEMA = "orbit-release-manifest/1"
EVIDENCE_SCHEMA = "orbit-compatibility-evidence/1"
BUILDS_SCHEMA = "orbit-release-builds/1"
SUMMARY_SCHEMA = "orbit-release-candidate-summary/1"
DRAFT_SCHEMA = "orbit-release-candidate-draft/1"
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
                  "recipe", "artifacts", "pending", "provenance", "evidence_sha256"}

# Who builds each artifact a candidate can select. Every artifact of release_selection.COMPONENTS is
# covered by exactly one of these (test_release_manifest.ProducerCoverage proves it):
#
# - built by ci.yml in the candidate's own run attempt: LINUX_ASSETS (release-binaries) and
#   SIGNING_INPUT_TARGETS (apple-signing-inputs.yml's verified unsigned inputs);
# - EXTERNAL_PRODUCERS: built and published by another workflow's run for the same push. Its build
#   records that workflow and its own run id and attempt (github.py station-build verifies them);
# - PENDING_POLICY: no CI producer exists, or none for this build. The candidate carries the promoted
#   entry forward unchanged and lists the artifact under `pending` with the reason and the first
#   candidate commit whose change still awaits a build. A pending artifact stays pending across later
#   candidates and promotions until a candidate rebuilds it, so the change is never dropped, and release
#   emission never stalls on an artifact CI cannot build. Contract with the Hub (7B-3): a pending entry is
#   the promoted bytes, not a build of the candidate's source; the Hub must not present it as one, and
#   the private producer (the iPhone app, signed on Nick's Mac) clears it by building it into a later
#   candidate. A promoted manifest's `pending` must satisfy this same policy.
REMOTE_CONTROL = "remote-control-darwin-arm64"
EXTERNAL_PRODUCERS = {rs.STATION_LINUX: rs.LINUX_SERVER_WORKFLOWS}
PENDING_POLICY = {
    # Legacy promoted manifests may carry a pre-CI-build pending iOS entry until a candidate builds it.
    "commander-ios-arm64": ("private-apple-build",),
    # A Commander Desktop build without the approved signed CEF release tuple is never a signing input.
    "commander-darwin-arm64": ("unpinned-cef-bootstrap",),
}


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
    if not isinstance(artifacts, dict):
        raise ManifestError(f"{what}: incomplete artifacts (expected an object)")
    if artifacts.keys() != components.keys():
        missing = sorted(components.keys() - artifacts.keys())
        extra = sorted(artifacts.keys() - components.keys())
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


def naming_set(names, *, default=rs.COMPONENTS):
    """Pick a single schema-1 vocabulary before resolving any aliases."""
    legacy = any(name in names for name in rs.HARMONIZED_IDS)
    harmonized = any(name in names for name in rs.HARMONIZED_IDS.values())
    if legacy and harmonized:
        raise ManifestError("mixed legacy and harmonized artifact IDs")
    if harmonized:
        return rs.HARMONIZED_COMPONENTS
    return rs.LEGACY_COMPONENTS if legacy else default


def carry_forward(prior: dict, rebuilt: dict, components=None) -> dict:
    """Copy verified builds into the candidate vocabulary without touching the predecessor."""
    previous = naming_set(prior)
    target = components or naming_set(rebuilt, default=previous)
    ids = {rs.logical_artifact(name): name for name in target}
    carried = {}
    for name, entry in prior.items():
        dest = ids.get(rs.logical_artifact(name))
        if dest is None or entry.get("component") != previous[name]["component"]:
            raise ManifestError(f"invalid previous artifact {name}")
        carried[dest] = json.loads(json.dumps(entry))
        carried[dest]["component"] = target[dest]["component"]
    for name, entry in rebuilt.items():
        if prior and name not in carried and name != REMOTE_CONTROL:
            raise ManifestError(f"rebuilt artifact {name} is not in the previous manifest")
        if name not in target or entry.get("component") != target[name]["component"]:
            raise ManifestError(f"invalid rebuilt artifact {name}")
        carried[name] = dict(entry)
    return dict(sorted(carried.items()))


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
    return select or rs.select, components or rs.COMPONENTS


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
    repository = run["repository"]
    if not (isinstance(repository, str) and repository and not re.search(r"\s", repository)):
        raise ManifestError(f"{what}: run repository {repository!r} is not a name")
    if run["workflow"] != ".github/workflows/ci.yml":
        raise ManifestError(f"{what}: candidate run must come from .github/workflows/ci.yml")
    for key in ("run_id", "run_attempt"):
        if not (type(run[key]) is int and run[key] >= 1):
            raise ManifestError(f"{what}: run {key} {run[key]!r} is not a positive integer")
    return dict(run)


def verify_build(build, what: str, name: str | None = None) -> None:
    """A build's provenance. An external producer's build (EXTERNAL_PRODUCERS) also names its workflow."""
    external = EXTERNAL_PRODUCERS.get(rs.logical_artifact(name)) if name else None
    if isinstance(build, dict) and "workflow" in build:
        if external is None or build["workflow"] not in external:
            raise ManifestError(f"{what}: build workflow is not {name}'s external producer")
        build = {key: value for key, value in build.items() if key != "workflow"}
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
    if isinstance(manifest["artifacts"], dict):
        components = naming_set(manifest["artifacts"], default=components)
        # Promotions before the first standalone build have no Remote Control entry.
        if REMOTE_CONTROL not in manifest["artifacts"]:
            components = {k: v for k, v in components.items() if k != REMOTE_CONTROL}
    verify_entries(manifest["artifacts"], components, "promoted manifest", keys=(*ENTRY, "build"),
                   version=release_version, ref=production_ref)
    verify_pending(manifest["pending"], components, "promoted manifest")
    for name, entry in manifest["artifacts"].items():
        verify_build(entry["build"], f"promoted manifest: {name}", name)
        if not is_ancestor(root, entry["build"]["source_commit"], source):
            raise ManifestError(f"promoted manifest: {name} was built at "
                                f"{entry['build']['source_commit']}, not an ancestor of its source commit")
    return manifest


def verify_pending(pending, components: dict, what: str) -> None:
    """`pending`: artifact -> {reason, since_commit}, each allowed by PENDING_POLICY."""
    if not isinstance(pending, dict):
        raise ManifestError(f"{what}: pending must map artifact IDs to reasons")
    for name, item in pending.items():
        reasons = PENDING_POLICY.get(rs.logical_artifact(name))
        if name not in components or not reasons:
            raise ManifestError(f"{what}: {name!r} may not be pending in this manifest")
        if not (isinstance(item, dict) and set(item) == {"reason", "since_commit"}
                and item["reason"] in reasons
                and isinstance(item["since_commit"], str) and COMMIT.fullmatch(item["since_commit"])):
            raise ManifestError(f"{what}: pending {name} must be a reason the policy allows "
                                f"({', '.join(reasons)}) and a full since_commit")


def verified_external(builds: dict, run: dict) -> dict:
    """The other workflows' runs a builds document binds (EXTERNAL_PRODUCERS), by artifact."""
    external = builds.get("external", {})
    if not isinstance(external, dict):
        raise ManifestError("builds: external must map artifact IDs to producer runs")
    for name, producer in external.items():
        workflows = EXTERNAL_PRODUCERS.get(rs.logical_artifact(name))
        if workflows is None:
            raise ManifestError(f"builds: {name!r} has no external producer")
        if not (isinstance(producer, dict) and set(producer) == {"workflow", "run_id", "run_attempt"}
                and producer["workflow"] in workflows
                and all(type(producer[key]) is int and producer[key] >= 1 for key in ("run_id", "run_attempt"))):
            raise ManifestError(f"builds: {name}'s producer must be exactly a trusted workflow "
                                f"({' or '.join(workflows)}), run_id and run_attempt")
        if producer["run_id"] == run["run_id"]:
            raise ManifestError(f"builds: {name}'s external producer cannot be the candidate's own run")
    return external


def verified_builds(builds: dict, candidate: str, run: dict, affected: dict, version: str,
                    components: dict) -> tuple[dict, dict]:
    """The selected artifacts built at the candidate, exactly, as manifest entries, and the selected
    artifacts PENDING_POLICY defers (artifact -> reason). Every build comes from this run's attempt,
    except an EXTERNAL_PRODUCERS artifact, which comes from its own workflow's recorded run and attempt."""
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
    external = verified_external(builds, run)
    deferred = builds.get("deferred", {})
    if not isinstance(deferred, dict):
        raise ManifestError("builds: deferred must map artifact IDs to reasons")
    for name, reason in deferred.items():
        if reason not in PENDING_POLICY.get(rs.logical_artifact(name), ()):
            raise ManifestError(f"builds: {name} cannot be deferred for {reason!r}; only "
                                f"{sorted(PENDING_POLICY)} may be, for their policy reasons")
        if name in built:
            raise ManifestError(f"builds: {name} is both built and deferred")
    unselected_deferred = sorted(set(deferred) - set(affected))
    if unselected_deferred:
        raise ManifestError(f"builds: {unselected_deferred} were deferred but not selected")
    missing = sorted(set(affected) - set(built) - set(deferred))
    if missing:
        raise ManifestError(f"builds: selected artifacts {missing} were not built by this run's attempt "
                            "(or their external producer), and no pending policy covers them")
    unselected = sorted(set(built) - set(affected))
    if unselected:
        raise ManifestError(f"builds: {unselected} were built but not selected; an unaffected artifact is "
                            "carried forward from the promoted release, never rebuilt")
    unused = sorted(set(external) - set(built))
    if unused:
        raise ManifestError(f"builds: external producers {unused} name no build")
    entries = {}
    for name, record in sorted(built.items()):
        keys = {"version", "ref", "sha256", "source_commit", "run_id", "run_attempt"}
        if not isinstance(record, dict) or set(record) != keys:
            raise ManifestError(f"builds: {name} must be exactly {', '.join(sorted(keys))}")
        if record["source_commit"] != candidate:
            raise ManifestError(f"builds: {name} was built at {record['source_commit']!r}, not the candidate")
        producer = external.get(name, run)
        if (record["run_id"], record["run_attempt"]) != (producer["run_id"], producer["run_attempt"]):
            raise ManifestError(f"builds: {name} comes from run {record['run_id']} attempt "
                                f"{record['run_attempt']}, not run {producer['run_id']} attempt "
                                f"{producer['run_attempt']} (mixed run attempts)")
        if record["version"] != version:
            raise ManifestError(f"builds: {name} was built as {record['version']!r}, not {version}")
        build = {key: record[key] for key in BUILD}
        if name in external:
            build["workflow"] = external[name]["workflow"]
        entries[name] = {**components[name], "version": version, "ref": record["ref"],
                         "sha256": record["sha256"], "build": build}
    verify_entries(entries, {name: components[name] for name in entries}, "builds",
                   keys=(*ENTRY, "build"), version=release_version, ref=production_ref)
    return entries, dict(deferred)


def next_pending(prior: dict | None, rebuilt: dict, deferred: dict, head: str, components=None) -> dict:
    """Still pending: every earlier pending artifact this candidate did not rebuild (keeping when it first
    became pending), and every artifact this candidate defers."""
    if deferred and prior is None:
        raise ManifestError(f"builds: {sorted(deferred)} cannot be deferred in the first release: there is "
                            "no promoted entry to carry forward")
    previous = (prior or {}).get("pending", {})
    target = components or naming_set(rebuilt.keys() | deferred.keys(), default=naming_set(previous))
    ids = {rs.logical_artifact(name): name for name in target}
    pending = {ids[rs.logical_artifact(name)]: dict(item) for name, item in previous.items()}
    for name in rebuilt:
        pending.pop(name, None)
    for name, reason in sorted(deferred.items()):
        since = pending.get(name, {}).get("since_commit", head)
        pending[name] = {"reason": reason, "since_commit": since}
    return dict(sorted(pending.items()))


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


def next_version(prior: dict | None) -> str:
    """The version CI proposes: the next patch after the promoted release's, so it is never reused."""
    if prior is None:
        raise ManifestError("the first release has no predecessor to count from; pass --version")
    major, minor, patch = (int(part) for part in prior["version"].split("-")[0].split("."))
    return f"{major}.{minor}.{patch + 1}"


def prepare(root: Path, *, version: str | None, builds: dict | None, run: dict,
            promoted_path: Path | None = None, promoted_sha256: str | None = None, bootstrap: bool = False,
            candidate_commit: str = "HEAD", select=None, components=None, export=None) -> dict:
    """Everything of a candidate except its evidence: the verified predecessor, the plan, the summary and,
    when there is a release, the version and complete artifacts (this attempt's builds plus every promoted
    entry carried forward). `version=None` takes `next_version` of the promoted release. `builds` is the
    parsed builds document, a function of the version and the selected artifact IDs that returns it, or
    None to stop after planning."""
    select, components = default_selector(select, components)
    if components not in (rs.LEGACY_COMPONENTS, rs.HARMONIZED_COMPONENTS):
        raise ManifestError("candidate: expected one complete schema-1 artifact set")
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
    prepared = {"head": head, "prior": prior, "digest": digest, "plan": plan, "run": run,
                "summary": summary, "version": None, "artifacts": None, "pending": None}
    if not affected and not plan["recipe_changed"]:
        prepared["summary"] = summary | {"kind": "none", "reason": "no recipe change and no shipped change"}
        return prepared
    if version is None:
        version = next_version(prior)
    refusal = release_version(version)
    if refusal:
        raise ManifestError(f"version {version!r} {refusal}")
    if prior is not None:
        used = {prior["version"], *(entry["version"] for entry in prior["artifacts"].values())}
        if version in used:
            raise ManifestError(f"version {version} was already used by the promoted release")
    prepared["version"] = version
    if builds is None:
        return prepared
    if callable(builds):
        builds = builds(version, sorted(affected))
    prepared["builds"] = builds
    rebuilt, deferred = verified_builds(builds, head, run, affected, version, components)
    previous = prior["artifacts"] if prior else {}
    artifacts = carry_forward(previous, rebuilt, components)
    if missing := set(components) - artifacts.keys():
        raise ManifestError(f"first release must build {sorted(missing)}")
    prepared["artifacts"] = artifacts
    prepared["pending"] = next_pending(prior, rebuilt, deferred, head, components)
    return prepared


def draft(root: Path, prepared: dict) -> dict:
    """What compatibility evidence must cover before the candidate can be emitted: the exact recipe,
    every artifact digest and every required check, bound to this source, predecessor and attempt."""
    prior, head = prepared["prior"], prepared["head"]
    return {
        "schema": DRAFT_SCHEMA,
        "version": prepared["version"],
        "source_commit": head,
        "source_tree": tree(root, head),
        "previous": None if prior is None else {
            "manifest_sha256": prepared["digest"], "version": prior["version"],
            "source_commit": prior["source_commit"]},
        "recipe": prepared["plan"]["recipe"],
        "artifacts": prepared["artifacts"],
        "pending": prepared["pending"],
        "required": prepared["plan"]["required"],
        "provenance": prepared["run"],
    }


def candidate(root: Path, *, version: str, builds_path: Path | None, evidence_path: Path | None, run: dict,
              promoted_path: Path | None = None, promoted_sha256: str | None = None, bootstrap: bool = False,
              candidate_commit: str = "HEAD", select=None, components=None, export=None) -> dict:
    """The production candidate manifest and how it was derived, as a JSON-safe dict:
    `{"manifest": <candidate or None>, "summary": {...}}`. Identical inputs give identical bytes."""
    root = Path(root).resolve()
    prepared = prepare(root, version=version, run=run, promoted_path=promoted_path,
                       promoted_sha256=promoted_sha256, bootstrap=bootstrap, candidate_commit=candidate_commit,
                       select=select, components=components, export=export,
                       builds=lambda *_: read_json(builds_path, "builds")[0])
    if prepared["version"] is None:
        return {"manifest": None, "summary": prepared["summary"]}
    head, prior, plan, run = prepared["head"], prepared["prior"], prepared["plan"], prepared["run"]
    affected, artifacts = plan["affected"], prepared["artifacts"]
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
            "manifest_sha256": prepared["digest"], "version": prior["version"],
            "source_commit": prior["source_commit"]},
        "recipe": plan["recipe"],
        "artifacts": artifacts,
        "pending": prepared["pending"],
        "provenance": run,
        "evidence_sha256": evidence_digest,
    }
    kind = "bootstrap" if bootstrap else "artifacts" if affected else "recipe-only"
    return {"manifest": manifest, "summary": prepared["summary"] | {
        "kind": kind, "version": version, "pending": prepared["pending"],
        "manifest_sha256": sha256(canonical(manifest))}}


# What a CI attempt built, as an orbit-release-builds/1 document.

# Linux builds published to builds-main by `publish` (github.py ASSET names), by artifact.
LINUX_ASSETS = {
    "hub-linux-x86_64": "orbit-gateway-{sha}-linux-x86_64",
    "technician-linux-x86_64": "orbit-agent-{sha}-linux-x86_64.tar.gz",
    "dns-linux-x86_64": "orbit-dns-{sha}-linux-x86_64",
}
# Unsigned Apple signing inputs verified by apple-signing-inputs.yml, by artifact. They are never the
# signed distributables: their references say so (SIGNING_INPUT_REF), and the Hub's signing replaces them.
SIGNING_INPUT_TARGETS = (REMOTE_CONTROL, "station-darwin-arm64", "technician-darwin-arm64", "commander-darwin-arm64",
                         "orbit-darwin-arm64", "commander-ios-arm64")
SIGNING_INPUT_REF = "apple-signing-input:"
STATION_LINUX = "station-linux-x86_64"


def collect_builds(directory: Path, *, candidate: str, run: dict, version: str, repository: str,
                   signing_inputs: dict | None = None, station: dict | None = None,
                   selected=()) -> dict:
    """The builds document of this attempt: each Linux asset of `directory` (with its `.sha256` sidecar,
    which must match its bytes) and each verified Apple signing input, all at the candidate commit and
    from this run's attempt; the Linux Station that station-linux.yml's own run published for this
    commit (`station`, from github.py station-build), bound to that run's id, attempt and digest; and,
    for selected artifacts without a CI producer, the PENDING_POLICY deferral. A signing input from
    another attempt is refused (mixed run attempts)."""
    run = verify_run(run, "run")
    directory = Path(directory)
    # Accept either complete input vocabulary, keeping the selector's output IDs.
    signing_inputs = signing_inputs or {}
    naming_set(signing_inputs)
    components = naming_set(selected)
    ids = {rs.logical_artifact(name): name for name in components}
    artifacts = {}
    for name, pattern in LINUX_ASSETS.items():
        asset = pattern.format(sha=candidate)
        path = directory / asset
        if not path.exists():
            continue
        if path.is_symlink() or not path.is_file():
            raise ManifestError(f"builds: {asset} is not a regular file")
        sidecar = directory / f"{asset}.sha256"
        try:
            recorded = sidecar.read_text().split()
        except OSError as error:
            raise ManifestError(f"builds: {asset} has no .sha256 sidecar") from error
        digest = sha256(path.read_bytes())
        if len(recorded) != 2 or recorded != [digest, asset]:
            raise ManifestError(f"builds: {asset}.sha256 does not match its bytes")
        ref = f"https://github.com/{repository}/releases/download/builds-main/{asset}@sha256:{digest}"
        artifacts[ids[name]] = {"version": version, "ref": ref, "sha256": digest, "source_commit": candidate,
                                "run_id": run["run_id"], "run_attempt": run["run_attempt"]}
    deferred, external = {}, {}
    for target, record in sorted(signing_inputs.items()):
        logical = rs.logical_artifact(target)
        if logical not in SIGNING_INPUT_TARGETS:
            raise ManifestError(f"builds: {target!r} is not an Apple signing-input target")
        name = ids[logical]
        if not record:
            continue
        if isinstance(record, dict) and set(record) == {"deferred"}:
            # verify-commander ran this attempt but the build is an unpinned CEF bootstrap: never a
            # signing input, so the promoted Commander stays and the change stays pending.
            if record["deferred"] not in PENDING_POLICY.get(rs.logical_artifact(name), ()):
                raise ManifestError(f"builds: signing input {name} cannot be deferred for {record['deferred']!r}")
            if name in selected:
                deferred[name] = record["deferred"]
            continue
        if not isinstance(record, dict) or set(record) != {"sha256", "artifact_id", "run_attempt"}:
            raise ManifestError(f"builds: signing input {name} must be exactly sha256, artifact_id, run_attempt")
        if str(record["run_attempt"]) != str(run["run_attempt"]):
            raise ManifestError(f"builds: signing input {name} was verified in attempt {record['run_attempt']!r}, "
                                f"not {run['run_attempt']} (mixed run attempts)")
        if not (isinstance(record["sha256"], str) and SHA.fullmatch(record["sha256"])):
            raise ManifestError(f"builds: signing input {name} has no SHA-256")
        if not re.fullmatch(r"[1-9][0-9]*", str(record["artifact_id"])):
            raise ManifestError(f"builds: signing input {name} has no artifact id")
        ref = (f"{SIGNING_INPUT_REF}https://github.com/{repository}/actions/runs/{run['run_id']}/artifacts/"
               f"{record['artifact_id']}@sha256:{record['sha256']}")
        artifacts[name] = {"version": version, "ref": ref, "sha256": record["sha256"],
                           "source_commit": candidate, "run_id": run["run_id"],
                           "run_attempt": run["run_attempt"]}
    if station and station.get("selected"):
        name = ids[STATION_LINUX]
        asset = f"orbit-station-{candidate}-linux-x86_64.tar.gz"
        if not (set(station) == {"selected", "sha256", "asset", "run_id", "run_attempt", "workflow"}
                and station["workflow"] in EXTERNAL_PRODUCERS[STATION_LINUX] and station["asset"] == asset
                and isinstance(station["sha256"], str) and SHA.fullmatch(station["sha256"])
                and all(type(station[key]) is int and station[key] >= 1 for key in ("run_id", "run_attempt"))):
            raise ManifestError(f"builds: the Linux Station producer must be a verified publication of {asset} "
                                f"by {' or '.join(EXTERNAL_PRODUCERS[STATION_LINUX])} (sha256, run_id, run_attempt)")
        external[name] = {"workflow": station["workflow"], "run_id": station["run_id"],
                          "run_attempt": station["run_attempt"]}
        artifacts[name] = {"version": version, "sha256": station["sha256"], "source_commit": candidate,
                           "ref": f"https://github.com/{repository}/releases/download/builds-main/{asset}"
                                  f"@sha256:{station['sha256']}",
                           "run_id": station["run_id"], "run_attempt": station["run_attempt"]}
    document = {"schema": BUILDS_SCHEMA, "source_commit": candidate, "run": run, "artifacts": artifacts}
    if external:
        document["external"] = external
    if deferred:
        document["deferred"] = dict(sorted(deferred.items()))
    return document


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
    emit.add_argument("--out", type=Path, help="where to write the candidate manifest, when there is one")
    ready = commands.add_parser("prepare", help="CI: assemble this attempt's builds and check the candidate "
                                                "is complete; emit the draft its evidence must cover")
    ready.add_argument("--promoted", type=Path, required=True, help="the manifest of the last Hub promotion")
    ready.add_argument("--promoted-sha256", required=True, help="the promotion digest it must match")
    ready.add_argument("--assets", type=Path, required=True, help="this attempt's downloaded release assets")
    ready.add_argument("--signing-inputs", type=Path,
                       help="JSON: verified Apple signing inputs by target (sha256, artifact_id, run_attempt)")
    ready.add_argument("--station", type=Path,
                       help="JSON: station-linux.yml's producer for this commit (github.py station-build)")
    ready.add_argument("--version", help="the release version (default: next patch of the promoted one)")
    ready.add_argument("--out-dir", type=Path, required=True)
    for command in (emit, ready):
        command.add_argument("--repository", default="", help="owner/name of the repository CI runs in")
        command.add_argument("--workflow", default="", help="the workflow file that builds the candidate")
        command.add_argument("--run-id", type=int, default=0, help="the CI run id")
        command.add_argument("--run-attempt", type=int, default=0, help="the CI run attempt")
        command.add_argument("--candidate", default="HEAD", help="the candidate commit (the clean checkout's HEAD)")
        command.add_argument("--cargo", default="cargo", help="cargo for the exporter check (e.g. dev/cargo.sh)")
    args = parser.parse_args(argv)
    run = {"repository": args.repository, "workflow": args.workflow, "run_id": args.run_id,
           "run_attempt": args.run_attempt}
    try:
        root = Path(git(Path.cwd(), "rev-parse", "--show-toplevel").decode().strip())
        export = lambda root: exporter_check(root, args.cargo)  # noqa: E731
        if args.command == "prepare":
            return prepare_main(root, args, run, export)
        result = candidate(root, version=args.version, builds_path=args.builds, evidence_path=args.evidence,
                           run=run, promoted_path=args.promoted, promoted_sha256=args.promoted_sha256,
                           bootstrap=args.bootstrap, candidate_commit=args.candidate, export=export)
    except ManifestError as error:
        print(f"release candidate refused: {error}", file=sys.stderr)
        return 1
    if result["manifest"] is not None and args.out:
        args.out.write_bytes(canonical(result["manifest"]))
    sys.stdout.buffer.write(canonical(result["summary"]))
    return 0


def prepare_main(root: Path, args, run: dict, export) -> int:
    """`prepare`: plan from the promoted baseline, collect this attempt's builds, refuse an incomplete
    candidate, and write builds.json, draft.json and summary.json (only summary.json when there is no
    release). Raises ManifestError on any refusal."""
    head = commit(root, args.candidate)
    signing = station = None
    if args.signing_inputs is not None:
        signing, _ = read_json(args.signing_inputs, "signing inputs")
    if args.station is not None:
        station, _ = read_json(args.station, "Linux Station producer")
    args.out_dir.mkdir(parents=True, exist_ok=True)
    prepared = prepare(root, version=args.version, run=run, promoted_path=args.promoted,
                       promoted_sha256=args.promoted_sha256, candidate_commit=head, export=export,
                       builds=lambda version, selected: collect_builds(
                           args.assets, candidate=head, run=run, version=version, repository=run["repository"],
                           signing_inputs=signing, station=station, selected=selected))
    if prepared["version"] is None:
        (args.out_dir / "summary.json").write_bytes(canonical(prepared["summary"]))
        sys.stdout.buffer.write(canonical(prepared["summary"]))
        return 0
    builds = prepared["builds"]
    summary = prepared["summary"] | {"kind": "artifacts" if prepared["plan"]["affected"] else "recipe-only",
                                     "version": prepared["version"], "complete": True}
    (args.out_dir / "builds.json").write_bytes(canonical(builds))
    (args.out_dir / "draft.json").write_bytes(canonical(draft(root, prepared)))
    (args.out_dir / "summary.json").write_bytes(canonical(summary))
    sys.stdout.buffer.write(canonical(summary))
    return 0


if __name__ == "__main__":
    sys.exit(main())
