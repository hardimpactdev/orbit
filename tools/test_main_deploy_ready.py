"""Offline publication races for the main deployment gate."""

import contextlib
import io
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import call, patch

import main_deploy_ready as gate


HEAD, PARENT, OLD = CHAIN = ["bd01a9e4", "6c4f1016", "91abb4f2"]
HUB, AGENT = gate.BINARIES
FORMER = "orbit-gateway"


def pair(binary, sha):
    name = f"{binary}-{sha}-linux-x86_64"
    if binary == AGENT:
        name += ".tar.gz"
    return [{"name": name + ext, "state": "uploaded", "size": 42} for ext in ("", ".sha256")]


OLD_PAIRS = pair(HUB, OLD) + pair(AGENT, OLD)
REAL_RELEASES = gate.releases
# A planner from before 3P-9a still reads the manifest that 3P-9a deleted.
CRASHING_PLANNER = (b"raise FileNotFoundError(2, 'No such file or directory', "
                    b"'conn/apps/gpui/panels/bundled-panels.txt')")


def fake_git(planners, timeouts=(), target=b"PLANNER_LAYOUT_VERSION = 0"):
    """Serve each candidate's standalone plan.py from `planners`; run it for real unless it times out."""
    real_run = subprocess.run

    def run(command, **kwargs):
        if command[:2] == ["git", "cat-file"]:
            return subprocess.CompletedProcess(command, 1)  # Older standalone planner.
        if command[:2] == ["git", "show"]:
            sha, path = command[2].split(":", 1)
            assert path == "tools/ci-plan/plan.py", path
            if sha == "HEAD":
                if target is None:
                    raise subprocess.CalledProcessError(128, command)
                return subprocess.CompletedProcess(command, 0, stdout=target)
            return subprocess.CompletedProcess(command, 0, stdout=planners[sha])
        if command[-1] in timeouts:
            raise subprocess.TimeoutExpired(command, kwargs["timeout"])
        # Without a timeout Popen does not poll through the patched time.sleep.
        kwargs.pop("timeout")
        return real_run(command, stderr=subprocess.DEVNULL, **kwargs)

    return patch.object(subprocess, "run", side_effect=run)


def planner(releases):
    return f"print('releases={json.dumps(releases)}')".encode()


