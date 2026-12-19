"""Synthetic, offline fixtures for release_preview.py: scenario commits on a throwaway clone of this
repository, a fictional previous manifest, and compatibility evidence. Nothing here builds, allocates a
release, signs, installs, publishes or reads a credential.

    python3 tools/ci-plan/release_preview_fixture.py --out <results.json> [--base <commit>]

writes every scenario's preview (each run twice, in two fresh clones, to show the bytes repeat), the
expected and actual artifact lists, and the refusals of the negative cases. The commits are
deterministic: a fixed author, committer and date over the same base give the same ids every time.
"""

from __future__ import annotations

import argparse
from collections.abc import Callable
import contextlib
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

import release_preview as rp

HUB = "hub-linux-x86_64"
TECHNICIANS = ["technician-darwin-arm64", "technician-linux-x86_64"]
DNS = "dns-linux-x86_64"
STATIONS = ["station-darwin-arm64", "station-linux-x86_64"]
COMMANDERS = ["commander-darwin-arm64", "commander-ios-arm64"]
ORBIT_APP = "orbit-darwin-arm64"
VERSION = "0.0.0-preview.4"
# The versions each artifact last changed in, in the fictional previous release 0.0.0-fixture.3.
LAST_CHANGED = {
    HUB: "0.0.0-fixture.3", "technician-linux-x86_64": "0.0.0-fixture.3",
    "technician-darwin-arm64": "0.0.0-fixture.3", DNS: "0.0.0-fixture.3", "station-linux-x86_64": "0.0.0-fixture.2",
    "station-darwin-arm64": "0.0.0-fixture.2", "commander-darwin-arm64": "0.0.0-fixture.1",
    "commander-ios-arm64": "0.0.0-fixture.2", ORBIT_APP: "0.0.0-fixture.2",
}
PREVIOUS = "0.0.0-fixture.3"
IDENTITY = {
    "GIT_AUTHOR_NAME": "Release Preview Fixture", "GIT_AUTHOR_EMAIL": "fixture@invalid",
    "GIT_COMMITTER_NAME": "Release Preview Fixture", "GIT_COMMITTER_EMAIL": "fixture@invalid",
    "GIT_AUTHOR_DATE": "2026-01-01T00:00:00+0000", "GIT_COMMITTER_DATE": "2026-01-01T00:00:00+0000",
}
REPOSITORY = Path(__file__).resolve().parents[2]
SOURCE_EDIT = "docs/api/activity/show.mdx"


def appended(text: str) -> Callable[[bytes], bytes]:
    return lambda old: old + text.encode()


def replaced(old_text: str, new_text: str) -> Callable[[bytes], bytes]:
    def edit(old: bytes) -> bytes:
        assert old.count(old_text.encode()) == 1, old_text
        return old.replace(old_text.encode(), new_text.encode())
    return edit


def caddy_pin(old: bytes) -> bytes:
    return (old.replace(b'version: "2.11.9"', b'version: "2.12.0"')
               .replace(b"v2.11.9/caddy_2.11.9_", b"v2.12.0/caddy_2.12.0_")
               .replace(b"bbea4aeaadc86b233c168cc33bad9daa1cbce756dc08949b783b45398f8e65cb",
                        hashlib.sha256(b"synthetic caddy 2.12.0").hexdigest().encode()))


CONN_SERVER_PIN = re.compile(
    rb'(\n  conn-server:\n(?:    .*\n)*?    version: ")([^"]+)("\n(?:    .*\n)*?'
    rb'        url: \S*?conn-server-v)\2(/conn-server-)\2(-\S*\n        sha256: )([0-9a-f]{64})')


def conn_server_pin(old: bytes) -> bytes:
    """Bump whichever conn-server release the base pins to the next patch, with a synthetic digest."""
    match = CONN_SERVER_PIN.search(old)
    assert match, "conn-server pin"
    head, pinned, mid, sep, tail, _ = match.groups()
    major, minor, patch = pinned.split(b".")
    new = b"%s.%s.%d" % (major, minor, int(patch) + 1)
    digest = hashlib.sha256(b"synthetic conn-server " + new).hexdigest().encode()
    return (old[:match.start()] + head + new + mid + new + sep + new + tail + digest
            + old[match.end():])


