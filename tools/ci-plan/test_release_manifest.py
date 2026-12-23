"""release_manifest.py's production candidate on a small synthetic repository: offline, no cargo.

Like test_release_preview_offline.py, each test builds its own Git history in a temporary folder with the
candidate's recipe and role table, and selection is a hand-written stand-in, so these prove the candidate's
own rules: the promoted baseline (never the previous push), carry-forward, builds from one run attempt,
the predecessor checks, the evidence and the first-release bootstrap.
"""

from __future__ import annotations

import contextlib
import copy
import hashlib
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
import unittest.mock

import release_manifest as rm
import release_preview as rp
import release_preview_fixture as fx
import release_selection as rs
import test_release_preview_offline as off

HUB, TECHNICIANS = rs.HUB, [rs.TECHNICIAN_DARWIN, rs.TECHNICIAN_LINUX]
MAC_BUNDLES = sorted([rs.COMMANDER_MACOS, rs.STATION_DARWIN])
IOS_SOURCE = "conn/apps/ios/Conn/BodyCount.swift"
HUB_SOURCE = "crates/gateway/src/api/activity.rs"
RUN = {"repository": "example/orbit", "workflow": ".github/workflows/ci.yml", "run_id": 4242, "run_attempt": 1}
PROMOTED_RUN = RUN | {"run_id": 4100}
VERSION = "1.4.0"
PROMOTED_VERSION = "1.3.0"
# The release each artifact last changed in, in the promoted release 1.3.0.
LAST_CHANGED = {name: ("1.3.0" if name in (HUB, *TECHNICIANS, rs.DNS_LINUX) else "1.2.0")
                for name in rs.COMPONENTS}


def ref(entry: dict, digest: str) -> str:
    return f"ghcr.io/example/orbit-{entry['component']}-{entry['platform']}@sha256:{digest}"


def promoted_manifest(repo: Path, source: str, older: str) -> dict:
    """The last promoted candidate at `source`. Artifacts that last changed in 1.2.0 were built at `older`
    by an earlier run, so a carried entry keeps that older provenance."""
    revision = fx.run(repo, "log", "-1", "--format=%H", source, "--", rm.RECIPE)
    artifacts = {}
    for name, info in sorted(rs.COMPONENTS.items()):
        version = LAST_CHANGED[name]
        digest = hashlib.sha256(f"promoted\0{name}\0{version}".encode()).hexdigest()
        built = source if version == PROMOTED_VERSION else older
        run = PROMOTED_RUN if version == PROMOTED_VERSION else PROMOTED_RUN | {"run_id": 3900, "run_attempt": 2}
        artifacts[name] = {**info, "version": version, "sha256": digest, "ref": ref(info, digest),
                           "build": {"source_commit": built, "run_id": run["run_id"],
                                     "run_attempt": run["run_attempt"]}}
    return {"schema": rm.MANIFEST_SCHEMA, "outcome": "candidate", "version": PROMOTED_VERSION,
            "source_commit": source, "source_tree": rm.tree(repo, source), "bootstrap": False,
            "previous": {"manifest_sha256": "a" * 64, "version": "1.2.0", "source_commit": older},
            "recipe": {"revision": revision, "path": rm.RECIPE,
                       "sha256": rm.sha256(rm.blob(repo, revision, rm.RECIPE))},
            "artifacts": artifacts, "pending": {}, "provenance": dict(PROMOTED_RUN), "evidence_sha256": "b" * 64}


@contextlib.contextmanager
def synthetic(*commits, tamper=None):
    """A repository: the recipe commit (the 1.2.0 source), the promoted 1.3.0 source, then `commits`.

    Yields a dict with repo, scratch, promoted (path), digest (its promotion digest), source and ids."""
    with tempfile.TemporaryDirectory(prefix="release-manifest-") as folder:
        repo, scratch = Path(folder) / "repo", Path(folder) / "scratch"
        repo.mkdir()
        scratch.mkdir()
        fx.run(repo, "init", "--quiet")
        for path in off.COPIED:
            (repo / path).parent.mkdir(parents=True, exist_ok=True)
            (repo / path).write_bytes((off.ROOT / path).read_bytes())
        for path, data in off.FILES.items():
            (repo / path).parent.mkdir(parents=True, exist_ok=True)
            (repo / path).write_bytes(data)
        fx.run(repo, "add", "--all")
        fx.run(repo, "commit", "--quiet", "--no-verify", "--no-gpg-sign", "-m", "recipe")
        older = fx.run(repo, "rev-parse", "HEAD")
        source = fx.commit_edits(repo, "promoted release", {fx.SOURCE_EDIT: fx.appended("released\n")})
        ids = [fx.commit_edits(repo, message, edits) for message, edits in commits]
        manifest = promoted_manifest(repo, source, older)
        if tamper:
            manifest = tamper(manifest, repo)
        path = fx.write(scratch, "promoted.json", manifest)
        yield {"repo": repo, "scratch": scratch, "promoted": path, "digest": rm.sha256(path.read_bytes()),
               "source": source, "ids": ids, "manifest": manifest}


def builds_for(names, candidate: str, run: dict = RUN, version: str = VERSION) -> dict:
    artifacts = {}
    for name in sorted(names):
        digest = hashlib.sha256(f"built\0{name}\0{candidate}".encode()).hexdigest()
        artifacts[name] = {"version": version, "sha256": digest, "ref": ref(rs.COMPONENTS[name], digest),
                           "source_commit": candidate, "run_id": run["run_id"], "run_attempt": run["run_attempt"]}
    return {"schema": rm.BUILDS_SCHEMA, "source_commit": candidate, "run": dict(run), "artifacts": artifacts}


def evidence_for(manifest_artifacts: dict, recipe: dict, required: list, candidate: str, run: dict = RUN) -> dict:
    document = fx.passing_evidence({"proposed": {"recipe": recipe, "artifacts": manifest_artifacts},
                                    "required": required})
    return document | {"source_commit": candidate, "run": dict(run)}


def emit(env: dict, select, *, run=RUN, version=VERSION, builds=None, tamper_builds=None, tamper_evidence=None,
         bootstrap=False, promoted=True, digest=None):
    """Plan as CI would (to know what to build and check), write builds and passing evidence for that plan,
    optionally tampered, then emit the candidate."""
    repo, scratch = env["repo"], env["scratch"]
    head = fx.run(repo, "rev-parse", "HEAD")
    if bootstrap:
        plan = rm.bootstrap_plan(repo, head, rs.COMPONENTS)
        prior_artifacts = {}
    else:
        plan = rm.plan_release(repo, head, env["manifest"], rs.COMPONENTS, select, off.export(True))
        prior_artifacts = env["manifest"]["artifacts"]
    build_doc = builds_for(plan["affected"] if builds is None else builds, head, run, version)
    if tamper_builds:
        build_doc = tamper_builds(build_doc)
    rebuilt = {name: {**rs.COMPONENTS[name], "version": version, "ref": b["ref"], "sha256": b["sha256"]}
               for name, b in build_doc["artifacts"].items()}
    artifacts = prior_artifacts | rebuilt
    evidence = evidence_for(artifacts, plan["recipe"], plan["required"], head, run)
    if tamper_evidence:
        evidence = tamper_evidence(evidence)
    select.calls.clear()
    return rm.candidate(
        repo, version=version, run=run, select=select, components=rs.COMPONENTS, export=off.export(True),
        builds_path=fx.write(scratch, "builds.json", build_doc),
        evidence_path=fx.write(scratch, "evidence.json", evidence),
        promoted_path=env["promoted"] if promoted and not bootstrap else None,
        promoted_sha256=env["digest"] if digest is None else digest, bootstrap=bootstrap)


