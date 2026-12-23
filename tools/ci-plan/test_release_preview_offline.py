"""release_preview.py on a small synthetic repository: offline, no cargo, no history of this checkout.

These tests run in the plan job's `unittest discover` and pass in a fresh depth-1 clone of the candidate:
they read only the candidate's files (the recipe and the agent's role table) and build their own Git
history in a temporary folder. Selection is a hand-written stand-in, so they prove the preview's own rules:
the diff base, the manifest, the recipe binding, the carried entries, the evidence and the refusals.

The real selector on this tree's Cargo graphs and lockfiles runs in test_release_selection.py and
test_release_preview.py when ORBIT_TEST_RELEASE_GRAPH=1 (see the monorepo guide).
"""

from __future__ import annotations

import contextlib
import copy
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

import release_preview as rp
import release_preview_fixture as fx
import release_selection as rs

ROOT = Path(__file__).resolve().parents[2]
ICON = "conn/apps/gpui/icons/Conn.icns"
HUB, TECHNICIANS = rs.HUB, [rs.TECHNICIAN_DARWIN, rs.TECHNICIAN_LINUX]
MAC_BUNDLES = sorted([rs.COMMANDER_MACOS, rs.STATION_DARWIN])
CADDY_ROLES = ["app-dev", "app-prod", "ingress", "mail-dev", "websocket"]
# Real bytes from the candidate's checkout: the recipe and the role table the preview reads.
COPIED = (rp.RECIPE, rp.ROLES_SOURCE, rp.PARTS_SOURCE)
FILES = {
    rp.DOCUMENT: b'{"openapi": "3.1.0"}\n',
    "docs/page.mdx": b"# Page\n",
    fx.SOURCE_EDIT: b"# Activity\n",
    ICON: b"icns placeholder\n",
    "conn/apps/ios/Conn/BodyCount.swift": b"// app\n",
    "crates/gateway/src/api/activity.rs": b"// handler\n",
    "contracts/gateway-openapi/src/components.rs": b"// exporter\n",
}
NODES = fx.SCENARIOS["recipe-caddy-pin"]["nodes"]


def stand_in(artifacts, *, checks=(), simulated=None, uncertainties=()):
    """A selection with the given artifacts; records every call."""
    def select(root, paths, *, generated_unchanged, base):
        select.calls.append({"paths": paths, "generated_unchanged": generated_unchanged, "base": base})
        reasons = lambda names: {name: [f"stand-in: {name}"] for name in sorted(names)}  # noqa: E731
        return {"checks": list(checks), "artifacts": reasons(artifacts), "uncertainties": list(uncertainties),
                "manifest_simulation": {"artifacts": reasons(artifacts if simulated is None else simulated),
                                        "uncertainties": []}}
    select.calls = []
    return select


def export(passes):
    def check(root):
        check.calls.append(root)
        return passes
    check.calls = []
    return check


@contextlib.contextmanager
def synthetic(*commits, tamper=None):
    """A new repository: the recipe commit, the previous release's source commit, then `commits`.

    Yields (repo, scratch, manifest path, scenario commit ids). The recipe's last change is the first commit,
    strictly older than the diff base."""
    with tempfile.TemporaryDirectory(prefix="release-preview-offline-") as folder:
        repo, scratch = Path(folder) / "repo", Path(folder) / "scratch"
        repo.mkdir()
        scratch.mkdir()
        fx.run(repo, "init", "--quiet")
        for path in COPIED:
            (repo / path).parent.mkdir(parents=True, exist_ok=True)
            (repo / path).write_bytes((ROOT / path).read_bytes())
        for path, data in FILES.items():
            (repo / path).parent.mkdir(parents=True, exist_ok=True)
            (repo / path).write_bytes(data)
        fx.run(repo, "add", "--all")
        fx.run(repo, "commit", "--quiet", "--no-verify", "--no-gpg-sign", "-m", "recipe")
        source = fx.commit_edits(repo, "previous release", {fx.SOURCE_EDIT: fx.appended("released\n")})
        ids = [fx.commit_edits(repo, message, edits) for message, edits in commits]
        manifest = fx.previous_manifest(repo, source, rs.COMPONENTS)
        if tamper:
            manifest = tamper("manifest", manifest, repo)
        yield repo, scratch, fx.write(scratch, "manifest.json", manifest), ids


