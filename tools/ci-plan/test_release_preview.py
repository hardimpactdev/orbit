"""The release preview on the real repository graph: synthetic commits over this tree's base, a fictional
previous manifest and evidence (release_preview_fixture.py). Each expectation is written by hand.

This is the full regression suite: it runs the real selector (`cargo metadata --locked` on every graph, so
the crates must be available) and takes about two minutes, so it runs only when ORBIT_TEST_RELEASE_GRAPH=1.
ORBIT_TEST_RELEASE_PREVIEW_EXPORTER=1 also compiles and runs the real exporter. The always-run, offline
proof of the preview's rules is test_release_preview_offline.py."""

import contextlib
import io
from pathlib import Path
import json
import os
import subprocess
import unittest

import release_preview as rp
import release_preview_fixture as fx

BASE = subprocess.run(["git", "rev-parse", "HEAD"], cwd=fx.REPOSITORY, check=True,
                      capture_output=True, text=True).stdout.strip()
EVERY = sorted([fx.HUB, *fx.TECHNICIANS, fx.DNS, *fx.STATIONS, *fx.COMMANDERS, fx.ORBIT_APP])
CADDY_ROLES = ["app-dev", "app-prod", "ingress", "websocket"]
real_graph = unittest.skipUnless(os.environ.get("ORBIT_TEST_RELEASE_GRAPH") == "1",
                                 "runs the real selector on the Cargo graphs; set ORBIT_TEST_RELEASE_GRAPH=1")


def exporter(passes):
    """A stand-in for the candidate's exporter check (the real one compiles; see RealExporterTests)."""
    def stand_in(root):
        stand_in.calls.append(root)
        return passes
    stand_in.calls = []
    return stand_in


def scenario(spec, **options):
    options.setdefault("export", exporter(True))
    return fx.scenario(fx.SCENARIOS[spec] if isinstance(spec, str) else spec, BASE, **options)


def rebuilt(result):
    return fx.affected(result["preview"])