ICON_EDIT = [("Mac icon", {off.ICON: fx.appended("x")})]
CADDY_PIN = [("Caddy pin", {rm.RECIPE: fx.caddy_pin})]


class CandidateRules(unittest.TestCase):
    def check_candidate(self, result, env, expected, *, run=RUN):
        """Exactly `expected` rebuilt by this run's attempt; every other entry the promoted one verbatim."""
        manifest = result["manifest"]
        prior = env["manifest"]["artifacts"]
        head = env["ids"][-1]
        self.assertEqual(result["summary"]["rebuild"], sorted(expected))
        self.assertEqual(set(manifest["artifacts"]), set(rs.COMPONENTS))
        for name, entry in manifest["artifacts"].items():
            if name in expected:
                self.assertEqual(entry["version"], VERSION)
                self.assertEqual(entry["build"], {"source_commit": head, "run_id": run["run_id"],
                                                  "run_attempt": run["run_attempt"]})
                self.assertTrue(entry["ref"].endswith("@sha256:" + entry["sha256"]))
            else:  # version, reference, digest and the provenance of the release it last changed in
                self.assertEqual(entry, prior[name])
        self.assertEqual(manifest["outcome"], "candidate")
        self.assertEqual(manifest["source_commit"], head)
        self.assertEqual(manifest["source_tree"], rm.tree(env["repo"], head))
        self.assertEqual(manifest["previous"], {"manifest_sha256": env["digest"], "version": PROMOTED_VERSION,
                                                "source_commit": env["source"]})
        self.assertIs(manifest["bootstrap"], False)
        self.assertEqual(manifest["provenance"], run)
        self.assertEqual(result["summary"]["base"], env["source"])
        self.assertEqual(result["summary"]["manifest_sha256"], rm.sha256(rm.canonical(manifest)))
        self.assertEqual(set(manifest), rm.CANDIDATE_KEYS)

    def test_unchanged_artifacts_are_carried_forward_verbatim(self):
        select = off.stand_in(MAC_BUNDLES)
        with synthetic(*ICON_EDIT) as env:
            result = emit(env, select)
            self.check_candidate(result, env, MAC_BUNDLES)
            self.assertEqual(result["summary"]["kind"], "artifacts")
            self.assertEqual(result["manifest"]["recipe"], env["manifest"]["recipe"])  # older revision, reused
            self.assertEqual(select.calls[0]["base"], env["source"])
            evidence = json.loads((env["scratch"] / "evidence.json").read_bytes())
            self.assertEqual(result["manifest"]["evidence_sha256"], rm.sha256(rm.canonical(evidence)))

    def test_harmonized_candidate_preserves_legacy_builds_pending_and_promotion_digest(self):
        item = {"reason": "private-apple-build", "since_commit": "e" * 40}

        def pending(manifest, repo):
            return manifest | {"pending": {rs.COMMANDER_IOS: item}}

        with synthetic(*ICON_EDIT, tamper=pending) as env:
            head = env["ids"][-1]
            original = env["promoted"].read_bytes()
            builds = builds_for([rs.STATION_LINUX], head)
            server = "conn-server-linux-x86_64"
            workflow = ".github/workflows/station-linux.yml"
            builds["artifacts"][server] = builds["artifacts"].pop(rs.STATION_LINUX) | {"run_id": 9001}
            builds["external"] = {server: {"workflow": workflow, "run_id": 9001, "run_attempt": 1}}
            builds["deferred"] = {"conn-darwin-arm64": "unpinned-cef-bootstrap"}
            options = dict(version=VERSION, run=RUN, promoted_path=env["promoted"], promoted_sha256=env["digest"],
                           components=rs.HARMONIZED_COMPONENTS, select=off.stand_in([server, "conn-darwin-arm64"]))
            prepared = rm.prepare(env["repo"], builds=builds, **options)
            evidence = evidence_for(prepared["artifacts"], prepared["plan"]["recipe"], [], head)
            result = rm.candidate(env["repo"], builds_path=fx.write(env["scratch"], "builds.json", builds),
                                  evidence_path=fx.write(env["scratch"], "evidence.json", evidence), **options)
            manifest = result["manifest"]
            self.assertEqual(manifest["previous"]["manifest_sha256"], rm.sha256(original))
            self.assertEqual(env["promoted"].read_bytes(), original)
            self.assertEqual(manifest["pending"]["conn-ios-arm64"], item)
            self.assertEqual(manifest["pending"]["conn-darwin-arm64"]["since_commit"], head)
            self.assertEqual(manifest["artifacts"][server]["build"]["workflow"], workflow)
            self.assertEqual(set(manifest["artifacts"]), set(rs.HARMONIZED_COMPONENTS))
            for name, entry in manifest["artifacts"].items():
                if name != server:
                    prior = env["manifest"]["artifacts"][rs.logical_artifact(name)]
                    self.assertEqual(entry, prior | rs.HARMONIZED_COMPONENTS[name])
            digest = rm.sha256(rm.canonical(manifest))
            self.assertEqual(rm.verified_promoted(env["repo"], manifest, digest, digest, rs.COMPONENTS), manifest)
            builds["external"][server]["workflow"] = RUN["workflow"]
            with self.assertRaisesRegex(rm.ManifestError, "producer"):
                rm.prepare(env["repo"], builds=builds, **options)

    def test_first_remote_control_release_requires_a_fresh_build(self):
        def before_remote_control(manifest, repo):
            del manifest["artifacts"][rs.REMOTE_CONTROL]
            return manifest

        with synthetic(*ICON_EDIT, tamper=before_remote_control) as env:
            with self.assertRaisesRegex(rm.ManifestError, "first release must build"):
                emit(env, off.stand_in(MAC_BUNDLES))
            result = emit(env, off.stand_in([rs.REMOTE_CONTROL]))
            self.check_candidate(result, env, [rs.REMOTE_CONTROL])

    def test_a_missed_promotion_stays_in_the_diff(self):
        # C1 changed the iPhone app and emitted a candidate that the Hub never promoted. C2's candidate still
        # diffs from the promoted 1.3.0 source, so it rebuilds the iPhone app as well as the Hub.
        select = off.stand_in([rs.COMMANDER_IOS, HUB])
        with synthetic(("C1", {IOS_SOURCE: fx.appended("// c1\n")}),
                       ("C2", {HUB_SOURCE: fx.appended("// c2\n")})) as env:
            result = emit(env, select)
            self.check_candidate(result, env, [rs.COMMANDER_IOS, HUB])
            self.assertEqual(select.calls[0]["paths"], [IOS_SOURCE, HUB_SOURCE])
            self.assertEqual(result["summary"]["paths"], [IOS_SOURCE, HUB_SOURCE])

    def test_an_intervening_failed_push_cannot_drop_its_changes(self):
        # Push A (iPhone) failed; push B (Hub) planned from its `before` commit would build only the Hub.
        # Against the promoted baseline the iPhone app is selected too, and a missing build refuses.
        select = off.stand_in([rs.COMMANDER_IOS, HUB])
        with synthetic(("A failed", {IOS_SOURCE: fx.appended("// a\n")}),
                       ("B", {HUB_SOURCE: fx.appended("// b\n")})) as env:
            with self.assertRaisesRegex(rm.ManifestError,
                                        r"selected artifacts \['commander-ios-arm64'\] were not built"):
                emit(env, select, builds=[HUB])

    def test_a_recipe_only_change_carries_every_artifact_and_needs_the_recipe_proofs(self):
        select = off.stand_in([])
        with synthetic(*CADDY_PIN) as env:
            result = emit(env, select)
            self.check_candidate(result, env, [])
            self.assertEqual(result["summary"]["kind"], "recipe-only")
            self.assertEqual(result["manifest"]["recipe"]["revision"], env["ids"][-1])
            self.assertEqual(result["manifest"]["recipe"]["sha256"],
                             rm.sha256(rm.blob(env["repo"], env["ids"][-1], rm.RECIPE)))
            required = {c["name"]: c for c in result["summary"]["required"]}
            self.assertEqual(required["ingress-tls-routing"]["roles"], off.CADDY_ROLES)

            def no_ingress(document):
                document["checks"] = [c | {"roles": [r for r in c["roles"] if r != "ingress"]}
                                      for c in document["checks"]]
                return document
            with self.assertRaisesRegex(rm.ManifestError, r"did not cover roles \['ingress'\]"):
                emit(env, select, tamper_evidence=no_ingress)

            def previous_recipe(document):
                document["recipe"] = copy.deepcopy(env["manifest"]["recipe"])
                return document
            with self.assertRaisesRegex(rm.ManifestError, "tested a different recipe"):
                emit(env, select, tamper_evidence=previous_recipe)

    def test_no_shipped_change_emits_no_candidate(self):
        with synthetic(("docs", {"docs/page.mdx": fx.appended("more\n")})) as env:
            result = rm.candidate(env["repo"], version="", builds_path=None, evidence_path=None, run=RUN,
                                  promoted_path=env["promoted"], promoted_sha256=env["digest"],
                                  select=off.stand_in([]), components=rs.COMPONENTS, export=off.export(True))
        self.assertIsNone(result["manifest"])
        self.assertEqual(result["summary"]["kind"], "none")

    def test_a_complete_rerun_is_accepted_with_its_attempt(self):
        rerun = RUN | {"run_attempt": 2}
        with synthetic(*ICON_EDIT) as env:
            self.check_candidate(emit(env, off.stand_in(MAC_BUNDLES), run=rerun), env, MAC_BUNDLES, run=rerun)

    def test_mixed_run_attempts_refuse(self):
        rerun = RUN | {"run_attempt": 2}

        def one_from_attempt_1(document):
            document["artifacts"][rs.STATION_DARWIN]["run_attempt"] = 1
            return document

        def all_from_attempt_1(document):
            document["run"]["run_attempt"] = 1
            for record in document["artifacts"].values():
                record["run_attempt"] = 1
            return document

        def evidence_from_attempt_1(document):
            document["run"] = dict(RUN)
            return document
        cases = [
            ({"tamper_builds": one_from_attempt_1}, "station-darwin-arm64 comes from run 4242 attempt 1"),
            ({"tamper_builds": all_from_attempt_1}, "mixed run attempts"),
            ({"tamper_builds": lambda d: d | {"run": d["run"] | {"run_id": 1}}}, "another run or attempt"),
            ({"tamper_evidence": evidence_from_attempt_1}, "evidence: from another run or attempt"),
        ]
        with synthetic(*ICON_EDIT) as env:
            for options, pattern in cases:
                with self.subTest(pattern=pattern), self.assertRaisesRegex(rm.ManifestError, pattern):
                    emit(env, off.stand_in(MAC_BUNDLES), run=rerun, **options)

    def test_missing_extra_and_foreign_builds_refuse(self):
        head = {}

        def at_other_commit(document):
            document["artifacts"][rs.COMMANDER_MACOS]["source_commit"] = head["source"]
            return document

        def field(name, key, value):
            def tamper(document):
                document["artifacts"][name][key] = value
                return document
            return tamper
        cases = [
            ({"builds": [rs.COMMANDER_MACOS]}, r"selected artifacts \['station-darwin-arm64'\] were not built"),
            ({"builds": [*MAC_BUNDLES, HUB]}, r"\['hub-linux-x86_64'\] were built but not selected"),
            ({"tamper_builds": at_other_commit}, "commander-darwin-arm64 was built at .*, not the candidate"),
            ({"tamper_builds": lambda d: d | {"source_commit": head["source"]}}, "builds: built"),
            ({"tamper_builds": field(rs.COMMANDER_MACOS, "version", "1.3.9")}, "was built as '1.3.9'"),
            ({"tamper_builds": field(rs.COMMANDER_MACOS, "sha256", "nope")}, "has no SHA-256"),
            ({"tamper_builds": field(rs.COMMANDER_MACOS, "ref", "ghcr.io/x:latest")}, "ref is not immutable"),
            ({"tamper_builds": lambda d: d | {"schema": "x"}}, "builds: schema"),
        ]
        with synthetic(*ICON_EDIT) as env:
            head["source"] = env["source"]
            for options, pattern in cases:
                with self.subTest(pattern=pattern), self.assertRaisesRegex(rm.ManifestError, pattern):
                    emit(env, off.stand_in(MAC_BUNDLES), **options)

    def test_simulated_versions_and_references_never_pass_as_production(self):
        def preview_ref(document):
            record = document["artifacts"][rs.COMMANDER_MACOS]
            record["ref"] = f"preview:commander/darwin-arm64/{VERSION}@sha256:{record['sha256']}"
            return document
        with synthetic(*ICON_EDIT) as env:
            for options, pattern in [({"version": fx.VERSION}, "preview or fixture version"),
                                     ({"version": "v1.4"}, "is not a release version"),
                                     ({"version": PROMOTED_VERSION}, "already used by the promoted release"),
                                     ({"version": "1.2.0"}, "already used"),
                                     ({"tamper_builds": preview_ref}, "preview or fixture reference")]:
                with self.subTest(pattern=pattern), self.assertRaisesRegex(rm.ManifestError, pattern):
                    emit(env, off.stand_in(MAC_BUNDLES), **options)
            # The preview, in turn, refuses a production manifest as its previous release.
            with self.assertRaisesRegex(rp.PreviewError, "not a successful release"):
                rp.draft(env["repo"], env["promoted"], fx.VERSION, select=off.stand_in(MAC_BUNDLES),
                         components=rs.COMPONENTS, export=off.export(True))

    def test_incomplete_evidence_refuses(self):
        def drop_artifact(document):
            del document["artifacts"][rs.COMMANDER_IOS]
            return document

        def stale_carried_digest(document):
            document["artifacts"][HUB]["sha256"] = "c" * 64
            return document

        def no_darwin_smoke(document):
            document["checks"] = [c for c in document["checks"] if c["platform"] != "darwin-arm64"]
            return document
        cases = [
            (drop_artifact, "does not cover every proposed artifact"),
            (stale_carried_digest, "hub-linux-x86_64 was tested with a different digest"),
            (no_darwin_smoke, r"no passing check exercised \['commander-darwin-arm64'"),
            (lambda d: d | {"checks": []}, "digests alone are not evidence"),
            (lambda d: d | {"result": "fail"}, "result is 'fail'"),
            (lambda d: d | {"source_commit": "0" * 40}, "evidence: tested"),
            (lambda d: {k: v for k, v in d.items() if k != "run"}, "evidence: from another run"),
        ]
        with synthetic(*ICON_EDIT) as env:
            for tamper, pattern in cases:
                with self.subTest(pattern=pattern), self.assertRaisesRegex(rm.ManifestError, pattern):
                    emit(env, off.stand_in(MAC_BUNDLES), tamper_evidence=tamper)
        with synthetic(*CADDY_PIN) as env:
            with self.assertRaisesRegex(rm.ManifestError, "required check ingress-tls-routing did not run"):
                emit(env, off.stand_in([]), tamper_evidence=lambda d: d | {
                    "checks": [c for c in d["checks"] if c["name"] != "ingress-tls-routing"]})

    def test_a_repeat_run_gives_identical_bytes(self):
        first, second = [], []
        for out in (first, second):
            with synthetic(*ICON_EDIT) as env:
                out.append(rm.canonical(emit(env, off.stand_in(MAC_BUNDLES))))
        self.assertEqual(first, second)