def run(repo, scratch, manifest, select, *, target="today", check=None, tamper=None, nodes=None):
    """Draft, passing evidence (optionally tampered), preview: as fx.scenario, with the stand-in."""
    options = {"target": target, "select": select, "components": rs.COMPONENTS,
               "export": check or export(True),
               "nodes_path": fx.write(scratch, "nodes.json", nodes) if nodes else None}
    drafted = rp.draft(repo, manifest, fx.VERSION, **options)
    evidence = None
    if drafted["release"] is not None:
        document = fx.passing_evidence(drafted["release"])
        if tamper:
            document = tamper("evidence", document, repo)
        evidence = fx.write(scratch, "evidence.json", document)
    return rp.preview(repo, manifest, evidence, fx.VERSION, **options)


def scenario(commits, select, **options):
    with synthetic(*commits, tamper=options.pop("tamper_manifest", None)) as (repo, scratch, manifest, ids):
        preview = run(repo, scratch, manifest, select, **options)
        return {"preview": preview, "manifest": json.loads(manifest.read_bytes()), "commits": ids}


ICON_EDIT = [("Mac icon", {ICON: fx.appended("x")})]
CADDY_PIN = [("Caddy pin", {rp.RECIPE: fx.caddy_pin})]


class PreviewRules(unittest.TestCase):
    def check_release(self, result, expected):
        """Exactly `expected` rebuilt at the shared version; every other entry carried byte for byte."""
        prior = result["manifest"]["artifacts"]
        proposed = result["preview"]["release"]["proposed"]
        self.assertEqual(fx.affected(result["preview"]), sorted(expected))
        self.assertEqual(set(proposed["artifacts"]), set(rs.COMPONENTS))
        for name, entry in proposed["artifacts"].items():
            if name in expected:
                self.assertEqual(entry["version"], fx.VERSION)
                self.assertTrue(entry["ref"].endswith("@sha256:" + entry["sha256"]))
                self.assertNotEqual(entry["sha256"], prior[name]["sha256"])
            else:  # origin, version, ref and digest
                self.assertEqual(entry, prior[name])
        self.assertEqual(proposed["source_commit"], result["commits"][-1])

    def test_the_mac_icon_rebuilds_only_the_mac_bundles_with_no_ci_check(self):
        # The selector's own table for the icon (bundle-app.sh and macos-app.sh copy it); CI selects no check.
        ids, _ = rs.PACKAGING[ICON]
        self.assertEqual(sorted(ids), MAC_BUNDLES)
        select = stand_in(ids, checks=[])
        result = scenario(ICON_EDIT, select)
        self.check_release(result, MAC_BUNDLES)
        self.assertEqual(select.calls[0]["paths"], [ICON])
        release = result["preview"]["release"]
        self.assertEqual(release["required"], [])
        self.assertEqual(release["proposed"]["recipe"], result["manifest"]["recipe"])  # older revision, reused
        self.assertNotEqual(release["proposed"]["recipe"]["revision"], result["preview"]["base"])
        self.assertEqual(scenario(ICON_EDIT, stand_in(ids), target="phase7-simulated")["preview"]["release"]
                         ["versions"], release["versions"])

        def no_mac_smoke(kind, document, _):
            if kind == "evidence":
                document["checks"] = [c for c in document["checks"] if c["platform"] != "darwin-arm64"]
            return document
        # Without a CI check, the Mac bundles still need a passing check that ran them on their platform.
        with self.assertRaisesRegex(rp.PreviewError, "no passing check exercised .*commander-darwin-arm64"):
            scenario(ICON_EDIT, stand_in(ids), tamper=no_mac_smoke)

    def test_a_recipe_pin_binds_the_candidate_today_and_is_recipe_only_in_phase7(self):
        select = stand_in([HUB, *TECHNICIANS], simulated=[])
        today = scenario(CADDY_PIN, select, nodes=NODES)
        self.check_release(today, [HUB, *TECHNICIANS])
        recipe = today["preview"]["release"]["proposed"]["recipe"]
        self.assertEqual(recipe["revision"], today["commits"][-1])
        self.assertEqual([p["package"] for p in today["preview"]["recipe"]["packages"]], ["caddy"])
        required = {c["name"]: c for c in today["preview"]["release"]["required"]}
        self.assertEqual(required["ingress-tls-routing"],
                         {"name": "ingress-tls-routing", "platforms": ["linux-x86_64"], "roles": CADDY_ROLES})
        self.assertEqual({row["node"]: row["status"] for row in today["preview"]["nodes"]},
                         {"edge-1": "drift", "dev-1": "current", "ws-1": "already-proposed", "db-1": "unrelated"})
        target = scenario(CADDY_PIN, select, target="phase7-simulated")
        self.check_release(target, [])
        self.assertEqual(target["preview"]["release"]["kind"], "recipe-only")
        self.assertEqual(target["preview"]["release"]["proposed"]["recipe"], recipe)
        self.assertEqual(target["preview"]["release"]["required"], today["preview"]["release"]["required"])

    def test_phase7_keeps_a_cause_other_than_the_recipe(self):
        # The selector's mixed-dependency simulation (a manifest beside the pin) keeps the Hub; the preview
        # rebuilds exactly that and still requires the recipe's proofs.
        select = stand_in([HUB, *TECHNICIANS], simulated=[HUB])
        result = scenario(CADDY_PIN, select, target="phase7-simulated")
        self.check_release(result, [HUB])
        self.assertEqual(result["preview"]["release"]["kind"], "artifacts")
        self.assertIn("ingress-tls-routing", {c["name"] for c in result["preview"]["release"]["required"]})

    def test_a_retry_compares_with_the_last_success_not_the_failed_attempt(self):
        select = stand_in([rs.COMMANDER_IOS, HUB])
        result = scenario([("failed attempt", {"conn/apps/ios/Conn/BodyCount.swift": fx.appended("// a\n")}),
                           ("second change", {"crates/gateway/src/api/activity.rs": fx.appended("// b\n")})],
                          select)
        self.check_release(result, [rs.COMMANDER_IOS, HUB])
        self.assertEqual(select.calls[0]["base"], result["manifest"]["source_commit"])
        self.assertEqual(result["preview"]["paths"],
                         ["conn/apps/ios/Conn/BodyCount.swift", "crates/gateway/src/api/activity.rs"])

    def test_generated_unchanged_is_computed_never_taken_from_the_caller(self):
        exporter_edit = [("exporter", {"contracts/gateway-openapi/src/components.rs": fx.appended("// x\n")})]
        for passes in (True, False):
            select, check = stand_in([]), export(passes)
            scenario(exporter_edit, select, check=check)
            self.assertTrue(check.calls)
            self.assertEqual(select.calls[0]["generated_unchanged"], passes)
        select, check = stand_in([HUB]), export(True)
        preview = scenario([("document", {rp.DOCUMENT: fx.replaced("3.1.0", "3.1.1")})], select,
                           check=check)["preview"]
        self.assertEqual((select.calls[0]["generated_unchanged"], check.calls), (False, []))
        self.assertEqual(preview["generated"]["proof"], "the committed bytes differ")
        with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
            rp.main(["--generated-unchanged"])

    def test_no_shipped_change_is_empty_and_needs_no_evidence(self):
        with synthetic(("docs", {"docs/page.mdx": fx.appended("more\n")})) as (repo, _, manifest, _ids):
            preview = rp.preview(repo, manifest, None, fx.VERSION, select=stand_in([]), components=rs.COMPONENTS)
        self.assertIsNone(preview["release"])
        self.assertEqual(preview["reason"], "no recipe change and no shipped change")

    def test_a_repeat_run_gives_identical_bytes(self):
        first, second = (scenario(CADDY_PIN, stand_in([HUB, *TECHNICIANS]), nodes=NODES) for _ in range(2))
        self.assertEqual(first["commits"], second["commits"])
        self.assertEqual(rp.canonical(first["preview"]), rp.canonical(second["preview"]))

    def test_package_roles_follow_the_agents_role_table(self):
        with synthetic() as (repo, _, _manifest, _ids):
            every, mapped = rp.package_roles(repo, "HEAD")
        self.assertTrue(every)
        self.assertEqual(every, sorted(set(every)))
        self.assertEqual(mapped["caddy"], CADDY_ROLES)
        self.assertEqual(mapped["mailpit"], ["mail-dev"])
        self.assertEqual(set(mapped), set(rp.PACKAGE_PARTS))
        for package, roles in mapped.items():
            self.assertTrue(roles, package)
            self.assertTrue(set(roles).issubset(every), f"{package}: {roles} not subset of {every}")

    def test_package_roles_parser_on_synthetic_tables(self):
        with synthetic((
            "roles",
            {
                rp.ROLES_SOURCE: lambda _: (
                    'pub const ROLES: &[&str] = &["alpha", "beta", "gamma"];\n'
                ).encode(),
                rp.PARTS_SOURCE: lambda _: (
                    'pub fn parts(role: &str) -> &\'static [Part] {\n'
                    '    match role {\n'
                    '        "alpha" => &[Part::Caddy],\n'
                    '        "beta" => &[Part::Mailpit, Part::Caddy],\n'
                    '        _ => &[],\n'
                    '    }\n'
                    '}\n'
                ).encode(),
            },
        )) as (repo, _, _manifest, _ids):
            every, mapped = rp.package_roles(repo, "HEAD")
        self.assertEqual(every, ["alpha", "beta", "gamma"])
        self.assertEqual(mapped, {"caddy": ["alpha", "beta"], "mailpit": ["beta"]})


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