GATEWAY_MANIFEST = "crates/gateway/Cargo.toml"
gateway_description = replaced('name = "orbit-gateway"\n', 'name = "orbit-gateway"\ndescription = "Orbit Gateway"\n')

workspace_version = replaced('license = "MIT"\nversion = "0.1.0"\n', 'license = "MIT"\nversion = "0.1.1"\n')


def workspace_lock(old: bytes) -> bytes:
    """The lockfile `cargo metadata --offline` writes for workspace_version: every root member that
    inherits the version (orbit-gateway-operations and orbit-github-pr keep their own 0.1.0), and no registry package."""
    new, count = re.subn(rb'(\[\[package\]\]\nname = "(?!orbit-gateway-operations"|orbit-github-pr")[^"]+"\n)'
                         rb'version = "0\.1\.0"\n(?!source = )', rb'\1version = "0.1.1"\n', old)
    assert count, "no workspace member at 0.1.0"
    return new


ASSETS = "conn/apps/gpui/crates/conn-assets/assets"
FONTS = f"{ASSETS}/fonts/jetbrains-mono"
FONT_FILES = ("AUTHORS.txt", "JetBrainsMono-Italic[wght].ttf", "JetBrainsMono[wght].ttf", "OFL.txt")
FONTS_RS = "conn/apps/gpui/crates/conn-assets/src/fonts.rs"


def copy_of(path: str) -> Callable[[bytes], bytes]:
    """A new file holding `path`'s committed bytes at this repository's HEAD."""
    return lambda _old: subprocess.run(["git", "show", f"HEAD:{path}"], cwd=REPOSITORY, check=True,
                                       capture_output=True).stdout


def renamed(old: str, new: str) -> dict:
    """`old` moved to `new` with its bytes: the diff carries the deletion and the addition."""
    return {old: None, new: copy_of(old)}


# Licence, notice and provenance texts that no artifact carries: below RustEmbed folders whose filters
# leave them out (rust-embed embeds only the *.ttf, *.svg and *.png there), beside those folders, beside
# included sources (conn-preview's Playwright texts; injected.js carries its own copy and selects), and
# beside a build script that never names them (gpui-pre-apple).
UNSHIPPED_LEGAL = (
    f"{FONTS}/OFL.txt", f"{FONTS}/AUTHORS.txt",
    f"{ASSETS}/icons/files/LICENSE.md", f"{ASSETS}/icons/files/PROVENANCE.md",
    f"{ASSETS}/icons/brand/PROVENANCE.md",
    f"{ASSETS}/icons/superhero/LICENSE", f"{ASSETS}/icons/superhero/PROVENANCE.md",
    "conn/apps/server/crates/conn-preview/LICENSE.playwright",
    "conn/apps/server/crates/conn-preview/NOTICE.playwright",
    "conn/apps/gpui/crates/conn-panel-files/assets/themes/ayu/LICENSE",
    "conn/apps/gpui/vendor/gpui-pre-apple/LICENSE-APACHE",
    "conn/apps/gpui/vendor/gpui-pre-macos/LICENSE-APACHE",
    "conn/apps/gpui/panels/api/src/assets/superhero/PROVENANCE.md",
    "conn/LICENSE",
)
# Added beside the embedded icons, outside the folder's `*.svg` filter.
ADDED_NOTICE = f"{ASSETS}/icons/files/NOTICE.txt"


def moved_fonts() -> dict:
    """The font folder renamed with its RustEmbed declaration: both paths of every file in the diff."""
    edits = {f"{ASSETS}/fonts/jetbrains_mono/{name}": copy_of(f"{FONTS}/{name}") for name in FONT_FILES}
    edits |= {f"{FONTS}/{name}": None for name in FONT_FILES}
    edits[FONTS_RS] = replaced('#[folder = "assets/fonts/jetbrains-mono"]', '#[folder = "assets/fonts/jetbrains_mono"]')
    return edits


