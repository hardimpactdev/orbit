"""The release selector against this repository's real sources, resolved Cargo graphs and lockfiles.

The tests that read only the checkout's files run everywhere, including the plan job's discovery in a
shallow clone. The rest need cargo (every `cargo metadata --locked` the planner and surfaces.py already
run, so the crates must be available) and git, take about half a minute, and run only when
ORBIT_TEST_RELEASE_GRAPH=1:

    ORBIT_TEST_RELEASE_GRAPH=1 python3 -m unittest discover -s tools/ci-plan -p 'test_release_*.py'

The graphs are loaded once and shared; nothing builds, installs or writes outside a temporary folder.
"""

from __future__ import annotations

import io
import json
import os
from contextlib import redirect_stdout
import importlib.util
from pathlib import Path
import subprocess
import unittest
from unittest import mock

import plan
import release_selection as rs
from release_selection import (COMMANDER_IOS, COMMANDER_MACOS, COMPONENTS, DNS_LINUX, HUB, ORBIT_MACOS,
                               STATION_DARWIN, STATION_LINUX, TECHNICIAN_DARWIN, TECHNICIAN_LINUX)
import surfaces

ROOT = Path(__file__).resolve().parents[2]
HUB_AND_TECHNICIANS = {HUB, TECHNICIAN_LINUX, TECHNICIAN_DARWIN}
STATIONS = {STATION_LINUX, STATION_DARWIN}
_CACHE: dict = {}
# The real graph and lockfile regression suite: opt-in, so the always-run plan job stays offline and fast.
real_graph = unittest.skipUnless(os.environ.get("ORBIT_TEST_RELEASE_GRAPH") == "1",
                                 "reads the real Cargo graphs; set ORBIT_TEST_RELEASE_GRAPH=1")


def setUpModule():
    real_conn, real_metadata = rs.load_conn, plan.metadata

    def load_conn(root):
        key = ("conn", Path(root).resolve())
        if key not in _CACHE:
            _CACHE[key] = real_conn(root)
        return _CACHE[key]

    def metadata(root):
        key = ("orbit", Path(root).resolve())
        if key not in _CACHE:
            _CACHE[key] = real_metadata(root)
        return _CACHE[key]

    for patcher in (mock.patch.object(rs, "load_conn", load_conn), mock.patch.object(plan, "metadata", metadata)):
        patcher.start()
        unittest.addModuleCleanup(patcher.stop)


def select(*paths, **options):
    return rs.select(ROOT, list(paths), **options)


class InterfaceTests(unittest.TestCase):
    def test_components_name_every_shipped_artifact_by_a_stable_id(self):
        self.assertEqual(COMPONENTS, {
            "hub-linux-x86_64": {"component": "hub", "platform": "linux-x86_64"},
            "technician-linux-x86_64": {"component": "technician", "platform": "linux-x86_64"},
            "technician-darwin-arm64": {"component": "technician", "platform": "darwin-arm64"},
            "dns-linux-x86_64": {"component": "dns", "platform": "linux-x86_64"},
            "station-linux-x86_64": {"component": "station", "platform": "linux-x86_64"},
            "station-darwin-arm64": {"component": "station", "platform": "darwin-arm64"},
            "commander-darwin-arm64": {"component": "commander", "platform": "darwin-arm64"},
            "commander-ios-arm64": {"component": "commander", "platform": "ios-arm64"},
            "remote-control-darwin-arm64": {"component": "remote-control", "platform": "darwin-arm64"},
            "orbit-darwin-arm64": {"component": "orbit", "platform": "darwin-arm64"},
        })
        reached = {a for ids in rs.BINARY_ARTIFACTS.values() for a in ids}
        reached |= {a for ids in rs.CONN_PRODUCTS.values() for a in ids}
        reached.update((ORBIT_MACOS, rs.REMOTE_CONTROL))
        self.assertEqual(reached, set(COMPONENTS), "every artifact has a real build root")

    def test_orbit_dns_is_a_linux_only_artifact_of_release_binaries(self):
        self.assertEqual(rs.BINARY_ARTIFACTS["orbit-dns"], (DNS_LINUX,))
        self.assertIn(DNS_LINUX, rs.RELEASE_WORKFLOWS[".github/workflows/ci.yml"]["release-binaries"])
        self.assertNotIn(DNS_LINUX, rs.RELEASE_WORKFLOWS[".github/workflows/ci.yml"]["release-agent-darwin"])
        self.assertEqual([a for a in COMPONENTS if COMPONENTS[a]["component"] == "dns"], [DNS_LINUX])

    @real_graph
    def test_the_result_is_json_safe_and_complete(self):
        result = select("docs/concepts/vpn.mdx")
        self.assertEqual(json.loads(json.dumps(result)), result)
        self.assertLessEqual({"checks", "artifacts", "current_releases", "uncertainties", "station_linux",
                              "manifest_simulation"}, set(result))
        self.assertEqual(set(result["manifest_simulation"]), {"artifacts", "recipes", "uncertainties", "note"})


class RemoteControlTests(unittest.TestCase):
    def setUp(self):
        # Exercise the selector offline without resolving other products' Cargo graphs.
        self.enterContext(mock.patch.object(rs, "orbit_current", return_value=plan.Plan([], [], [], False, False)))
        orbit = {"releases": set(), "gated": set(), "attributed": {}}
        self.enterContext(mock.patch.object(rs, "_orbit", return_value=orbit))
        self.enterContext(mock.patch.object(rs, "_conn"))

    def test_feature_gates_use_the_standalone_darwin_resolution(self):
        paths = ["crates/proto/src/egress.rs", "crates/proto/src/egress/worker.rs"]
        for enabled in ([], ["egress"]):
            metadata = {
                "packages": [{"id": "proto", "manifest_path": str(ROOT / "crates/proto/Cargo.toml")}],
                "resolve": {"nodes": [{"id": "proto", "features": enabled}]},
            }
            with self.subTest(enabled=enabled), mock.patch.object(rs, "run", return_value=json.dumps(metadata)) as run:
                result = select(*paths)
                run.assert_called_once_with("cargo", "metadata", "--locked", "--format-version", "1",
                                            "--filter-platform", "aarch64-apple-darwin", cwd=ROOT / "apps/remote-control")
                self.assertEqual(rs.REMOTE_CONTROL in result["artifacts"], bool(enabled))
                self.assertEqual(rs.REMOTE_CONTROL in result["manifest_simulation"]["artifacts"], bool(enabled))

    def test_remote_control_release_tracks_its_own_workspace_and_shared_inputs(self):
        for path in ("apps/remote-control/src/main.rs", "apps/remote-control/macos/Package.swift",
                     "apps/remote-control/tools/build-app.sh", "apps/remote-control/Cargo.lock",
                     "crates/proto/src/lib.rs", "crates/core-yaml/src/lib.rs", rs.CORE_YAML,
                     "rust-toolchain.toml", ".cargo/config.toml", "apps/.cargo/config"):
            with self.subTest(path=path):
                result = select(path)
                self.assertEqual(set(result["artifacts"]), {rs.REMOTE_CONTROL})
                self.assertEqual(result["uncertainties"], [])
        for path in ("docs/index.mdx", "crates/core-yaml/src/bin/nightly/main.rs",
                     "crates/core-yaml/src/bin/provider-releases/feeds.rs"):
            with self.subTest(path=path):
                self.assertEqual(select(path)["artifacts"], {})

    def test_remote_control_compares_inherited_workspace_inputs_with_the_release_base(self):
        manifest = (ROOT / "Cargo.toml").read_text()
        for field, replacement, expected in (
            ('"rt-multi-thread"', '"rt"', True),  # tokio features inherited by orbit-proto
            ('edition = "2024"', 'edition = "2021"', True),
            ('axum = "0.8"', 'axum = "0.7"', False),  # the app declares its own axum
            ('tempfile = "3"', 'tempfile = "2"', False),  # optional updater dependency
        ):
            previous = manifest.replace(field, replacement)
            self.assertNotEqual(previous, manifest)
            with self.subTest(field=field), mock.patch.object(rs, "git_show", return_value=previous):
                result = select("Cargo.toml", base="HEAD")
                self.assertEqual(rs.REMOTE_CONTROL in result["artifacts"], expected)
                self.assertEqual(rs.REMOTE_CONTROL in result["manifest_simulation"]["artifacts"], expected)