def setting(*path, value):
    def tamper(manifest, repo):
        target = manifest
        for key in path[:-1]:
            target = target[key]
        if value is off.DELETE:
            del target[path[-1]]
        else:
            target[path[-1]] = value(target[path[-1]], repo) if callable(value) else value
        return manifest
    return tamper


class Predecessors(unittest.TestCase):
    """Each untrusted or inconsistent promoted manifest refuses before any selection."""

    def refuses(self, pattern, *, tamper=None, **options):
        select = off.stand_in(MAC_BUNDLES)
        with synthetic(*ICON_EDIT, tamper=tamper) as env, self.assertRaisesRegex(rm.ManifestError, pattern):
            emit(env, select, **options) if tamper is None else rm.candidate(
                env["repo"], version=VERSION, builds_path=None, evidence_path=None, run=RUN,
                promoted_path=env["promoted"], promoted_sha256=options.get("digest", env["digest"]),
                select=select, components=rs.COMPONENTS, export=off.export(True))
        self.assertEqual(select.calls, [], "refused before any selection")

    def test_the_promotion_digest_binds_the_bytes(self):
        self.refuses("not the promotion digest", digest="d" * 64)
        self.refuses("no promotion digest", tamper=lambda m, _: m, digest="")

    def test_mixed_ids_duplicates_components_and_pending_refuse(self):
        def mixed(manifest, repo):
            entries = manifest["artifacts"]
            entries["agent-linux-x86_64"] = entries[rs.TECHNICIAN_LINUX] | {"component": "agent"}
            if not duplicate:
                del entries[rs.TECHNICIAN_LINUX]
            return manifest

        for duplicate in (True, False):
            with self.subTest(duplicate=duplicate):
                self.refuses("mixed", tamper=mixed)
        self.refuses("is not station", tamper=setting("artifacts", rs.STATION_LINUX, "component",
                                                     value="conn-server"))
        self.refuses("pending", tamper=setting("pending", value={
            "conn-ios-arm64": {"reason": "private-apple-build", "since_commit": "a" * 40}}))

    def test_manifest_refusals(self):
        older = lambda _, repo: fx.run(repo, "rev-parse", "HEAD~2")  # noqa: E731
        unrelated = off.unrelated_commit
        cases = [
            (("outcome",), "succeeded", "not a production candidate manifest"),
            (("outcome",), "failed", "not a production candidate manifest"),
            (("provenance",), off.DELETE, "not a production candidate manifest"),
            (("schema",), "orbit-release-manifest/0", "schema is not"),
            (("version",), "0.0.0-fixture.3", "preview or fixture version"),
            (("source_commit",), "1" * 40, "not a full commit id"),
            (("source_tree",), "e" * 40, "is not the tree of"),
            (("recipe", "sha256"), "0" * 64, "do not have SHA-256"),
            (("artifacts", rs.STATION_DARWIN), off.DELETE, "incomplete artifacts"),
            (("artifacts", HUB, "ref"), lambda r, _: "preview:" + r, "preview or fixture reference"),
            (("artifacts", HUB, "version"), "0.0.0-fixture.3", "preview or fixture version"),
            (("artifacts", HUB, "build"), off.DELETE, "must be exactly"),
            (("artifacts", HUB, "build", "run_attempt"), 0, "not a positive integer"),
            (("artifacts", HUB, "build", "source_commit"), lambda _, repo: fx.run(repo, "rev-parse", "HEAD"),
             "not an ancestor of its source commit"),
            (("bootstrap",), True, "bootstrap and previous disagree"),
            (("previous", "source_commit"), "2" * 40, "previous must be"),
            (("previous", "manifest_sha256"), "short", "previous must be"),
            (("provenance", "run_id"), "4100", "not a positive integer"),
        ]
        for path, value, pattern in cases:
            with self.subTest(path=path, pattern=pattern):
                self.refuses(pattern, tamper=self.retreed(path, value))
        # A side-branch source, with the builds it records made there: it is not an ancestor of the candidate.
        def side_branch(manifest, repo):
            old = manifest["source_commit"]
            manifest["source_commit"] = unrelated(None, repo)
            manifest["source_tree"] = rm.tree(repo, manifest["source_commit"])
            for entry in manifest["artifacts"].values():
                if entry["build"]["source_commit"] == old:
                    entry["build"]["source_commit"] = manifest["source_commit"]
            return manifest
        select = off.stand_in(MAC_BUNDLES)
        with synthetic(*ICON_EDIT, tamper=side_branch) as env:
            with self.assertRaisesRegex(rm.ManifestError, "source commit .* is not an ancestor of the candidate"):
                rm.candidate(env["repo"], version=VERSION, builds_path=None, evidence_path=None, run=RUN,
                             promoted_path=env["promoted"], promoted_sha256=env["digest"], select=select,
                             components=rs.COMPONENTS)
        # A source commit that is an ancestor of the candidate but whose tree is not the recorded one.
        self.refuses("is not the tree of", tamper=setting("source_commit", value=older))

    @staticmethod
    def retreed(path, value):
        """Tamper `path`, keeping source_tree consistent with source_commit so each case tests one rule."""
        def tamper(manifest, repo):
            setting(*path, value=value)(manifest, repo)
            if path == ("source_commit",) and rm.is_commit(repo, manifest["source_commit"]):
                manifest["source_tree"] = rm.tree(repo, manifest["source_commit"])
            return manifest
        return tamper

    def test_a_baseline_is_required_and_bootstrap_is_explicit(self):
        with synthetic(*ICON_EDIT) as env:
            with self.assertRaisesRegex(rm.ManifestError, "missing promoted manifest .*--bootstrap"):
                emit(env, off.stand_in(MAC_BUNDLES), promoted=False)
            with self.assertRaisesRegex(rm.ManifestError, "--bootstrap is only for the first release"):
                rm.candidate(env["repo"], version=VERSION, builds_path=None, evidence_path=None, run=RUN,
                             promoted_path=env["promoted"], promoted_sha256=env["digest"], bootstrap=True,
                             select=off.stand_in([]), components=rs.COMPONENTS)

    def test_a_shallow_clone_refuses_and_names_the_missing_history(self):
        with synthetic(*ICON_EDIT) as env:
            shallow = env["scratch"] / "shallow"
            fx.run(env["scratch"], "clone", "--quiet", "--depth", "1", f"file://{env['repo']}", str(shallow))
            select = off.stand_in(MAC_BUNDLES)
            with self.assertRaisesRegex(rm.ManifestError, "not a full commit id here .*shallow.*fetch-depth: 0"):
                rm.candidate(shallow, version=VERSION, builds_path=None, evidence_path=None, run=RUN,
                             promoted_path=env["promoted"], promoted_sha256=env["digest"], select=select,
                             components=rs.COMPONENTS)
            self.assertEqual(select.calls, [])