# Each scenario: commits (message, {path: edit}) on the base, and the artifacts it must rebuild. The
# expectations are written by hand from what each artifact really compiles or packages today.
SCENARIOS = {
    "ios-only": {
        "commits": [("iPhone app source", {"conn/apps/ios/Conn/BodyCount.swift": appended("// preview\n")})],
        "today": ["commander-ios-arm64"],
    },
    "station-installer-input": {
        "commits": [("Conn Server package script", {
            "conn/apps/server/tools/release-tarball.mjs": appended("// preview\n")})],
        "today": STATIONS,
    },
    "mac-icon-packaging": {
        # Copied into Commander.app (bundle-app.sh) and Conn Server.app (macos-app.sh); CI selects no check
        # for it, and no Linux or iPhone artifact carries it.
        "commits": [("Mac app icon", {"conn/apps/gpui/icons/Conn.icns": appended("preview")})],
        "today": ["commander-darwin-arm64", "station-darwin-arm64"],
        "phase7-simulated": ["commander-darwin-arm64", "station-darwin-arm64"],
    },
    "hub-handler": {
        "commits": [("Gateway handler", {"crates/gateway/src/api/activity.rs": appended("// preview\n")})],
        "today": [HUB],
    },
    "shared-operation-runtime": {
        "commits": [("operation:show definition", {
            "contracts/gateway-operations/src/operation_show.rs": appended("// preview\n")})],
        # Compiled into the Gateway (ext-conn, extension), the agent (through orbit-proto) and, through
        # conn-gateway-api, into Conn Server, conn-ffi (iPhone) and the desktop app.
        "today": [HUB, *TECHNICIANS, *STATIONS, *COMMANDERS],
    },
    "dns-only": {
        # orbit-dns's own server: no other binary links it.
        "commits": [("orbit-dns server", {"crates/dns/src/server.rs": appended("// preview\n")})],
        "today": [DNS],
    },
    "vpn-zone-shared": {
        # The private DNS zone: built by the Gateway (gateway-core), served by the agent (agent-vpn) and by orbit-dns.
        "commits": [("private DNS zone", {"crates/vpn-zone/src/lib.rs": appended("// preview\n")})],
        "today": [HUB, *TECHNICIANS, DNS],
    },
    "exporter-unchanged-output": {
        "commits": [("OpenAPI exporter helper", {
            "contracts/gateway-openapi/src/components.rs": appended("// preview\n")})],
        "today": [],
    },
    "served-document": {
        "commits": [("served OpenAPI document", {
            "docs/openapi.json": replaced('"openapi": "3.1.0"', '"openapi": "3.1.1"')})],
        "today": [HUB],
    },
    "docs-only": {
        "commits": [("docs page", {"docs/api/activity/list.mdx": appended("\n{/* preview */}\n")})],
        "today": [],
    },
    "recipe-station-pin": {
        "commits": [("Station pin in the recipe", {rp.RECIPE: conn_server_pin})],
        "today": [HUB, *TECHNICIANS],
        "phase7-simulated": [],
    },
    "recipe-caddy-pin": {
        "commits": [("Caddy pin in the recipe", {rp.RECIPE: caddy_pin})],
        "today": [HUB, *TECHNICIANS],
        "phase7-simulated": [],
        "nodes": {"schema": rp.NODES_SCHEMA, "nodes": [
            {"name": "edge-1", "roles": ["ingress"], "packages": {"caddy": "2.11.8"}},
            {"name": "dev-1", "roles": ["app-dev"], "packages": {"caddy": "2.11.9"}},
            {"name": "ws-1", "roles": ["websocket"], "packages": {"caddy": "2.12.0"}},
            {"name": "db-1", "roles": ["database", "vpn"], "packages": {}},
        ]},
    },
    "gateway-manifest-only": {
        # A release field of the Gateway's manifest: plan.py compares it with base, so no single path
        # carries the release. The phase 7 target removes only the recipe's cause, so it keeps the Hub.
        "commits": [("Gateway manifest description", {GATEWAY_MANIFEST: gateway_description})],
        "today": [HUB],
        "phase7-simulated": [HUB],
    },
    "gateway-manifest-and-caddy-pin": {
        # The recipe also reaches the Hub today; dropping it in phase 7 must not drop the manifest's cause.
        "commits": [("Gateway manifest description and Caddy pin", {
            GATEWAY_MANIFEST: gateway_description, rp.RECIPE: caddy_pin})],
        "today": [HUB, *TECHNICIANS],
        "phase7-simulated": [HUB],
    },
    "workspace-version-and-caddy-pin": {
        # The root workspace version: every member's Cargo.lock entry and inherited version move, which
        # plan.py sees only by comparing the resolved inputs with base. Every binary keeps rebuilding.
        "commits": [("workspace version and Caddy pin", {
            "Cargo.toml": workspace_version, "Cargo.lock": workspace_lock, rp.RECIPE: caddy_pin})],
        "today": [HUB, *TECHNICIANS, DNS],
        "phase7-simulated": [HUB, *TECHNICIANS, DNS],
    },
    "embedded-font": {
        # Embedded by conn-assets' RustEmbed folder (no build script, outside src): only the Mac client,
        # in both targets; CI's own check for it does not decide the release.
        "commits": [("JetBrains Mono font", {f"{FONTS}/JetBrainsMono[wght].ttf": appended("preview")})],
        "today": ["commander-darwin-arm64"],
        "phase7-simulated": ["commander-darwin-arm64"],
    },
    "embedded-icons-delete-and-add": {
        # A brand mark removed and a file-type icon added: the removed path is still placed by its folder.
        "commits": [("brand mark removed, file icon added", {
            f"{ASSETS}/icons/brand/claude.svg": None,
            f"{ASSETS}/icons/files/preview-type.svg": copy_of(f"{ASSETS}/icons/files/astro-color-light.svg")})],
        "today": ["commander-darwin-arm64"],
    },
    "embedded-folder-renamed": {
        # The old paths are placed by the base's declaration, the new ones by the candidate's.
        "commits": [("font folder renamed", moved_fonts())],
        "today": ["commander-darwin-arm64"],
    },
    "licence-and-docs-only": {
        # The deterministic control: every licence, notice and provenance text above, one added notice
        # and a docs page. No build reads them, so nothing rebuilds in either target.
        "commits": [("licence, notice and docs texts", {
            **{path: appended("\n") for path in UNSHIPPED_LEGAL},
            ADDED_NOTICE: lambda _old: b"Pierre icons notice (preview)\n",
            "docs/api/activity/list.mdx": appended("\n{/* preview */}\n")})],
        "today": [],
        "phase7-simulated": [],
    },
    "embedded-icon-renamed-out-of-filter": {
        # An embedded icon renamed to an extension the folder's `*.svg` filter leaves out: the old path
        # left the binary, so the Mac client rebuilds; the new path alone would not.
        "commits": [("file icon renamed out of the filter", renamed(
            f"{ASSETS}/icons/files/astro-color-light.svg", f"{ASSETS}/icons/files/astro-color-light.svg.txt"))],
        "today": ["commander-darwin-arm64"],
    },
    "licence-renamed-into-filter": {
        # The reverse: an unembedded text renamed to a name the `*.ttf` filter takes now enters the binary.
        "commits": [("font licence renamed into the filter", renamed(f"{FONTS}/OFL.txt", f"{FONTS}/OFL.ttf"))],
        "today": ["commander-darwin-arm64"],
    },
    "station-chrome-pin": {
        # A file inside conn-preview's package folder that release-tarball.mjs copies, not compiles.
        "commits": [("Chrome pin", {"conn/apps/server/crates/conn-preview/chrome.json": appended("\n")})],
        "today": STATIONS,
    },
    "retry-after-failed-attempt": {
        # The first commit's release attempt failed (no manifest); the second follows it. Both count.
        "commits": [("failed attempt: iPhone app", {"conn/apps/ios/Conn/BodyCount.swift": appended("// a\n")}),
                    ("second change: Gateway handler", {
                        "crates/gateway/src/api/activity.rs": appended("// b\n")})],
        "today": ["commander-ios-arm64", HUB],
    },
}


