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
HUB, AGENT, BUS = "orbit-hub", "orbit-agent", "orbit-bus"


def pair(binary, sha, platforms=None):
    rows = []
    for platform in platforms or gate.PLATFORMS.get(binary, ("linux-x86_64",)):
        name = f"{binary}-{sha}-{platform}"
        if binary == AGENT:
            name += ".tar.gz"
        rows.extend({"name": name + ext, "state": "uploaded", "size": 42} for ext in ("", ".sha256"))
    return rows


def servers(sha):
    """Current pairs of Orbit's two servers. Only the bus is part of a runtime."""
    return pair("orbit-dns", sha) + pair("orbit-bus", sha)


OLD_PAIRS = pair(HUB, OLD) + pair(AGENT, OLD) + pair(BUS, OLD)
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
        self.addCleanup(gate.current_releases.cache_clear)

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

    def test_candidate_planner_ignores_dns_only_changes_and_counts_the_bus(self):
        for package, expected in [(HUB, [HUB]), ("orbit-dns", []), (BUS, [BUS])]:
            with self.subTest(package=package), fake_git({OLD: planner([package])}):
                gate.releases.cache_clear()
                self.assertEqual(gate.releases(OLD, self.deadline), expected)
                self.assertEqual(gate.missing_pairs(CHAIN, OLD_PAIRS, self.deadline), dict.fromkeys(expected, 2))

    def test_only_its_own_name_counts_as_the_hub(self):
        for token, expected in [(HUB, {HUB: 2}), ("orbit-other", {})]:
            with self.subTest(token=token), fake_git({OLD: planner([token])}):
                gate.releases.cache_clear()
                self.assertEqual(gate.missing_pairs(CHAIN, OLD_PAIRS, self.deadline), expected)
        others = pair("orbit-other", HEAD) + pair(AGENT, HEAD) + pair(BUS, HEAD)
        self.assertEqual(gate.missing_pairs(CHAIN, others, self.deadline), {HUB: 3})

    def test_supplement_selects_the_hub_only_without_its_pair(self):
        others = pair(AGENT, HEAD) + servers(HEAD)
        plan = gate.supplement_plan(CHAIN, pair(HUB, HEAD) + others, [], {}, False, False, False, False, self.deadline)
        self.assertEqual(plan, ([], {}, False, False, False, False, ""))
        plan = gate.supplement_plan(CHAIN, others, [], {}, False, False, False, False, self.deadline)
        self.assertEqual(plan, ([HUB], {HUB: "orbit-hub"}, True, False, False, False, ""))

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
                                         {} if compatible else {AGENT: 2, BUS: 2})
                    self.assertNotIn("synthetic-secret", log.getvalue())

    def test_unverified_layout_bindings_reject_every_historical_pair(self):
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
                                     {HUB: 2, AGENT: 2, BUS: 2})

    def test_crashed_or_timed_out_planner_makes_every_binary_incompatible(self):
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
            # Never an empty plan: the newest complete pair stays incompatible for every binary.
            with contextlib.redirect_stderr(io.StringIO()):
                self.assertEqual(gate.missing_pairs(CHAIN, OLD_PAIRS, self.deadline), {HUB: 2, AGENT: 2, BUS: 2})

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

    def test_agent_requires_both_linux_x86_64_and_linux_aarch64_pairs(self):
        hub = pair(HUB, HEAD) + pair(BUS, HEAD)
        x86_only = pair(AGENT, HEAD, platforms=("linux-x86_64",))
        arm64_only = pair(AGENT, HEAD, platforms=("linux-aarch64",))
        both = pair(AGENT, HEAD)
        self.assertEqual(gate.missing_pairs(CHAIN, hub + x86_only, self.deadline), {AGENT: 3})
        self.assertEqual(gate.missing_pairs(CHAIN, hub + arm64_only, self.deadline), {AGENT: 3})
        self.assertEqual(gate.missing_pairs(CHAIN, hub + both, self.deadline), {})

    def test_required_release_job_names_match_ci_workflow(self):
        ci_yml = (Path(__file__).resolve().parent.parent / ".github" / "workflows" / "ci.yml").read_text()
        for job_name in (*gate.REQUIRED_RELEASE_JOBS, gate.LINUX_ARM64_AGENT_JOB, gate.DARWIN_AGENT_JOB):
            with self.subTest(job_name=job_name):
                self.assertIn(f"name: {job_name}\n", ci_yml)

    def test_current_releases_returns_none_on_error_and_all_releases_fails_closed(self):
        for completed in [
            subprocess.CompletedProcess(["plan.py"], 1, stdout="", stderr="boom"),
            subprocess.CompletedProcess(["plan.py"], 0, stdout="releases=not json\n", stderr=""),
            subprocess.CompletedProcess(["plan.py"], 0, stdout="releases=[1]\n", stderr=""),
            subprocess.CompletedProcess(["plan.py"], 0, stdout="rust=true\n", stderr=""),
        ]:
            with self.subTest(stdout=completed.stdout, rc=completed.returncode):
                gate.current_releases.cache_clear()
                with patch.object(subprocess, "run", return_value=completed):
                    self.assertIsNone(gate.current_releases(OLD, self.deadline))
                    self.assertEqual(gate.all_releases(OLD, self.deadline), list(gate.SUPPLEMENT_BINARIES))