@real_graph
class ScenarioTests(unittest.TestCase):
    def check_release(self, result, expected):
        """Exactly `expected` rebuilt at the shared version; every other entry carried byte for byte."""
        prior = result["manifest"]["artifacts"]
        proposed = result["preview"]["release"]["proposed"]
        self.assertEqual(rebuilt(result), sorted(expected))
        self.assertEqual(sorted(proposed["artifacts"]), EVERY)
        for name, entry in proposed["artifacts"].items():
            if name in expected:
                self.assertEqual(entry["version"], fx.VERSION)
                self.assertTrue(entry["ref"].endswith("@sha256:" + entry["sha256"]))
                self.assertNotEqual(entry["sha256"], prior[name]["sha256"])
            else:
                self.assertEqual(entry, prior[name])
        self.assertEqual(proposed["source_commit"], result["commits"][-1])

    def test_ios_only_rebuilds_the_iphone_app_and_reuses_the_older_recipe_reference(self):
        result = scenario("ios-only")
        self.check_release(result, ["commander-ios-arm64"])
        recipe = result["preview"]["release"]["proposed"]["recipe"]
        self.assertEqual(recipe, result["manifest"]["recipe"])
        self.assertNotEqual(recipe["revision"], result["preview"]["base"])  # not the diff base

    def test_station_installer_input_rebuilds_both_stations_only(self):
        result = scenario("station-installer-input")
        self.check_release(result, fx.STATIONS)
        self.assertFalse(result["preview"]["recipe"]["changed"])

    def test_the_mac_icon_rebuilds_both_mac_bundles_only_with_no_ci_check(self):
        for target in rp.TARGETS:
            result = scenario("mac-icon-packaging", target=target)
            self.check_release(result, ["commander-darwin-arm64", "station-darwin-arm64"])
            release = result["preview"]["release"]
            self.assertEqual(result["preview"]["selection"]["checks"], ["lint"])
            self.assertEqual(release["required"], [{"name": "lint", "platforms": [], "roles": []}])
            self.assertEqual(release["proposed"]["recipe"], result["manifest"]["recipe"])

    def test_an_embedded_font_rebuilds_only_the_mac_client_in_both_targets(self):
        for target in rp.TARGETS:
            result = scenario("embedded-font", target=target)
            self.check_release(result, ["commander-darwin-arm64"])
            row = result["preview"]["release"]["versions"]
            reasons = next(r["reasons"] for r in row if r["artifact"] == "commander-darwin-arm64")
            self.assertTrue(any("RustEmbed" in r and "JetBrainsMono[wght].ttf" in r for r in reasons), reasons)
            self.assertEqual(result["preview"]["selection"]["uncertainties"], [])

    def test_embedded_icon_deletion_and_addition_rebuild_only_the_mac_client(self):
        result = scenario("embedded-icons-delete-and-add")
        self.check_release(result, ["commander-darwin-arm64"])
        self.assertIn(f"{fx.ASSETS}/icons/brand/claude.svg", result["preview"]["paths"])

    def test_a_renamed_embedded_folder_places_its_old_paths_by_the_base_declaration(self):
        result = scenario("embedded-folder-renamed")
        self.check_release(result, ["commander-darwin-arm64"])
        reasons = next(r["reasons"] for r in result["preview"]["release"]["versions"]
                       if r["artifact"] == "commander-darwin-arm64")
        excluded = result["preview"]["selection"]["excluded"]
        for name in fx.FONT_FILES:
            for path in (f"{fx.FONTS}/{name}", f"{fx.ASSETS}/fonts/jetbrains_mono/{name}"):
                if name.endswith(".ttf"):  # the base's folder places the old path, the candidate's the new
                    self.assertTrue(any(r.startswith(f"{path}: ") for r in reasons), path)
                else:  # both declarations' `*.ttf` filter leaves the licence texts out, by an explicit reason
                    self.assertFalse(any(r.startswith(f"{path}: ") for r in reasons), path)
                    self.assertIn("leave it out of commander-darwin-arm64", excluded[path])

    def test_licence_notice_and_docs_texts_alone_rebuild_nothing_in_either_target(self):
        for target in rp.TARGETS:
            result = scenario("licence-and-docs-only", target=target)
            preview = result["preview"]
            self.assertIsNone(preview["release"], preview["selection"]["artifacts"])
            self.assertEqual(preview["reason"], "no recipe change and no shipped change")
            self.assertEqual(preview["selection"]["uncertainties"], [])
            excluded = preview["selection"]["excluded"]
            for path in (*fx.UNSHIPPED_LEGAL, fx.ADDED_NOTICE):
                self.assertIn(path, preview["paths"])
                self.assertTrue(excluded.get(path), path)  # every exclusion says why

    def test_an_icon_renamed_out_of_the_filter_rebuilds_the_mac_client_by_its_old_path(self):
        result = scenario("embedded-icon-renamed-out-of-filter")
        self.check_release(result, ["commander-darwin-arm64"])
        reasons = next(r["reasons"] for r in result["preview"]["release"]["versions"]
                       if r["artifact"] == "commander-darwin-arm64")
        old = f"{fx.ASSETS}/icons/files/astro-color-light.svg"
        new = f"{old}.txt"
        self.assertTrue(all(r.startswith(f"{old}: embedded by RustEmbed") for r in reasons), reasons)
        self.assertIn("leave it out", result["preview"]["selection"]["excluded"][new])

    def test_a_licence_renamed_into_the_filter_rebuilds_the_mac_client_by_its_new_path(self):
        result = scenario("licence-renamed-into-filter")
        self.check_release(result, ["commander-darwin-arm64"])
        reasons = next(r["reasons"] for r in result["preview"]["release"]["versions"]
                       if r["artifact"] == "commander-darwin-arm64")
        self.assertTrue(all(r.startswith(f"{fx.FONTS}/OFL.ttf: embedded by RustEmbed") for r in reasons), reasons)
        self.assertIn(f"{fx.FONTS}/OFL.txt", result["preview"]["selection"]["excluded"])

    def test_the_station_chrome_pin_inside_a_package_folder_rebuilds_both_stations(self):
        self.check_release(scenario("station-chrome-pin"), fx.STATIONS)

    def test_hub_handler_rebuilds_the_hub_only(self):
        self.check_release(scenario("hub-handler"), [fx.HUB])

    def test_dns_only_rebuilds_the_linux_dns_server_only(self):
        result = scenario("dns-only")
        self.check_release(result, [fx.DNS])
        dns = next(r for r in result["preview"]["release"]["versions"] if r["artifact"] == fx.DNS)
        self.assertEqual(dns["reasons"], ["crates/dns/src/server.rs: release input of orbit-dns (plan.py)"])

    def test_the_shared_vpn_zone_rebuilds_the_hub_both_technicians_and_dns(self):
        self.check_release(scenario("vpn-zone-shared"), [fx.HUB, *fx.TECHNICIANS, fx.DNS])

    def test_shared_operation_runtime_rebuilds_its_real_consumers(self):
        result = scenario("shared-operation-runtime")
        self.check_release(result, [fx.HUB, *fx.TECHNICIANS, *fx.STATIONS, *fx.COMMANDERS])

    def test_exporter_helper_with_identical_verified_output_releases_nothing(self):
        export = exporter(True)
        preview = scenario("exporter-unchanged-output", export=export)["preview"]
        self.assertTrue(export.calls)  # the exporter input changed, so the exporter had to run
        self.assertEqual(preview["generated"]["proof"], "exporter --check passed at the candidate")
        self.assertIsNone(preview["release"])

    def test_exporter_helper_whose_output_is_not_verified_refuses(self):
        with self.assertRaisesRegex(rp.PreviewError, "uncertain"):
            scenario("exporter-unchanged-output", export=exporter(False))

    def test_served_document_change_rebuilds_the_hub(self):
        result = scenario("served-document")
        self.assertFalse(result["preview"]["generated"]["unchanged"])
        self.check_release(result, [fx.HUB])

    def test_docs_only_is_empty_and_needs_no_evidence(self):
        with fx.prepared(fx.SCENARIOS["docs-only"], BASE) as (repo, _, manifest, _nodes, _commits):
            preview = rp.preview(repo, manifest, None, fx.VERSION)
        self.assertIsNone(preview["release"])
        self.assertEqual(preview["reason"], "no recipe change and no shipped change")

    def test_station_pin_control_rebuilds_hub_and_technicians_today_but_only_the_recipe_in_phase7(self):
        today = scenario("recipe-station-pin")
        self.check_release(today, [fx.HUB, *fx.TECHNICIANS])  # the recipe is compiled in today
        recipe = today["preview"]["release"]["proposed"]["recipe"]
        self.assertEqual(recipe["revision"], today["commits"][-1])
        self.assertEqual([p["package"] for p in today["preview"]["recipe"]["packages"]], ["conn-server"])
        target = scenario("recipe-station-pin", target="phase7-simulated")
        self.check_release(target, [])
        self.assertEqual(target["preview"]["release"]["kind"], "recipe-only")
        self.assertEqual(target["preview"]["release"]["proposed"]["recipe"], recipe)

    def test_caddy_pin_needs_its_role_checks_and_places_the_change_on_nodes(self):
        result = scenario("recipe-caddy-pin")
        self.check_release(result, [fx.HUB, *fx.TECHNICIANS])
        required = {c["name"]: c for c in result["preview"]["release"]["required"]}
        self.assertEqual(required["ingress-tls-routing"],
                         {"name": "ingress-tls-routing", "platforms": ["linux-x86_64"], "roles": CADDY_ROLES})
        self.assertEqual(required["doctor"]["roles"], CADDY_ROLES)
        statuses = {row["node"]: row["status"] for row in result["preview"]["nodes"]}
        self.assertEqual(statuses, {"edge-1": "drift", "dev-1": "current", "ws-1": "already-proposed",
                                    "db-1": "unrelated"})

    def compare_targets(self, name, today, simulated):
        """Both targets of one scenario: exactly the expected rebuilds, the same recipe and the same proofs;
        the phase 7 target drops only artifacts whose every reason is the compiled-in recipe."""
        real, target = scenario(name), scenario(name, target="phase7-simulated")
        self.check_release(real, today)
        self.check_release(target, simulated)
        real_release, target_release = real["preview"]["release"], target["preview"]["release"]
        self.assertEqual(target_release["kind"], "artifacts")
        self.assertEqual(target_release["proposed"]["recipe"], real_release["proposed"]["recipe"])
        self.assertEqual(target_release["required"], real_release["required"])
        reasons = {row["artifact"]: row["reasons"] for row in real_release["versions"]}
        for artifact in set(today) - set(simulated):
            self.assertTrue(reasons[artifact] and all(r.startswith(rp.RECIPE) for r in reasons[artifact]),
                            (artifact, reasons[artifact]))
        for row in target_release["versions"]:
            self.assertFalse(any(r.startswith(rp.RECIPE) for r in row["reasons"]), row)
        return real, target

    def test_a_gateway_manifest_alone_rebuilds_the_hub_in_both_targets(self):
        real, target = self.compare_targets("gateway-manifest-only", [fx.HUB], [fx.HUB])
        self.assertFalse(real["preview"]["recipe"]["changed"])
        self.assertEqual(target["preview"]["selection"]["manifest_simulation"]["artifacts"],
                         {fx.HUB: ["orbit-gateway: resolved release inputs or manifests differ from base (plan.py)"]})

    def test_a_gateway_manifest_with_a_caddy_pin_keeps_the_hub_in_phase7(self):
        real, _ = self.compare_targets("gateway-manifest-and-caddy-pin", [fx.HUB, *fx.TECHNICIANS], [fx.HUB])
        self.assertEqual([p["package"] for p in real["preview"]["recipe"]["packages"]], ["caddy"])
        required = {c["name"]: c for c in real["preview"]["release"]["required"]}
        self.assertEqual(required["ingress-tls-routing"]["roles"], CADDY_ROLES)
        hub = next(r for r in real["preview"]["release"]["versions"] if r["artifact"] == fx.HUB)
        self.assertEqual(len(hub["reasons"]), 2, hub)  # the recipe and the manifest, both named

    def test_a_workspace_version_with_a_caddy_pin_keeps_every_orbit_binary_in_phase7(self):
        self.compare_targets("workspace-version-and-caddy-pin", [fx.HUB, *fx.TECHNICIANS, fx.DNS],
                             [fx.HUB, *fx.TECHNICIANS, fx.DNS])

    def test_retry_compares_with_the_last_success_not_the_failed_attempt(self):
        result = scenario("retry-after-failed-attempt")
        self.check_release(result, ["commander-ios-arm64", fx.HUB])
        self.assertEqual(result["preview"]["base"], result["manifest"]["source_commit"])
        self.assertNotIn(result["preview"]["base"], result["commits"])
        self.assertEqual(result["preview"]["paths"], ["conn/apps/ios/Conn/BodyCount.swift",
                                                       "crates/gateway/src/api/activity.rs"])

    def test_a_repeat_run_gives_identical_bytes(self):
        spec = fx.SCENARIOS["recipe-caddy-pin"]
        first, second = (scenario(spec, fresh=True) for _ in range(2))
        self.assertEqual(first["commits"], second["commits"])
        self.assertEqual(rp.canonical(first["preview"]), rp.canonical(second["preview"]))