class RealSourceTests(unittest.TestCase):
    """The tables point at real packages, targets, scripts and workflow jobs."""

    @real_graph
    def test_conn_products_are_real_path_packages_with_the_shipped_targets(self):
        graph = rs.load_conn(ROOT)
        shipped = {
            "conn/apps/server/crates/conn-server": ("bin", "src/main.rs"),
            "conn/apps/gpui/crates/conn-app": ("bin", "src/main.rs"),
            "conn/crates/conn-database": ("bin", "src/bin/conn-database-helper.rs"),
            "conn/crates/conn-browser-panel": ("bin", None),
            "conn/crates/conn-ffi": ("lib", None),
        }
        self.assertEqual(set(shipped), set(rs.CONN_PRODUCTS))
        for folder, (kind, source) in shipped.items():
            targets = graph.targets[folder]
            self.assertTrue(any(kind in kinds and (source is None or src == f"{folder}/{source}")
                                for kinds, src, _ in targets), (folder, targets))

    def test_bundle_scripts_build_the_mapped_packages(self):
        bundle = (ROOT / rs.GPUI / "scripts/bundle-app.sh").read_text()
        for name in (
            "conn-app",
            "conn-database-helper",
            "conn-browser-panel",
            "conn-cef-helper",
            "conn-cef-renderer",
            "Conn.icns",
        ):
            self.assertIn(name, bundle)
        # Commander.app ships no web panels: Orbit hosts them.
        self.assertNotIn("stage-panels.sh", bundle)
        self.assertFalse((ROOT / rs.GPUI / "scripts/stage-panels.sh").exists())
        self.assertFalse((ROOT / rs.GPUI / "panels/bundled-panels.txt").exists())
        self.assertIn("-p conn-ffi", (ROOT / rs.IOS / "scripts/build-core.sh").read_text().replace("--package", "-p"))
        tarball = (ROOT / rs.TARBALL).read_text()
        self.assertIn("crates/conn-preview/chrome.json", tarball)
        self.assertEqual(rs.sdk_host_files(ROOT), ["index.mjs", "drivers", "package.json", "package-lock.json", ".npmrc"])
        self.assertIn("gpui/icons/Conn.icns", (ROOT / rs.SERVER / "tools/macos-app.sh").read_text())

    def test_packaging_files_exist(self):
        for path in [*rs.PACKAGING, *rs.PACKAGING_TREES]:
            self.assertTrue((ROOT / path).exists(), path)

    def test_release_workflow_jobs_exist_and_build_the_mapped_artifacts(self):
        expected = {
            ("ci.yml", "release-binaries"): 'cargo build --locked --release "${cargo_args[@]}"',
            ("ci.yml", "release-agent-darwin"): "cargo build --locked --release -p orbit-agent",
            ("conn-server-release.yml", "linux"): "node tools/release-tarball.mjs --out dist",
            ("conn-server-release.yml", "macos"): "release-tarball.mjs --platform macos-arm64",
            ("apple-signing-inputs.yml", "build-station"): "release-tarball.mjs --platform macos-arm64",
            ("apple-signing-inputs.yml", "build-commander"): "scripts/bundle-app.sh --unsigned-release",
            ("apple-signing-inputs.yml", "build-remote-control"): "tools/build-app.sh --unsigned",
            ("apple-signing-inputs.yml", "build-orbit"): "apps/macos/scripts/bundle-unsigned.sh",
        }
        for workflow, jobs in rs.RELEASE_WORKFLOWS.items():
            blocks = rs.workflow_blocks((ROOT / workflow).read_text())
            for job in jobs:
                self.assertIn(expected[(Path(workflow).name, job)], blocks[job], (workflow, job))

    def test_core_yaml_is_compiled_into_orbit_core_yaml(self):
        self.assertIn('include_str!("../core.yaml")', (ROOT / "crates/core-yaml/src/lib.rs").read_text())

    def test_the_mac_icon_is_packaged_into_both_mac_bundles_only(self):
        ids, _ = rs.PACKAGING["conn/apps/gpui/icons/Conn.icns"]
        self.assertEqual(set(ids), {COMMANDER_MACOS, STATION_DARWIN})
        self.assertIn('cp "$ROOT/icons/Conn.icns"', (ROOT / rs.GPUI / "scripts/bundle-app.sh").read_text())
        self.assertIn('cp "$icon_icns"', (ROOT / rs.SERVER / "tools/macos-app.sh").read_text())


ASSETS = "conn/apps/gpui/crates/conn-assets/assets"
FONT = f"{ASSETS}/fonts/jetbrains-mono/JetBrainsMono[wght].ttf"
# conn-assets' tracked files that no RustEmbed filter takes and no source includes: 2 below the font
# folder (`*.ttf`), 3 below the icon folders (`*.svg`, `*.png`), 2 beside 16/solid outside every folder.
UNEMBEDDED = (f"{ASSETS}/fonts/jetbrains-mono/OFL.txt", f"{ASSETS}/fonts/jetbrains-mono/AUTHORS.txt",
              f"{ASSETS}/icons/files/LICENSE.md", f"{ASSETS}/icons/files/PROVENANCE.md",
              f"{ASSETS}/icons/brand/PROVENANCE.md", f"{ASSETS}/icons/superhero/LICENSE",
              f"{ASSETS}/icons/superhero/PROVENANCE.md")
LEGAL_ELSEWHERE = ("conn/apps/server/crates/conn-preview/LICENSE.playwright",
                   "conn/apps/server/crates/conn-preview/NOTICE.playwright",
                   "conn/apps/gpui/crates/conn-panel-files/assets/themes/ayu/LICENSE",
                   "conn/apps/gpui/vendor/gpui-pre-apple/LICENSE-APACHE",
                   "conn/apps/gpui/vendor/gpui-pre-macos/LICENSE-APACHE",
                   "conn/apps/gpui/panels/api/src/assets/superhero/PROVENANCE.md",
                   "conn/LICENSE")


def git(repo, *args):
    return subprocess.run(["git", *args], cwd=repo, check=True, capture_output=True, text=True,
                          env={**os.environ, "GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@invalid",
                               "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@invalid"}).stdout.strip()


class FakeGraph:
    """The three things embed_folders asks of a Conn graph, for one package `conn/pkg` with a lib target."""

    def __init__(self):
        self.targets = {"conn/pkg": [({"lib"}, "conn/pkg/src/lib.rs", ())]}
        self.features = {"conn/pkg": set()}
        self.names = {"conn/pkg": "pkg"}

    def package_of(self, path):
        return "conn/pkg" if path.startswith("conn/pkg/") else None