class DeploymentTests(unittest.TestCase):
    def setUp(self):
        self.recent_runs = []
        self.sha_runs = {}
        self.run_jobs = {}
        self.release_responses = None
        self.api_paths = []
        self.addCleanup(gate.current_releases.cache_clear)

        def fake_api(path, *args):
            self.api_paths.append(path)
            if path == "releases/tags/builds-main":
                if self.release_responses is not None:
                    result = self.release_responses.pop(0)
                    if isinstance(result, BaseException):
                        raise result
                    return result
                return {"id": 42}
            if path == "actions/workflows/ci.yml/runs?branch=main&event=push&per_page=100":
                if isinstance(self.recent_runs, BaseException):
                    raise self.recent_runs
                if callable(self.recent_runs):
                    return {"workflow_runs": self.recent_runs()}
                return {"workflow_runs": list(self.recent_runs)}
            if path.startswith("actions/workflows/ci.yml/runs?head_sha="):
                sha = path.split("head_sha=", 1)[1].split("&", 1)[0]
                runs = self.sha_runs.get(sha, [])
                if isinstance(runs, BaseException):
                    raise runs
                if callable(runs):
                    runs = runs()
                return {"workflow_runs": list(runs)}
            if path.startswith("actions/runs/") and "/attempts/" in path and path.endswith("/jobs?per_page=100"):
                parts = path.split("/")
                key = (int(parts[2]), int(parts[4]))
                jobs = self.run_jobs.get(key, [])
                if isinstance(jobs, BaseException):
                    raise jobs
                if callable(jobs):
                    jobs = jobs()
                return [{"jobs": list(jobs)}]
            raise AssertionError(f"unexpected api path: {path}")

        self.api = self.enterContext(patch.object(gate.github, "api", side_effect=fake_api))
        self.assets = self.enterContext(patch.object(gate.github, "assets"))
        self.clock = self.enterContext(patch.object(gate.time, "monotonic", return_value=0))
        self.sleep = self.enterContext(patch.object(gate.time, "sleep", side_effect=self.advance))
        self.plan = self.enterContext(patch.object(gate, "releases", side_effect=lambda sha, deadline:
                                                    [HUB] if sha == OLD else []))
        self.current_plan = self.enterContext(patch.object(
            gate, "current_releases", side_effect=lambda sha, deadline: self.plan(sha, deadline)
        ))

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

    def test_the_bus_the_fleet_needs_is_waited_for_until_its_bare_pair_is_there(self):
        # An overlapping push finished first: the parent, which changed the bus, still builds it.
        self.plan.side_effect = lambda sha, deadline: [BUS] if sha == OLD else []
        others = pair(HUB, HEAD) + pair(AGENT, HEAD)
        bus = pair(BUS, PARENT)
        archive = [{**row, "name": row["name"].replace("x86_64", "x86_64.tar.gz")} for row in bus]
        for old in ([], pair(BUS, OLD)):
            with self.subTest(old=bool(old)):
                self.sleep.reset_mock()
                self.recent_runs = [{"head_sha": PARENT, "status": "in_progress"}]
                self.assets.side_effect = [others + old, others + old + archive, others + old + bus[:1], others + old + bus]
                gate.wait_for_builds(CHAIN)
                self.assertEqual(self.sleep.call_args_list, [call(15)] * 3)

    def test_a_missing_or_incompatible_bus_nobody_builds_refuses_the_deploy(self):
        self.plan.side_effect = lambda sha, deadline: [BUS] if sha == OLD else []
        others = pair(HUB, HEAD) + pair(AGENT, HEAD) + pair("orbit-dns", HEAD)
        for old, words in ((pair(BUS, OLD), f"incompatible pair at {OLD}"), ([], "no complete pair")):
            with self.subTest(words=words):
                self.assets.side_effect = None
                self.assets.return_value = others + old
                with self.assertRaisesRegex(SystemExit, f"orbit-bus at {HEAD}.*{words}"):
                    gate.wait_for_builds(CHAIN)

    def test_a_missing_dns_server_holds_no_deploy_back(self):
        self.assets.return_value = pair(HUB, HEAD) + pair(AGENT, HEAD) + pair(BUS, HEAD)
        gate.wait_for_builds(CHAIN)
        self.sleep.assert_not_called()

    def test_new_build_and_unchanged_ancestor(self):
        self.assets.return_value = pair(HUB, HEAD) + pair(AGENT, OLD) + pair(BUS, HEAD)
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
        self.assets.return_value = pair(HUB, PARENT) + pair(AGENT, PARENT) + pair(BUS, PARENT)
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
        self.assets.return_value = pair(AGENT, HEAD) + pair(BUS, HEAD)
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
                self.assets.return_value = pair(HUB, HEAD) + agent + pair(BUS, HEAD)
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
        self.assets.return_value = pair(HUB, HEAD) + pair(AGENT, OLD) + pair(BUS, HEAD)
        self.recent_runs = [{"head_sha": PARENT, "status": "completed", "conclusion": "success"}]
        with self.assertRaisesRegex(
                SystemExit, "no compatible ancestor CI run active: "
                f"orbit-agent at {HEAD} \\(first parent {PARENT}, incompatible pair at {OLD}\\)$"):
            gate.wait_for_builds(CHAIN)
        self.sleep.assert_not_called()

    def test_fresh_agent_pair_restores_readiness_over_crashed_planner(self):
        # The new pair on main is the newest one, so the crashed planner of OLD is never run.
        self.stale_agent({PARENT: planner([HUB])})
        self.assets.return_value = pair(HUB, HEAD) + pair(AGENT, OLD) + pair(AGENT, PARENT) + pair(BUS, HEAD)
        gate.wait_for_builds(CHAIN)
        self.assertEqual(self.plan.call_args_list, [call(PARENT, 900)])

    def test_waits_for_fresh_agent_pair_after_crashed_planner(self):
        self.stale_agent({PARENT: planner([])})
        stale = pair(HUB, HEAD) + pair(AGENT, OLD) + pair(BUS, HEAD)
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
        # Hub already matches HEAD, DNS and the bus match OLD with no changes, Agent at OLD is stale.
        dns_pair = servers(OLD)
        assets = pair(HUB, HEAD) + pair(AGENT, OLD) + dns_pair
        self.plan.side_effect = lambda sha, deadline: [AGENT] if sha == OLD else []
        with patch.object(gate, "all_releases", return_value=[]):
            rels, pkgs, gw, ag, dns, bus, agent_base = gate.supplement_plan(
                CHAIN, assets, [], {}, False, False, False, False, 900
            )
        self.assertEqual(rels, [AGENT])
        self.assertEqual(pkgs, {AGENT: AGENT})
        self.assertFalse(gw)
        self.assertTrue(ag)
        self.assertFalse(dns or bus)
        self.assertEqual(agent_base, OLD)

    def test_supplement_plan_ignores_partial_upload_and_catches_up_dns_and_bus(self):
        # Partial agent upload (no .sha256) at HEAD must not mask missing agent; missing DNS and bus are added.
        partial_agent = [{"name": f"orbit-agent-{HEAD}-linux-x86_64.tar.gz", "state": "uploaded", "size": 42}]
        assets = pair(HUB, HEAD) + partial_agent
        self.plan.side_effect = lambda sha, deadline: []
        with patch.object(gate, "all_releases", return_value=[]):
            rels, pkgs, gw, ag, dns, bus, agent_base = gate.supplement_plan(
                CHAIN, assets, [], {}, False, False, False, False, 900
            )
        self.assertEqual(rels, [AGENT, "orbit-dns", "orbit-bus"])
        self.assertEqual(pkgs, {AGENT: AGENT, "orbit-dns": "orbit-dns", "orbit-bus": "orbit-bus"})
        self.assertFalse(gw)
        self.assertTrue(ag)
        self.assertTrue(dns and bus)
        self.assertEqual(agent_base, "")

    def test_a_compressed_hub_counts_and_a_pair_never_mixes_archive_and_binary(self):
        archive = [{"name": f"orbit-hub-{HEAD}-linux-x86_64.tar.gz" + ext, "state": "uploaded", "size": 42}
                   for ext in ("", ".sha256")]
        agent = pair(AGENT, HEAD) + pair(BUS, HEAD)
        self.assertEqual(gate.missing_pairs(CHAIN, archive + agent, 900), {})
        self.assertEqual(gate.missing_pairs(CHAIN, archive[:1] + pair(HUB, HEAD)[1:] + agent, 900), {HUB: 3})

    def emit_plan(self, assets, env, chain=CHAIN):
        self.assets.return_value = assets
        out, err = io.StringIO(), io.StringIO()
        with (patch.dict(gate.os.environ, env), contextlib.redirect_stdout(out),
              contextlib.redirect_stderr(err),
              patch.object(gate.publishing, "enabled", return_value=True),
              patch.object(subprocess, "check_output", return_value="\n".join(chain))):
            gate.emit_supplement_plan()
        return dict(line.split("=", 1) for line in out.getvalue().splitlines()), err.getvalue()

    def test_unreadable_assets_rebuild_every_runtime_binary(self):
        with patch.object(gate, "published_assets", side_effect=OSError("synthetic")):
            outputs, _ = self.emit_plan([], {"GITHUB_SHA": HEAD})
        self.assertEqual(json.loads(outputs["releases"]), [HUB, AGENT, BUS])
        self.assertEqual([outputs[f"{name}_changed"] for name in ("hub", "agent", "dns", "bus")], ["true", "true", "false", "true"])

    def test_active_compatible_ancestor_skips_redundant_supplement(self):
        # PARENT changed orbit-agent and is actively building it across its lifecycle. HEAD changed
        # only orbit-hub, so HEAD must not queue a redundant orbit-agent rebuild on orbit-linux-release.
        dns = servers(HEAD)
        env = {"PLAN_RELEASES": '["orbit-hub"]', "PLAN_RELEASE_PACKAGES": "{}", "PLAN_HUB_CHANGED": "true",
               "GITHUB_SHA": HEAD}
        self.plan.side_effect = lambda sha, deadline: [AGENT] if sha == OLD else []

        for label, status, jobs in [
            ("queued-before-jobs", "queued", []),
            ("building-before-verdict", "in_progress", [
                {"name": "Plan", "conclusion": "success"},
                {"name": "Build Linux release binaries", "conclusion": None},
                {"name": "Build orbit-agent for macOS", "conclusion": None},
            ]),
            ("publishing-after-verdict", "in_progress", [
                {"name": "Plan", "conclusion": "success"},
                {"name": "Checks verdict", "conclusion": "success"},
                {"name": "Build Linux release binaries", "conclusion": "success"},
                {"name": "Build orbit-agent for macOS", "conclusion": "success"},
                {"name": "Publish main builds", "conclusion": None},
            ]),
        ]:
            with self.subTest(stage=label):
                self.api_paths.clear()
                self.recent_runs = [{"id": 7, "run_attempt": 1, "head_sha": PARENT, "status": status}]
                self.run_jobs = {(7, 1): jobs}
                outputs, err = self.emit_plan(OLD_PAIRS + dns, env)
                self.assertEqual(json.loads(outputs["releases"]), [HUB])
                self.assertEqual((outputs["hub_changed"], outputs["agent_changed"], outputs["supplement_agent_base"]),
                                 ("true", "false", ""))
                self.assertIn(f"skipping {AGENT} supplement; active ancestor run 7 at {PARENT}", err)

        # Once PARENT publishes its pair to builds-main, no workflow-runs lookup is needed at all.
        self.api_paths.clear()
        outputs, _ = self.emit_plan(OLD_PAIRS + dns + pair(AGENT, PARENT), env)
        self.assertEqual(json.loads(outputs["releases"]), [HUB])
        self.assertEqual(outputs["agent_changed"], "false")
        self.assertFalse([p for p in self.api_paths if "runs" in p])

    def test_active_compatible_ancestor_skips_dns_supplement(self):
        dns_old = servers(OLD)
        self.plan.side_effect = lambda sha, deadline: []
        self.current_plan.side_effect = lambda sha, deadline: ["orbit-dns"] if sha == OLD else []
        self.recent_runs = [{"id": 12, "run_attempt": 1, "head_sha": PARENT, "status": "in_progress"}]
        self.run_jobs = {(12, 1): [
            {"name": "Plan", "conclusion": "success"},
            {"name": "Build Linux release binaries", "conclusion": None},
            {"name": "Build orbit-agent for macOS", "conclusion": "skipped"},
        ]}
        env = {"PLAN_RELEASES": "[]", "PLAN_RELEASE_PACKAGES": "{}", "GITHUB_SHA": HEAD}
        outputs, err = self.emit_plan(pair(HUB, HEAD) + pair(AGENT, HEAD) + dns_old, env)
        self.assertEqual(json.loads(outputs["releases"]), [])
        self.assertEqual(outputs["dns_changed"], "false")
        self.assertIn(f"skipping orbit-dns supplement; active ancestor run 12 at {PARENT}", err)

    def test_self_heal_when_boundary_ancestor_failed_or_cancelled(self):
        dns = servers(HEAD)
        self.plan.side_effect = lambda sha, deadline: [AGENT] if sha == OLD else []
        env = {"PLAN_RELEASES": "[]", "PLAN_RELEASE_PACKAGES": "{}", "GITHUB_SHA": HEAD}
        for conclusion in ("failure", "cancelled"):
            with self.subTest(conclusion=conclusion):
                self.recent_runs = [{"id": 7, "run_attempt": 1, "head_sha": PARENT,
                                     "status": "completed", "conclusion": conclusion}]
                self.sha_runs = {PARENT: list(self.recent_runs)}
                outputs, _ = self.emit_plan(OLD_PAIRS + dns, env)
                self.assertEqual(json.loads(outputs["releases"]), [AGENT])
                self.assertEqual((outputs["agent_changed"], outputs["supplement_agent_base"]), ("true", OLD))

    def test_active_ancestor_with_failed_release_path_job_still_supplements(self):
        dns = servers(HEAD)
        env = {"PLAN_RELEASES": "[]", "PLAN_RELEASE_PACKAGES": "{}", "GITHUB_SHA": HEAD}
        cases = [
            (HUB, [{"name": "Plan", "conclusion": "failure"}], True),
            (HUB, [{"name": "Checks verdict", "conclusion": "failure"}], True),
            (HUB, [{"name": "Checks verdict", "conclusion": "cancelled"}], True),
            (HUB, [{"name": "Build Linux release binaries", "conclusion": "failure"}], True),
            (HUB, [{"name": "Build Linux release binaries", "conclusion": "timed_out"}], True),
            (HUB, [{"name": "Build Linux release binaries", "conclusion": "skipped"}], True),
            (HUB, [{"name": "Publish main builds", "conclusion": "failure"}], True),
            (HUB, [{"name": "Publish main builds", "conclusion": "skipped"}], True),
            # `publish` requires release-agent-linux-aarch64 and release-agent-darwin to succeed or skip,
            # so a failure in either agent build blocks Hub too.
            (HUB, [{"name": "Build orbit-agent for Linux ARM64", "conclusion": "failure"}], True),
            (HUB, [{"name": "Build orbit-agent for Linux ARM64", "conclusion": "cancelled"}], True),
            (HUB, [{"name": "Build orbit-agent for macOS", "conclusion": "failure"}], True),
            (HUB, [{"name": "Build orbit-agent for macOS", "conclusion": "cancelled"}], True),
            # Skipped agent-only builds are normal for Hub-only pushes, but mean Agent was not planned.
            (HUB, [{"name": "Build orbit-agent for Linux ARM64", "conclusion": "skipped"}], False),
            (HUB, [{"name": "Build orbit-agent for macOS", "conclusion": "skipped"}], False),
            (AGENT, [{"name": "Build orbit-agent for Linux ARM64", "conclusion": "skipped"}], True),
            (AGENT, [{"name": "Build orbit-agent for Linux ARM64", "conclusion": "failure"}], True),
            (AGENT, [{"name": "Build orbit-agent for macOS", "conclusion": "skipped"}], True),
            (AGENT, [{"name": "Build orbit-agent for macOS", "conclusion": "failure"}], True),
        ]
        for binary, jobs, should_supplement in cases:
            with self.subTest(binary=binary, jobs=jobs):
                self.plan.side_effect = lambda sha, deadline, b=binary: [b] if sha == OLD else []
                self.recent_runs = [{"id": 15, "run_attempt": 1, "head_sha": PARENT, "status": "in_progress"}]
                self.sha_runs = {PARENT: list(self.recent_runs)}
                self.run_jobs = {(15, 1): jobs}
                outputs, _ = self.emit_plan(OLD_PAIRS + dns, env)
                self.assertEqual(json.loads(outputs["releases"]), [binary] if should_supplement else [])

    def test_failed_ancestor_not_masked_by_newer_active_push(self):
        # Chain: C (HEAD, docs-only) -> B (still active) -> A (changed Hub and already failed) -> OLD.
        c, b, a, old = "c0000001", "b0000001", "a0000001", OLD
        chain = [c, b, a, old]
        dns = servers(c)
        env = {"PLAN_RELEASES": "[]", "PLAN_RELEASE_PACKAGES": "{}", "GITHUB_SHA": c}

        # Case 1: B is docs-only and still active; A changed Hub and failed. B must not mask A.
        self.plan.side_effect = lambda sha, deadline: [HUB] if sha == old else []
        self.recent_runs = [
            {"id": 21, "run_attempt": 1, "head_sha": b, "status": "in_progress"},
            {"id": 20, "run_attempt": 1, "head_sha": a, "status": "completed", "conclusion": "failure"},
        ]
        self.sha_runs = {b: [self.recent_runs[0]], a: [self.recent_runs[1]]}
        self.run_jobs = {(21, 1): [{"name": "Plan", "conclusion": "success"}]}
        outputs, _ = self.emit_plan(OLD_PAIRS + dns, env, chain=chain)
        self.assertEqual(json.loads(outputs["releases"]), [HUB])
        self.assertEqual(outputs["hub_changed"], "true")

        # Case 2: B changed Agent (active and healthy) while A changed Hub (failed).
        # C must self-heal Hub without wastefully rebuilding B's active Agent.
        def hub_at_a_agent_at_b(sha, deadline):
            if sha == old:
                return [HUB, AGENT]
            if sha == a:
                return [AGENT]
            return []

        self.plan.side_effect = hub_at_a_agent_at_b
        self.run_jobs = {(21, 1): [
            {"name": "Plan", "conclusion": "success"},
            {"name": "Build Linux release binaries", "conclusion": None},
            {"name": "Build orbit-agent for macOS", "conclusion": None},
        ]}
        outputs, err = self.emit_plan(OLD_PAIRS + dns, env, chain=chain)
        self.assertEqual(json.loads(outputs["releases"]), [HUB])
        self.assertEqual((outputs["hub_changed"], outputs["agent_changed"], outputs["supplement_agent_base"]),
                         ("true", "false", ""))
        self.assertIn(f"skipping {AGENT} supplement; active ancestor run 21 at {b}", err)

        # Case 3: Both A and B changed Hub; B failed while A is still active. A is incompatible with C,
        # so C must supplement Hub.
        self.plan.side_effect = lambda sha, deadline: [HUB] if sha in (old, a) else []
        self.recent_runs = [
            {"id": 23, "run_attempt": 1, "head_sha": b, "status": "completed", "conclusion": "failure"},
            {"id": 22, "run_attempt": 1, "head_sha": a, "status": "in_progress"},
        ]
        self.sha_runs = {b: [self.recent_runs[0]], a: [self.recent_runs[1]]}
        self.run_jobs = {(22, 1): [{"name": "Plan", "conclusion": "success"}]}
        outputs, _ = self.emit_plan(OLD_PAIRS + dns, env, chain=chain)
        self.assertEqual(json.loads(outputs["releases"]), [HUB])

    def test_own_commit_changes_are_never_removed_by_active_ancestor(self):
        dns = servers(HEAD)
        self.plan.side_effect = lambda sha, deadline: [HUB] if sha in (OLD, PARENT) else []
        self.recent_runs = [{"id": 7, "run_attempt": 1, "head_sha": PARENT, "status": "in_progress"}]
        env = {"PLAN_RELEASES": '["orbit-hub"]', "PLAN_RELEASE_PACKAGES": "{}", "PLAN_HUB_CHANGED": "true",
               "GITHUB_SHA": HEAD}
        outputs, _ = self.emit_plan(OLD_PAIRS + dns, env)
        self.assertEqual(json.loads(outputs["releases"]), [HUB])
        self.assertEqual(outputs["hub_changed"], "true")
        self.assertFalse([p for p in self.api_paths if "runs" in p])

    def test_active_boundary_ancestor_recovered_via_head_sha_on_branch_listing_lag(self):
        dns = servers(HEAD)
        self.plan.side_effect = lambda sha, deadline: [AGENT] if sha == OLD else []
        env = {"PLAN_RELEASES": "[]", "PLAN_RELEASE_PACKAGES": "{}", "GITHUB_SHA": HEAD}

        # Branch listing omits PARENT completely; direct head_sha lookup recovers it.
        self.recent_runs = []
        self.sha_runs = {PARENT: [{"id": 9, "run_attempt": 1, "head_sha": PARENT, "status": "in_progress"}]}
        self.run_jobs = {(9, 1): [{"name": "Plan", "conclusion": "success"}]}
        outputs, err = self.emit_plan(OLD_PAIRS + dns, env)
        self.assertEqual(json.loads(outputs["releases"]), [])
        self.assertEqual(outputs["agent_changed"], "false")
        self.assertIn(f"skipping {AGENT} supplement; active ancestor run 9 at {PARENT}", err)

        # Branch listing only shows an unhealthy run 9; head_sha lookup finds a healthy rerun 10
        # without re-fetching jobs for run 9.
        self.api_paths.clear()
        unhealthy = {"id": 9, "run_attempt": 1, "head_sha": PARENT, "status": "in_progress"}
        healthy = {"id": 10, "run_attempt": 1, "head_sha": PARENT, "status": "in_progress"}
        self.recent_runs = [unhealthy]
        self.sha_runs = {PARENT: [unhealthy, healthy]}
        self.run_jobs = {
            (9, 1): [{"name": "Checks verdict", "conclusion": "failure"}],
            (10, 1): [{"name": "Plan", "conclusion": "success"}],
        }
        outputs, err = self.emit_plan(OLD_PAIRS + dns, env)
        self.assertEqual(json.loads(outputs["releases"]), [])
        self.assertEqual(self.api_paths.count("actions/runs/9/attempts/1/jobs?per_page=100"), 1)
        self.assertIn(f"skipping {AGENT} supplement; active ancestor run 10 at {PARENT}", err)

    def test_reruns_never_suppress_supplement_and_skip_attempt_jobs_lookup(self):
        dns_head = servers(HEAD)
        dns_old = servers(OLD)
        env = {"PLAN_RELEASES": "[]", "PLAN_RELEASE_PACKAGES": "{}", "GITHUB_SHA": HEAD}

        carried_over_partial = [
            {"name": "Plan", "conclusion": "success"},
            {"name": "Build Linux release binaries", "conclusion": "success"},
            {"name": "Build orbit-agent for macOS", "conclusion": "success"},
            {"name": "Checks verdict", "conclusion": None},
        ]
        full_rerun_jobs = [
            {"name": "Plan", "conclusion": "success"},
            {"name": "Build Linux release binaries", "conclusion": None},
            {"name": "Build orbit-agent for macOS", "conclusion": None},
        ]

        # Any rerun (`run_attempt > 1`) fails closed without calling `attempt_jobs`, even when GitHub's
        # attempt-2 jobs endpoint would report carried-over `success` jobs from attempt 1.
        for label, attempt, binary, jobs in [
            ("carried-over-partial-hub", 2, HUB, carried_over_partial),
            ("carried-over-partial-agent", 2, AGENT, carried_over_partial),
            ("carried-over-partial-dns", 2, "orbit-dns", carried_over_partial),
            ("empty-attempt2-hub", 2, HUB, []),
            ("full-rerun-attempt2-agent", 2, AGENT, full_rerun_jobs),
            ("attempt3-hub", 3, HUB, full_rerun_jobs),
        ]:
            with self.subTest(case=label):
                self.api_paths.clear()
                if binary == "orbit-dns":
                    self.plan.side_effect = lambda sha, deadline: []
                    self.current_plan.side_effect = lambda sha, deadline: ["orbit-dns"] if sha == OLD else []
                    assets = pair(HUB, HEAD) + pair(AGENT, HEAD) + dns_old
                else:
                    self.plan.side_effect = lambda sha, deadline, b=binary: [b] if sha == OLD else []
                    self.current_plan.side_effect = lambda sha, deadline: self.plan(sha, deadline)
                    assets = OLD_PAIRS + dns_head
                self.recent_runs = [{"id": 18, "run_attempt": attempt, "head_sha": PARENT, "status": "in_progress"}]
                self.sha_runs = {PARENT: list(self.recent_runs)}
                self.run_jobs = {(18, attempt): jobs}
                outputs, _ = self.emit_plan(assets, env)
                self.assertEqual(json.loads(outputs["releases"]), [binary])
                self.assertFalse([p for p in self.api_paths if "/jobs" in p])

        # A rerun on the same SHA is ignored without calling `attempt_jobs`, while a healthy attempt-1
        # sibling run still covers the binary.
        self.api_paths.clear()
        self.plan.side_effect = lambda sha, deadline: [HUB] if sha == OLD else []
        self.current_plan.side_effect = lambda sha, deadline: self.plan(sha, deadline)
        rerun = {"id": 18, "run_attempt": 2, "head_sha": PARENT, "status": "in_progress"}
        first = {"id": 19, "run_attempt": 1, "head_sha": PARENT, "status": "in_progress"}
        self.recent_runs = [rerun, first]
        self.sha_runs = {PARENT: [rerun, first]}
        self.run_jobs = {
            (18, 2): carried_over_partial,
            (19, 1): [],
        }
        outputs, err = self.emit_plan(OLD_PAIRS + dns_head, env)
        self.assertEqual(json.loads(outputs["releases"]), [])
        self.assertEqual([p for p in self.api_paths if "/jobs" in p],
                         ["actions/runs/19/attempts/1/jobs?per_page=100"])
        self.assertIn(f"skipping {HUB} supplement; active ancestor run 19 at {PARENT}", err)

    def test_malformed_run_status_and_job_records_fail_closed(self):
        dns = servers(HEAD)
        self.plan.side_effect = lambda sha, deadline: [HUB] if sha == OLD else []
        env = {"PLAN_RELEASES": "[]", "PLAN_RELEASE_PACKAGES": "{}", "GITHUB_SHA": HEAD}

        for status in ("queued", "in_progress", "waiting", "requested", "pending"):
            with self.subTest(active_status=status):
                self.assertTrue(gate.is_active_run({"status": status}))

        invalid_runs = [
            None,
            "in_progress",
            123,
            {"id": 40, "run_attempt": 1, "head_sha": PARENT},
            {"id": 40, "run_attempt": 1, "head_sha": PARENT, "status": None},
            {"id": 40, "run_attempt": 1, "head_sha": PARENT, "status": ""},
            {"id": 40, "run_attempt": 1, "head_sha": PARENT, "status": 123},
            {"id": 40, "run_attempt": 1, "head_sha": PARENT, "status": "unknown"},
            {"id": 40, "run_attempt": 1, "head_sha": PARENT, "status": "completed"},
        ]
        for bad_run in invalid_runs:
            with self.subTest(bad_run=bad_run):
                self.assertFalse(gate.is_active_run(bad_run))
                self.recent_runs = [bad_run]
                self.sha_runs = {PARENT: [bad_run]}
                self.run_jobs = {(40, 1): [{"name": "Plan", "conclusion": "success"}]}
                outputs, _ = self.emit_plan(OLD_PAIRS + dns, env)
                self.assertEqual(json.loads(outputs["releases"]), [HUB])
                self.assets.return_value = OLD_PAIRS
                with self.assertRaisesRegex(SystemExit, "no compatible ancestor CI run active"):
                    gate.wait_for_builds(CHAIN)

        malformed_jobs = [
            ("missing-name-failure", [{"conclusion": "failure"}]),
            ("null-name", [{"name": None, "conclusion": "failure"}]),
            ("empty-name", [{"name": "", "conclusion": "failure"}]),
            ("blank-name", [{"name": "   ", "conclusion": "failure"}]),
            ("int-name", [{"name": 7, "conclusion": "failure"}]),
            ("null-job", [None]),
            ("string-job", ["Build Linux release binaries"]),
            ("missing-conclusion", [{"name": "Plan"}]),
            ("empty-conclusion", [{"name": "Plan", "conclusion": ""}]),
            ("blank-conclusion", [{"name": "Plan", "conclusion": "  "}]),
            ("int-conclusion", [{"name": "Plan", "conclusion": 123}]),
        ]
        for label, jobs in malformed_jobs:
            with self.subTest(malformed_jobs=label):
                self.recent_runs = [{"id": 41, "run_attempt": 1, "head_sha": PARENT, "status": "in_progress"}]
                self.sha_runs = {PARENT: list(self.recent_runs)}
                self.run_jobs = {(41, 1): jobs}
                outputs, err = self.emit_plan(OLD_PAIRS + dns, env)
                self.assertEqual(json.loads(outputs["releases"]), [HUB])
                self.assertIn("ignoring active ancestor run 41 (attempt 1)", err)

        # A malformed earlier run is rejected without preventing a healthy sibling run on the same SHA from covering.
        bad = {"id": 41, "run_attempt": 1, "head_sha": PARENT, "status": "in_progress"}
        good = {"id": 42, "run_attempt": 1, "head_sha": PARENT, "status": "in_progress"}
        self.recent_runs = [bad, good]
        self.sha_runs = {PARENT: [bad, good]}
        self.run_jobs = {
            (41, 1): [{"conclusion": "failure"}],
            (42, 1): [{"name": "Plan", "conclusion": "success"}],
        }
        outputs, err = self.emit_plan(OLD_PAIRS + dns, env)
        self.assertEqual(json.loads(outputs["releases"]), [])
        self.assertIn("ignoring active ancestor run 41 (attempt 1)", err)
        self.assertIn(f"skipping {HUB} supplement; active ancestor run 42 at {PARENT}", err)

    def test_active_ancestor_check_failures_fail_closed(self):
        dns = servers(HEAD)
        self.plan.side_effect = lambda sha, deadline: [HUB] if sha == OLD else []
        env = {"PLAN_RELEASES": "[]", "PLAN_RELEASE_PACKAGES": "{}", "GITHUB_SHA": HEAD}

        # 1. recent_push_runs API error or malformed workflow_runs payload -> fails closed and supplements Hub.
        for bad_recent in [
            subprocess.CalledProcessError(1, "gh", stderr="gh: Forbidden (HTTP 403)"),
            lambda: None,
        ]:
            with self.subTest(bad_recent=bad_recent):
                self.recent_runs = bad_recent
                outputs, err = self.emit_plan(OLD_PAIRS + dns, env)
                self.assertEqual(json.loads(outputs["releases"]), [HUB])
                self.assertIn("could not check active ancestor runs", err)

        # 2. attempt_jobs malformed payload -> run ignored, fails closed and supplements Hub.
        self.recent_runs = [{"id": 30, "run_attempt": 1, "head_sha": PARENT, "status": "in_progress"}]
        self.sha_runs = {PARENT: list(self.recent_runs)}
        self.run_jobs = {(30, 1): gate.github.Malformed("unexpected jobs schema")}
        outputs, err = self.emit_plan(OLD_PAIRS + dns, env)
        self.assertEqual(json.loads(outputs["releases"]), [HUB])
        self.assertIn("ignoring active ancestor run 30 (attempt 1)", err)

        # 3. current_releases returns None (planner failure) -> fails closed without raising.
        self.run_jobs = {(30, 1): [{"name": "Plan", "conclusion": "success"}]}
        self.current_plan.side_effect = lambda sha, deadline: None
        outputs, _ = self.emit_plan(OLD_PAIRS + dns, env)
        self.assertEqual(json.loads(outputs["releases"]), [HUB])

        # 4. Active run with missing or non-positive int id/run_attempt -> ignored, fails closed.
        self.current_plan.side_effect = lambda sha, deadline: self.plan(sha, deadline)
        for bad_ids in [
            {"head_sha": PARENT, "status": "in_progress"},
            {"id": 0, "run_attempt": 1, "head_sha": PARENT, "status": "in_progress"},
            {"id": -1, "run_attempt": 1, "head_sha": PARENT, "status": "in_progress"},
            {"id": True, "run_attempt": 1, "head_sha": PARENT, "status": "in_progress"},
            {"id": "30", "run_attempt": 1, "head_sha": PARENT, "status": "in_progress"},
            {"id": 30, "run_attempt": 0, "head_sha": PARENT, "status": "in_progress"},
            {"id": 30, "run_attempt": -1, "head_sha": PARENT, "status": "in_progress"},
            {"id": 30, "run_attempt": True, "head_sha": PARENT, "status": "in_progress"},
            {"id": 30, "run_attempt": "1", "head_sha": PARENT, "status": "in_progress"},
        ]:
            with self.subTest(bad_ids=bad_ids):
                self.recent_runs = [bad_ids]
                self.sha_runs = {PARENT: [bad_ids]}
                outputs, _ = self.emit_plan(OLD_PAIRS + dns, env)
                self.assertEqual(json.loads(outputs["releases"]), [HUB])

        # 5. Deadline timeout during active ancestor check -> fails closed instead of aborting Plan.
        def expired(_chain, _candidates, _deadline):
            raise SystemExit("builds-main: timed out checking orbit-hub")

        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            rels, pkgs, gw, ag, dns_changed, bus_changed, _ = gate.supplement_plan(
                CHAIN, OLD_PAIRS + dns, [], {}, False, False, False, False, 900, active_builds=expired
            )
        self.assertEqual(rels, [HUB])
        self.assertEqual(pkgs, {HUB: HUB})
        self.assertTrue(gw)
        self.assertFalse(ag or dns_changed or bus_changed)
        self.assertIn("could not check active ancestor runs", err.getvalue())

    def test_supplement_plan_leaves_compatible_pairs_unchanged(self):
        dns_pair = servers(OLD)
        assets = OLD_PAIRS + dns_pair
        self.plan.side_effect = lambda sha, deadline: []
        with patch.object(gate, "all_releases", return_value=[]):
            rels, pkgs, gw, ag, dns, bus, agent_base = gate.supplement_plan(
                CHAIN, assets, [], {}, False, False, False, False, 900
            )
        self.assertEqual(rels, [])
        self.assertEqual(pkgs, {})
        self.assertFalse(gw or ag or dns or bus)
        self.assertEqual(agent_base, "")