class Bootstrap(unittest.TestCase):
    def test_the_first_release_builds_everything_and_becomes_a_valid_baseline(self):
        with synthetic(*ICON_EDIT) as env:
            result = emit(env, off.stand_in([]), bootstrap=True)
            manifest = result["manifest"]
            self.assertEqual(result["summary"]["kind"], "bootstrap")
            self.assertIs(manifest["bootstrap"], True)
            self.assertIsNone(manifest["previous"])
            self.assertEqual(sorted(manifest["artifacts"]), sorted(rs.COMPONENTS))
            self.assertTrue(all(e["version"] == VERSION for e in manifest["artifacts"].values()))
            every, _ = rm.package_roles(env["repo"], "HEAD")
            self.assertEqual(result["summary"]["required"],
                             [{"name": p, "platforms": [rm.NODE_PLATFORM], "roles": every}
                              for p in rm.BASELINE_PROOFS])
            with self.assertRaisesRegex(rm.ManifestError, r"selected artifacts \['dns-linux-x86_64'\]"):
                emit(env, off.stand_in([]), bootstrap=True, builds=sorted(set(rs.COMPONENTS) - {rs.DNS_LINUX}))

            # Once the Hub promotes it (outside CI), the exact bytes are the next candidate's baseline.
            promoted = fx.write(env["scratch"], "bootstrap.json", manifest)
            fx.commit_edits(env["repo"], "next", {HUB_SOURCE: fx.appended("// next\n")})
            env.update(promoted=promoted, digest=rm.sha256(promoted.read_bytes()), manifest=manifest,
                       source=manifest["source_commit"], ids=[*env["ids"], fx.run(env["repo"], "rev-parse", "HEAD")])
            follow = emit(env, off.stand_in([HUB]), version="1.5.0")
            self.assertEqual(follow["summary"]["rebuild"], [HUB])
            self.assertEqual(follow["manifest"]["previous"]["manifest_sha256"], env["digest"])
            for name, entry in follow["manifest"]["artifacts"].items():
                if name != HUB:
                    self.assertEqual(entry, manifest["artifacts"][name])