def run(repo: Path, *args: str, env=None) -> str:
    return subprocess.run(["git", *args], cwd=repo, check=True, capture_output=True,
                          env={**os.environ, **IDENTITY, **(env or {})}).stdout.decode().strip()


@contextlib.contextmanager
def clone(base: str, source: Path = REPOSITORY):
    """A throwaway clone at `base`, sharing the source's objects read-only."""
    with tempfile.TemporaryDirectory(prefix="release-preview-") as folder:
        repo = Path(folder) / "repo"
        run(Path(folder), "clone", "--quiet", "--shared", "--no-checkout", str(source), str(repo))
        run(repo, "checkout", "--quiet", "--detach", base)
        yield repo


def commit_edits(repo: Path, message: str, edits: dict) -> str:
    for path, edit in edits.items():
        file = repo / path
        if edit is None:
            run(repo, "rm", "--quiet", path)
            continue
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_bytes(edit(file.read_bytes() if file.exists() else b""))
        run(repo, "add", path)
    run(repo, "commit", "--quiet", "--no-verify", "--no-gpg-sign", "-m", message)
    return run(repo, "rev-parse", "HEAD")


def previous_manifest(repo: Path, source: str, components: dict) -> dict:
    """The fictional last successful release at `source`. Its recipe reference names the commit that last
    changed the recipe, which is older than `source`: a reused reference must keep that revision."""
    revision = run(repo, "log", "-1", "--format=%H", source, "--", rp.RECIPE)
    artifacts = {}
    for name, info in sorted(components.items()):
        version = LAST_CHANGED[name]
        digest = hashlib.sha256(f"fixture\0{name}\0{version}".encode()).hexdigest()
        artifacts[name] = {**info, "version": version, "sha256": digest,
                           "ref": f"fixture:{info['component']}/{info['platform']}/{version}@sha256:{digest}"}
    return {"schema": rp.MANIFEST_SCHEMA, "outcome": "succeeded", "version": PREVIOUS,
            "source_commit": source, "artifacts": artifacts,
            "recipe": {"revision": revision, "path": rp.RECIPE,
                       "sha256": rp.sha256(rp.blob(repo, revision, rp.RECIPE))}}