def setting(path, value):
    def tamper(kind, document, repo):
        if kind == path[0]:
            target = document
            for key in path[1:-1]:
                target = target[key]
            if value is DELETE:
                del target[path[-1]]
            else:
                target[path[-1]] = value(target[path[-1]], repo) if callable(value) else value
        return document
    return tamper


DELETE = object()


def other_commit(_, repo):
    """A commit with the base's tree that the candidate does not descend from."""
    return fx.run(repo, "commit-tree", f"{BASE}^{{tree}}", "-p", BASE, "-m", "elsewhere")


def later_recipe(_, repo):
    """The candidate's recipe: a real blob, but not the one the previous release shipped."""
    head = fx.run(repo, "rev-parse", "HEAD")
    return {"revision": head, "path": rp.RECIPE, "sha256": rp.sha256(rp.blob(repo, head, rp.RECIPE))}


def drop_roles(checks, _):
    return [c | {"roles": [r for r in c["roles"] if r != "ingress"]} for c in checks]


def move_darwin_to_linux(checks, _):
    return [c | {"platform": "linux-x86_64"} if c["name"] == "smoke-darwin-arm64" else c for c in checks]


def fail_one(checks, _):
    return [c | {"result": "fail"} if c["name"] == "ingress-tls-routing" else c for c in checks]