class Cli(unittest.TestCase):
    def test_the_cli_refuses_with_status_1_and_writes_nothing(self):
        script = Path(rm.__file__).resolve()
        with synthetic() as env:
            out = env["scratch"] / "candidate.json"
            refused = subprocess.run(
                [sys.executable, "-I", str(script), "candidate", "--version", VERSION, "--repository",
                 RUN["repository"], "--workflow", RUN["workflow"], "--run-id", "1", "--run-attempt", "1",
                 "--out", str(out)], cwd=env["repo"], capture_output=True, text=True, env={**os.environ})
            self.assertEqual(refused.returncode, 1)
            self.assertRegex(refused.stderr, "^release candidate refused: missing promoted manifest")
            self.assertFalse(out.exists())

    def test_the_cli_requires_a_run(self):
        with synthetic() as env, contextlib.redirect_stderr(io.StringIO()) as err:
            cwd = os.getcwd()
            os.chdir(env["repo"])
            try:
                self.assertEqual(rm.main(["candidate", "--bootstrap"]), 1)
            finally:
                os.chdir(cwd)
        self.assertIn("run repository '' is not a name", err.getvalue())


if __name__ == "__main__":
    unittest.main()


def linux_assets(folder: Path, candidate: str, binaries=("orbit-gateway",)) -> Path:
    """This attempt's release-binaries output: each asset and its sha256sum sidecar."""
    names = {"orbit-gateway": f"orbit-gateway-{candidate}-linux-x86_64",
             "orbit-agent": f"orbit-agent-{candidate}-linux-x86_64.tar.gz",
             "orbit-dns": f"orbit-dns-{candidate}-linux-x86_64"}
    folder.mkdir(parents=True, exist_ok=True)
    for binary in binaries:
        data = f"{binary} at {candidate}".encode()
        (folder / names[binary]).write_bytes(data)
        (folder / f"{names[binary]}.sha256").write_text(f"{hashlib.sha256(data).hexdigest()}  {names[binary]}\n")
    return folder