class EmbedDeclarationTests(unittest.TestCase):
    """RustEmbed folders, read from sources without cargo: part of the always-run offline set."""

    def test_the_real_declarations_and_their_filters_are_read(self):
        found = {}
        for source in ("conn/apps/gpui/crates/conn-assets/src/fonts.rs",
                       "conn/apps/gpui/crates/conn-assets/src/superhero.rs"):
            for _, folder, includes, excludes in rs.embed_declarations((ROOT / source).read_text()):
                found[folder] = (includes, excludes)
        self.assertEqual(found, {
            "assets/fonts/jetbrains-mono": (["*.ttf"], []),
            "assets/icons/superhero/16/solid": (["*.svg"], []),
            "assets/icons/brand": (["*.svg", "*.png"], []),
            "assets/icons/files": (["*.svg"], []),
        })

    def test_the_grep_finds_every_folder_attribute_a_python_scan_finds(self):
        listed = subprocess.run(["git", "grep", "--untracked", "-l", "-E", rs.EMBED_GREP, "--", "conn/*.rs",
                                 "contracts/*.rs"], cwd=ROOT, capture_output=True, text=True).stdout.split()
        scanned = set()
        for top in ("conn", "contracts"):
            for folder, dirs, files in os.walk(ROOT / top):
                dirs[:] = [d for d in dirs if d not in surfaces.SKIP_DIRS]
                for name in files:
                    path = Path(folder) / name
                    if name.endswith(".rs") and rs.embed_declarations(path.read_text(errors="replace")):
                        scanned.add(path.relative_to(ROOT).as_posix())
        self.assertEqual(set(listed) - {p for p in listed if set(Path(p).parts) & surfaces.SKIP_DIRS}, scanned)
        self.assertTrue(scanned, "conn-assets declares RustEmbed folders")

    def test_every_real_folder_is_a_tracked_directory(self):
        for source in ("fonts.rs", "superhero.rs"):
            text = (ROOT / "conn/apps/gpui/crates/conn-assets/src" / source).read_text()
            for _, folder, _, _ in rs.embed_declarations(text):
                tracked = subprocess.run(["git", "ls-files", f"conn/apps/gpui/crates/conn-assets/{folder}"],
                                         cwd=ROOT, capture_output=True, text=True).stdout.split()
                self.assertTrue(tracked, folder)

    def test_base_untracked_test_only_and_unresolvable_declarations(self):
        import tempfile
        with tempfile.TemporaryDirectory() as folder:
            repo = Path(folder)
            git(repo, "init", "--quiet")
            src = repo / "conn/pkg/src"
            src.mkdir(parents=True)
            (src / "lib.rs").write_text('#[derive(RustEmbed)]\n#[folder = "assets/old"]\n'
                                        '#[include = "*.svg"]\n#[exclude = "draft/*"]\nstruct Old;\n')
            git(repo, "add", ".")
            git(repo, "commit", "--quiet", "-m", "base")
            base = git(repo, "rev-parse", "HEAD")
            (src / "lib.rs").write_text('#[derive(RustEmbed)]\n#[folder = "$CARGO_MANIFEST_DIR/assets/new"]\n'
                                        'struct New;\n#[cfg(test)]\nmod tests {\n    #[derive(RustEmbed)]\n'
                                        '    #[folder = "testdata/embed"]\n    struct T;\n}\n')
            (src / "extra.rs").write_text('// untracked\n#[derive(rust_embed::Embed)]\n#[folder = "$OUT/x"]\n'
                                          'struct X;\n')
            now = {(e.folder, e.state) for e in rs.embed_folders(repo, FakeGraph())}
            self.assertEqual(now, {("conn/pkg/assets/new", "production"), ("conn/pkg/testdata/embed", "test"),
                                   (None, "production")})
            then = rs.embed_folders(repo, FakeGraph(), base)
            self.assertEqual([(e.folder, e.includes, e.excludes) for e in then],
                             [("conn/pkg/assets/old", ["*.svg"], ["draft/*"])])
            old = then[0]
            self.assertTrue(old.embeds("conn/pkg/assets/old/a/b.svg"))  # globset's `*` crosses folders
            self.assertFalse(old.embeds("conn/pkg/assets/old/draft/b.svg"))
            self.assertFalse(old.embeds("conn/pkg/assets/old/LICENSE"))


    def test_the_real_filters_take_what_rust_embed_8_11_embeds(self):
        # Counts from rust-embed 8.11.0 itself (include-exclude on), run over these folders and attributes.
        expected = {"assets/fonts/jetbrains-mono": 2, "assets/icons/superhero/16/solid": 264,
                    "assets/icons/brand": 13, "assets/icons/files": 130}
        package = "conn/apps/gpui/crates/conn-assets"
        for source in ("fonts.rs", "superhero.rs"):
            for _, folder, includes, excludes in rs.embed_declarations((ROOT / package / "src" / source).read_text()):
                embed = rs.Embed(package, source, folder, f"{package}/{folder}", includes, excludes, "production")
                files = subprocess.run(["git", "ls-files", embed.folder], cwd=ROOT, capture_output=True, text=True,
                                       check=True).stdout.split()
                taken = [f for f in files if embed.embeds(f)]
                self.assertEqual(len(taken), expected[folder], folder)
                self.assertFalse([f for f in taken if rs.LEGAL_NAME.match(Path(f).name)], folder)

    def test_globset_semantics(self):
        cases = [("*.svg", "a/b.svg", True), ("*.svg", "b.svgz", False), ("*.ttf", "OFL.txt", False),
                 ("**/x", "x", True), ("**/x", "a/b/x", True), ("a/**", "a/b/c", True), ("a/**/b", "a/b", True),
                 ("a/**/b", "a/x/y/b", True), ("{a,b}.txt", "b.txt", True), ("[!a]*", "a", False),
                 ("?.svg", "/.svg", True), ("*.SVG", "x.svg", False), (r"\*.svg", "*.svg", True),
                 (r"\*.svg", "x.svg", False)]
        for glob, path, expected in cases:
            with self.subTest(glob=glob, path=path):
                self.assertEqual(bool(rs.globset_regex(glob).fullmatch(path)), expected)
        for glob in ("a**", "**b/c", "{a,{b,c}}", "[ab", "{a"):  # globset rejects them or this does not model them
            self.assertIsNone(rs.globset_regex(glob), glob)
        unread = rs.embed_declarations('#[derive(RustEmbed)]\n#[folder = "x"]\n#[include = "a\\\"b"]\nstruct X;\n')
        self.assertEqual(unread, [(21, "x", None, None)])
        embed = rs.Embed("conn/pkg", "lib.rs", "x", "conn/pkg/x", None, None, "production")
        self.assertIsNone(embed.filtered)
        self.assertIsNone(embed.embeds("conn/pkg/x/a"))

    def test_cfg_conditions_per_artifact_target(self):
        mac, linux = rs.RUST_TARGETS[COMMANDER_MACOS][0], rs.RUST_TARGETS[STATION_LINUX][0]
        cases = [(None, True, True), ('cfg(not(target_family = "wasm"))', True, True),
                 ('cfg(target_os = "macos")', True, False), ("cfg(windows)", False, False),
                 ('cfg(all(unix, not(target_os = "macos")))', False, True), ('cfg(target_env = "musl")', False, True),
                 ("aarch64-apple-darwin", True, False), ('cfg(feature = "x")', None, None),
                 ('cfg(any(target_os = "ios", feature = "x"))', None, None),
                 ('cfg(any(target_os = "macos", feature = "x"))', True, None)]
        for spec, on_mac, on_linux in cases:
            with self.subTest(spec=spec):
                self.assertIs(rs.cfg_holds(spec, mac), on_mac)
                self.assertIs(rs.cfg_holds(spec, linux), on_linux)
        self.assertEqual([t for t, _ in rs.RUST_TARGETS[COMMANDER_IOS]], ["aarch64-apple-ios", "aarch64-apple-ios-sim"])

    def test_the_filter_feature_follows_the_resolved_graph(self):
        def graph(target, features=("include-exclude",), declared=("include-exclude",), table=None):
            pkg = lambda name, deps, source=None, feats=None: {
                "id": name, "name": name, "source": source, "manifest_path": f"/r/conn/{name}/Cargo.toml",
                "dependencies": deps, "features": feats or {}}
            embed_dep = {"name": "rust-embed", "kind": None, "features": list(declared), "target": target,
                         "rename": None}
            plain = lambda name: {"name": name, "kind": None, "features": [], "target": None, "rename": None}
            always = [{"kind": None, "target": None}]
            # app -> assets -> rust-embed (no features: conn-assets) and app -> kit -> rust-embed (the request).
            documents = {"ws": {"packages": [
                pkg("app", [plain("kit"), plain("assets")]),
                pkg("assets", [plain("rust-embed")]),
                pkg("kit", [embed_dep], feats=table),
                pkg("rust-embed", [], "registry")],
                "resolve": {"nodes": [
                    {"id": "app", "features": [], "deps": [{"pkg": "kit", "dep_kinds": always},
                                                           {"pkg": "assets", "dep_kinds": always}]},
                    {"id": "assets", "features": [], "deps": [{"pkg": "rust-embed", "dep_kinds": always}]},
                    {"id": "kit", "features": ["embed"] if table else [],
                     "deps": [{"pkg": "rust-embed", "dep_kinds": [{"kind": None, "target": target}]}]},
                    {"id": "rust-embed", "features": list(features), "deps": []}]}}}

            class Fake:
                def workspace_of(self, _):
                    return type("W", (), {"key": "ws"})

                def folder(self, manifest):
                    return Path(manifest).parent.relative_to("/r").as_posix()
            fake = Fake()
            fake.documents = documents
            return fake

        mac = rs.RUST_TARGETS[COMMANDER_MACOS][0]
        on = lambda g: rs.embed_filters_on(g, "conn/app", mac)
        self.assertIs(on(graph('cfg(not(target_family = "wasm"))')), True)
        self.assertIs(on(graph('cfg(target_os = "linux")')), False)  # requested only on another platform
        self.assertIs(on(graph(None, features=())), False)  # no resolve enables it: every file is embedded
        self.assertIsNone(on(graph('cfg(feature = "x")')))
        self.assertIsNone(on(graph(None, declared=(), table={"embed": ["rust-embed/include-exclude"]})))