def unrelated_commit(_, repo):
    """A commit with the source's tree on a side branch: not an ancestor of the candidate."""
    return fx.run(repo, "commit-tree", "HEAD~1^{tree}", "-p", "HEAD~2", "-m", "elsewhere")


def candidate_recipe(_, repo):
    head = fx.run(repo, "rev-parse", "HEAD")
    return {"revision": head, "path": rp.RECIPE, "sha256": rp.sha256(rp.blob(repo, head, rp.RECIPE))}


class Refusals(unittest.TestCase):
    """Each missing, failed, uncertain or mismatched input refuses the preview."""

    def refuses(self, pattern, commits=CADDY_PIN, select=None, **options):
        with self.assertRaisesRegex(rp.PreviewError, pattern):
            scenario(commits, select or stand_in([HUB, *TECHNICIANS]), **options)

    def test_manifest_refusals(self):
        cases = [
            (("manifest", "outcome"), "failed", "not a successful release"),
            (("manifest", "artifacts", rs.STATION_DARWIN), DELETE, "incomplete artifacts"),
            (("manifest", "recipe", "sha256"), "0" * 64, "do not have SHA-256"),
            (("manifest", "artifacts", HUB, "ref"), "fixture:hub/latest", "not immutable"),
            (("manifest", "source_commit"), "1" * 40, "not a full commit id"),
            (("manifest", "source_commit"), unrelated_commit, "not an ancestor"),
            (("manifest", "version"), "1.4.0", "not a fictional"),
            (("manifest", "recipe"), candidate_recipe, "not the recipe at its source commit"),
        ]
        for path, value, pattern in cases:
            with self.subTest(path=path, pattern=pattern):
                self.refuses(pattern, tamper_manifest=setting(path, value))

    def test_evidence_refusals(self):
        cases = [
            (("evidence", "result"), "fail", "result is 'fail'"),
            (("evidence", "checks"), [], "digests alone are not evidence"),
            (("evidence", "recipe", "sha256"), "f" * 64, "do not have SHA-256"),
            (("evidence", "artifacts", rs.STATION_LINUX, "sha256"), "a" * 64, "station-linux-x86_64 was tested"),
            (("evidence", "artifacts", rs.COMMANDER_IOS), DELETE, "does not cover every proposed artifact"),
            (("evidence", "checks"), lambda checks, _: [c | {"roles": [r for r in c["roles"] if r != "ingress"]}
                                                       for c in checks], "did not cover roles \\['ingress'\\]"),
            (("evidence", "checks"), lambda checks, _: [c | {"platform": "linux-x86_64"}
                                                       if c["name"] == "smoke-darwin-arm64" else c for c in checks],
             "on 'linux-x86_64'"),
        ]
        for path, value, pattern in cases:
            with self.subTest(path=path, pattern=pattern):
                self.refuses(pattern, tamper=setting(path, value))

    def test_the_evidence_must_bind_the_new_recipe_not_the_previous_one(self):
        def previous_recipe(kind, document, _):
            if kind == "evidence":
                document["recipe"] = copy.deepcopy(previous_recipe.recipe)
            return document

        def remember(kind, document, _):
            previous_recipe.recipe = document["recipe"]
            return document
        self.refuses("tested a different recipe", tamper=previous_recipe, tamper_manifest=remember)

    def test_uncertain_selection_deleted_recipe_and_dirty_checkout(self):
        self.refuses("selection is uncertain", select=stand_in([], uncertainties=["x: unknown"]))
        self.refuses("the candidate has no crates/core-yaml/core.yaml", commits=[("drop", {rp.RECIPE: None})])
        with synthetic(*ICON_EDIT) as (repo, _, manifest, _ids):
            for args, pattern in [((None, None, fx.VERSION), "missing previous manifest"),
                                  ((manifest, None, fx.VERSION), "missing compatibility evidence"),
                                  ((manifest, None, "1.0.0"), "not a fictional"),
                                  ((manifest, None, fx.PREVIOUS), "already used")]:
                with self.subTest(pattern=pattern), self.assertRaisesRegex(rp.PreviewError, pattern):
                    rp.preview(repo, *args, select=stand_in(MAC_BUNDLES), components=rs.COMPONENTS)
            (repo / "stray.txt").write_text("x")
            with self.assertRaisesRegex(rp.PreviewError, "untracked"):
                rp.draft(repo, manifest, fx.VERSION, select=stand_in(MAC_BUNDLES), components=rs.COMPONENTS)

    def test_a_shallow_clone_refuses_and_names_the_missing_history(self):
        with synthetic(*ICON_EDIT) as (repo, scratch, manifest, _ids):
            shallow = scratch / "shallow"
            fx.run(scratch, "clone", "--quiet", "--depth", "1", f"file://{repo}", str(shallow))
            select = stand_in(MAC_BUNDLES)
            with self.assertRaisesRegex(rp.PreviewError, "not a full commit id here .*shallow.*fetch-depth: 0"):
                rp.draft(shallow, manifest, fx.VERSION, select=select, components=rs.COMPONENTS)
            self.assertEqual(select.calls, [], "refused before any selection")

    def test_the_cli_refuses_with_status_1(self):
        script = Path(rp.__file__).resolve()
        with synthetic() as (repo, _, _manifest, _ids):
            refused = subprocess.run([sys.executable, "-I", str(script)], cwd=repo, capture_output=True, text=True,
                                     env={**os.environ})
        self.assertEqual(refused.returncode, 1)
        self.assertRegex(refused.stderr, "^release preview refused: missing previous manifest")


if __name__ == "__main__":
    unittest.main()
