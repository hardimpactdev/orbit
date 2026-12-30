"""Offline publication races for the main deployment gate."""

import contextlib
import hashlib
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


def pair(binary, sha, platforms=None):
    rows = []
    for platform in platforms or gate.PLATFORMS.get(binary, ("linux-x86_64",)):
        name = f"{binary}-{sha}-{platform}"
        if binary == AGENT:
            name += ".tar.gz"
        rows.extend({"name": name + ext, "state": "uploaded", "size": 42} for ext in ("", ".sha256"))
    return rows


def servers(sha):
    """Current pairs of the two servers a runtime plan ignores."""
    return pair("orbit-dns", sha) + pair("orbit-bus", sha)


OLD_PAIRS = pair(HUB, OLD) + pair(AGENT, OLD)
REAL_RELEASES = gate.releases
REAL_NEEDS_CLEAN = gate.needs_clean_build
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

    def test_candidate_planner_ignores_dns_and_bus_only_changes(self):
        for package, expected in [(HUB, [HUB]), ("orbit-dns", []), ("orbit-bus", [])]:
            with self.subTest(package=package), fake_git({OLD: planner([package])}):
                gate.releases.cache_clear()
                self.assertEqual(gate.releases(OLD, self.deadline), expected)
                if package != HUB:
                    self.assertEqual(gate.missing_pairs(CHAIN, OLD_PAIRS, self.deadline), {})

    def test_only_its_own_name_counts_as_the_hub(self):
        for token, expected in [(HUB, {HUB: 2}), ("orbit-other", {})]:
            with self.subTest(token=token), fake_git({OLD: planner([token])}):
                gate.releases.cache_clear()
                self.assertEqual(gate.missing_pairs(CHAIN, OLD_PAIRS, self.deadline), expected)
        others = pair("orbit-other", HEAD) + pair(AGENT, HEAD)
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

    def test_agent_requires_both_linux_x86_64_and_linux_aarch64_pairs(self):
        hub = pair(HUB, HEAD)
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


def ended(**conclusions):
    """The jobs of a main push run, by short name; `None` is a job that is still queued or running."""
    names = {"plan": gate.PLAN_JOB, "verdict": gate.VERDICT_JOB, "admission": gate.ADMISSION_JOB, "linux": gate.LINUX_JOB,
             "arm64": gate.LINUX_ARM64_AGENT_JOB, "darwin": gate.DARWIN_AGENT_JOB, "publish": gate.PUBLISH_JOB}
    return [{"name": names[key], "conclusion": conclusion} for key, conclusion in conclusions.items()]


PLANNED = dict(plan="success")
CHECKED = dict(plan="success", verdict="success")
WAITING = CHECKED | dict(admission=None)
BUILDING = CHECKED | dict(admission="success", linux=None)
PUBLISHED = CHECKED | dict(admission="success", linux="success", publish="success")
NOT_BUILT = CHECKED | dict(admission="success", linux="skipped", arm64="skipped", darwin="skipped", publish="skipped")