@real_graph
class RefusalTests(unittest.TestCase):
    """Each missing, failed, uncertain or mismatched input refuses the preview."""

    def refuses(self, tamper, pattern, name="recipe-caddy-pin"):
        with self.assertRaisesRegex(rp.PreviewError, pattern):
            scenario(name, tamper=tamper)

    def test_manifest_refusals(self):
        cases = [
            (("manifest", "outcome"), "failed", "not a successful release"),
            (("manifest", "artifacts", "station-darwin-arm64"), DELETE, "incomplete artifacts"),
            (("manifest", "recipe", "sha256"), "0" * 64, "do not have SHA-256"),
            (("manifest", "artifacts", fx.HUB, "ref"), "fixture:hub/latest", "not immutable"),
            (("manifest", "source_commit"), "1" * 40, "not a full commit id"),
            (("manifest", "source_commit"), other_commit, "not an ancestor"),
            (("manifest", "version"), "1.4.0", "not a fictional"),
        ]
        for path, value, pattern in cases:
            with self.subTest(path=path, pattern=pattern):
                self.refuses(setting(path, value), pattern, name="ios-only")
        self.refuses(setting(("manifest", "recipe"), later_recipe), "not the recipe at its source commit")

    def test_evidence_refusals(self):
        cases = [
            (("evidence", "result"), "fail", "result is 'fail'"),
            (("evidence", "checks"), fail_one, "ingress-tls-routing is 'fail'"),
            (("evidence", "checks"), [], "digests alone are not evidence"),
            (("evidence", "recipe", "revision"), lambda _, repo: BASE, "do not have SHA-256|different recipe"),
            (("evidence", "recipe", "sha256"), "f" * 64, "do not have SHA-256"),
            (("evidence", "artifacts", "station-linux-x86_64", "sha256"), "a" * 64, "station-linux-x86_64 was tested"),
            (("evidence", "artifacts", "commander-ios-arm64"), DELETE, "does not cover every proposed artifact"),
            (("evidence", "checks"), drop_roles, "did not cover roles \\['ingress'\\]"),
            (("evidence", "checks"), move_darwin_to_linux, "on 'linux-x86_64'"),
        ]
        for path, value, pattern in cases:
            with self.subTest(path=path, pattern=pattern):
                self.refuses(setting(path, value), pattern)

    def test_the_evidence_must_bind_the_new_recipe_not_the_previous_one(self):
        def previous_recipe(kind, document, repo):
            if kind == "manifest":
                previous_recipe.recipe = dict(document["recipe"])
            if kind == "evidence":
                document["recipe"] = previous_recipe.recipe
            return document
        self.refuses(previous_recipe, "tested a different recipe")

    def test_missing_inputs_version_and_dirty_checkout(self):
        with fx.prepared(fx.SCENARIOS["hub-handler"], BASE) as (repo, scratch, manifest, _nodes, _commits):
            for args, pattern in [
                ((None, None, fx.VERSION), "missing previous manifest"),
                ((manifest, None, fx.VERSION), "missing compatibility evidence"),
                ((manifest, None, "1.0.0"), "not a fictional"),
                ((manifest, None, fx.PREVIOUS), "already used"),
                ((manifest, scratch / "absent.json", fx.VERSION), "No such file"),
            ]:
                with self.subTest(pattern=pattern):
                    with self.assertRaisesRegex(rp.PreviewError, pattern):
                        rp.preview(repo, *args)
            (repo / "stray.txt").write_text("x")
            with self.assertRaisesRegex(rp.PreviewError, "untracked"):
                rp.draft(repo, manifest, fx.VERSION)

    def test_a_deleted_recipe_or_an_uncertain_path_refuses(self):
        for spec, pattern in [
            ({"commits": [("drop recipe", {rp.RECIPE: None})]}, "the candidate has no crates/core-yaml/core.yaml"),
            ({"commits": [("unknown top-level", {"brand-new/thing.txt": fx.appended("x\n")})]}, "uncertain"),
        ]:
            with self.subTest(pattern=pattern):
                with self.assertRaisesRegex(rp.PreviewError, pattern):
                    scenario(spec)


    def test_an_unclassified_package_file_refuses_rather_than_passing_empty(self):
        icon = fx.copy_of(f"{fx.FONTS}/JetBrainsMono[wght].ttf")
        for path in (f"{fx.ASSETS}/fonts/inter/Inter.ttf",  # beside the embedded fonts, under no folder
                     "conn/apps/server/crates/conn-server/data/defaults.toml"):
            with self.subTest(path=path):
                with self.assertRaisesRegex(rp.PreviewError, "uncertain"):
                    scenario({"commits": [("unclassified package file", {path: icon})]})

    def test_a_lockfile_cargo_rejects_refuses(self):
        corrupt = fx.replaced("3bd1574e617a9a6c1f8f8181bd7e841e1f20e4277607ef28945765188d6284d4", "0" * 64)
        with self.assertRaisesRegex(rp.PreviewError, "^selection failed: .*cargo"):  # cargo explains on stderr
            scenario({"commits": [("corrupt lockfile", {"Cargo.lock": corrupt})]}, fresh=True)

    def test_a_shallow_clone_names_the_missing_history(self):
        with fx.prepared(fx.SCENARIOS["hub-handler"], BASE) as (repo, scratch, manifest, _nodes, _commits):
            shallow = scratch / "shallow"
            fx.run(scratch, "clone", "--quiet", "--depth", "1", f"file://{repo}", str(shallow))
            with self.assertRaisesRegex(rp.PreviewError, "not a full commit id here .*shallow"):
                rp.draft(shallow, manifest, fx.VERSION)