class CollectBuilds(unittest.TestCase):
    """collect_builds: the orbit-release-builds/1 document CI assembles from one attempt's producers."""

    HEAD = "c" * 40

    def test_linux_assets_and_signing_inputs_from_this_attempt(self):
        with tempfile.TemporaryDirectory() as folder:
            assets = linux_assets(Path(folder), self.HEAD, ("orbit-gateway", "orbit-agent"))
            signing = {"technician-darwin-arm64": {"sha256": "d" * 64, "artifact_id": 77, "run_attempt": 1},
                       "station-darwin-arm64": None}
            builds = rm.collect_builds(assets, candidate=self.HEAD, run=RUN, version="1.3.1",
                                       repository="example/orbit", signing_inputs=signing)
        self.assertEqual(builds["schema"], rm.BUILDS_SCHEMA)
        self.assertEqual(builds["run"], RUN)
        self.assertEqual(sorted(builds["artifacts"]),
                         [rs.HUB, rs.TECHNICIAN_DARWIN, rs.TECHNICIAN_LINUX])
        hub = builds["artifacts"][rs.HUB]
        self.assertEqual(hub["ref"], f"https://github.com/example/orbit/releases/download/builds-main/"
                                     f"orbit-gateway-{self.HEAD}-linux-x86_64@sha256:{hub['sha256']}")
        darwin = builds["artifacts"][rs.TECHNICIAN_DARWIN]
        # An unsigned signing input is never mistaken for a signed distributable.
        self.assertTrue(darwin["ref"].startswith(rm.SIGNING_INPUT_REF))
        self.assertTrue(darwin["ref"].endswith("/actions/runs/4242/artifacts/77@sha256:" + "d" * 64))
        for entry in builds["artifacts"].values():
            self.assertEqual((entry["source_commit"], entry["run_id"], entry["run_attempt"]),
                             (self.HEAD, 4242, 1))
            self.assertIsNone(rm.production_ref(entry["ref"]))

    def test_refuses_mismatched_sidecars_and_other_attempts(self):
        with tempfile.TemporaryDirectory() as folder:
            assets = linux_assets(Path(folder), self.HEAD)
            name = f"orbit-gateway-{self.HEAD}-linux-x86_64"
            (assets / name).write_bytes(b"rebuilt elsewhere")
            with self.assertRaisesRegex(rm.ManifestError, "does not match its bytes"):
                rm.collect_builds(assets, candidate=self.HEAD, run=RUN, version="1.3.1", repository="e/o")
            (assets / f"{name}.sha256").unlink()
            with self.assertRaisesRegex(rm.ManifestError, "no .sha256 sidecar"):
                rm.collect_builds(assets, candidate=self.HEAD, run=RUN, version="1.3.1", repository="e/o")
        cases = {
            "mixed run attempts": {"station-darwin-arm64": {"sha256": "d" * 64, "artifact_id": 7, "run_attempt": 2}},
            "not an Apple signing-input target": {"hub-linux-x86_64": {"sha256": "d" * 64, "artifact_id": 7,
                                                                      "run_attempt": 1}},
            "no SHA-256": {"orbit-darwin-arm64": {"sha256": "", "artifact_id": 7, "run_attempt": 1}},
            "no artifact id": {"orbit-darwin-arm64": {"sha256": "d" * 64, "artifact_id": "", "run_attempt": 1}},
            "must be exactly": {"orbit-darwin-arm64": {"sha256": "d" * 64}},
        }
        for message, signing in cases.items():
            with self.subTest(message), tempfile.TemporaryDirectory() as folder:
                with self.assertRaisesRegex(rm.ManifestError, message):
                    rm.collect_builds(Path(folder), candidate=self.HEAD, run=RUN, version="1.3.1",
                                      repository="e/o", signing_inputs=signing)

    def test_next_version_follows_the_promoted_release(self):
        self.assertEqual(rm.next_version({"version": "1.3.0"}), "1.3.1")
        self.assertEqual(rm.next_version({"version": "2.0.9-rc.1"}), "2.0.10")
        with self.assertRaisesRegex(rm.ManifestError, "first release"):
            rm.next_version(None)