class RecipeEntryTests(unittest.TestCase):
    """recipe_changes with the base's bytes stubbed: no graph and no history."""

    @unittest.skipUnless(importlib.util.find_spec("yaml"), "names recipe entries with PyYAML")
    def test_recipe_changes_name_the_changed_core_yaml_entries(self):
        text = (ROOT / rs.CORE_YAML).read_text()
        import yaml
        pinned = yaml.safe_load(text)["packages"]["codex"]["version"]
        line = f'version: "{pinned}"'
        # The first version line under codex, so the edit follows whatever Codex release is pinned.
        at = text.index(line, text.index("\n  codex:\n"))
        codex = text[:at] + 'version: "0.0.0"' + text[at + len(line):]
        self.assertNotEqual(codex, text)
        with mock.patch.object(rs, "git_show", return_value=codex):
            self.assertEqual(rs.recipe_changes(ROOT, "base"), {"codex": "recipe changed"})
        document = yaml.safe_load(text)
        document["packages"]["caddy"]["version"] = "0.0.0"
        with mock.patch.object(rs, "git_show", return_value=yaml.safe_dump(document)):
            self.assertEqual(rs.recipe_changes(ROOT, "base"), {"caddy": "recipe changed"})

    def test_a_removed_core_yaml_is_named_not_raised(self):
        import tempfile
        with tempfile.TemporaryDirectory() as folder, \
                mock.patch.object(rs, "git_show", return_value="packages: {}\n"):
            self.assertEqual(rs.recipe_changes(Path(folder), "base"), {"core.yaml": "removed"})