def passing_evidence(release: dict) -> dict:
    """Evidence that each proposed artifact ran its platform's smoke check and every required check passed."""
    proposed = release["proposed"]
    by_platform: dict[str, list[str]] = {}
    for name, entry in proposed["artifacts"].items():
        by_platform.setdefault(entry["platform"], []).append(name)
    checks = [{"name": f"smoke-{platform}", "result": "pass", "platform": platform, "roles": [],
               "artifacts": sorted(names)} for platform, names in sorted(by_platform.items())]
    for need in release["required"]:
        for platform in need["platforms"] or [None]:
            checks.append({"name": need["name"], "result": "pass", "platform": platform,
                           "roles": need["roles"], "artifacts": sorted(by_platform.get(platform, []))})
    return {"schema": rp.EVIDENCE_SCHEMA, "result": "pass", "recipe": dict(proposed["recipe"]),
            "artifacts": {name: {"sha256": entry["sha256"], "platform": entry["platform"]}
                          for name, entry in proposed["artifacts"].items()},
            "checks": checks}


def write(folder: Path, name: str, value) -> Path:
    path = folder / name
    path.write_bytes(rp.canonical(value))
    return path


@contextlib.contextmanager
def prepared(spec: dict, base: str, *, tamper=None):
    """A fresh clone with the scenario's commits and the fictional previous manifest written out.

    Yields (repo, scratch folder, manifest path, nodes path or None, scenario commits). `tamper(kind, value, repo)` may
    rewrite the manifest ("manifest") before it is written."""
    import release_selection

    with clone(base) as repo, tempfile.TemporaryDirectory() as scratch:
        scratch = Path(scratch)
        # The previous release's source: one prose commit past the base, so the recipe's last change is
        # always strictly older than the diff base, whatever the base is.
        source = commit_edits(repo, "previous release", {SOURCE_EDIT: appended("\n{/* released */}\n")})
        commits = [commit_edits(repo, message, edits) for message, edits in spec["commits"]]
        manifest = previous_manifest(repo, source, release_selection.COMPONENTS)
        if tamper:
            manifest = tamper("manifest", manifest, repo)
        nodes = write(scratch, "nodes.json", spec["nodes"]) if "nodes" in spec else None
        yield repo, scratch, write(scratch, "manifest.json", manifest), nodes, commits


_SELECTIONS: dict = {}