class RealTreeRoleTableTests(unittest.TestCase):
    """Always-on check (no Cargo graph needed) so role-table edits fail on the introducing PR
    instead of surfacing later only inside `@real_graph` Station merge groups."""

    def test_package_roles_follow_the_agents_role_table(self):
        every, mapped = rp.package_roles(fx.REPOSITORY, BASE)
        self.assertTrue(every)
        self.assertEqual(every, sorted(set(every)))
        self.assertEqual(mapped["caddy"], CADDY_ROLES)
        self.assertEqual(set(mapped), set(rp.PACKAGE_PARTS))
        for package, roles in mapped.items():
            self.assertTrue(roles, package)
            self.assertTrue(set(roles).issubset(every), f"{package}: {roles} not subset of {every}")


@real_graph
class InterfaceTests(unittest.TestCase):
    def test_generated_unchanged_is_computed_never_taken_from_the_caller(self):
        import release_selection
        seen = []

        def spy(root, paths, *, generated_unchanged, base):
            seen.append(generated_unchanged)
            return release_selection.select(root, paths, generated_unchanged=generated_unchanged, base=base)

        for name, expected in [("exporter-unchanged-output", True), ("served-document", False)]:
            with fx.prepared(fx.SCENARIOS[name], BASE) as (repo, _, manifest, _nodes, _commits):
                rp.draft(repo, manifest, fx.VERSION, select=spy, components=release_selection.COMPONENTS,
                         export=exporter(True))
            self.assertEqual(seen.pop(), expected)
        with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
            rp.main(["--generated-unchanged"])  # no such option: callers cannot assert it

    def test_the_cli_prints_the_preview_and_refuses_with_status_1(self):
        script = Path(rp.__file__).resolve()
        with fx.prepared(fx.SCENARIOS["docs-only"], BASE) as (repo, _, manifest, _nodes, _commits):
            ok = subprocess.run(["python3", "-I", str(script), "--manifest", str(manifest)],
                                cwd=repo, capture_output=True, text=True, env={**os.environ})
            self.assertEqual(ok.returncode, 0, ok.stderr)
            self.assertIsNone(json.loads(ok.stdout)["release"])
            refused = subprocess.run(["python3", "-I", str(script)], cwd=repo, capture_output=True, text=True)
            self.assertEqual(refused.returncode, 1)
            self.assertRegex(refused.stderr, "^release preview refused: missing previous manifest")


@unittest.skipUnless(os.environ.get("ORBIT_TEST_RELEASE_PREVIEW_EXPORTER") == "1",
                     "compiles the contracts exporter; set ORBIT_TEST_RELEASE_PREVIEW_EXPORTER=1")
class RealExporterTests(unittest.TestCase):
    def test_the_real_exporter_verifies_an_exporter_only_change(self):
        preview = fx.scenario(fx.SCENARIOS["exporter-unchanged-output"], BASE)["preview"]
        self.assertEqual(preview["generated"]["proof"], "exporter --check passed at the candidate")
        self.assertIsNone(preview["release"])


if __name__ == "__main__":
    unittest.main()