@real_graph
class ScenarioTests(unittest.TestCase):
    def assertSelects(self, result, artifacts, current=()):
        self.assertEqual(result["uncertainties"], [], result)
        self.assertEqual(set(result["artifacts"]), set(artifacts), result["artifacts"])
        # station-linux.yml releases the Linux Station on main whenever it is selected (builds-main on).
        current = set(current) | ({STATION_LINUX} & set(artifacts))
        self.assertEqual(set(result["current_releases"]), current)
        for reasons in result["artifacts"].values():
            self.assertTrue(reasons and all(isinstance(r, str) for r in reasons))

    def test_docs_only_and_test_only_select_nothing(self):
        self.assertSelects(select("docs/concepts/vpn.mdx", "conn/docs/index.mdx", "README.md"), set())
        self.assertSelects(select("crates/gateway/src/api/conn_profiles_tests.rs",
                                  "conn/crates/conn-orbit/src/held_session/tests.rs",
                                  "conn/apps/ios/ConnTests/InboxAttentionTests.swift"), set())

    def test_station_only_change_with_unchanged_recipes_selects_station(self):
        result = select("conn/apps/server/helpers/sdk-host/index.mjs")
        self.assertSelects(result, STATIONS)
        self.assertEqual(set(result["manifest_simulation"]["artifacts"]), STATIONS)
        self.assertSelects(select("conn/apps/server/crates/conn-server/src/main.rs"), STATIONS)
        self.assertSelects(select(rs.TARBALL), STATIONS)

    def test_removed_mac_sources_are_covered_by_the_changed_packager(self):
        removed = f"{rs.SERVER}/macos/Removed/Package.swift"
        self.assertSelects(select(rs.MACOS_APP, removed), {STATION_DARWIN})
        self.assertTrue(select(removed)["uncertainties"])

    def test_ios_only_change_selects_only_ios(self):
        self.assertSelects(select("conn/apps/ios/Conn/ConnApp.swift"), {COMMANDER_IOS})
        self.assertSelects(select("conn/apps/ios/project.yml"), {COMMANDER_IOS})

    def test_desktop_change_selects_only_the_mac_client(self):
        self.assertSelects(select("conn/apps/gpui/crates/conn-app/src/main.rs"), {COMMANDER_MACOS})
        # Orbit hosts the web panels; Commander.app ships none, so panel source selects no artifact.
        self.assertSelects(select("conn/apps/gpui/panels/api/src/App.tsx"), set())

    def test_the_mac_icon_selects_the_mac_bundles_though_ci_selects_no_check(self):
        result = select("conn/apps/gpui/icons/Conn.icns")
        self.assertSelects(result, {COMMANDER_MACOS, STATION_DARWIN})
        self.assertEqual(result["checks"], ["lint"])  # CI runs only always-on lint; the release selects both bundles
        self.assertEqual(set(result["manifest_simulation"]["artifacts"]), {COMMANDER_MACOS, STATION_DARWIN})

    def test_every_tracked_embedded_asset_selects_only_the_mac_client_and_the_rest_says_why_not(self):
        assets = subprocess.run(["git", "ls-files", ASSETS], cwd=ROOT, capture_output=True, text=True,
                                check=True).stdout.split()
        self.assertEqual(len(assets), 417)
        result = select(*assets)
        self.assertSelects(result, {COMMANDER_MACOS})
        named = {r.split(": ", 1)[0] for r in result["artifacts"][COMMANDER_MACOS]}
        # 409 files rust-embed takes (2 fonts, 264 drawings, 13 brand marks, 130 file icons) and the
        # manifest superhero.rs includes; the 7 licence and provenance texts are excluded, each with why.
        self.assertEqual(len(named), 410)
        self.assertEqual(set(assets) - named, set(UNEMBEDDED))
        self.assertEqual({p for p in result["excluded"] if p in UNEMBEDDED}, set(UNEMBEDDED))
        font = [r for r in result["artifacts"][COMMANDER_MACOS] if r.startswith(FONT + ": ")]
        self.assertEqual(font, [f'{FONT}: embedded by RustEmbed #[folder = "assets/fonts/jetbrains-mono"] in '
                                'conn/apps/gpui/crates/conn-assets/src/fonts.rs, reaches conn-app'])
        self.assertEqual(result["manifest_simulation"]["artifacts"].keys(), {COMMANDER_MACOS})

    def test_embedded_deletions_and_renames_are_placed_by_their_folder(self):
        # Removed or new paths (both sides of a rename) below a declared folder; the files need not exist.
        self.assertSelects(select(f"{ASSETS}/icons/brand/gone.svg", f"{ASSETS}/icons/files/new-type.svg",
                                  f"{ASSETS}/icons/superhero/16/solid/renamed.svg"), {COMMANDER_MACOS})

    def test_unclassified_package_files_are_uncertain_not_empty(self):
        for path in (f"{ASSETS}/fonts/inter/Inter.ttf", f"{ASSETS}/data.bin",
                     "conn/apps/server/crates/conn-server/data/defaults.toml",
                     "conn/crates/conn-theme/palette.json"):
            result = select(path)
            self.assertTrue(result["uncertainties"] and all(u.startswith(path) for u in result["uncertainties"]),
                            (path, result["uncertainties"]))
        # Classified package files outside the targets stay empty: prose, tests, tools and named lists.
        self.assertSelects(select("conn/apps/gpui/crates/conn-assets/README.md",
                                  "conn/apps/server/crates/conn-engine/tools/t3-fixture-replay/check.mjs",
                                  "conn/apps/server/crates/conn-mcp/tools.implemented",
                                  "conn/apps/gpui/crates/conn-assets/tests/new_test.rs",
                                  "contracts/target-notices/LICENSE"), set())

    def test_licence_and_notice_texts_alone_select_nothing_and_say_why(self):
        for path in (*UNEMBEDDED, *LEGAL_ELSEWHERE):
            with self.subTest(path=path):
                result = select(path)
                self.assertSelects(result, set())
                self.assertTrue(result["excluded"].get(path), path)
        reason = select(f"{ASSETS}/fonts/jetbrains-mono/OFL.txt")["excluded"]
        self.assertEqual(reason, {f"{ASSETS}/fonts/jetbrains-mono/OFL.txt": (
            'below RustEmbed #[folder = "assets/fonts/jetbrains-mono"] in conn/apps/gpui/crates/conn-assets/src/'
            "fonts.rs, but its filters (include ['*.ttf'], exclude []) leave it out of commander-darwin-arm64")})
        self.assertIn("names no such file and lists no folder",
                      select("conn/apps/gpui/vendor/gpui-pre-apple/LICENSE-APACHE")["excluded"][
                          "conn/apps/gpui/vendor/gpui-pre-apple/LICENSE-APACHE"])

    def test_shipped_neighbours_of_licence_texts_still_select(self):
        # Playwright's licence text ships inside injected.js, which conn-preview and conn-preview-driver include.
        self.assertSelects(select("conn/apps/server/crates/conn-preview/src/injected.js"), {*STATIONS, COMMANDER_MACOS})
        self.assertSelects(select("conn/apps/gpui/crates/conn-panel-files/assets/themes/ayu/ayu.json"),
                           {COMMANDER_MACOS})
        self.assertSelects(select(f"{ASSETS}/icons/superhero/manifest.json"), {COMMANDER_MACOS})
        # The same licence texts with a real carrier in the same diff: the carrier selects, the texts do not.
        result = select(FONT, f"{ASSETS}/fonts/jetbrains-mono/OFL.txt")
        self.assertSelects(result, {COMMANDER_MACOS})
        self.assertEqual({r.split(": ", 1)[0] for r in result["artifacts"][COMMANDER_MACOS]}, {FONT})

    def test_filter_both_directions_added_and_renamed_paths(self):
        files = f"{ASSETS}/icons/files"
        # Into the filter: a new or renamed path the `*.ttf`, `*.svg` or `*.png` filter takes selects.
        for path in (f"{ASSETS}/fonts/jetbrains-mono/OFL.ttf", f"{files}/new-type.svg", f"{ASSETS}/icons/brand/x.png",
                     f"{files}/nested/deeper.svg"):  # globset's `*` crosses folders, as rust-embed walks them
            with self.subTest(path=path):
                self.assertSelects(select(path), {COMMANDER_MACOS})
        # Out of the filter: added files the filters leave out select nothing, each excluded with why.
        for path in (f"{files}/NOTICE.txt", f"{files}/astro-color-light.svg.txt", f"{ASSETS}/icons/brand/logo.SVG",
                     f"{ASSETS}/fonts/jetbrains-mono/README.txt"):
            with self.subTest(path=path):
                result = select(path)
                self.assertSelects(result, set())
                self.assertIn("leave it out of commander-darwin-arm64", result["excluded"][path])
        # A rename out of the filter still selects by its old (embedded) path.
        result = select(f"{files}/astro-color-light.svg", f"{files}/astro-color-light.svg.txt")
        self.assertSelects(result, {COMMANDER_MACOS})

    def test_rust_embed_filters_are_on_for_the_mac_client_through_gpui_kit_assets(self):
        graph = rs.load_conn(ROOT)
        target = rs.RUST_TARGETS[COMMANDER_MACOS][0]
        self.assertIs(rs.embed_filters_on(graph, "conn/apps/gpui/crates/conn-app", target), True)
        # The only request for the feature: gpui-kit-assets' declaration, on every non-wasm target.
        ws = graph.workspace_of("conn/apps/gpui/crates/conn-app")
        requests = [(p["name"], d["target"]) for p in graph.documents[ws.key]["packages"] for d in p["dependencies"]
                    if d["name"] == rs.EMBED_CRATE and rs.EMBED_FILTER_FEATURE in d["features"]]
        self.assertEqual(requests, [("gpui-kit-assets", 'cfg(not(target_family = "wasm"))')])

    def test_a_packaged_file_inside_a_package_folder_is_not_shadowed(self):
        result = select("conn/apps/server/crates/conn-preview/chrome.json")
        self.assertSelects(result, STATIONS)
        self.assertIn("conn/apps/server/crates/conn-preview/chrome.json: copied into the release folder by "
                      "release-tarball.mjs", result["artifacts"][STATION_LINUX])

    def test_a_standalone_workspace_lockfile_is_compared_not_dropped(self):
        head = subprocess.run(["git", "rev-parse", "HEAD"], cwd=ROOT, capture_output=True, text=True,
                              check=True).stdout.strip()
        lock = "conn/apps/server/crates/conn-gateway-api/Cargo.lock"
        self.assertSelects(select(lock, base=head), set())  # no product resolves from this lockfile

    def test_every_tracked_package_file_outside_the_targets_is_placed(self):
        graph = rs.load_conn(ROOT)
        files = subprocess.run(["git", "ls-files", "conn", "contracts"], cwd=ROOT, capture_output=True,
                               text=True, check=True).stdout.split()
        outside = []
        for path in files:
            package = graph.package_of(path)
            if package is None or plan.test_path(path) or Path(path).name in ("Cargo.toml", "Cargo.lock"):
                continue
            compiled, why = rs.production_file(ROOT, package, graph.targets.get(package, []),
                                               graph.features.get(package, set()), path)
            if compiled is False and why.startswith("outside every production target"):
                outside.append(path)
        self.assertGreater(len(outside), 417)
        self.assertEqual(select(*outside, generated_unchanged=True)["uncertainties"], [])

    def test_hub_only_handler_and_served_document_select_the_hub(self):
        self.assertSelects(select("crates/gateway/src/api/gateway.rs"), {HUB}, {HUB})
        # Embedded and served by the Gateway; Conn's generated client is checked in, so only the Hub.
        self.assertSelects(select("docs/openapi.json"), {HUB}, {HUB})

    def test_dns_only_selects_the_dns_server_and_the_shared_zone_fans_out(self):
        dns = {DNS_LINUX}
        result = select("crates/dns/src/server.rs")
        self.assertSelects(result, dns, dns)
        self.assertEqual(result["artifacts"][DNS_LINUX], ["crates/dns/src/server.rs: release input of orbit-dns (plan.py)"])
        self.assertNotIn("nats", result["checks"])
        # The zone the Gateway builds and the agent and orbit-dns serve: every Orbit binary that links it.
        self.assertSelects(select("crates/vpn-zone/src/lib.rs"), {*HUB_AND_TECHNICIANS, DNS_LINUX},
                           {*HUB_AND_TECHNICIANS, DNS_LINUX})
        # The agent's own DNS server and orbit-dns's tests reach no DNS release.
        self.assertSelects(select("crates/agent-vpn/src/dns.rs"), {TECHNICIAN_LINUX, TECHNICIAN_DARWIN},
                           {TECHNICIAN_LINUX, TECHNICIAN_DARWIN})
        self.assertSelects(select("crates/dns/tests/standalone.rs"), set())

    def test_broker_handoff_selects_the_hub_and_technicians(self):
        # The Hub runs the handoff in-process for a local agentless broker; the Technician runs it on managed nodes.
        self.assertSelects(select("crates/broker-handoff/src/lib.rs"), HUB_AND_TECHNICIANS, HUB_AND_TECHNICIANS)

    def test_shared_runtime_selects_its_real_dependents(self):
        self.assertSelects(select("crates/proto/src/egress.rs"), HUB_AND_TECHNICIANS, HUB_AND_TECHNICIANS)
        self.assertSelects(select("crates/proto/src/lib.rs"), HUB_AND_TECHNICIANS | {rs.REMOTE_CONTROL}, HUB_AND_TECHNICIANS)
        # The wire types both products build: the Hub, the agent (through orbit-proto), Station and both
        # Commanders.
        result = select("contracts/gateway-operations/src/wire.rs")
        self.assertSelects(result, {*HUB_AND_TECHNICIANS, rs.REMOTE_CONTROL, *STATIONS, COMMANDER_MACOS, COMMANDER_IOS},
                           HUB_AND_TECHNICIANS)
        # The Hub's own wire types: the Hub, agent and Remote Control, no Station and no Commander.
        result = select("contracts/hub-operations/src/task.rs")
        self.assertSelects(result, HUB_AND_TECHNICIANS | {rs.REMOTE_CONTROL}, HUB_AND_TECHNICIANS)
        # A Conn core crate reaches both clients through the graph; conn-ws reaches the server too.
        self.assertSelects(select("conn/crates/conn-orbit/src/fleet.rs"), {COMMANDER_MACOS, COMMANDER_IOS})
        graph = rs.load_conn(ROOT)
        self.assertIn("conn/apps/server/crates/conn-server", graph.products({"conn/apps/server/crates/conn-ws"}))

    def test_schema_only_exporter_helper_with_identical_output_releases_nothing(self):
        result = select("contracts/gateway-operations/src/schema.rs", generated_unchanged=True)
        self.assertSelects(result, set(), HUB_AND_TECHNICIANS)  # today's control still names both binaries
        self.assertIn("contracts/gateway-operations/src/schema.rs", result["excluded"])
        self.assertSelects(select("contracts/gateway-openapi/src/lib.rs", generated_unchanged=True), set())
        # The agent reaches the shared crate through orbit-hub-operations, which orbit-proto re-exports.
        self.assertIn("orbit-hub-operations", (ROOT / "crates/proto/Cargo.toml").read_text())
        self.assertIn("orbit-gateway-operations", (ROOT / "contracts/hub-operations/Cargo.toml").read_text())

    def test_exporter_inputs_without_proof_are_uncertain(self):
        for path in ("contracts/gateway-openapi/src/lib.rs", "contracts/gateway-operations/src/schema.rs"):
            result = select(path)
            self.assertTrue(any(line.startswith(path) for line in result["uncertainties"]), result)
        # With the regenerated document in the diff, the document itself is the evidence.
        result = select("contracts/gateway-openapi/src/lib.rs", "docs/openapi.json")
        self.assertSelects(result, {HUB}, {HUB})

    def test_core_yaml_pin_releases_its_consumers_today_and_nothing_simulated(self):
        result = select(rs.CORE_YAML)
        self.assertSelects(result, HUB_AND_TECHNICIANS | {rs.REMOTE_CONTROL}, HUB_AND_TECHNICIANS)
        self.assertEqual(result["manifest_simulation"]["artifacts"], {})
        self.assertEqual(result["manifest_simulation"]["recipes"], {"core.yaml": ["changed"]})
        # Combined with a Station change, the simulation keeps the genuine build.
        result = select(rs.CORE_YAML, "conn/apps/server/helpers/sdk-host/index.mjs")
        self.assertEqual(set(result["manifest_simulation"]["artifacts"]), STATIONS)
        self.assertEqual(set(result["artifacts"]), STATIONS | HUB_AND_TECHNICIANS | {rs.REMOTE_CONTROL})

    def test_past_the_per_path_limit_the_simulation_still_removes_only_the_recipe(self):
        docs = [f"docs/bulk/page-{i:03}.mdx" for i in range(rs.PER_PATH_LIMIT + 1)]
        handler = "crates/gateway/src/api/gateway.rs"
        result = select(rs.CORE_YAML, handler, *docs)
        self.assertSelects(result, HUB_AND_TECHNICIANS | {rs.REMOTE_CONTROL}, HUB_AND_TECHNICIANS)
        self.assertEqual(result["manifest_simulation"]["artifacts"],
                         {HUB: ["orbit-gateway: release input in this diff (plan.py)"]})
        # The recipe is still named past the limit, so its reasons stay attributed.
        self.assertTrue(any(r.startswith(rs.CORE_YAML) for r in result["artifacts"][TECHNICIAN_LINUX]))
        self.assertEqual(select(rs.CORE_YAML, *docs)["manifest_simulation"]["artifacts"], {})

    def test_the_simulation_recomputes_orbit_without_the_recipe(self):
        calls = []
        real = rs.orbit_current

        def spy(root, paths, base, full):
            calls.append(set(paths))
            return real(root, paths, base, full)

        with mock.patch.object(rs, "orbit_current", spy):
            result = select(rs.CORE_YAML, "crates/proto/src/lib.rs")
        self.assertEqual(calls[-1], {"crates/proto/src/lib.rs"})
        self.assertEqual(set(result["manifest_simulation"]["artifacts"]), HUB_AND_TECHNICIANS | {rs.REMOTE_CONTROL})
        with mock.patch.object(rs, "orbit_current", spy):
            select("crates/proto/src/lib.rs")
        self.assertEqual(calls[-1], {"crates/proto/src/lib.rs"}, "no recipe: no second planner run")

    def test_an_unknown_base_and_unnamed_recipe_entries_fail_closed(self):
        with self.assertRaisesRegex(ValueError, "base '0{40}' is not a commit in this repository"):
            select("docs/concepts/vpn.mdx", base="0" * 40)
        err = io.StringIO()
        with mock.patch.object(rs, "run", return_value=str(ROOT).encode()), redirect_stdout(io.StringIO()), \
                mock.patch("sys.stderr", err):
            self.assertEqual(rs.main(["--base", "no-such-ref", "docs/concepts/vpn.mdx"]), 1)
        self.assertIn("release selection refused: base 'no-such-ref' is not a commit", err.getvalue())
        head = subprocess.run(["git", "rev-parse", "HEAD"], cwd=ROOT, capture_output=True, text=True,
                              check=True).stdout.strip()
        unnamed = {"core.yaml": "changed (PyYAML unavailable to name the entries)"}
        with mock.patch.object(rs, "recipe_changes", return_value=unnamed):
            simulated = select(rs.CORE_YAML, base=head)["manifest_simulation"]
        self.assertEqual(simulated["uncertainties"], [f"{rs.CORE_YAML}: {unnamed['core.yaml']}"])

    def test_unknown_and_unplaced_paths_fail_explicitly(self):
        for path in ("brand-new/thing.txt", "conn/apps/brand-new/main.rs", "crates/brand-new/src/lib.rs"):
            result = select(path)
            self.assertTrue(result["uncertainties"], path)
            self.assertTrue(all(line.startswith(path) for line in result["uncertainties"]), result)

    def test_orbit_macos_app_maps_to_orbit_darwin_arm64(self):
        self.assertSelects(select("apps/macos/Sources/OrbitApp/OrbitApp.swift"), {ORBIT_MACOS})
        self.assertSelects(select("apps/macos/Package.swift"), {ORBIT_MACOS})
        self.assertSelects(select("apps/macos/Tests/OrbitCoreTests/ModelsTests.swift"), set())
        self.assertSelects(
            select("apps/macos/Resources/Orbit.icns"),
            {ORBIT_MACOS, TECHNICIAN_LINUX, TECHNICIAN_DARWIN},
            current={TECHNICIAN_LINUX, TECHNICIAN_DARWIN},
        )
        self.assertSelects(
            select("scripts/package-orbit-agent-app.sh"),
            {TECHNICIAN_LINUX, TECHNICIAN_DARWIN},
            current={TECHNICIAN_LINUX, TECHNICIAN_DARWIN},
        )

    def test_manifests_lockfiles_and_release_workflows_need_a_base(self):
        for path in ("conn/Cargo.lock", "Cargo.lock", "crates/gateway/Cargo.toml",
                     ".github/workflows/conn-server-release.yml", ".github/workflows/ci.yml"):
            self.assertTrue(select(path)["uncertainties"], path)
        # Conservative while uncertain: the workspace's products stay selected.
        self.assertEqual(set(select("conn/Cargo.lock")["artifacts"]), {COMMANDER_MACOS, COMMANDER_IOS})

    def test_with_base_head_an_unchanged_lockfile_selects_nothing(self):
        head = subprocess.run(["git", "rev-parse", "HEAD"], cwd=ROOT, capture_output=True, text=True,
                              check=True).stdout.strip()
        if subprocess.run(["git", "diff", "--quiet", "HEAD", "--", "conn/Cargo.lock", "conn/Cargo.toml",
                           ".github/workflows/conn-server-release.yml"], cwd=ROOT).returncode:
            self.skipTest("working tree differs from HEAD in the compared files")
        result = select("conn/Cargo.lock", ".github/workflows/conn-server-release.yml",
                        "conn/crates/conn-orbit/Cargo.toml", "conn/apps/server/Cargo.toml", base=head)
        self.assertSelects(result, set())

    def test_current_releases_are_exactly_todays_planner(self):
        for paths in (["crates/proto/src/lib.rs"], ["crates/gateway/src/api/gateway.rs"], [rs.CORE_YAML],
                      ["conn/apps/server/crates/conn-server/src/main.rs"], ["docs/concepts/vpn.mdx"],
                      ["contracts/gateway-operations/src/schema.rs"]):
            orbit, selection = plan.plan_paths(ROOT, set(paths))
            outputs = plan.outputs(orbit, selection)
            expected = [a for b in json.loads(outputs["releases"]) for a in rs.BINARY_ARTIFACTS[b]]
            result = select(*paths, generated_unchanged=True)
            if result["station_linux"]["selected"]:  # station-linux.yml's main release, beside ci.yml's
                expected.append(STATION_LINUX)
            self.assertEqual(set(result["current_releases"]), set(expected), paths)
            self.assertEqual(result["checks"], json.loads(outputs["selected"]), paths)

    def test_the_target_never_drops_a_current_release_without_saying_why(self):
        for paths in (["crates/proto/src/lib.rs"], [rs.CORE_YAML], ["docs/openapi.json"],
                      ["contracts/gateway-operations/src/wire.rs"], ["crates/agent/src/main.rs"]):
            result = select(*paths)
            missing = set(result["current_releases"]) - set(result["artifacts"])
            self.assertFalse(missing and not result["excluded"], (paths, missing))