def cached_select(root, paths, *, generated_unchanged, base):
    """release_selection.select, remembered per candidate commit (the checkout is verified clean at it)."""
    import release_selection

    key = (run(Path(root), "rev-parse", "HEAD"), tuple(paths), generated_unchanged, base)
    if key not in _SELECTIONS:
        _SELECTIONS[key] = rp.canonical(release_selection.select(
            root, paths, generated_unchanged=generated_unchanged, base=base))
    return json.loads(_SELECTIONS[key])


def real_exporter(root: Path) -> bool:
    """The candidate's own exporter, through the build-slot wrapper when the clone has one, building in a
    reused target folder outside the throwaway clone."""
    wrapper = root / "dev/cargo.sh"
    target = Path(os.environ.get("RELEASE_PREVIEW_TARGET", Path.home() / ".cache/release-preview-target"))
    return rp.exporter_check(root, str(wrapper) if wrapper.exists() else "cargo",
                             env={"CARGO_TARGET_DIR": str(target)})


def scenario(spec: dict, base: str, *, target: str = "today", tamper=None, fresh: bool = False,
             export=real_exporter) -> dict:
    """One scenario end to end in a fresh clone: commits, manifest, draft, evidence, preview.

    `tamper(kind, value, repo)` may rewrite the manifest ("manifest") or the evidence ("evidence") for a
    negative case; the preview then raises PreviewError. Unless `fresh`, a selection already made for the
    same candidate commit is reused, which keeps the negative cases fast."""
    import release_selection

    with prepared(spec, base, tamper=tamper) as (repo, scratch, manifest_path, nodes_path, commits):
        options = {"target": target, "nodes_path": nodes_path, "components": release_selection.COMPONENTS,
                   "select": release_selection.select if fresh else cached_select, "export": export}
        drafted = rp.draft(repo, manifest_path, VERSION, **options)
        evidence_path = None
        if drafted["release"] is not None:
            evidence = passing_evidence(drafted["release"])
            if tamper:
                evidence = tamper("evidence", evidence, repo)
            evidence_path = write(scratch, "evidence.json", evidence)
        result = rp.preview(repo, manifest_path, evidence_path, VERSION, **options)
        manifest = json.loads(manifest_path.read_bytes())
        return {"commits": commits, "manifest": manifest, "preview": result}


def affected(result: dict) -> list[str]:
    release = result["release"]
    return sorted(row["artifact"] for row in release["versions"] if row["action"] == "rebuild") \
        if release else []


def summary(name: str, base: str, target: str) -> dict:
    spec = SCENARIOS[name]
    first, second = (scenario(spec, base, target=target, fresh=True) for _ in range(2))
    bytes_first, bytes_second = rp.canonical(first["preview"]), rp.canonical(second["preview"])
    release = first["preview"]["release"]
    return {
        "scenario": name, "target": target, "fixture_base": base,
        "previous_source": first["manifest"]["source_commit"], "commits": first["commits"],
        "expected": sorted(spec[target]), "actual": affected(first["preview"]),
        "kind": release["kind"] if release else "empty",
        "recipe": first["preview"]["recipe"]["proposed"],
        "recipe_reused": not first["preview"]["recipe"]["changed"],
        "versions": [{key: row[key] for key in ("artifact", "previous", "proposed", "action")}
                     for row in release["versions"]] if release else [],
        "nodes": first["preview"]["nodes"],
        "preview_sha256": rp.sha256(bytes_first),
        "repeat_identical": bytes_first == bytes_second,
    }


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--base", default="HEAD")
    args = parser.parse_args(argv)
    base = run(REPOSITORY, "rev-parse", f"{args.base}^{{commit}}")
    runs = [(name, target) for name, spec in SCENARIOS.items() for target in rp.TARGETS if target in spec]
    results = [summary(name, base, target) for name, target in runs]
    sample = scenario(SCENARIOS["recipe-caddy-pin"], base)["preview"]["release"]
    out = {"base": base, "version": VERSION, "scenarios": results,
           "manifest_sample": {"previous": sample["previous"], "proposed": sample["proposed"]}}
    args.out.write_bytes(rp.canonical(out))
    print(f"wrote {args.out} ({rp.sha256(args.out.read_bytes())})")
    return 0 if all(r["repeat_identical"] for r in results) else 1


if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    sys.exit(main())
