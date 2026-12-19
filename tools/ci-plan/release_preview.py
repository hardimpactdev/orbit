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

The manifest rules this shares with the production candidate CI emits (Git identities, the recipe
binding, complete entries, carry-forward, the evidence and the diff plan) live in `release_manifest.py`;
the fictional versions and synthetic digests below are the preview's own and never pass as production.

No recipe change and no shipped change gives an empty preview, which needs no evidence. Exit status: 0 with
the preview on stdout, 1 with the refusal on stderr.
"""

from __future__ import annotations

import argparse
from pathlib import Path
import re
import sys

if __name__ == "__main__":  # python3 -I leaves the script's folder off sys.path
    sys.path.insert(0, str(Path(__file__).resolve().parent))
import release_manifest as rm  # noqa: E402
from release_manifest import (  # noqa: E402,F401  (re-exported: the preview's public names)
    BASELINE_PROOFS, COMMIT, DOCUMENT, EVIDENCE_SCHEMA, EXPORTER, EXPORTER_INPUTS, MANIFEST_SCHEMA,
    NODE_PLATFORM, PACKAGE_PARTS, PARTS_SOURCE, RECIPE, ROLES_SOURCE, SHA, TARGETS, blob, canonical,
    changed_paths, commit, exporter_check, field, generated_document, git, is_commit, package_roles,
    read_json, recipe_changes, recipe_checks, recipe_packages, require_clean_checkout, required_checks,
    sha256, shallow, verified_recipe, verified_selection, verify_evidence,
)

NODES_SCHEMA = "orbit-preview-nodes/1"
PREVIEW_SCHEMA = "orbit-release-preview/1"
# Only fictional versions: a preview never allocates or claims a real release version.
FICTIONAL = re.compile(r"0\.0\.0-[a-z]+\.[1-9][0-9]*")

# A missing, uncertain or mismatched input. The preview refuses rather than guessing.
PreviewError = rm.ManifestError


def fictional(value) -> str | None:
    return None if isinstance(value, str) and FICTIONAL.fullmatch(value) else "is not fictional"


def verified_manifest(root: Path, manifest: dict, components: dict) -> dict:
    """The previous successful release, complete for every artifact of every platform."""
    if manifest.get("schema") != MANIFEST_SCHEMA:
        raise PreviewError(f"manifest: schema is not {MANIFEST_SCHEMA}")
    if manifest.get("outcome") != "succeeded":
        raise PreviewError("manifest: not a successful release; compare with the last success")
    version = manifest.get("version")
    if not (isinstance(version, str) and FICTIONAL.fullmatch(version)):
        raise PreviewError(f"manifest: version {version!r} is not a fictional 0.0.0-<label>.<n>")
    rm.verified_source(root, manifest)
    rm.verify_entries(manifest.get("artifacts"), components, "manifest", version=fictional)
    return manifest


# The release.

def synthetic_digest(artifact: str, candidate: str, version: str) -> str:
    """Stands in for a build's digest: this is a dry run, so nothing is built."""
    return sha256(f"orbit-release-preview/1\0{artifact}\0{candidate}\0{version}".encode())


def proposed_manifest(prior: dict, affected: dict, candidate: str, version: str, recipe: dict) -> dict:
    rebuilt = {}
    for name in affected:
        entry = prior["artifacts"][name]
        digest = synthetic_digest(name, candidate, version)
        rebuilt[name] = {
            "component": entry["component"], "platform": entry["platform"], "version": version,
            "ref": f"preview:{entry['component']}/{entry['platform']}/{version}@sha256:{digest}",
            "sha256": digest,
        }
    return {"schema": MANIFEST_SCHEMA, "outcome": "proposed", "version": version,
            "source_commit": candidate, "recipe": recipe,
            "artifacts": rm.carry_forward(prior["artifacts"], rebuilt)}  # exact reuse of every other entry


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
    select, components = rm.default_selector(select, components)
    root = Path(root).resolve()
    candidate = commit(root, candidate)
    require_clean_checkout(root, candidate)
    manifest, manifest_digest = read_json(manifest_path, "previous manifest")
    prior = verified_manifest(root, manifest, components)
    plan = rm.plan_release(root, candidate, prior, components, select, export or exporter_check, target)
    affected, recipe_changed, recipe, changes = (plan[key] for key in
                                                 ("affected", "recipe_changed", "recipe", "changes"))
    nodes = read_json(nodes_path, "nodes")[0] if nodes_path else None
    result = {
        "schema": PREVIEW_SCHEMA,
        "dry_run": True,
        "target": target,
        "candidate": candidate,
        "base": plan["base"],
        "previous_manifest_sha256": manifest_digest,
        "paths": plan["paths"],
        "generated": plan["generated"],
        "selection": plan["selection"],
        "recipe": {"changed": recipe_changed, "previous": prior["recipe"], "proposed": recipe,
                   "packages": changes},
        "nodes": node_report(changes, plan["roles_of"], nodes),
    }
    if not affected and not recipe_changed:
        return result | {"release": None, "reason": "no recipe change and no shipped change"}
    if not (isinstance(version, str) and FICTIONAL.fullmatch(version)):
        raise PreviewError(f"version {version!r} is not a fictional 0.0.0-<label>.<n>")
    used = {prior["version"], *(entry["version"] for entry in prior["artifacts"].values())}
    if version in used:
        raise PreviewError(f"version {version} was already used by the previous release")
    proposed = proposed_manifest(prior, affected, candidate, version, recipe)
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
        "required": plan["required"],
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