@real_graph
class CommandLineTests(unittest.TestCase):
    def test_exit_status_follows_uncertainty(self):
        out = io.StringIO()
        with mock.patch.object(rs, "run", return_value=str(ROOT).encode()), redirect_stdout(out):
            self.assertEqual(rs.main(["docs/concepts/vpn.mdx"]), 0)
        self.assertEqual(json.loads(out.getvalue())["artifacts"], {})
        with mock.patch.object(rs, "run", return_value=str(ROOT).encode()), redirect_stdout(io.StringIO()):
            self.assertEqual(rs.main(["brand-new/thing.txt"]), 1)


def no_graph():
    raise AssertionError("this case must place every path without Conn's Cargo graphs")


class StationLinuxOfflineTests(unittest.TestCase):
    """The Linux Station decision for paths placed without Cargo: always run, also in the plan job."""

    def station(self, *paths, **options):
        return rs.station_linux(ROOT, list(paths), graph=no_graph, **options)

    def test_its_own_workflows_and_verifier_select_it(self):
        for path in (".github/workflows/station-linux.yml", ".github/workflows/station-linux-build.yml",
                     ".github/workflows/conn-server-linux.yml", ".github/workflows/conn-server-linux-build.yml"):
            result = self.station(path)
            self.assertTrue(result["selected"], path)
            self.assertTrue(any(reason.startswith(f"{path}:") for reason in result["reasons"]), result)
        self.assertEqual(rs.PACKAGING[f"{rs.SERVER}/tools/release/station-verify.sh"][0], (STATION_LINUX,))
        for path in (".github/workflows/station-linux.yml", ".github/workflows/station-linux-build.yml",
                     f"{rs.SERVER}/tools/release/station-verify.sh"):
            self.assertTrue((ROOT / path).exists(), path)

    def test_ci_definitions_the_selector_and_unknown_paths_select_it_conservatively(self):
        for path in ("tools/ci-plan/github.py", "tools/ci-plan/release_selection.py", ".github/workflows/ci.yml",
                     "brand-new/thing.txt"):
            result = self.station(path)
            self.assertTrue(result["selected"], path)
            self.assertTrue(any("conservatively" in r or "every check runs cold" in r for r in result["reasons"]), result)

    def test_the_release_workflow_selects_it_unless_its_linux_job_is_unchanged(self):
        path = ".github/workflows/conn-server-release.yml"
        without_base = self.station(path)
        self.assertTrue(without_base["selected"])
        self.assertTrue(any("uncertain" in r for r in without_base["reasons"]))
        if subprocess.run(["git", "diff", "--quiet", "HEAD", "--", path], cwd=ROOT).returncode:
            self.skipTest("working tree differs from HEAD in the release workflow")
        self.assertEqual(self.station(path, base="HEAD"), {"selected": False, "reasons": []})

    def test_orbit_only_docs_only_and_orbit_app_changes_do_not_select_it(self):
        for paths in (["docs/concepts/vpn.mdx", "README.md"], ["crates/gateway/src/lib.rs"],
                      ["apps/macos/Sources/OrbitApp/OrbitApp.swift"], ["AGENTS.orbit.md"]):
            self.assertEqual(self.station(*paths), {"selected": False, "reasons": []}, paths)
        # Orbit's own instructions: ordinary prose, not one of the exemptions no checks input may name.
        self.assertFalse(surfaces.is_prose("AGENTS.orbit.md"))

    def test_only_doubts_of_the_conn_rules_or_its_release_workflows_count(self):
        result = rs.Result()
        result.uncertain("apps/macos/x.swift", "Orbit.app has no release job")
        before = list(result.uncertainties)
        selection = surfaces.Selection()
        self.assertFalse(rs._station_verdict(result, before, selection)["selected"])
        result.uncertain("conn/apps/server/new.file", "no rule places it")
        self.assertTrue(rs._station_verdict(result, before, selection)["selected"])
        workflow = rs.Result()
        workflow.uncertain(".github/workflows/conn-server-release.yml", "give a base")
        self.assertTrue(rs._station_verdict(workflow, list(workflow.uncertainties), selection)["selected"])
        self.assertTrue(rs._station_verdict(rs.Result(), [], surfaces.Selection(unknown=["x"]))["selected"])
        # Unknown Conn paths are the Conn rules' to place.
        self.assertFalse(rs._station_verdict(rs.Result(), [], surfaces.Selection(unknown=["conn/x"]))["selected"])
        self.assertTrue(rs._station_verdict(rs.Result(), [], surfaces.Selection(full=["CI"], clean=True))["selected"])
        # A check-coverage fallback alone (every check, warm) is no release input.
        self.assertFalse(rs._station_verdict(rs.Result(), [], surfaces.Selection(full=["no check"]))["selected"])
        self.assertEqual(rs.STATION_WORKFLOWS, (".github/workflows/conn-server-release.yml",))