class PrepareInCI(unittest.TestCase):
    """prepare: what CI runs after its producers. It plans from the promoted baseline, collects only this
    attempt's builds and refuses an incomplete candidate; evidence comes later, against its draft."""

    def prepare(self, env, select, builds, run=RUN, version=None):
        return rm.prepare(env["repo"], version=version, builds=builds, run=run, promoted_path=env["promoted"],
                          promoted_sha256=env["digest"], select=select, components=rs.COMPONENTS,
                          export=off.export(True))

    def test_complete_candidate_from_a_promoted_baseline(self):
        select = off.stand_in([HUB])
        with synthetic(("Hub", {HUB_SOURCE: fx.appended("// hub\n")})) as env:
            head = env["ids"][-1]
            with tempfile.TemporaryDirectory() as folder:
                assets = linux_assets(Path(folder), head)
                prepared = self.prepare(env, select, lambda version, selected: rm.collect_builds(
                    assets, candidate=head, run=RUN, version=version, repository="example/orbit"))
            self.assertEqual(prepared["version"], "1.3.1")
            self.assertEqual(prepared["summary"]["base"], env["source"])
            artifacts = prepared["artifacts"]
            self.assertEqual(artifacts[HUB]["build"], {"source_commit": head, "run_id": 4242, "run_attempt": 1})
            for name in set(rs.COMPONENTS) - {HUB}:
                self.assertEqual(artifacts[name], env["manifest"]["artifacts"][name])
            document = rm.draft(env["repo"], prepared)
            self.assertEqual(document["schema"], rm.DRAFT_SCHEMA)
            self.assertEqual(document["previous"]["manifest_sha256"], env["digest"])
            self.assertEqual(document["provenance"], RUN)

    def test_an_intervening_failed_push_makes_the_candidate_incomplete(self):
        # A failed push changed the Mac Station; this push only rebuilt the Hub. The promoted baseline still
        # selects the Mac Station, and with no verified signing input for it the candidate is refused, not
        # silently dropped.
        select = off.stand_in([rs.STATION_DARWIN, HUB])
        with synthetic(("A failed", {off.ICON: fx.appended("a")}),
                       ("B", {HUB_SOURCE: fx.appended("// b\n")})) as env:
            head = env["ids"][-1]
            with tempfile.TemporaryDirectory() as folder:
                assets = linux_assets(Path(folder), head)
                with self.assertRaisesRegex(rm.ManifestError, "were not built by this run's attempt"):
                    self.prepare(env, select, lambda version, selected: rm.collect_builds(
                        assets, candidate=head, run=RUN, version=version, repository="example/orbit",
                        selected=selected))

    def test_an_intervening_iphone_change_requires_its_ci_signing_input(self):
        # The iPhone app now has a CI signing-input producer (apple-signing-inputs.yml).
        # Without it the candidate refuses; with it, commander-ios-arm64 is rebuilt and nothing stays pending.
        select = off.stand_in([rs.COMMANDER_IOS, HUB])
        with synthetic(("A failed", {IOS_SOURCE: fx.appended("// a\n")}),
                       ("B", {HUB_SOURCE: fx.appended("// b\n")})) as env:
            head = env["ids"][-1]
            with tempfile.TemporaryDirectory() as folder:
                assets = linux_assets(Path(folder), head)
                with self.assertRaisesRegex(rm.ManifestError, "were not built by this run's attempt"):
                    self.prepare(env, select, lambda version, selected: rm.collect_builds(
                        assets, candidate=head, run=RUN, version=version, repository="example/orbit",
                        selected=selected))
                signing = {rs.COMMANDER_IOS: {"sha256": "e" * 64, "artifact_id": 88, "run_attempt": 1}}
                prepared = self.prepare(env, select, lambda version, selected: rm.collect_builds(
                    assets, candidate=head, run=RUN, version=version, repository="example/orbit",
                    signing_inputs=signing, selected=selected))
            self.assertEqual(prepared["pending"], {})
            self.assertTrue(prepared["artifacts"][rs.COMMANDER_IOS]["ref"].startswith(rm.SIGNING_INPUT_REF))
            self.assertEqual(prepared["artifacts"][rs.COMMANDER_IOS]["build"]["run_id"], RUN["run_id"])
            self.assertEqual(prepared["artifacts"][HUB]["build"]["run_id"], RUN["run_id"])

    def test_a_rerun_attempt_cannot_reuse_an_earlier_attempts_inputs(self):
        select = off.stand_in([rs.TECHNICIAN_DARWIN])
        with synthetic(("Hub", {HUB_SOURCE: fx.appended("// hub\n")})) as env:
            head = env["ids"][-1]
            rerun = RUN | {"run_attempt": 2}
            signing = {"technician-darwin-arm64": {"sha256": "d" * 64, "artifact_id": 9, "run_attempt": 1}}
            with tempfile.TemporaryDirectory() as folder:
                with self.assertRaisesRegex(rm.ManifestError, "mixed run attempts"):
                    self.prepare(env, select, lambda version, selected: rm.collect_builds(
                        Path(folder), candidate=head, run=rerun, version=version, repository="e/o",
                        signing_inputs=signing), run=rerun)

    def test_no_shipped_change_prepares_nothing(self):
        select = off.stand_in([])
        with synthetic(("docs", {"docs/notes.md": fx.appended("x\n")})) as env:
            prepared = self.prepare(env, select, lambda version, selected: self.fail("nothing to build"))
            self.assertIsNone(prepared["version"])
            self.assertEqual(prepared["summary"]["kind"], "none")

    def test_cli_writes_builds_draft_and_summary(self):
        select = off.stand_in([HUB])
        with synthetic(("Hub", {HUB_SOURCE: fx.appended("// hub\n")})) as env:
            head = env["ids"][-1]
            assets = linux_assets(env["scratch"] / "assets", head)
            out = env["scratch"] / "out"
            argv = ["prepare", "--promoted", str(env["promoted"]), "--promoted-sha256", env["digest"],
                    "--assets", str(assets), "--out-dir", str(out), "--repository", RUN["repository"],
                    "--workflow", RUN["workflow"], "--run-id", "4242", "--run-attempt", "1"]
            cwd = os.getcwd()
            os.chdir(env["repo"])
            try:
                stdout = io.BytesIO()
                with unittest.mock.patch.object(rm, "default_selector", lambda s, c: (select, rs.COMPONENTS)), \
                        unittest.mock.patch.object(rm, "exporter_check", lambda root, cargo="cargo": True), \
                        unittest.mock.patch.object(sys, "stdout", io.TextIOWrapper(stdout)):
                    self.assertEqual(rm.main(argv), 0)
                # A tampered promotion digest refuses.
                bad = argv.copy()
                bad[bad.index(env["digest"])] = "f" * 64
                with contextlib.redirect_stderr(io.StringIO()) as err:
                    self.assertEqual(rm.main(bad), 1)
                self.assertIn("promotion digest", err.getvalue())
            finally:
                os.chdir(cwd)
            summary = json.loads((out / "summary.json").read_bytes())
            self.assertEqual((summary["kind"], summary["version"], summary["complete"]), ("artifacts", "1.3.1", True))
            builds = json.loads((out / "builds.json").read_bytes())
            self.assertEqual(sorted(builds["artifacts"]), [HUB])
            draft = json.loads((out / "draft.json").read_bytes())
            self.assertEqual(draft["artifacts"][HUB]["sha256"], builds["artifacts"][HUB]["sha256"])


def producer_inputs(folder: Path, candidate: str, names) -> dict:
    """What CI's producers would hand collect_builds for `names`: Linux assets, verified signing inputs and
    station-linux.yml's publication."""
    binaries = {rs.HUB: "orbit-gateway", rs.TECHNICIAN_LINUX: "orbit-agent", rs.DNS_LINUX: "orbit-dns"}
    linux_assets(folder, candidate, [binaries[name] for name in names if name in binaries])
    signing = {name: {"sha256": hashlib.sha256(name.encode()).hexdigest(), "artifact_id": 100 + i, "run_attempt": 1}
               for i, name in enumerate(sorted(names)) if name in rm.SIGNING_INPUT_TARGETS}
    station = None
    if rs.STATION_LINUX in names:
        station = {"selected": True, "sha256": "5" * 64, "asset": f"orbit-station-{candidate}-linux-x86_64.tar.gz",
                   "run_id": 9001, "run_attempt": 3, "workflow": ".github/workflows/station-linux.yml"}
    return {"signing_inputs": signing, "station": station}