class DeploymentTests(unittest.TestCase):
    def setUp(self):
        self.main = list(CHAIN)
        self.recent_runs = []
        self.sha_runs = {}
        self.run_jobs = {}
        self.release_responses = None
        self.api_paths = []
        self.page = 100
        self.addCleanup(gate.current_releases.cache_clear)

        def fake_api(path, *args):
            self.api_paths.append(path)
            if path.startswith("commits?sha="):
                start = path.removeprefix("commits?sha=").removesuffix("&per_page=100")
                main = self.main() if callable(self.main) else self.main
                if isinstance(main, BaseException):
                    raise main
                rows = main if start == "refs/heads/main" else main[main.index(start):]
                # GitHub lists merged side commits between the first parents.
                return [row for sha, parent in zip(rows, [*rows[1:], None]) for row in (
                    {"sha": sha, "parents": [{"sha": parent}, {"sha": f"side-{sha}"}] if parent else []},
                    {"sha": f"side-{sha}", "parents": [{"sha": parent}] if parent else []})][:self.page]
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
        # Runs the whole planner against real history. test_a_cold_build_is_owed_until_it_happened covers it.
        self.needs_clean = self.enterContext(patch.object(gate, "needs_clean_build", return_value=False))

    def runs(self, *runs):
        """Main push runs, as (id, sha, jobs) or (id, sha, jobs, run fields)."""
        self.recent_runs = []
        for run_id, sha, jobs, *fields in runs:
            run = {"id": run_id, "run_attempt": 1, "head_sha": sha, "status": "in_progress"} | (fields[0] if fields else {})
            self.recent_runs.append(run)
            self.run_jobs[run_id, run["run_attempt"]] = ended(**jobs) if isinstance(jobs, dict) else jobs

    def look(self, sha, run_id, attempt=1, **options):
        """What the waiting run decides now. A new process each time, so nothing is remembered from an earlier look."""
        return gate.Admission(sha, run_id, attempt).look(**options)

    def admit(self, sha, run_id, attempt=1):
        with contextlib.redirect_stderr(io.StringIO()) as err:
            return gate.admit(sha, run_id, attempt), err.getvalue()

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
        agent = pair(AGENT, HEAD)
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

    # ---- admission: one build at a time, and only the newest eligible push that waits -----------------------------

    def test_latest_main_build_covers_burst(self):
        """A builds. B changes orbit-bus and C only docs, and both wait. Only C builds next, once, with B's orbit-bus."""
        a, b, c, old = "a", "b", "c", OLD
        self.main = [c, b, a, old]
        assets = OLD_PAIRS + servers(old)
        changed = {old: [HUB, "orbit-bus"], a: ["orbit-bus"], b: [], c: []}
        self.plan.side_effect = lambda sha, deadline: [x for x in changed[sha] if x in gate.BINARIES]
        self.current_plan.side_effect = lambda sha, deadline: changed[sha]
        docs_only = {"PLAN_RELEASES": "[]", "PLAN_RELEASE_PACKAGES": "{}", "GITHUB_SHA": c}

        self.runs((3, c, WAITING), (2, b, WAITING), (1, a, BUILDING))
        self.assertEqual(self.look(b, 2), ("superseded", c))
        decision, detail = self.look(c, 3)
        self.assertEqual(decision, "wait")
        self.assertIn("run 1 at a", detail)  # Publication that already runs is waited for, never cancelled.
        # B ended without a build. A still publishes.
        self.runs((3, c, WAITING), (2, b, NOT_BUILT), (1, a, BUILDING | dict(linux="success", publish=None)))
        self.assertEqual(self.look(c, 3), ("wait", "run 1 at a"))
        self.runs((3, c, WAITING), (2, b, NOT_BUILT), (1, a, PUBLISHED))
        self.assertEqual(self.look(c, 3), ("admitted", ""))
        outputs, _ = self.emit_plan(assets + pair(HUB, a), docs_only, chain=self.main)
        self.assertEqual(json.loads(outputs["releases"]), ["orbit-bus"])
        self.assertEqual(json.loads(outputs["release_packages"]), {"orbit-bus": "orbit-bus"})
        self.assertEqual([outputs[f"{name}_changed"] for name in ("hub", "agent", "dns", "bus")],
                         ["false", "false", "false", "true"])
        # Once C published, nothing is left: the next docs push builds nothing.
        self.main = ["d", *self.main]
        changed["d"] = []
        self.runs((4, "d", WAITING), (3, c, PUBLISHED), (2, b, NOT_BUILT), (1, a, PUBLISHED))
        self.assertEqual(self.look("d", 4), ("admitted", ""))
        outputs, _ = self.emit_plan(assets + pair(HUB, a) + pair("orbit-bus", c), docs_only | {"GITHUB_SHA": "d"},
                                    chain=self.main)
        self.assertEqual(json.loads(outputs["releases"]), [])

    def test_a_burst_builds_each_binary_once_whatever_order_the_jobs_run_in(self):
        """Every interleaving of B, C and D behind A: one more build, of D, and never two builds at once."""
        from itertools import permutations
        shas = {1: "a", 2: "b", 3: "c", 4: "d"}
        for order in permutations((2, 3, 4)):
            with self.subTest(order=order):
                self.main = ["d", "c", "b", "a", OLD]
                state = {1: BUILDING, 2: WAITING, 3: WAITING, 4: WAITING}
                built = []
                for step in range(12):
                    if step == 4:
                        state[1] = PUBLISHED
                    for run_id in order:
                        if state[run_id] is WAITING:
                            self.runs(*((i, shas[i], jobs) for i, jobs in state.items()))
                            decision, _ = self.look(shas[run_id], run_id)
                            if decision == "superseded":
                                state[run_id] = NOT_BUILT
                            elif decision == "admitted":
                                self.assertNotIn(BUILDING, state.values())
                                state[run_id] = BUILDING
                                built.append(shas[run_id])
                self.assertEqual(built, ["d"])

    def test_a_stale_event_never_displaces_the_newest_push(self):
        """B's run starts only after C's: GitHub promises no order."""
        self.main = ["c", "b", "a", OLD]
        for newest in (WAITING, BUILDING, PUBLISHED, NOT_BUILT):
            with self.subTest(newest=newest):
                self.runs((9, "b", WAITING), (3, "c", newest))
                self.assertEqual(self.look("b", 9), ("superseded", "c"))
        # Beside C it changes nothing for C, also while B is still planning: it finds C whenever it looks.
        self.runs((9, "b", PLANNED | dict(plan=None)), (3, "c", WAITING))
        self.assertEqual(self.look("c", 3), ("admitted", ""))
        # C builds beside its checks. Until they pass it covers nobody, and B still does not build next to it.
        self.runs((9, "b", WAITING), (3, "c", BUILDING | dict(verdict=None)))
        self.assertEqual(self.look("b", 9), ("wait", "run 3 at c"))
        # Only main's real tip counts. A newer run that is not on main covers nobody.
        self.main = ["b", "a", OLD]
        self.runs((9, "b", WAITING), (12, "side", PUBLISHED))
        self.assertEqual(self.look("b", 9), ("admitted", ""))

    def test_main_is_followed_by_first_parents_across_pages(self):
        self.main = [f"m{i}" for i in range(9)] + CHAIN
        self.page = 4
        self.assertEqual(gate.main_history(PARENT), ([*self.main[:9], HEAD], [PARENT, OLD]))
        self.assertEqual(gate.main_history("m0")[0], [])
        with self.assertRaisesRegex(LookupError, "is not on main"):
            gate.main_history("side-m0")
        self.runs((1, "gone", WAITING))
        with self.assertRaisesRegex(SystemExit, "gone is not on main; it is never built"):
            self.admit("gone", 1)

    def test_a_newer_push_that_cannot_publish_covers_nobody(self):
        """No push gives way to a failed verdict or a broken build, so the newest eligible one is never lost."""
        self.main = ["c", "b", "a", OLD]
        over = {"status": "completed", "conclusion": "failure"}
        for label, jobs, *fields in [
            ("failed verdict", PLANNED | dict(verdict="failure", admission="success", linux="skipped")),
            ("cancelled verdict", PLANNED | dict(verdict="cancelled", admission=None)),
            ("failed plan", dict(plan="failure", verdict="failure", admission="skipped")),
            ("failed admission", CHECKED | dict(admission="failure", linux="skipped")),
            ("failed build", CHECKED | dict(admission="success", linux="failure", publish="skipped"), over),
            ("failed agent build", BUILDING | dict(linux="success", arm64="failure")),
            ("failed publication", CHECKED | dict(admission="success", linux="success", publish="failure"), over),
            ("cancelled run", CHECKED | dict(admission="cancelled"), over),
        ]:
            with self.subTest(label):
                self.runs((2, "b", WAITING), (3, "c", jobs, *fields))
                self.assertEqual(self.look("b", 2), ("admitted", ""))
        # While C's checks still run, B is the newest eligible push. C then waits for B's build.
        self.runs((2, "b", WAITING), (3, "c", PLANNED | dict(admission=None)))
        self.assertEqual(self.look("b", 2), ("admitted", ""))
        self.assertEqual(self.look("c", 3), ("wait", "run 2 at b"))
        self.runs((2, "b", BUILDING), (3, "c", WAITING))
        self.assertEqual(self.look("c", 3), ("wait", "run 2 at b"))

    def test_a_push_whose_own_checks_failed_is_refused(self):
        self.main = ["b", "a", OLD]
        for verdict in ("failure", "cancelled", "skipped"):
            self.runs((2, "b", PLANNED | dict(verdict=verdict, admission=None)), (1, "a", PUBLISHED))
            self.assertEqual(self.look("b", 2), ("refused", "its checks failed"))
        # A build starts beside the checks, as long as they have not failed.
        self.runs((2, "b", PLANNED | dict(verdict=None, admission=None)), (1, "a", PUBLISHED))
        self.assertEqual(self.look("b", 2), ("admitted", ""))

    def test_a_push_during_the_build_waits_and_builds_next(self):
        self.main = ["c", "b", "a", OLD]
        self.runs((1, "a", PUBLISHED), (2, "b", BUILDING), (3, "c", WAITING))
        self.assertEqual(self.look("c", 3), ("wait", "run 2 at b"))
        self.runs((1, "a", PUBLISHED), (2, "b", PUBLISHED), (3, "c", WAITING))
        self.assertEqual(self.look("c", 3), ("admitted", ""))

    def test_a_second_run_of_one_commit_waits_and_builds_nothing_again(self):
        self.runs((1, HEAD, BUILDING), (2, HEAD, WAITING))
        self.assertEqual(self.look(HEAD, 2), ("wait", f"run 1 at {HEAD}"))
        # Both wait: the first one goes first, and neither waits for the other for ever.
        self.runs((1, HEAD, WAITING), (2, HEAD, WAITING))
        self.assertEqual(self.look(HEAD, 1), ("admitted", ""))
        self.assertEqual(self.look(HEAD, 2), ("wait", f"run 1 at {HEAD}"))
        self.runs((1, HEAD, PUBLISHED), (2, HEAD, WAITING))
        self.assertEqual(self.look(HEAD, 2), ("admitted", ""))
        self.plan.side_effect = lambda sha, deadline: []
        env = {"PLAN_RELEASES": '["orbit-hub","orbit-agent"]', "PLAN_HUB_CHANGED": "true", "PLAN_AGENT_CHANGED": "true",
               "PLAN_RELEASE_PACKAGES": '{"orbit-hub":"orbit-hub","orbit-agent":"orbit-agent"}', "GITHUB_SHA": HEAD}
        assets = pair(HUB, HEAD) + servers(OLD)
        outputs, _ = self.emit_plan(assets + pair(AGENT, HEAD), env | {"GITHUB_RUN_ATTEMPT": "1"})
        self.assertEqual((outputs["releases"], outputs["release_packages"]), ("[]", "{}"))
        self.assertEqual((outputs["hub_changed"], outputs["agent_changed"]), ("false", "false"))
        # Half an Agent is none.
        outputs, _ = self.emit_plan(assets + pair(AGENT, HEAD, platforms=("linux-x86_64",)), env | {"GITHUB_RUN_ATTEMPT": "1"})
        self.assertEqual(json.loads(outputs["releases"]), [AGENT])
        # A full rerun rebuilds everything: publication and signing take only artifacts of their own attempt.
        outputs, _ = self.emit_plan(assets + pair(AGENT, HEAD), env | {"GITHUB_RUN_ATTEMPT": "2"})
        self.assertEqual(json.loads(outputs["releases"]), [HUB, AGENT])
        self.assertEqual((outputs["hub_changed"], outputs["agent_changed"]), ("true", "true"))

    def test_the_wait_ends_with_the_build_before_it(self):
        self.main = ["b", "a", OLD]
        stages = [BUILDING, BUILDING | dict(linux="success", publish=None), PUBLISHED]

        def jobs():
            return ended(**stages[min(self.sleep.call_count, 2)])
        self.runs((1, "a", jobs), (2, "b", WAITING))
        decision, log = self.admit("b", 2)
        self.assertEqual(decision, ("admitted", ""))
        self.assertEqual(self.sleep.call_args_list, [call(gate.ADMISSION_POLL_SECONDS)] * 2)
        self.assertIn("Waiting to build: run 1 at a", log)

    def test_a_push_waiting_gives_way_as_soon_as_a_newer_one_is_eligible(self):
        self.main = lambda: ["b", "a", OLD] if self.sleep.call_count < 2 else ["c", "b", "a", OLD]
        self.runs((1, "a", BUILDING), (2, "b", WAITING), (3, "c", WAITING))
        decision, log = self.admit("b", 2)
        self.assertEqual(decision, ("superseded", "c"))
        self.assertEqual(self.sleep.call_count, 2)
        self.assertIn("superseded by c, whose build covers b", log)

    def test_a_build_that_never_ends_holds_nobody_back_for_ever(self):
        self.main = ["b", "a", OLD]
        self.runs((1, "a", BUILDING | dict(linux="success", darwin=None)), (2, "b", WAITING))
        decision, log = self.admit("b", 2)
        self.assertEqual(decision, ("admitted", ""))
        self.assertGreaterEqual(self.clock.return_value, gate.ADMISSION_WAIT_SECONDS)
        self.assertIn("::warning::builds-main: still waiting", log)

    def test_a_settled_push_is_read_once_and_one_whose_checks_still_run_again(self):
        self.main = ["c", "b", "a", OLD]
        verdicts = [None, "success"]
        self.runs((1, "a", BUILDING), (2, "b", NOT_BUILT | dict(verdict="failure")), (3, "c", WAITING),
                  (4, "old", PUBLISHED, {"status": "completed"}))
        waiting = gate.Admission("c", 3, 1)
        waiting.look()
        waiting.look()
        reads = lambda run: self.api_paths.count(f"actions/runs/{run}/attempts/1/jobs?per_page=100")
        self.assertEqual([reads(1), reads(2), reads(4)], [2, 1, 0])
        # C needs no build, which settles it before its checks do. B must still see them pass.
        self.runs((2, "b", WAITING), (3, "c", lambda: ended(**NOT_BUILT | dict(verdict=verdicts.pop(0)))), (1, "a", BUILDING))
        waiting = gate.Admission("b", 2, 1)
        self.assertEqual(waiting.look(), ("wait", "run 1 at a"))
        self.assertEqual(waiting.look(), ("superseded", "c"))

    # ---- what an admitted push builds, and who it waits for, after each way an earlier one can end ----------------

    def test_an_active_build_is_waited_for_and_never_repeated(self):
        # PARENT changed orbit-agent and is actively building it across its lifecycle. HEAD changed
        # only orbit-hub, so HEAD must not queue a redundant orbit-agent rebuild on orbit-linux-release.
        dns = servers(HEAD)
        env = {"PLAN_RELEASES": '["orbit-hub"]', "PLAN_RELEASE_PACKAGES": "{}", "PLAN_HUB_CHANGED": "true",
               "GITHUB_SHA": HEAD}
        self.plan.side_effect = lambda sha, deadline: [AGENT] if sha == OLD else []
        for label, status, jobs in [
            ("queued-before-jobs", "queued", {}),
            ("building-before-verdict", "in_progress", PLANNED | dict(admission="success", linux=None, darwin=None)),
            ("admitted-before-its-builds-are-listed", "in_progress", CHECKED | dict(admission="success")),
            ("publishing-after-verdict", "in_progress",
             CHECKED | dict(admission="success", linux="success", darwin="success", publish=None)),
        ]:
            with self.subTest(stage=label):
                self.runs((7, PARENT, jobs, {"status": status}), (8, HEAD, PLANNED | dict(admission=None)))
                self.assertEqual(self.look(HEAD, 8), ("wait", f"run 7 at {PARENT}"))
        self.runs((7, PARENT, PUBLISHED), (8, HEAD, WAITING))
        self.assertEqual(self.look(HEAD, 8), ("admitted", ""))
        outputs, _ = self.emit_plan(OLD_PAIRS + dns + pair(AGENT, PARENT), env)
        self.assertEqual(json.loads(outputs["releases"]), [HUB])
        self.assertEqual((outputs["hub_changed"], outputs["agent_changed"], outputs["supplement_agent_base"]),
                         ("true", "false", ""))

    def test_an_active_dns_build_is_waited_for_and_never_repeated(self):
        self.plan.side_effect = lambda sha, deadline: []
        self.current_plan.side_effect = lambda sha, deadline: ["orbit-dns"] if sha == OLD else []
        env = {"PLAN_RELEASES": "[]", "PLAN_RELEASE_PACKAGES": "{}", "GITHUB_SHA": HEAD}
        runtime = pair(HUB, HEAD) + pair(AGENT, HEAD)
        self.runs((12, PARENT, BUILDING | dict(darwin="skipped")), (13, HEAD, WAITING))
        self.assertEqual(self.look(HEAD, 13), ("wait", f"run 12 at {PARENT}"))
        outputs, _ = self.emit_plan(runtime + servers(OLD) + pair("orbit-dns", PARENT), env)
        self.assertEqual((outputs["releases"], outputs["dns_changed"]), ("[]", "false"))
        # orbit-dns is selected on its own: a compatible Hub and Agent stay as they are.
        outputs, _ = self.emit_plan(runtime + servers(OLD), env)
        self.assertEqual((outputs["releases"], outputs["dns_changed"], outputs["hub_changed"], outputs["agent_changed"]),
                         ('["orbit-dns"]', "true", "false", "false"))

    def test_self_heal_when_boundary_ancestor_failed_or_cancelled(self):
        dns = servers(HEAD)
        self.plan.side_effect = lambda sha, deadline: [AGENT] if sha == OLD else []
        env = {"PLAN_RELEASES": "[]", "PLAN_RELEASE_PACKAGES": "{}", "GITHUB_SHA": HEAD}
        for conclusion in ("failure", "cancelled"):
            with self.subTest(conclusion=conclusion):
                self.runs((7, PARENT, CHECKED | dict(admission="success", linux=conclusion),
                           {"status": "completed", "conclusion": conclusion}), (8, HEAD, WAITING))
                self.assertEqual(self.look(HEAD, 8), ("admitted", ""))
                outputs, _ = self.emit_plan(OLD_PAIRS + dns, env)
                self.assertEqual(json.loads(outputs["releases"]), [AGENT])
                self.assertEqual((outputs["agent_changed"], outputs["supplement_agent_base"]), ("true", OLD))

    def test_an_active_run_with_a_failed_release_path_job_is_not_waited_for(self):
        for jobs, settled in [
            (dict(plan="failure"), True),
            (PLANNED | dict(verdict="failure"), True),
            (PLANNED | dict(verdict="cancelled"), True),
            (BUILDING | dict(linux="failure"), True),
            (BUILDING | dict(linux="timed_out"), True),
            (BUILDING | dict(linux="skipped"), True),
            (BUILDING | dict(publish="failure"), True),
            # `publish` requires both agent builds to succeed or skip, so a failure in either blocks every binary.
            (BUILDING | dict(arm64="failure"), True),
            (BUILDING | dict(arm64="cancelled"), True),
            (BUILDING | dict(darwin="failure"), True),
            (BUILDING | dict(darwin="cancelled"), True),
            # Skipped agent-only builds are normal for a push that builds no Agent.
            (BUILDING | dict(arm64="skipped"), False),
            (BUILDING | dict(darwin="skipped"), False),
        ]:
            with self.subTest(jobs=jobs):
                self.runs((15, PARENT, jobs), (16, HEAD, WAITING))
                self.assertEqual(self.look(HEAD, 16)[0], "admitted" if settled else "wait")

    def test_failed_ancestor_not_masked_by_a_later_push(self):
        # Chain: C (HEAD, docs-only) -> B -> A (changed Hub and already failed) -> OLD.
        c, b, a, old = "c0000001", "b0000001", "a0000001", OLD
        self.main = chain = [c, b, a, old]
        dns = servers(c)
        env = {"PLAN_RELEASES": "[]", "PLAN_RELEASE_PACKAGES": "{}", "GITHUB_SHA": c}
        failed = (20, a, CHECKED | dict(admission="success", linux="failure"), {"status": "completed", "conclusion": "failure"})

        # Case 1: B is docs-only and gives way to C. A's Hub change still reaches C's build.
        self.plan.side_effect = lambda sha, deadline: [HUB] if sha == old else []
        self.runs((22, c, WAITING), (21, b, WAITING), failed)
        self.assertEqual(self.look(b, 21), ("superseded", c))
        self.assertEqual(self.look(c, 22), ("wait", f"run 21 at {b}"))
        self.runs((22, c, WAITING), (21, b, NOT_BUILT), failed)
        self.assertEqual(self.look(c, 22), ("admitted", ""))
        outputs, _ = self.emit_plan(OLD_PAIRS + dns, env, chain=chain)
        self.assertEqual((json.loads(outputs["releases"]), outputs["hub_changed"]), ([HUB], "true"))

        # Case 2: B changed Agent and published while A changed Hub and failed. C heals the Hub alone.
        changed = {old: [HUB, AGENT], a: [AGENT]}
        self.plan.side_effect = lambda sha, deadline: changed.get(sha, [])
        outputs, _ = self.emit_plan(OLD_PAIRS + pair(AGENT, b) + dns, env, chain=chain)
        self.assertEqual((json.loads(outputs["releases"]), outputs["supplement_agent_base"]), ([HUB], ""))
        # B gave way instead: C builds both.
        outputs, _ = self.emit_plan(OLD_PAIRS + dns, env, chain=chain)
        self.assertEqual((json.loads(outputs["releases"]), outputs["supplement_agent_base"]), ([HUB, AGENT], old))

        # Case 3: Both A and B changed Hub; B failed after A published. A is incompatible with C.
        self.plan.side_effect = lambda sha, deadline: [HUB] if sha in (old, a) else []
        outputs, _ = self.emit_plan(OLD_PAIRS + pair(HUB, a) + dns, env, chain=chain)
        self.assertEqual(json.loads(outputs["releases"]), [HUB])

    def test_own_commit_changes_are_always_built_and_keep_the_agents_signing_base(self):
        dns = servers(HEAD)
        self.plan.side_effect = lambda sha, deadline: [HUB] if sha in (OLD, PARENT) else []
        env = {"PLAN_RELEASES": '["orbit-hub"]', "PLAN_RELEASE_PACKAGES": "{}", "PLAN_HUB_CHANGED": "true",
               "GITHUB_SHA": HEAD}
        outputs, _ = self.emit_plan(OLD_PAIRS + dns, env)
        self.assertEqual((json.loads(outputs["releases"]), outputs["hub_changed"]), ([HUB], "true"))
        self.assertFalse([p for p in self.api_paths if "runs" in p])
        # HEAD and the push it covers both changed the Agent. Signing compares from before both of them.
        self.plan.side_effect = lambda sha, deadline: [AGENT] if sha in (OLD, PARENT) else []
        env = {"PLAN_RELEASES": '["orbit-agent"]', "PLAN_RELEASE_PACKAGES": "{}", "PLAN_AGENT_CHANGED": "true",
               "GITHUB_SHA": HEAD}
        outputs, _ = self.emit_plan(OLD_PAIRS + dns, env)
        self.assertEqual((json.loads(outputs["releases"]), outputs["supplement_agent_base"]), ([AGENT], OLD))

    def test_an_active_run_the_branch_listing_left_out_is_found_by_its_commit(self):
        active = {"id": 9, "run_attempt": 1, "head_sha": PARENT, "status": "in_progress"}
        self.runs((10, HEAD, WAITING))
        self.sha_runs = {PARENT: [active]}
        self.run_jobs[9, 1] = ended(**BUILDING)
        self.assertEqual(self.look(HEAD, 10), ("admitted", ""))
        self.assertEqual(self.look(HEAD, 10, thorough=True), ("wait", f"run 9 at {PARENT}"))
        # admit() never builds on the listing alone.
        self.run_jobs[9, 1] = lambda: ended(**(PUBLISHED if self.sleep.call_count else BUILDING))
        decision, _ = self.admit(HEAD, 10)
        self.assertEqual((decision, self.sleep.call_count), (("admitted", ""), 1))
        # The same for a newer push, and a run in both answers is read once.
        self.main = ["newer", *CHAIN]
        self.sha_runs = {"newer": [active | {"id": 11, "head_sha": "newer"}], HEAD: list(self.recent_runs)}
        self.run_jobs[11, 1] = ended(**WAITING)
        self.assertEqual(self.look(HEAD, 10, thorough=True), ("superseded", "newer"))

    def test_a_rerun_is_waited_for_until_it_is_over(self):
        # A partial rerun carries the first attempt's jobs over, and its publication refuses them.
        carried_over = PLANNED | dict(verdict=None, admission="success", linux="success", darwin="success")
        for jobs in (carried_over, {}, BUILDING):
            with self.subTest(jobs=jobs):
                self.runs((18, PARENT, jobs, {"run_attempt": 2}), (19, HEAD, PLANNED | dict(admission=None)))
                self.assertEqual(self.look(HEAD, 19), ("wait", f"run 18 at {PARENT}"))
        self.runs((18, PARENT, carried_over | dict(verdict="success", publish="failure"), {"run_attempt": 2}), (19, HEAD, WAITING))
        self.assertEqual(self.look(HEAD, 19), ("admitted", ""))
        env = {"PLAN_RELEASES": "[]", "PLAN_RELEASE_PACKAGES": "{}", "GITHUB_SHA": HEAD}
        self.plan.side_effect = lambda sha, deadline: [HUB] if sha == OLD else []
        outputs, _ = self.emit_plan(OLD_PAIRS + servers(HEAD), env)
        self.assertEqual(json.loads(outputs["releases"]), [HUB])
        # A rerun of an old push finds the newer one that covers it.
        self.runs((18, PARENT, PLANNED | dict(admission=None), {"run_attempt": 2}), (19, HEAD, PUBLISHED, {"status": "completed"}))
        self.assertEqual(self.look(PARENT, 18, attempt=2), ("superseded", HEAD))

    def test_malformed_run_status_and_job_records_fail_closed(self):
        for status in ("queued", "in_progress", "waiting", "requested", "pending"):
            with self.subTest(active_status=status):
                self.assertTrue(gate.is_active_run({"status": status}))

        for bad_run in [
            None,
            "in_progress",
            123,
            {"id": 40, "run_attempt": 1, "head_sha": PARENT},
            {"id": 40, "run_attempt": 1, "head_sha": PARENT, "status": None},
            {"id": 40, "run_attempt": 1, "head_sha": PARENT, "status": ""},
            {"id": 40, "run_attempt": 1, "head_sha": PARENT, "status": 123},
            {"id": 40, "run_attempt": 1, "head_sha": PARENT, "status": "unknown"},
            {"id": 40, "run_attempt": 1, "head_sha": PARENT, "status": "completed"},
        ]:
            with self.subTest(bad_run=bad_run):
                self.assertFalse(gate.is_active_run(bad_run))
                self.runs((41, HEAD, WAITING))
                self.recent_runs.append(bad_run)
                self.sha_runs = {PARENT: [bad_run]}
                self.run_jobs[40, 1] = ended(**BUILDING)
                self.assertEqual(self.look(HEAD, 41, thorough=True), ("admitted", ""))
                self.assets.return_value = OLD_PAIRS
                self.plan.side_effect = lambda sha, deadline: [HUB] if sha == OLD else []
                with self.assertRaisesRegex(SystemExit, "no compatible ancestor CI run active"):
                    gate.wait_for_builds(CHAIN)

        # Active, but without a usable ID there is nothing to follow. It neither blocks nor covers anybody.
        self.sha_runs = {}
        for ids in [{}, {"id": 0, "run_attempt": 1}, {"id": -1, "run_attempt": 1}, {"id": True, "run_attempt": 1},
                    {"id": "30", "run_attempt": 1}, {"id": 30, "run_attempt": 0}, {"id": 30, "run_attempt": -1},
                    {"id": 30, "run_attempt": True}, {"id": 30, "run_attempt": "1"}]:
            with self.subTest(ids=ids):
                self.runs((41, HEAD, WAITING))
                self.recent_runs.append({"head_sha": PARENT, "status": "in_progress"} | ids)
                self.assertEqual(self.look(HEAD, 41), ("admitted", ""))

    def test_an_unreadable_answer_is_asked_again_and_never_admits_or_supersedes_at_once(self):
        self.main = ["c", *CHAIN]
        for label, jobs in [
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
        ]:
            with self.subTest(malformed_jobs=label):
                self.sleep.reset_mock()
                # Unreadable once, and then a build that is still going, and then a newer eligible push.
                answers = [jobs, ended(**BUILDING), ended(**BUILDING)]
                self.runs((41, PARENT, lambda: answers[min(self.sleep.call_count, 2)]), (42, HEAD, WAITING),
                          (43, "c", lambda: ended(**(WAITING if self.sleep.call_count >= 2 else PLANNED))))
                decision, log = self.admit(HEAD, 42)
                self.assertEqual(decision, ("superseded", "c"))
                self.assertIn("could not read the other main pushes", log)
                self.assertEqual(self.sleep.call_count, 2)

    def test_a_push_builds_when_github_keeps_failing(self):
        forbidden = subprocess.CalledProcessError(1, "gh", stderr="gh: Forbidden (HTTP 403)")
        for label, change in [("runs", {"recent_runs": forbidden}), ("no list", {"recent_runs": lambda: None}),
                              ("history", {"main": forbidden}), ("timeout", {"main": subprocess.TimeoutExpired("gh", 60)})]:
            with self.subTest(label):
                self.main = list(CHAIN)
                self.runs((1, PARENT, BUILDING), (2, HEAD, WAITING))
                self.sleep.reset_mock()
                for name, value in change.items():
                    setattr(self, name, value)
                decision, log = self.admit(HEAD, 2)
                self.assertEqual(decision, ("admitted", ""))
                waits = [c for c in self.sleep.call_args_list if c == call(gate.ADMISSION_POLL_SECONDS)]
                self.assertEqual(len(waits), gate.ADMISSION_ATTEMPTS - 1)
                self.assertIn("::warning::builds-main: could not read the other main pushes", log)
                self.assertNotIn("Traceback", log)
        # A planner that cannot answer selects the binary instead of dropping it.
        self.plan.side_effect = lambda sha, deadline: [HUB] if sha == OLD else []
        self.current_plan.side_effect = lambda sha, deadline: None
        env = {"PLAN_RELEASES": "[]", "PLAN_RELEASE_PACKAGES": "{}", "GITHUB_SHA": HEAD}
        outputs, _ = self.emit_plan(OLD_PAIRS + servers(OLD), env)
        self.assertEqual(json.loads(outputs["releases"]), [HUB, "orbit-dns", "orbit-bus"])
        # Without the list of published assets nothing is known to be covered: both runtime binaries, from cold.
        self.release_responses = [forbidden]
        outputs, _ = self.emit_plan([], env)
        self.assertEqual((json.loads(outputs["releases"]), outputs["clean"]), ([HUB, AGENT], "true"))

    def test_readiness_never_waits_for_a_superseded_push(self):
        """PARENT gave way and still runs its other jobs. It never gets a pair, so waiting for one is pointless."""
        self.plan.side_effect = lambda sha, deadline: [HUB] if sha == OLD else []
        self.assets.return_value = OLD_PAIRS
        self.runs((7, PARENT, NOT_BUILT))
        with self.assertRaisesRegex(SystemExit, "no compatible ancestor CI run active"):
            gate.wait_for_builds(CHAIN)
        self.sleep.assert_not_called()
        # One that builds is still waited for, also while its jobs cannot be read.
        for jobs in (BUILDING, WAITING, subprocess.CalledProcessError(1, "gh", stderr="Forbidden (HTTP 403)")):
            with self.subTest(jobs=jobs), contextlib.redirect_stderr(io.StringIO()):
                self.sleep.reset_mock()
                self.runs((7, PARENT, jobs))
                self.assets.side_effect = [OLD_PAIRS, OLD_PAIRS + pair(HUB, PARENT)]
                gate.wait_for_builds(CHAIN)
                self.sleep.assert_called_once_with(15)

    # ---- which published artifacts count --------------------------------------------------------------------------

    def test_latest_main_build_requires_provenance(self):
        """Only a whole, matching pair of its exact commit on builds-main spares a build. A tree proof never does."""
        self.plan.side_effect = lambda sha, deadline: []
        env = {"PLAN_RELEASES": "[]", "PLAN_RELEASE_PACKAGES": "{}", "GITHUB_SHA": HEAD, "PLAN_PROVED": "true"}
        others = pair(AGENT, OLD) + servers(OLD)
        name = f"orbit-hub-{PARENT}-linux-x86_64.tar.gz"
        digest = "d" * 64
        line = hashlib.sha256(f"{digest}  {name}\n".encode()).hexdigest()

        def hub(**change):
            rows = [{"name": name, "state": "uploaded", "size": 42, "digest": f"sha256:{digest}"},
                    {"name": f"{name}.sha256", "state": "uploaded", "size": 120, "digest": f"sha256:{line}"}]
            for key, value in change.items():
                index, field = int(key[-1]), key[:-1]
                rows[index][field] = value
            return rows

        self.assertEqual(self.emit_plan(hub() + others, env)[0]["releases"], "[]")
        for label, rows in [
            ("nothing published", []),
            ("no checksum", hub()[:1]),
            ("only the checksum", hub()[1:]),
            ("unfinished binary", hub(state0="starter")),
            ("unfinished checksum", hub(state1="starter")),
            ("empty binary", hub(size0=0)),
            ("oversized checksum", hub(size1=513)),
            ("checksum of other bytes", hub(digest0="sha256:" + "e" * 64)),
            ("rewritten checksum", hub(digest1="sha256:" + "e" * 64)),
            ("another commit", [row | {"name": row["name"].replace(PARENT, "f" * 40)} for row in hub()]),
            ("checksum of another commit", [hub()[0], hub()[1] | {"name": f"orbit-hub-{OLD}-linux-x86_64.tar.gz.sha256"}]),
            ("another platform", [row | {"name": row["name"].replace("x86_64", "aarch64")} for row in hub()]),
            ("another binary", [row | {"name": row["name"].replace("orbit-hub", "orbit-hubs")} for row in hub()]),
        ]:
            with self.subTest(label):
                outputs, _ = self.emit_plan(rows + others, env)
                self.assertEqual((json.loads(outputs["releases"]), outputs["hub_changed"]), ([HUB], "true"))
        # A corrupt newest pair is what the runtime would pick, so an older sound one behind it does not count.
        self.assertEqual(gate.missing_pairs(CHAIN, hub(digest1="sha256:" + "e" * 64) + OLD_PAIRS, 900), {HUB: 1})

    def test_a_cold_build_is_owed_until_it_happened(self):
        """A superseded push that asked for a clean build never made one. The build that covers it starts cold."""
        chain = ["c", "b", "a", OLD]
        everywhere = pair(HUB, "a") + pair(AGENT, "a") + servers("a")
        self.plan.side_effect = lambda sha, deadline: [HUB] if sha == "a" else []
        self.current_plan.side_effect = lambda sha, deadline: []
        for label, stdout, code, expected in [("clean", "clean=true\n", 0, True), ("warm", "clean=false\nrust=true\n", 0, False),
                                              ("failed planner", "", 1, True), ("no answer", "rust=true\n", 0, True)]:
            with self.subTest(label), patch.object(subprocess, "run", return_value=subprocess.CompletedProcess(
                    [], code, stdout=stdout, stderr="")) as run:
                self.assertIs(REAL_NEEDS_CLEAN(chain, everywhere, 900), expected)
                self.assertEqual(run.call_args.args[0][-1], "a")  # From the last published pair, over every push since.
        with patch.object(subprocess, "run", side_effect=AssertionError("planned")):
            self.assertIs(REAL_NEEDS_CLEAN(chain, pair(HUB, "b") + pair(AGENT, "b") + servers("b"), 900), False)
            self.assertIs(REAL_NEEDS_CLEAN(chain, [], 900), True)  # Nothing to compare with.
        env = {"PLAN_RELEASES": "[]", "PLAN_RELEASE_PACKAGES": "{}", "GITHUB_SHA": HEAD}
        for planned, owed, expected in (("true", False, "true"), ("false", True, "true"), ("false", False, "false")):
            with patch.object(gate, "needs_clean_build", return_value=owed):
                self.assertEqual(self.emit_plan(OLD_PAIRS, env | {"PLAN_CLEAN": planned})[0]["clean"], expected)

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