class PlannerTests(unittest.TestCase):
    def setUp(self):
        self.deadline = gate.time.monotonic() + 900
        self.addCleanup(gate.releases.cache_clear)

    def test_only_exact_historical_declaration_enables_releases_only(self):
        for declaration, extra in [
            ('RELEASES_ONLY_FLAG = "--releases-only"', ["--releases-only"]),
            ("", []),
            ('# RELEASES_ONLY_FLAG = "--releases-only"', []),
        ]:
            with self.subTest(declaration=declaration):
                gate.releases.cache_clear()
                source = (f"{declaration}\nimport sys\n"
                          f"assert sys.argv[1:] == {[OLD, *extra]!r}\n"
                          "print('releases=[]')").encode()
                with fake_git({OLD: source}):
                    self.assertEqual(gate.releases(OLD, self.deadline), [])

    def test_candidate_planner_ignores_dns_only_changes(self):
        for package, expected in [(HUB, [HUB]), ("orbit-dns", [])]:
            with self.subTest(package=package), fake_git({OLD: planner([package])}):
                gate.releases.cache_clear()
                self.assertEqual(gate.releases(OLD, self.deadline), expected)
                if package == "orbit-dns":
                    self.assertEqual(gate.missing_pairs(CHAIN, OLD_PAIRS, self.deadline), {})

    def test_former_hub_assets_and_planner_tokens_count_as_the_hub(self):
        old_agent = pair(AGENT, OLD)
        for tokens, expected in [([], {}), ([HUB], {HUB: 2}), ([FORMER], {HUB: 2}),
                                 (["orbit-dns"], {})]:
            for hub in (pair(HUB, OLD), pair(FORMER, OLD)):
                with self.subTest(tokens=tokens, asset=hub[0]["name"]), fake_git({OLD: planner(tokens)}):
                    gate.releases.cache_clear()
                    self.assertEqual(gate.missing_pairs(CHAIN, hub + old_agent, self.deadline), expected)
        # The newest pair under either name decides, and a pair never spans two names.
        with fake_git({OLD: planner([HUB])}):
            gate.releases.cache_clear()
            newest = pair(HUB, HEAD) + pair(FORMER, OLD) + pair(AGENT, HEAD)
            self.assertEqual(gate.missing_pairs(CHAIN, newest, self.deadline), {})
            mixed = [pair(HUB, HEAD)[0], pair(FORMER, HEAD)[1]] + pair(AGENT, HEAD)
            self.assertEqual(gate.missing_pairs(CHAIN, mixed, self.deadline), {HUB: 3})

    def test_supplement_selects_the_hub_only_without_a_pair_under_either_name(self):
        others = pair(AGENT, HEAD) + pair("orbit-dns", HEAD)
        for name in (HUB, FORMER):
            plan = gate.supplement_plan(CHAIN, pair(name, HEAD) + others, [], {}, False, False, False, self.deadline)
            self.assertEqual(plan, ([], {}, False, False, False, ""))
        plan = gate.supplement_plan(CHAIN, others, [], {}, False, False, False, self.deadline)
        self.assertEqual(plan, ([HUB], {HUB: "orbit-hub"}, True, False, False, ""))

    def test_layout_checked_before_accepting_empty_or_dns_only_plans(self):
        bumped = b"PLANNER_LAYOUT_VERSION = 1\n"
        for base, target, compatible in [
            (b"", bumped, False),
            (bumped, bumped, True),
            (bumped, b"pass", False),
            (b"", None, False),
            (b"", b"\xff", False),
            (b"", b"PLANNER_LAYOUT_VERSION = False", False),
            (b"PLANNER_LAYOUT_VERSION = -1\n", b"pass", False),
            (b"", bumped * 2, False),
            (b"", b"PLANNER_LAYOUT_VERSION", False),
            (b"", b"PLANNER_LAYOUT_VERSION = 'synthetic-secret'", False),
            (b"", b"PLANNER_LAYOUT_VERSION =", False),
        ]:
            for changes in ([], ["orbit-dns"]):
                with self.subTest(base=base, target=target, changes=changes):
                    gate.releases.cache_clear()
                    log = io.StringIO()
                    with fake_git({OLD: base + planner(changes)}, target=target), contextlib.redirect_stderr(log):
                        assets = pair(HUB, HEAD) + OLD_PAIRS
                        self.assertEqual(gate.missing_pairs(CHAIN, assets, self.deadline),
                                         {} if compatible else {AGENT: 2})
                    self.assertNotIn("synthetic-secret", log.getvalue())

    def test_unverified_layout_bindings_reject_both_historical_pairs(self):
        alias = b"from os import X_OK as PLANNER_LAYOUT_VERSION"
        for target in [
            alias,
            b"from surfaces import PLANNER_LAYOUT_VERSION",
            b"PLANNER_LAYOUT_VERSION = 0\n" + alias,
            b"from surfaces import *",
            b"def PLANNER_LAYOUT_VERSION(): pass",
        ]:
            with self.subTest(target=target), fake_git({OLD: planner([])}, target=target):
                gate.releases.cache_clear()
                with contextlib.redirect_stderr(io.StringIO()):
                    self.assertEqual(gate.missing_pairs(CHAIN, OLD_PAIRS, self.deadline),
                                     {HUB: 2, AGENT: 2})

    def test_crashed_or_timed_out_planner_makes_both_binaries_incompatible(self):
        planners = {OLD: CRASHING_PLANNER, PARENT: b"raise SystemExit(3)", HEAD: planner([])}
        with fake_git(planners, timeouts={HEAD}):
            for sha, logged in [(OLD, "exited with 1"), (PARENT, "exited with 3"), (HEAD, "timed out")]:
                with self.subTest(sha=sha):
                    gate.releases.cache_clear()
                    stderr = io.StringIO()
                    with contextlib.redirect_stderr(stderr):
                        self.assertEqual(gate.releases(sha, self.deadline), list(gate.BINARIES))
                    self.assertIn(f"{sha}: historical planner {logged}", stderr.getvalue())
            gate.releases.cache_clear()
            # Never an empty plan: the newest complete pair stays incompatible for both binaries.
            with contextlib.redirect_stderr(io.StringIO()):
                self.assertEqual(gate.missing_pairs(CHAIN, OLD_PAIRS, self.deadline), {HUB: 2, AGENT: 2})

    def test_extraction_failures_and_malformed_plans_still_raise(self):
        def unreadable(command, **kwargs):
            if command[:2] == ["git", "cat-file"]:
                return subprocess.CompletedProcess(command, 1)
            raise subprocess.CalledProcessError(128, command)

        gate.releases.cache_clear()
        with patch.object(subprocess, "run", side_effect=unreadable):
            with self.assertRaises(subprocess.CalledProcessError):
                gate.releases(OLD, self.deadline)
        for output, error in [(b"print('releases=not json')", json.JSONDecodeError),
                              (b"print('releases={\"a\": 1}')", ValueError),
                              (b"print('releases=[1]')", ValueError),
                              (b"print('rust=true')", ValueError)]:
            with self.subTest(output=output):
                gate.releases.cache_clear()
                with fake_git({OLD: output}), self.assertRaises(error):
                    gate.releases(OLD, self.deadline)