class RehearsalSwitchTests(unittest.TestCase):
    """builds-rehearsal is its own switch: the production release a main push would make follows
    builds-main alone, whatever the rehearsal switch says."""

    PATH = ".github/workflows/station-linux.yml"  # placed without Cargo, and selects the Linux Station

    def select_with(self, main, rehearsal):
        import tempfile
        with tempfile.TemporaryDirectory() as folder:
            switches = Path(folder) / "publishing.json"
            switches.write_text(json.dumps({"builds-main": main, "builds-rehearsal": rehearsal,
                                            "static-php": False, "core-yaml-nightly": False}))
            with mock.patch.object(rs.publishing, "FILE", switches):
                return rs.select(ROOT, [self.PATH])

    def test_rehearsal_on_with_builds_main_off_releases_nothing_to_production(self):
        result = self.select_with(main=False, rehearsal=True)
        self.assertEqual(result["uncertainties"], [])
        self.assertTrue(result["station_linux"]["selected"])
        self.assertFalse(result["current_publish"])
        self.assertNotIn(STATION_LINUX, result["current_releases"])

    def test_the_rehearsal_switch_never_changes_the_production_selection(self):
        for main in (True, False):
            with self.subTest(builds_main=main):
                off, on = self.select_with(main, False), self.select_with(main, True)
                for key in ("current_releases", "current_publish", "artifacts", "station_linux"):
                    self.assertEqual(off[key], on[key], key)
                self.assertEqual(STATION_LINUX in on["current_releases"], main)