class ProducerCoverage(unittest.TestCase):
    """Every artifact release_selection can select has a producer prepare collects, or a pending policy."""

    def prepare(self, env, select, inputs, run=RUN):
        head = env["ids"][-1]
        return rm.prepare(env["repo"], version=None, run=run, promoted_path=env["promoted"],
                          promoted_sha256=env["digest"], select=select, components=rs.COMPONENTS,
                          export=off.export(True),
                          builds=lambda version, selected: rm.collect_builds(
                              env["scratch"] / "assets", candidate=head, run=run, version=version,
                              repository="example/orbit", selected=selected, **inputs))

    def test_every_component_is_covered(self):
        produced = set(rm.LINUX_ASSETS) | set(rm.SIGNING_INPUT_TARGETS) | set(rm.EXTERNAL_PRODUCERS)
        self.assertEqual(set(rs.COMPONENTS) - produced - set(rm.PENDING_POLICY), set())
        self.assertLessEqual(produced | set(rm.PENDING_POLICY), set(rs.COMPONENTS))
        for name in rs.COMPONENTS:
            select = off.stand_in([name])
            with self.subTest(name), synthetic(("change", {HUB_SOURCE: fx.appended("// x\n")})) as env:
                head = env["ids"][-1]
                inputs = producer_inputs(env["scratch"] / "assets", head, [name])
                prepared = self.prepare(env, select, inputs)
                entry = prepared["artifacts"][name]
                if name in produced:
                    self.assertEqual(entry["build"]["source_commit"], head)
                    self.assertEqual(entry["version"], "1.3.1")
                    self.assertEqual(prepared["pending"], {})
                else:
                    self.assertEqual(entry, env["manifest"]["artifacts"][name])
                    self.assertEqual(set(prepared["pending"]), {name})

    def test_external_workflow_cannot_claim_to_be_the_candidate(self):
        for workflow in (*rs.LINUX_SERVER_WORKFLOWS, RUN["workflow"] + "@main"):
            with self.assertRaises(rm.ManifestError):
                rm.verify_run(RUN | {"workflow": workflow}, "candidate")

    def test_harmonized_producers_keep_exact_workflow_and_selected_ids(self):
        targets = [rs.STATION_DARWIN, rs.TECHNICIAN_DARWIN, rs.COMMANDER_MACOS, rs.COMMANDER_IOS]
        with tempfile.TemporaryDirectory() as folder:
            inputs = producer_inputs(Path(folder), "a" * 40, [*targets, rs.STATION_LINUX])
            workflow = ".github/workflows/conn-server-linux.yml"
            inputs["station"]["workflow"] = workflow
            signing = {rs.HARMONIZED_IDS[name]: record for name, record in inputs["signing_inputs"].items()}
            inputs["signing_inputs"] = signing
            for names in ([*targets, rs.STATION_LINUX], [*signing, "conn-server-linux-x86_64"]):
                builds = rm.collect_builds(Path(folder), candidate="a" * 40, run=RUN, version="1.0.1",
                                           repository="example/orbit", selected=names, **inputs)
                self.assertEqual(set(builds["artifacts"]), set(names))
                server = names[-1]
                producer = rm.verified_external(builds, RUN)[server]
                self.assertEqual(producer["workflow"], workflow)
                rm.verify_build(producer | {"source_commit": "a" * 40}, "server", server)
                with self.assertRaises(rm.ManifestError):
                    rm.verify_build(producer | {"source_commit": "a" * 40, "workflow": workflow + "@main"},
                                    "server", server)
            signing[rs.COMMANDER_IOS] = signing["conn-ios-arm64"]
            with self.assertRaisesRegex(rm.ManifestError, "mixed"):
                rm.collect_builds(Path(folder), candidate="a" * 40, run=RUN, version="1.0.1",
                                  repository="example/orbit", **inputs)

    def test_the_linux_station_binds_its_own_workflow_run(self):
        select = off.stand_in([rs.STATION_LINUX])
        with synthetic(("change", {HUB_SOURCE: fx.appended("// x\n")})) as env:
            head = env["ids"][-1]
            inputs = producer_inputs(env["scratch"] / "assets", head, [rs.STATION_LINUX])
            entry = self.prepare(env, select, inputs)["artifacts"][rs.STATION_LINUX]
            self.assertEqual(entry["build"], {"source_commit": head, "run_id": 9001, "run_attempt": 3,
                                              "workflow": ".github/workflows/station-linux.yml"})
            self.assertTrue(entry["ref"].endswith(f"builds-main/orbit-station-{head}-linux-x86_64.tar.gz@sha256:"
                                                  + "5" * 64))
            bad = {
                "workflow": dict(inputs["station"], workflow=".github/workflows/ci.yml"),
                "asset": dict(inputs["station"], asset="orbit-station-other.tar.gz"),
                "digest": dict(inputs["station"], sha256="nope"),
                "own run": dict(inputs["station"], run_id=RUN["run_id"]),
            }
            for label, station in bad.items():
                with self.subTest(label), self.assertRaises(rm.ManifestError):
                    self.prepare(env, select, inputs | {"station": station})
            # station-linux.yml published nothing for this commit: the selected Station is missing.
            with self.assertRaisesRegex(rm.ManifestError, "were not built"):
                self.prepare(env, select, inputs | {"station": {"selected": False, "run_id": 9001,
                                                                "run_attempt": 3, "workflow": "x"}})

    def test_an_unpinned_commander_is_pending_not_stuck(self):
        select = off.stand_in([rs.COMMANDER_MACOS, HUB])
        with synthetic(("change", {HUB_SOURCE: fx.appended("// x\n")})) as env:
            head = env["ids"][-1]
            inputs = producer_inputs(env["scratch"] / "assets", head, [HUB])
            inputs["signing_inputs"] = {rs.COMMANDER_MACOS: {"deferred": "unpinned-cef-bootstrap"}}
            prepared = self.prepare(env, select, inputs)
            self.assertEqual(prepared["pending"], {rs.COMMANDER_MACOS: {"reason": "unpinned-cef-bootstrap",
                                                                        "since_commit": head}})
            inputs["signing_inputs"] = {rs.COMMANDER_MACOS: {"deferred": "private-apple-build"}}
            with self.assertRaisesRegex(rm.ManifestError, "cannot be deferred"):
                self.prepare(env, select, inputs)

    def test_only_the_policy_may_defer(self):
        head = "c" * 40
        base = {"schema": rm.BUILDS_SCHEMA, "source_commit": head, "run": RUN, "artifacts": {}}
        for deferred, message in (({HUB: "private-apple-build"}, "cannot be deferred"),
                                  ({rs.COMMANDER_IOS: "unpinned-cef-bootstrap"}, "cannot be deferred"),
                                  ({rs.COMMANDER_IOS: "private-apple-build"}, "deferred but not selected")):
            with self.subTest(deferred=deferred), self.assertRaisesRegex(rm.ManifestError, message):
                rm.verified_builds(base | {"deferred": deferred}, head, RUN, {HUB: ["r"]}, "1.3.1", rs.COMPONENTS)
        with self.assertRaisesRegex(rm.ManifestError, "first release"):
            rm.next_pending(None, {}, {rs.COMMANDER_IOS: "private-apple-build"}, head)

    def test_pending_survives_promotions_until_rebuilt(self):
        earlier = "e" * 40

        def promoted_pending(manifest, repo):
            return manifest | {"pending": {rs.COMMANDER_IOS: {"reason": "private-apple-build",
                                                              "since_commit": earlier}}}

        select = off.stand_in([HUB])
        with synthetic(("change", {HUB_SOURCE: fx.appended("// x\n")}), tamper=promoted_pending) as env:
            head = env["ids"][-1]
            prepared = self.prepare(env, select, producer_inputs(env["scratch"] / "assets", head, [HUB]))
            self.assertEqual(prepared["pending"],
                             {rs.COMMANDER_IOS: {"reason": "private-apple-build", "since_commit": earlier}})
        self.assertEqual(rm.next_pending({"pending": {rs.COMMANDER_IOS: {"reason": "private-apple-build",
                                                                          "since_commit": earlier}}},
                                         {rs.COMMANDER_IOS: {}}, {}, "c" * 40), {})

    def test_a_promoted_manifest_must_respect_the_policy(self):
        for pending in ({HUB: {"reason": "private-apple-build", "since_commit": "e" * 40}},
                        {rs.COMMANDER_IOS: {"reason": "whatever", "since_commit": "e" * 40}},
                        {rs.COMMANDER_IOS: {"reason": "private-apple-build"}}):
            with self.subTest(pending=pending):
                with synthetic(("change", {HUB_SOURCE: fx.appended("// x\n")}),
                               tamper=lambda manifest, repo: manifest | {"pending": pending}) as env:
                    with self.assertRaisesRegex(rm.ManifestError, "pending"):
                        self.prepare(env, off.stand_in([HUB]), {"signing_inputs": None, "station": None})