class DeploymentTests(unittest.TestCase):
    def setUp(self):
        self.recent_runs = []
        self.sha_runs = {}
        self.release_responses = None
        self.api_paths = []

        def fake_api(path):
            self.api_paths.append(path)
            if path == "releases/tags/builds-main":
                if self.release_responses is not None:
                    result = self.release_responses.pop(0)
                    if isinstance(result, BaseException):
                        raise result
                    return result
                return {"id": 42}
            if path == "actions/workflows/ci.yml/runs?branch=main&event=push&per_page=100":
                if callable(self.recent_runs):
                    return {"workflow_runs": self.recent_runs()}
                return {"workflow_runs": list(self.recent_runs)}
            if path.startswith("actions/workflows/ci.yml/runs?head_sha="):
                sha = path.split("head_sha=", 1)[1].split("&", 1)[0]
                runs = self.sha_runs.get(sha, [])
                if callable(runs):
                    runs = runs()
                return {"workflow_runs": list(runs)}
            raise AssertionError(f"unexpected api path: {path}")

        self.api = self.enterContext(patch.object(gate.github, "api", side_effect=fake_api))
        self.assets = self.enterContext(patch.object(gate.github, "assets"))
        self.clock = self.enterContext(patch.object(gate.time, "monotonic", return_value=0))
        self.sleep = self.enterContext(patch.object(gate.time, "sleep", side_effect=self.advance))
        self.plan = self.enterContext(patch.object(gate, "releases", side_effect=lambda sha, deadline:
                                                    [HUB] if sha == OLD else []))

    def advance(self, seconds):
        self.clock.return_value += seconds

    def test_disabled_publishing_skips_before_git_or_github(self):
        with tempfile.TemporaryDirectory() as folder:
            config = Path(folder, "publishing.json")
            config.write_text('{"builds-main": false, "builds-rehearsal": false, "static-php": false, "core-yaml-nightly": false}')
            with patch.object(gate.publishing, "FILE", config), patch.object(subprocess, "check_output") as git:
                gate.main()
        git.assert_not_called()
        self.api.assert_not_called()

    def test_transient_server_error_during_poll(self):
        self.recent_runs = [{"head_sha": PARENT, "status": "in_progress"}]
        error = subprocess.CalledProcessError(1, "gh", stderr="gh: Bad Gateway (HTTP 502)")
        self.assets.side_effect = [OLD_PAIRS, error, OLD_PAIRS + pair(HUB, PARENT)]
        gate.wait_for_builds(CHAIN)
        self.assertEqual(self.sleep.call_args_list, [call(15), call(5)])

    def test_parent_upload_in_two_parts(self):
        hub = pair(HUB, PARENT)
        self.assets.side_effect = [OLD_PAIRS, OLD_PAIRS + hub[:1], OLD_PAIRS + hub]
        self.recent_runs = [{"head_sha": PARENT, "status": "in_progress"}]
        gate.wait_for_builds(CHAIN)
        self.assertEqual(self.sleep.call_args_list, [call(15), call(15)])
        run_queries = [p for p in self.api_paths if "ci.yml/runs" in p]
        self.assertTrue(run_queries)
        for query in run_queries:
            self.assertNotIn("status=", query)

    def test_non_queued_non_in_progress_status_still_waits(self):
        self.recent_runs = [{"head_sha": PARENT, "status": "waiting"}]
        self.assets.side_effect = [OLD_PAIRS, OLD_PAIRS + pair(HUB, PARENT)]
        gate.wait_for_builds(CHAIN)
        self.sleep.assert_called_once_with(15)

    def test_active_parent_omitted_from_branch_listing_recovered_by_head_sha(self):
        # Simulates run 50342560083: branch listing omits or lags behind the active parent run,
        # while the direct head_sha lookup still observes it in_progress.
        self.recent_runs = []
        self.sha_runs = {PARENT: [{"head_sha": PARENT, "status": "in_progress"}]}
        self.assets.side_effect = [OLD_PAIRS, OLD_PAIRS + pair(HUB, PARENT)]
        gate.wait_for_builds(CHAIN)
        self.sleep.assert_called_once_with(15)
        self.assertIn(f"actions/workflows/ci.yml/runs?head_sha={PARENT}&event=push&per_page=100", self.api_paths)

    def test_new_build_and_unchanged_ancestor(self):
        self.assets.return_value = pair(HUB, HEAD) + pair(AGENT, OLD)
        gate.wait_for_builds(CHAIN)
        self.plan.assert_called_once_with(OLD, 900)
        self.assertFalse([p for p in self.api_paths if "ci.yml/runs" in p])

    def test_failed_parent_and_unrelated_runs(self):
        self.assets.return_value = OLD_PAIRS
        self.recent_runs = [
            {"head_sha": PARENT, "status": "completed", "conclusion": "failure"},
            {"head_sha": HEAD, "status": "in_progress"},
            {"head_sha": OLD, "status": "in_progress"},
            {"head_sha": "side", "status": "in_progress"},
        ]
        self.sha_runs = {PARENT: [{"head_sha": PARENT, "status": "completed", "conclusion": "failure"}]}
        with self.assertRaisesRegex(SystemExit, f"orbit-hub.*{PARENT}.*{OLD}"):
            gate.wait_for_builds(CHAIN)
        self.sleep.assert_not_called()

    def test_completion_between_api_calls(self):
        self.assets.side_effect = [OLD_PAIRS, OLD_PAIRS + pair(HUB, PARENT)]
        gate.wait_for_builds(CHAIN)
        self.sleep.assert_not_called()

    def test_first_publication(self):
        self.release_responses = [subprocess.CalledProcessError(1, "gh", stderr="(HTTP 404)"), {"id": 42}]
        self.recent_runs = [{"head_sha": PARENT, "status": "queued"}]
        self.assets.return_value = pair(HUB, PARENT) + pair(AGENT, PARENT)
        gate.wait_for_builds(CHAIN)
        self.sleep.assert_called_once_with(15)

    def test_timeout(self):
        def assets(_):
            self.advance(899)
            return OLD_PAIRS

        self.assets.side_effect = assets
        self.recent_runs = [{"head_sha": PARENT, "status": "in_progress"}]
        with self.assertRaisesRegex(SystemExit, "timed out.*orbit-hub"):
            gate.wait_for_builds(CHAIN)
        self.sleep.assert_called_once_with(1)

    def test_deadline_stops_ancestor_scan_and_bounds_subprocesses(self):
        self.assets.return_value = pair(AGENT, HEAD)
        self.addCleanup(REAL_RELEASES.cache_clear)

        def evaluate(sha, deadline):
            self.advance(898)
            result = REAL_RELEASES(sha, deadline)
            self.advance(2)
            return result

        self.plan.side_effect = evaluate
        with fake_git({PARENT: planner([])}) as run:
            with self.assertRaisesRegex(SystemExit, "timed out.*orbit-hub"):
                gate.wait_for_builds(CHAIN)
        self.plan.assert_called_once_with(PARENT, 900)
        self.assertEqual(run.call_args.kwargs["timeout"], 2)
        self.assertTrue(all(c.kwargs["timeout"] <= 2 for c in run.call_args_list))
        self.assertFalse(any("head_sha=" in p for p in self.api_paths))
        self.sleep.assert_not_called()

    def test_invalid_or_absent_agent(self):
        for index, key, value in [(0, "size", 0), (0, "size", 2**28 + 1), (1, "size", 513),
                                  (1, "state", "starter"), (0, "name", "darwin")]:
            with self.subTest(value=value):
                agent = pair(AGENT, PARENT)
                agent[index][key] = value
                self.assets.return_value = pair(HUB, HEAD) + agent
                with self.assertRaisesRegex(SystemExit, f"orbit-agent.*{PARENT}"):
                    gate.wait_for_builds(CHAIN)
        self.sleep.assert_not_called()

    def stale_agent(self, planners):
        """Use the real gate planner: the newest agent pair predates 3P-9a and its planner crashes."""
        self.plan.side_effect = REAL_RELEASES
        REAL_RELEASES.cache_clear()
        self.addCleanup(REAL_RELEASES.cache_clear)
        self.enterContext(contextlib.redirect_stderr(io.StringIO()))
        self.enterContext(fake_git({OLD: CRASHING_PLANNER, **planners}))

    def test_stale_agent_with_crashed_planner_fails_cleanly(self):
        self.stale_agent({PARENT: planner([])})
        self.assets.return_value = pair(HUB, HEAD) + pair(AGENT, OLD)
        self.recent_runs = [{"head_sha": PARENT, "status": "completed", "conclusion": "success"}]
        with self.assertRaisesRegex(
                SystemExit, "no compatible ancestor CI run active: "
                f"orbit-agent at {HEAD} \\(first parent {PARENT}, incompatible pair at {OLD}\\)$"):
            gate.wait_for_builds(CHAIN)
        self.sleep.assert_not_called()

    def test_fresh_agent_pair_restores_readiness_over_crashed_planner(self):
        # The new pair on main is the newest one, so the crashed planner of OLD is never run.
        self.stale_agent({PARENT: planner([HUB])})
        self.assets.return_value = pair(HUB, HEAD) + pair(AGENT, OLD) + pair(AGENT, PARENT)
        gate.wait_for_builds(CHAIN)
        self.assertEqual(self.plan.call_args_list, [call(PARENT, 900)])

    def test_waits_for_fresh_agent_pair_after_crashed_planner(self):
        self.stale_agent({PARENT: planner([])})
        stale = pair(HUB, HEAD) + pair(AGENT, OLD)
        self.assets.side_effect = [stale, stale + pair(AGENT, PARENT)]
        self.recent_runs = [{"head_sha": PARENT, "status": "in_progress"}]
        gate.wait_for_builds(CHAIN)
        self.sleep.assert_called_once_with(15)

    def test_revert_does_not_skip_newest_complete_pair(self):
        self.plan.side_effect = lambda sha, deadline: [AGENT] if sha == PARENT else []
        self.assets.return_value = OLD_PAIRS + pair(AGENT, PARENT)
        with self.assertRaisesRegex(SystemExit, f"orbit-agent.*incompatible pair at {PARENT}"):
            gate.wait_for_builds(CHAIN)
        self.sleep.assert_not_called()

    def test_supplement_plan_recovers_stale_agent_after_earlier_failed_push(self):
        # Hub already matches HEAD, DNS matches OLD with no changes, Agent at OLD is stale.
        dns_pair = [{"name": f"orbit-dns-{OLD}-linux-x86_64" + ext, "state": "uploaded", "size": 42}
                    for ext in ("", ".sha256")]
        assets = pair(HUB, HEAD) + pair(AGENT, OLD) + dns_pair
        self.plan.side_effect = lambda sha, deadline: [AGENT] if sha == OLD else []
        with patch.object(gate, "all_releases", return_value=[]):
            rels, pkgs, gw, ag, dns, agent_base = gate.supplement_plan(
                CHAIN, assets, [], {}, False, False, False, 900
            )
        self.assertEqual(rels, [AGENT])
        self.assertEqual(pkgs, {AGENT: AGENT})
        self.assertFalse(gw)
        self.assertTrue(ag)
        self.assertFalse(dns)
        self.assertEqual(agent_base, OLD)

    def test_supplement_plan_ignores_partial_upload_and_catches_up_dns(self):
        # Partial agent upload (no .sha256) at HEAD must not mask missing agent; missing DNS is added.
        partial_agent = [{"name": f"orbit-agent-{HEAD}-linux-x86_64.tar.gz", "state": "uploaded", "size": 42}]
        assets = pair(HUB, HEAD) + partial_agent
        self.plan.side_effect = lambda sha, deadline: []
        with patch.object(gate, "all_releases", return_value=[]):
            rels, pkgs, gw, ag, dns, agent_base = gate.supplement_plan(
                CHAIN, assets, [], {}, False, False, False, 900
            )
        self.assertEqual(rels, [AGENT, "orbit-dns"])
        self.assertEqual(pkgs, {AGENT: AGENT, "orbit-dns": "orbit-dns"})
        self.assertFalse(gw)
        self.assertTrue(ag)
        self.assertTrue(dns)
        self.assertEqual(agent_base, "")

    def test_a_compressed_hub_counts_and_a_pair_never_mixes_archive_and_binary(self):
        archive = [{"name": f"orbit-hub-{HEAD}-linux-x86_64.tar.gz" + ext, "state": "uploaded", "size": 42}
                   for ext in ("", ".sha256")]
        agent = pair(AGENT, HEAD)
        self.assertEqual(gate.missing_pairs(CHAIN, archive + agent, 900), {})
        self.assertEqual(gate.missing_pairs(CHAIN, archive[:1] + pair(HUB, HEAD)[1:] + agent, 900), {HUB: 3})

    def in_flight(self, jobs, *, missing=None, changed=(HUB,), since=(), status="in_progress"):
        """What HEAD leaves to PARENT, whose own push changed `changed` and after which `since` changed again."""
        self.recent_runs = [{"id": 7, "run_attempt": 2, "head_sha": PARENT, "status": status}]
        self.plan.side_effect = lambda sha, deadline: list(since) if sha == PARENT else [HUB]
        current = None if changed is None else list(changed)
        with (patch.object(gate, "current_releases", return_value=current) as since_parent,
              patch.object(gate.github, "attempt_jobs", return_value=jobs) as attempt):
            covered = gate.upstream_builds(CHAIN, missing or {HUB: 2}, 900)
        if attempt.called:
            attempt.assert_called_once_with(7, 2)
        for used in since_parent.call_args_list:
            self.assertEqual(used, call(OLD, 900))
        return covered

    def test_a_build_an_earlier_push_is_publishing_is_not_repeated(self):
        building = {gate.VERDICT_JOB: ["success"], gate.BUILD_JOB: [None]}
        self.assertEqual(self.in_flight(building), {HUB})
        self.assertEqual(self.in_flight({gate.VERDICT_JOB: ["success"], gate.BUILD_JOB: ["success"],
                                         "Publish main builds": [None]}), {HUB})

    def test_an_earlier_build_that_may_not_come_is_repeated(self):
        building = {gate.VERDICT_JOB: ["success"], gate.BUILD_JOB: [None]}
        for jobs in [
            {gate.BUILD_JOB: [None]},  # Its checks have not finished,
            {gate.VERDICT_JOB: [None], gate.BUILD_JOB: [None]},
            {gate.VERDICT_JOB: ["failure"], gate.BUILD_JOB: ["success"]},  # or failed,
            {gate.VERDICT_JOB: ["success"]},  # it builds nothing,
            {gate.VERDICT_JOB: ["success"], gate.BUILD_JOB: ["skipped"]},
            {gate.VERDICT_JOB: ["success"], gate.BUILD_JOB: ["failure"]},  # or a release job failed.
            building | {"Build orbit-agent for macOS": ["failure"]},
            building | {"Publish main builds": ["cancelled"]},
        ]:
            with self.subTest(jobs=jobs):
                self.assertEqual(self.in_flight(jobs), set())
        # The Hub changed again since, the earlier push did not change it (it may have left it to another push in
        # turn), the planner cannot tell, the run ended, or the newest pair is the first parent's.
        self.assertEqual(self.in_flight(building, since=(HUB,)), set())
        self.assertEqual(self.in_flight(building, changed=()), set())
        self.assertEqual(self.in_flight(building, changed=None), set())
        self.assertEqual(self.in_flight(building, status="completed"), set())
        self.assertEqual(self.in_flight(building, missing={HUB: 1}), set())
        # Only the Hub and Agent are waited for by the deployment gates.
        self.assertEqual(self.in_flight(building, missing={"orbit-dns": 2}, changed=("orbit-dns",)), set())

    def test_supplement_plan_leaves_out_only_what_this_push_did_not_change(self):
        self.plan.side_effect = lambda sha, deadline: [HUB, AGENT] if sha == OLD else []
        dns_pair = [{"name": f"orbit-dns-{HEAD}-linux-x86_64" + ext, "state": "uploaded", "size": 42}
                    for ext in ("", ".sha256")]

        def supplement(releases, upstream):
            with contextlib.redirect_stderr(io.StringIO()):
                return gate.supplement_plan(CHAIN, OLD_PAIRS + dns_pair, releases, {}, HUB in releases, False, False,
                                            900, upstream=upstream)

        rels, _, hub, agent, _, agent_base = supplement([], lambda *_: {HUB, AGENT})
        self.assertEqual((rels, hub, agent, agent_base), ([], False, False, ""))
        rels, _, hub, agent, _, agent_base = supplement([], lambda *_: {HUB})
        self.assertEqual((rels, hub, agent, agent_base), ([AGENT], False, True, OLD))
        # This push changed the Hub itself, so no earlier build can stand in.
        rels, _, hub, agent, _, _ = supplement([HUB], lambda *_: {HUB, AGENT})
        self.assertEqual((rels, hub, agent), ([HUB], True, False))
        # An unreadable listing or a spent deadline never fails the plan: everything missing is built.
        for error in (subprocess.CalledProcessError(1, "gh"), SystemExit("timed out"), KeyError("id")):
            def broken(*_, error=error):
                raise error
            self.assertEqual(supplement([], broken)[0], [HUB, AGENT])

    def test_supplement_plan_leaves_compatible_pairs_unchanged(self):
        dns_pair = [{"name": f"orbit-dns-{OLD}-linux-x86_64" + ext, "state": "uploaded", "size": 42}
                    for ext in ("", ".sha256")]
        assets = OLD_PAIRS + dns_pair
        self.plan.side_effect = lambda sha, deadline: []
        with patch.object(gate, "all_releases", return_value=[]):
            rels, pkgs, gw, ag, dns, agent_base = gate.supplement_plan(
                CHAIN, assets, [], {}, False, False, False, 900
            )
        self.assertEqual(rels, [])
        self.assertEqual(pkgs, {})
        self.assertFalse(gw or ag or dns)
        self.assertEqual(agent_base, "")