@real_graph
class StationLinuxGraphTests(unittest.TestCase):
    """The Linux Station decision on this tree's real Cargo graphs, and its agreement with select()."""

    STATION_ONLY = (
        "conn/apps/server/crates/conn-server/src/main.rs",
        "conn/apps/server/helpers/sdk-host/index.mjs",
        "conn/apps/server/helpers/sdk-host/package-lock.json",  # the SDK pin
        "conn/apps/server/crates/conn-preview/chrome.json",  # the Chrome pin
        rs.TARBALL, f"{rs.SERVER}/tools/sealed-env.mjs", f"{rs.SERVER}/tools/release/release.mjs",
        f"{rs.SERVER}/tools/release/release-lib.mjs", f"{rs.SERVER}/tools/release/station-verify.sh",
        ".github/workflows/station-linux.yml",
    )
    NOT_SELECTED = (
        ("docs/concepts/vpn.mdx",), ("conn/docs/index.mdx",), ("conn/apps/server/docs/status.md",),
        ("conn/apps/gpui/crates/conn-app/src/main.rs",), (f"{rs.SERVER}/tools/macos-app.sh",),
        (f"{rs.SERVER}/tools/release/sign-macos.sh",), ("conn/apps/gpui/icons/Conn.icns",),
        ("conn/apps/ios/Conn/ConnApp.swift",), ("crates/gateway/src/api/gateway.rs",),
        ("crates/gateway/src/api/conn_profiles_tests.rs", "conn/crates/conn-orbit/src/held_session/tests.rs"),
        (f"{rs.SERVER}/tools/release/release.test.mjs",),
    )

    def agree(self, paths):
        alone = rs.station_linux(ROOT, list(paths))
        whole = select(*paths)
        self.assertEqual(alone["selected"], whole["station_linux"]["selected"], paths)
        return alone, whole

    def test_station_only_changes_select_it_and_a_main_push_publishes_it(self):
        for path in self.STATION_ONLY:
            alone, whole = self.agree((path,))
            self.assertTrue(alone["selected"], path)
            # The original omission: a Station-only change released nothing on main.
            self.assertIn(STATION_LINUX, whole["current_releases"], path)

    def test_mixed_changes_select_it_beside_the_orbit_binaries(self):
        alone, whole = self.agree(("conn/apps/server/crates/conn-server/src/main.rs", "crates/gateway/src/api/gateway.rs"))
        self.assertTrue(alone["selected"])
        self.assertLessEqual({HUB, STATION_LINUX}, set(whole["current_releases"]))
        # Shared contract inputs that conn-server builds select it too.
        alone, _ = self.agree(("contracts/github-pr/src/lib.rs",))
        self.assertTrue(alone["selected"])

    def test_mac_only_docs_only_test_only_and_orbit_only_controls_do_not(self):
        for paths in self.NOT_SELECTED:
            alone, whole = self.agree(paths)
            self.assertFalse(alone["selected"], (paths, alone))
            self.assertNotIn(STATION_LINUX, whole["current_releases"], paths)

    def test_deleted_and_renamed_sources_select_it(self):
        # git diff --no-renames gives both endpoints of a rename; a deleted source no longer exists.
        gone = "conn/apps/server/crates/conn-server/src/removed_for_the_test.rs"
        self.assertFalse((ROOT / gone).exists())
        alone, _ = self.agree((gone, "conn/apps/server/crates/conn-server/src/main.rs"))
        self.assertTrue(alone["selected"])
        alone, _ = self.agree((gone,))
        self.assertTrue(alone["selected"], alone)

    def test_the_station_plan_shares_one_graph_load(self):
        import station
        loads = []
        real = rs.load_conn

        def counting(root):
            loads.append(root)
            return real(root)

        head = subprocess.run(["git", "rev-parse", "HEAD"], cwd=ROOT, capture_output=True, text=True, check=True).stdout.strip()
        with mock.patch.object(rs, "load_conn", counting), \
                mock.patch.object(plan, "changed_paths", return_value={"conn/apps/server/crates/conn-server/src/main.rs"}):
            orbit, selection, decision = station.decide(ROOT, head)
        self.assertTrue(decision["selected"])
        self.assertEqual(len(loads), 1)
        self.assertIn("station-linux", json.loads(station.plan_outputs(orbit, selection, decision)["selected"]))


if __name__ == "__main__":
    unittest.main()
