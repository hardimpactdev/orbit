"""Offline publication races for the main deployment gate."""

import contextlib
import hashlib
import io
import itertools
from itertools import product
import json
from pathlib import Path
import re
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
        digest = hashlib.sha256(name.encode()).hexdigest()
        line = hashlib.sha256(f"{digest}  {name}\n".encode()).hexdigest()
        rows.extend({"name": name + ext, "state": "uploaded", "size": 42, "digest": f"sha256:{sha256}",
                     "uploader": {"login": gate.PUBLISHER}} for ext, sha256 in (("", digest), (".sha256", line)))
    return rows


def servers(sha):
    """Current pairs of Orbit's two servers. Only the bus is part of a runtime."""
    return pair("orbit-dns", sha) + pair("orbit-bus", sha)


OLD_PAIRS = pair(HUB, OLD) + pair(AGENT, OLD) + pair(BUS, OLD)
REAL_RELEASES = gate.releases
REAL_NEEDS_CLEAN = gate.needs_clean_build
REAL_RELEASABLE = gate.releasable
REAL_ORIGIN = gate.origin
REAL_API, REAL_ASSETS, REAL_DELETE = gate.github.api, gate.github.assets, gate.github.delete_asset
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
        # Which run made a pair is DeploymentTests' subject. Here every sound pair is released.
        for name in ("releasable", "origin"):
            self.enterContext(patch.object(gate, name, side_effect=lambda sha, own_run=0: digests(
                publication(sha, gate.SUPPLEMENT_BINARIES))))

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
        def supplement(assets):
            missing = gate.missing_pairs(CHAIN, assets, self.deadline, gate.SUPPLEMENT_BINARIES)
            return gate.supplement_plan(CHAIN, missing, [], {}, False, False, False, False)
        self.assertEqual(supplement(pair(HUB, HEAD) + others), ([], {}, False, False, False, False, ""))
        self.assertEqual(supplement(others), ([HUB], {HUB: "orbit-hub"}, True, False, False, False, ""))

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


def ended(**conclusions):
    """The jobs of a main push run, by short name; `None` is a job that is still queued or running."""
    names = {"plan": gate.PLAN_JOB, "verdict": gate.VERDICT_JOB, "admission": gate.ADMISSION_JOB, "linux": gate.LINUX_JOB,
             "arm64": gate.LINUX_ARM64_AGENT_JOB, "darwin": gate.DARWIN_AGENT_JOB, "publish": gate.PUBLISH_JOB,
             "ready": gate.READY_JOB}
    return [{"name": names[key], "conclusion": conclusion} for key, conclusion in conclusions.items()]


PLANNED = dict(plan="success")
CHECKED = dict(plan="success", verdict="success")
WAITING = CHECKED | dict(admission=None)
BUILDING = CHECKED | dict(admission="success", linux=None)
PUBLISHED = CHECKED | dict(admission="success", linux="success", publish="success", ready="success")
NOT_BUILT = CHECKED | dict(admission="success", linux="skipped", arm64="skipped", darwin="skipped", publish="skipped",
                           ready="success")
JOB_IDS = itertools.count(7000)
RUNNERS = {gate.LINUX_JOB: "orbit-linux-release", gate.LINUX_ARM64_AGENT_JOB: "ubuntu-24.04-arm",
           gate.DARWIN_AGENT_JOB: "orbit-studio", gate.PUBLISH_JOB: "ubuntu-24.04"}


def producer(binaries, *, agent=None, **conclusions):
    """The jobs of a run that published `binaries`, as GitHub reports them with their runner and steps."""
    agent = "success" if (AGENT in binaries if agent is None else agent) else "skipped"
    rows = ended(**PUBLISHED | dict(arm64=agent, darwin=agent) | conclusions)
    for row in rows:
        row |= {"id": next(JOB_IDS), "run_attempt": 1, "labels": [RUNNERS.get(row["name"], "ubuntu-24.04")],
                "published": list(binaries)}  # For the fake: its notice names these binaries at the run's commit.
    return rows


def publication(sha, binaries):
    """{asset name: digest} of the public files a run publishes, as pair() makes them."""
    return {row["name"]: row["digest"] for binary in binaries for row in pair(binary, sha)}


def digests(assets):
    """`assets` as origin() and releasable() answer."""
    return {name: {digest} for name, digest in assets.items()}


def notice(sha, assets):
    return {"title": gate.github.BUILD_RECORD, "message": json.dumps({"commit": sha, "assets": assets})}


def push_run(run_id, sha, **fields):
    repository = {"full_name": "hardimpactdev/orbit"}
    return {"id": run_id, "run_attempt": 1, "head_sha": sha, "status": "in_progress", "path": gate.github.WORKFLOW,
            "event": "push", "head_branch": "main", "repository": repository, "head_repository": repository} | fields


class DeploymentTests(unittest.TestCase):
    def setUp(self):
        self.main = list(CHAIN)
        self.ancestry = None  # What GitHub knows of main when its tip is shown late.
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
            if path.startswith("compare/"):
                base, head = path.removeprefix("compare/").removesuffix("?per_page=1").split("...")
                chain = self.ancestry if self.ancestry is not None else list(self.main)
                ahead = base in chain and head in chain and chain.index(base) > chain.index(head)
                return {"status": "ahead" if ahead else "diverged", "merge_base_commit": {"sha": base if ahead else "x"}}
            listed = self.recent_runs() if callable(self.recent_runs) else self.recent_runs
            known = [run for runs in (listed if isinstance(listed, list) else [], *self.sha_runs.values())
                     if isinstance(runs, (list, dict)) for run in ([runs] if isinstance(runs, dict) else runs)
                     if isinstance(run, dict)]
            if path.startswith("check-runs/"):
                job_id = int(path.split("/")[1])
                if job_id in self.notices:
                    return self.notices[job_id]
                [(run_id, row)] = [(key[0], row) for key, rows in self.run_jobs.items() if isinstance(rows, list)
                                   for row in rows if isinstance(row, dict) and row.get("id") == job_id]
                self.assertEqual(row["name"], gate.PUBLISH_JOB)
                [sha] = {run["head_sha"] for run in known if run.get("id") == run_id}
                return [{"title": "", "message": "a runner notice"}, notice(sha, publication(sha, row["published"]))]
            if (parts := path.split("/"))[:2] == ["actions", "runs"] and len(parts) == 3:
                run = next((run for run in known if run.get("id") == int(parts[2])), None)
                if run is None:
                    raise subprocess.CalledProcessError(1, "gh", stderr="Not Found (HTTP 404)")
                return run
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
        # builds-main: what is published, and the main build lock.
        self.published, self.lock, self.deleted = [], None, []
        self.assets = self.enterContext(patch.object(gate.github, "assets", side_effect=lambda _: [
            *self.published, *([self.lock] if self.lock else [])]))
        self.enterContext(patch.object(gate.github, "rolling_release", return_value=42))
        self.enterContext(patch.object(gate.github, "require_channel"))
        self.enterContext(patch.object(gate.github, "upload_lock", side_effect=self.upload_lock))
        self.enterContext(patch.object(gate.github, "delete_asset", side_effect=self.delete_asset))
        self.enterContext(patch.dict(gate.os.environ, {"GITHUB_REPOSITORY": "hardimpactdev/orbit"}))
        # The runs that made a pair are the subject of the tests that call real_releasable(). Elsewhere every sound
        # pair is released, except at the commits a test puts in `unreleased`.
        self.unreleased = set()
        self.releasable = self.enterContext(patch.object(gate, "releasable", side_effect=self.all_released))
        self.origin = self.enterContext(patch.object(gate, "origin", side_effect=self.all_made))
        self.notices = {}
        self.clock = self.enterContext(patch.object(gate.time, "monotonic", return_value=0))
        self.sleep = self.enterContext(patch.object(gate.time, "sleep", side_effect=self.advance))
        self.plan = self.enterContext(patch.object(gate, "releases", side_effect=lambda sha, deadline:
                                                    [HUB] if sha == OLD else []))
        self.current_plan = self.enterContext(patch.object(
            gate, "current_releases", side_effect=lambda sha, deadline: self.plan(sha, deadline)
        ))
        # Runs the whole planner against real history. test_a_cold_build_is_owed_until_it_happened covers it.
        self.needs_clean = self.enterContext(patch.object(gate, "needs_clean_build", return_value=False))

    def wait(self, **options):
        """wait_for_builds() with both servers covered. A test of the servers calls it itself."""
        real = gate.published_assets
        with patch.object(gate, "published_assets", side_effect=lambda: [*real(), *servers(HEAD)]):
            gate.wait_for_builds(CHAIN, gate.SUPPLEMENT_BINARIES, **options)

    def all_made(self, sha):
        """Every file that is there came from an accepted build."""
        published = {row["name"]: row["digest"] for row in self.published if f"-{sha}-" in row["name"] and row.get("digest")}
        return digests(publication(sha, gate.SUPPLEMENT_BINARIES) | published)

    def all_released(self, sha, own_run=0):
        return {} if sha in self.unreleased else self.all_made(sha)

    def real_releasable(self):
        self.releasable.side_effect, self.origin.side_effect = REAL_RELEASABLE, REAL_ORIGIN

    def upload_lock(self, release_id, name, holder, body):
        """GitHub keeps asset names unique, so one of any number of requests creates the lock."""
        self.assertEqual((release_id, name, body), (42, gate.github.MAIN_BUILD_LOCK, f"{holder}\n".encode()))
        if self.lock:
            return None
        self.lock_id = getattr(self, "lock_id", 900) + 1
        self.lock = {"id": self.lock_id, "name": name, "label": holder, "state": "uploaded", "size": len(body),
                     "digest": "sha256:" + hashlib.sha256(body).hexdigest(), "created_at": "2026-12-01T00:00:00Z"}
        return self.lock

    def delete_asset(self, repository, asset):
        if self.lock and self.lock["id"] == asset["id"]:
            self.deleted.append(self.lock["label"])
            self.lock = None

    def hold(self, run_id, attempt=1):
        holder = f"{run_id}-{attempt}-build"
        self.lock = None
        self.upload_lock(42, gate.github.MAIN_BUILD_LOCK, holder, f"{holder}\n".encode())

    def runs(self, *runs):
        """Main push runs, as (id, sha, jobs) or (id, sha, jobs, run fields)."""
        self.recent_runs = []
        for run_id, sha, jobs, *fields in runs:
            run = push_run(run_id, sha, **(fields[0] if fields else {}))
            self.recent_runs.append(run)
            self.run_jobs[run_id, run["run_attempt"]] = ended(**jobs) if isinstance(jobs, dict) else jobs

    def step(self, sha, run_id, attempt=1):
        """What the waiting run decides now. A new process each time, so nothing is remembered from an earlier look."""
        return gate.Admission(sha, run_id, attempt).step()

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
        self.wait()
        self.assertEqual(self.sleep.call_args_list, [call(15), call(5)])

    def test_parent_upload_in_two_parts(self):
        hub = pair(HUB, PARENT)
        self.assets.side_effect = [OLD_PAIRS, OLD_PAIRS + hub[:1], OLD_PAIRS + hub]
        self.recent_runs = [{"head_sha": PARENT, "status": "in_progress"}]
        self.wait()
        self.assertEqual(self.sleep.call_args_list, [call(15), call(15)])
        run_queries = [p for p in self.api_paths if "ci.yml/runs" in p]
        self.assertTrue(run_queries)
        for query in run_queries:
            self.assertNotIn("status=", query)

    def test_non_queued_non_in_progress_status_still_waits(self):
        self.recent_runs = [{"head_sha": PARENT, "status": "waiting"}]
        self.assets.side_effect = [OLD_PAIRS, OLD_PAIRS + pair(HUB, PARENT)]
        self.wait()
        self.sleep.assert_called_once_with(15)

    def test_active_parent_omitted_from_branch_listing_recovered_by_head_sha(self):
        # Simulates run 50342560083: branch listing omits or lags behind the active parent run,
        # while the direct head_sha lookup still observes it in_progress.
        self.recent_runs = []
        self.sha_runs = {PARENT: [{"head_sha": PARENT, "status": "in_progress"}]}
        self.assets.side_effect = [OLD_PAIRS, OLD_PAIRS + pair(HUB, PARENT)]
        self.wait()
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
                self.published = others + old
                with self.assertRaisesRegex(SystemExit, f"orbit-bus at {HEAD}.*{words}"):
                    gate.wait_for_builds(CHAIN)

    def test_a_missing_dns_server_holds_no_deploy_back(self):
        self.published = pair(HUB, HEAD) + pair(AGENT, HEAD) + pair(BUS, HEAD)
        gate.wait_for_builds(CHAIN)
        self.sleep.assert_not_called()
        # It is still no coverage: an older push that changed orbit-dns must not end without a build because of it.
        with self.assertRaisesRegex(SystemExit, f"orbit-dns at {HEAD}.*no complete pair"):
            gate.wait_for_builds(CHAIN, gate.SUPPLEMENT_BINARIES)

    def test_new_build_and_unchanged_ancestor(self):
        self.published = pair(HUB, HEAD) + pair(AGENT, OLD)
        self.wait()
        self.plan.assert_called_once_with(OLD, 900)
        self.assertFalse([p for p in self.api_paths if "ci.yml/runs" in p])

    def test_failed_parent_and_unrelated_runs(self):
        self.published = OLD_PAIRS
        self.recent_runs = [
            {"head_sha": PARENT, "status": "completed", "conclusion": "failure"},
            {"head_sha": HEAD, "status": "in_progress"},
            {"head_sha": OLD, "status": "in_progress"},
            {"head_sha": "side", "status": "in_progress"},
        ]
        self.sha_runs = {PARENT: [{"head_sha": PARENT, "status": "completed", "conclusion": "failure"}]}
        with self.assertRaisesRegex(SystemExit, f"orbit-hub.*{PARENT}.*{OLD}"):
            self.wait()
        self.sleep.assert_not_called()

    def test_completion_between_api_calls(self):
        self.assets.side_effect = [OLD_PAIRS, OLD_PAIRS + pair(HUB, PARENT)]
        self.wait()
        self.sleep.assert_not_called()

    def test_first_publication(self):
        self.release_responses = [subprocess.CalledProcessError(1, "gh", stderr="(HTTP 404)"), {"id": 42}]
        self.recent_runs = [{"head_sha": PARENT, "status": "queued"}]
        self.published = pair(HUB, PARENT) + pair(AGENT, PARENT)
        self.wait()
        self.sleep.assert_called_once_with(15)

    def test_timeout(self):
        def assets(_):
            self.advance(899)
            return OLD_PAIRS

        self.assets.side_effect = assets
        self.recent_runs = [{"head_sha": PARENT, "status": "in_progress"}]
        with self.assertRaisesRegex(SystemExit, "timed out.*orbit-hub"):
            self.wait()
        self.sleep.assert_called_once_with(1)

    def test_deadline_stops_ancestor_scan_and_bounds_subprocesses(self):
        self.published = pair(AGENT, HEAD)
        self.addCleanup(REAL_RELEASES.cache_clear)

        def evaluate(sha, deadline):
            self.advance(898)
            result = REAL_RELEASES(sha, deadline)
            self.advance(2)
            return result

        self.plan.side_effect = evaluate
        with fake_git({PARENT: planner([])}) as run:
            with self.assertRaisesRegex(SystemExit, "timed out.*orbit-hub"):
                self.wait()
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
                self.published = pair(HUB, HEAD) + agent
                with self.assertRaisesRegex(SystemExit, f"orbit-agent.*{PARENT}"):
                    self.wait()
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
        self.published = pair(HUB, HEAD) + pair(AGENT, OLD)
        self.recent_runs = [{"head_sha": PARENT, "status": "completed", "conclusion": "success"}]
        with self.assertRaisesRegex(
                SystemExit, "no compatible ancestor CI run active: "
                f"orbit-agent at {HEAD} \\(first parent {PARENT}, incompatible pair at {OLD}\\)$"):
            self.wait()
        self.sleep.assert_not_called()

    def test_fresh_agent_pair_restores_readiness_over_crashed_planner(self):
        # The new pair on main is the newest one, so the crashed planner of OLD is never run.
        self.stale_agent({PARENT: planner([HUB])})
        self.published = pair(HUB, HEAD) + pair(AGENT, OLD) + pair(AGENT, PARENT)
        self.wait()
        self.assertEqual(self.plan.call_args_list, [call(PARENT, 900)])

    def test_waits_for_fresh_agent_pair_after_crashed_planner(self):
        self.stale_agent({PARENT: planner([])})
        stale = pair(HUB, HEAD) + pair(AGENT, OLD) + pair(BUS, HEAD)
        self.assets.side_effect = [stale, stale + pair(AGENT, PARENT)]
        self.recent_runs = [{"head_sha": PARENT, "status": "in_progress"}]
        self.wait()
        self.sleep.assert_called_once_with(15)

    def test_revert_does_not_skip_newest_complete_pair(self):
        self.plan.side_effect = lambda sha, deadline: [AGENT] if sha == PARENT else []
        self.published = OLD_PAIRS + pair(AGENT, PARENT)
        with self.assertRaisesRegex(SystemExit, f"orbit-agent.*incompatible pair at {PARENT}"):
            self.wait()
        self.sleep.assert_not_called()

    def test_supplement_plan_recovers_stale_agent_after_earlier_failed_push(self):
        # Hub already matches HEAD, DNS and the bus match OLD with no changes, Agent at OLD is stale.
        dns_pair = servers(OLD)
        assets = pair(HUB, HEAD) + pair(AGENT, OLD) + dns_pair
        self.plan.side_effect = lambda sha, deadline: [AGENT] if sha == OLD else []
        with patch.object(gate, "all_releases", return_value=[]):
            rels, pkgs, gw, ag, dns, bus, agent_base = gate.supplement_plan(
                CHAIN, gate.missing_pairs(CHAIN, assets, 900, gate.SUPPLEMENT_BINARIES),
                [], {}, False, False, False, False,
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
                CHAIN, gate.missing_pairs(CHAIN, assets, 900, gate.SUPPLEMENT_BINARIES),
                [], {}, False, False, False, False,
            )
        self.assertEqual(rels, [AGENT, "orbit-dns", "orbit-bus"])
        self.assertEqual(pkgs, {AGENT: AGENT, "orbit-dns": "orbit-dns", "orbit-bus": "orbit-bus"})
        self.assertFalse(gw)
        self.assertTrue(ag)
        self.assertTrue(dns and bus)
        # No agent was ever verified: signing compares from as far back as the history goes.
        self.assertEqual(agent_base, OLD)

    def test_a_compressed_hub_counts_and_a_pair_never_mixes_archive_and_binary(self):
        name = f"orbit-hub-{HEAD}-linux-x86_64.tar.gz"
        archive = [{"name": name + ext, "state": "uploaded", "size": 42, "digest": f"sha256:{digest}",
                    "uploader": {"login": gate.PUBLISHER}} for ext, digest in (
                        ("", "a" * 64), (".sha256", hashlib.sha256(f"{'a' * 64}  {name}\n".encode()).hexdigest()))]
        agent = pair(AGENT, HEAD) + pair(BUS, HEAD)
        self.published = archive
        self.assertEqual(gate.missing_pairs(CHAIN, archive + agent, 900), {})
        self.assertEqual(gate.missing_pairs(CHAIN, archive[:1] + pair(HUB, HEAD)[1:] + agent, 900), {HUB: 3})

    def emit_plan(self, assets, env, chain=CHAIN):
        self.published = assets
        out, err = io.StringIO(), io.StringIO()
        with (patch.dict(gate.os.environ, env), contextlib.redirect_stdout(out),
              contextlib.redirect_stderr(err),
              patch.object(gate.publishing, "enabled", return_value=True),
              patch.object(subprocess, "check_output", return_value="\n".join(chain))):
            gate.emit_supplement_plan()
        return dict(line.split("=", 1) for line in out.getvalue().splitlines()), err.getvalue()

    def test_unreadable_assets_rebuild_every_binary(self):
        # Not only the fleet's: orbit-dns can be what a superseded push left.
        with patch.object(gate, "published_assets", side_effect=OSError("synthetic")):
            outputs, _ = self.emit_plan([], {"GITHUB_SHA": HEAD})
        self.assertEqual(json.loads(outputs["releases"]), [HUB, AGENT, "orbit-dns", BUS])
        self.assertEqual({outputs[f"{name}_changed"] for name in ("hub", "agent", "dns", "bus")}, {"true"})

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

        self.hold(1)
        self.runs((3, c, WAITING), (2, b, WAITING), (1, a, BUILDING))
        self.assertEqual(self.step(b, 2), ("wait", "run 3 at c is newer and builds first"))
        self.assertEqual(self.step(c, 3), ("wait", "run 1 at a builds"))
        # A publication that runs is waited for, never cancelled, and it counts only once Linux deploy ready passed.
        for jobs in (PUBLISHED | dict(publish=None, ready=None), PUBLISHED | dict(ready=None)):
            self.runs((3, c, WAITING), (2, b, WAITING), (1, a, jobs))
            self.assertEqual(self.step(c, 3), ("wait", "run 1 at a builds"))
        self.runs((3, c, WAITING), (2, b, WAITING), (1, a, PUBLISHED))
        self.assertEqual(self.step(b, 2)[0], "wait")
        self.assertEqual(self.step(c, 3), ("admitted", ""))
        self.assertEqual(self.lock["label"], "3-1-build")
        outputs, _ = self.emit_plan(assets + pair(HUB, a), docs_only, chain=self.main)
        self.assertEqual(json.loads(outputs["releases"]), ["orbit-bus"])
        self.assertEqual(json.loads(outputs["release_packages"]), {"orbit-bus": "orbit-bus"})
        self.assertEqual([outputs[f"{name}_changed"] for name in ("hub", "agent", "dns", "bus")],
                         ["false", "false", "false", "true"])
        # B stays until C's build is verified, and then ends without one.
        self.runs((3, c, BUILDING), (2, b, WAITING), (1, a, PUBLISHED))
        self.assertEqual(self.step(b, 2)[0], "wait")
        self.runs((3, c, PUBLISHED), (2, b, WAITING), (1, a, PUBLISHED))
        self.assertEqual(self.step(b, 2), ("superseded", c))
        # Nothing is left: the next docs push builds nothing.
        self.main = ["d", *self.main]
        changed["d"] = []
        self.runs((4, "d", WAITING), (3, c, PUBLISHED), (2, b, NOT_BUILT), (1, a, PUBLISHED))
        self.assertEqual(self.step("d", 4), ("admitted", ""))
        outputs, _ = self.emit_plan(assets + pair(HUB, a) + pair("orbit-bus", c), docs_only | {"GITHUB_SHA": "d"},
                                    chain=self.main)
        self.assertEqual(json.loads(outputs["releases"]), [])

    def simulate(self, order, *, rounds=16, events=None, outage=(), busy=3, lost=()):
        """Every waiting run takes its step() in `order`, round after round, on one shared GitHub. A's build ends in
        round `busy`, and any other takes two rounds. `events` change the runs at the start of a round. In a round of
        `outage` GitHub answers nothing. The answer to the first claim of each run in `lost` never arrives, although
        GitHub stored the lock. Returns the commits built and each run's end."""
        shas = {1: "a", 2: "b", 3: "c", 4: "d"}
        self.main = ["d", "c", "b", "a", OLD]
        self.hold(1)
        state, built, ends, until = {1: BUILDING} | {i: WAITING for i in order}, [], {}, {1: busy}
        lost, down = set(lost), subprocess.TimeoutExpired("gh", 60)

        def upload_lock(release_id, name, holder, body):
            lock = self.upload_lock(release_id, name, holder, body)
            run_id = int(holder.split("-")[0])
            if lock and run_id in lost:
                lost.discard(run_id)
                raise down
            return lock
        pushes = {i: gate.Admission(shas[i], i, 1) for i in order}
        for number in range(rounds):
            for run_id, jobs in ((events or {}).get(number) or {}).items():
                state[run_id] = jobs
            for run_id, end in list(until.items()):
                if number == end and state[run_id] is BUILDING:
                    state[run_id] = PUBLISHED
            for run_id in order:
                self.runs(*((i, shas[i], jobs) for i, jobs in state.items()))
                if state[run_id] not in (WAITING, PLANNED | dict(admission=None)):
                    continue
                try:
                    with contextlib.ExitStack() as github:
                        github.enter_context(patch.object(gate.github, "upload_lock", side_effect=upload_lock))
                        for name in ("api", "assets") if number in outage else ():
                            github.enter_context(patch.object(gate.github, name, side_effect=down))
                        decision, detail = pushes[run_id].step()
                except subprocess.TimeoutExpired:
                    continue  # As admit() does: it waits for the next look.
                self.assertNotIn(number, outage)
                if decision == "admitted":
                    self.assertNotIn(BUILDING, state.values(), "two builds at once")
                    state[run_id], until[run_id] = BUILDING, number + 2
                    built.append(shas[run_id])
                elif decision == "superseded":
                    state[run_id], ends[shas[run_id]] = NOT_BUILT, detail
        return built, ends

    def test_a_burst_builds_only_the_newest_whatever_order_the_jobs_run_in(self):
        from itertools import permutations
        for order in permutations((2, 3, 4)):
            with self.subTest(order=order):
                self.assertEqual(self.simulate(order), (["d"], {"b": "d", "c": "d"}))

    def test_no_outage_busy_build_or_lost_answer_changes_who_builds(self):
        """In every order, and wherever it hits: nobody builds while GitHub is silent or A is busy, and after that the
        newest push alone builds, once. A newest one that is cancelled meanwhile leaves it to the next."""
        from itertools import permutations
        cancelled = CHECKED | dict(admission="cancelled")
        for order in permutations((2, 3, 4)):
            for label, options, built in [
                ("outage while A builds", dict(outage=range(1, 6)), ["d"]),
                ("outage beyond the end of A", dict(outage=range(2, 12)), ["d"]),
                ("outage when the turn is free", dict(outage=range(3, 8)), ["d"]),
                ("A is busy for long", dict(busy=20), ["d"]),
                ("A is busy through an outage", dict(busy=20, outage=range(5, 18)), ["d"]),
                ("cancelled in the outage", dict(outage=range(1, 9), events={4: {4: cancelled}}), ["c"]),
                ("every first claim lost", dict(lost=(2, 3, 4)), ["d"]),
                ("a lost claim, then an outage", dict(lost=(2, 3, 4), outage=range(4, 9)), ["d"]),
            ]:
                with self.subTest(label, order=order):
                    found, ends = self.simulate(order, rounds=32, **options)
                    self.assertEqual(found, built)
                    self.assertEqual(set(ends.values()), {built[-1]})
        # C and D pass their checks only after B, still the newest eligible push, sent a claim that got lost.
        unchecked = PLANNED | dict(admission=None)
        for order in permutations((2, 3, 4)):
            with self.subTest("lost, then overtaken", order=order):
                found, _ = self.simulate(order, rounds=32, lost=(2,), events={
                    0: {3: unchecked, 4: unchecked}, 4: {3: WAITING, 4: WAITING}})
                self.assertEqual(found, ["d"])

    def test_a_cancelled_newer_push_leaves_the_build_to_the_one_before_it(self):
        """A publishes, B, C and D passed their checks and wait, and B has seen them. A run that is then cancelled, or
        whose build fails, hands its turn to the next newest. No further push is needed, and each builds once."""
        from itertools import permutations
        cancelled = CHECKED | dict(admission="cancelled")
        broken = CHECKED | dict(admission="success", linux="failure", publish="skipped", ready="failure")
        for order in permutations((2, 3, 4)):
            for label, events, built in [
                ("before admission", {1: {3: cancelled, 4: cancelled}}, ["b"]),
                ("only the newest", {1: {4: cancelled}}, ["c"]),
                ("the one in between", {1: {3: cancelled}}, ["d"]),
                ("during its build", {5: {4: broken}}, ["d", "c"]),
                ("its checks fail after all", {1: {3: cancelled, 4: PLANNED | dict(verdict="failure")}}, ["b"]),
            ]:
                with self.subTest(label, order=order):
                    found, ends = self.simulate(order, events=events)
                    self.assertEqual(found, built)
                    self.assertTrue(set(ends.values()) <= {built[-1]}, ends)

    def test_two_pushes_that_see_a_free_turn_never_both_build(self):
        """The lock decides, and whoever takes it looks again: what changed between the two looks still counts."""
        self.main = ["c", "b", OLD]
        unchecked = PLANNED | dict(admission=None)
        self.runs((2, "b", unchecked), (3, "c", unchecked))
        b, c = gate.Admission("b", 2, 1), gate.Admission("c", 3, 1)
        self.assertEqual((b.look(), c.look()), (("free", ""), ("free", "")))
        self.assertTrue(b.claim())
        self.assertFalse(c.claim())
        self.assertEqual(c.step(), ("wait", "run 2 at b builds"))
        # C passes its checks right after B took the lock: B gives it back, and C builds.
        self.runs((2, "b", unchecked), (3, "c", WAITING))
        self.assertEqual(b.step(), ("wait", "run 3 at c is newer and builds first"))
        self.assertEqual(self.deleted, ["2-1-build"])
        self.assertEqual(c.step(), ("admitted", ""))
        # The same when it happens between B's own two looks.
        self.lock = None
        self.runs((2, "b", WAITING), (3, "c", unchecked))
        late = gate.Admission("b", 2, 1)
        claim = late.claim

        def claimed():
            self.runs((2, "b", WAITING), (3, "c", WAITING))
            return claim()
        with patch.object(late, "claim", side_effect=claimed):
            self.assertEqual(late.step(), ("wait", "run 3 at c is newer and builds first"))
        self.assertIsNone(self.lock)

    def test_a_push_that_lost_the_lock_never_builds_without_it(self):
        """Another push took it first, and gives it back a moment later. The loser still has to take it itself."""
        self.main = ["b", OLD]
        self.runs((2, "b", WAITING))
        push = gate.Admission("b", 2, 1)
        with patch.object(gate.github, "upload_lock", return_value=None):
            self.assertEqual(push.step(), ("wait", "another push took the main build lock first"))
        self.assertIsNone(self.lock)
        self.assertEqual(push.step(), ("admitted", ""))
        self.assertEqual(self.lock["label"], "2-1-build")

    def test_the_lock_outlives_nobody_and_yields_to_nobody_alive(self):
        self.main = ["b", "a", OLD]
        over = {"status": "completed"}
        for label, jobs, fields, removed in [
            ("building", BUILDING, {}, False),
            ("just admitted", CHECKED | dict(admission="success"), {}, False),
            ("deciding", WAITING, {}, False),
            ("not verified yet", PUBLISHED | dict(ready=None), {}, False),
            ("verified", PUBLISHED, {}, True),
            ("nothing to build", NOT_BUILT | dict(ready=None), {}, True),
            ("red", PUBLISHED | dict(ready="failure"), {}, True),
            ("its checks failed, its build still runs", BUILDING | dict(verdict="failure"), {}, False),
            ("one build failed, another still runs", BUILDING | dict(darwin="failure"), {}, False),
            ("publication failed, not concluded", PUBLISHED | dict(publish="failure", ready=None), {}, False),
            ("cancelled", CHECKED | dict(admission="cancelled"), over, True),
            ("a later attempt", BUILDING, {"run_attempt": 2}, None),
        ]:
            with self.subTest(label):
                self.deleted.clear()
                self.hold(1)
                self.runs((2, "b", WAITING), (1, "a", jobs, fields))
                decision, _ = self.step("b", 2)
                self.assertEqual(self.deleted, [] if removed is False else ["1-1-build"])
                # The second attempt builds without the lock of the first. It is found by its jobs.
                self.assertEqual(decision, "admitted" if removed else "wait")
        # A run that somebody deleted holds nothing. Right after its lock, not finding it is only a late answer.
        created = gate.github.asset_created_at({"created_at": "2026-12-01T00:00:00Z"})
        for age, decision in ((60, None), (3600, ("admitted", ""))):
            self.hold(77)
            self.runs((2, "b", WAITING))
            with patch.object(gate.time, "time", return_value=created + age):
                if decision:
                    self.assertEqual(self.step("b", 2), decision)
                else:
                    with self.assertRaises(subprocess.CalledProcessError):
                        self.step("b", 2)
                    self.assertEqual(self.lock["label"], "77-1-build")
        # An answer from before the holder's attempt says nothing about it.
        self.hold(1, attempt=2)
        self.runs((1, "a", WAITING), (2, "b", WAITING))
        with self.assertRaises(gate.github.Malformed):
            self.step("b", 2)
        self.assertEqual(self.lock["label"], "1-2-build")
        # A lock that names nobody is an upload that goes on, or one that broke off long ago.
        for change, age, decision in [({"state": "starter"}, 60, "wait"), ({"state": "starter"}, 3600, "admitted"),
                                      ({"label": "x"}, 60, "wait"), ({"digest": None}, 60, "wait"),
                                      ({"state": "starter", "created_at": None}, 3600, "wait")]:
            with self.subTest(change=change, age=age):
                self.hold(1)
                self.lock |= change
                created = gate.github.asset_created_at({"created_at": "2026-12-01T00:00:00Z"})
                with patch.object(gate.time, "time", return_value=created + age):
                    self.assertEqual(self.step("b", 2)[0], decision)
        # The answer to the claim got lost, and the lock is this push's own.
        self.hold(2)
        self.assertEqual(self.step("b", 2), ("admitted", ""))
        self.assertEqual(self.lock["label"], "2-1-build")

    def test_a_stale_event_never_displaces_the_newest_push(self):
        """B's run starts only after C's: GitHub promises no order."""
        self.main = ["c", "b", "a", OLD]
        for newest, decision in ((WAITING, "wait"), (BUILDING, "wait"), (PUBLISHED, "superseded"), (NOT_BUILT, "superseded")):
            with self.subTest(newest=newest):
                self.runs((9, "b", WAITING), (3, "c", newest))
                self.assertEqual(self.step("b", 9)[0], decision)
                self.assertIsNone(self.lock)
        # Beside C it changes nothing for C, whatever B does.
        for late in (PLANNED | dict(plan=None), PLANNED | dict(admission=None), WAITING):
            self.lock = None
            self.runs((9, "b", late), (3, "c", WAITING))
            self.assertEqual(self.step("c", 3), ("admitted", ""))
        # C builds beside its checks. Until they pass it covers nobody, and B still does not build next to it.
        self.hold(3)
        self.runs((9, "b", WAITING), (3, "c", BUILDING | dict(verdict=None)))
        self.assertEqual(self.step("b", 9), ("wait", "run 3 at c builds"))
        self.lock = None
        self.assertEqual(self.step("b", 9), ("wait", "run 3 at c builds"))
        # Only main's real tip counts. A run that is not on main covers nobody.
        self.main = ["b", "a", OLD]
        self.runs((9, "b", WAITING), (12, "side", PUBLISHED))
        self.assertEqual(self.step("b", 9), ("admitted", ""))

    def test_nobody_goes_first_before_the_real_order_is_known(self):
        """C's run is listed, and GitHub still shows B as the tip of main. B waits until it sees where C is."""
        self.main = ["b", "a", OLD]
        self.runs((2, "b", WAITING), (3, "c", WAITING), (1, "a", PUBLISHED))
        self.assertEqual(self.step("b", 2), ("wait", "run 3 at c has no known place on main"))
        self.assertIsNone(self.lock)
        self.main = ["c", "b", "a", OLD]
        self.assertEqual(self.step("b", 2), ("wait", "run 3 at c is newer and builds first"))
        self.assertEqual(self.step("c", 3), ("admitted", ""))
        # An older push that the first page of main does not reach is no reason to wait. It waits for this one.
        self.lock = None
        self.ancestry = ["c", *(f"m{i}" for i in range(9)), "far", OLD]
        self.main, self.page = self.ancestry, 4
        self.runs((3, "c", WAITING), (4, "far", WAITING))
        push = gate.Admission("c", 3, 1)
        self.assertEqual(push.step(), ("admitted", ""))
        self.assertEqual(sum(path.startswith("compare/far...c") for path in self.api_paths), 1)
        self.lock = None
        self.assertEqual(self.step("far", 4), ("wait", "run 3 at c is newer and builds first"))

    def test_a_lock_whose_answer_got_lost_stalls_nobody(self):
        """GitHub stores B's lock, and the connection drops. C passes its checks before B looks again. B finds its
        own lock first, gives it back and stays, and C builds once."""
        self.main = ["c", "b", "a", OLD]
        unchecked = PLANNED | dict(admission=None)
        failures = [subprocess.TimeoutExpired("gh", 60), subprocess.CalledProcessError(1, "gh", stderr="HTTP 502"),
                    gate.github.Malformed("no valid ID")]
        for failure in failures:
            for listed_late in (0, 1, 3):
                with self.subTest(failure=type(failure).__name__, listed_late=listed_late):
                    self.lock = None
                    self.deleted.clear()
                    self.runs((2, "b", WAITING), (3, "c", unchecked), (1, "a", PUBLISHED))
                    b, c = gate.Admission("b", 2, 1), gate.Admission("c", 3, 1)

                    def lost(*request):
                        self.upload_lock(*request)
                        raise failure
                    with patch.object(gate.github, "upload_lock", side_effect=lost):
                        with self.assertRaises(type(failure)):
                            b.step()
                    self.assertEqual(self.lock["label"], "2-1-build")
                    self.runs((2, "b", WAITING), (3, "c", WAITING), (1, "a", PUBLISHED))
                    # The outage goes on for B, and then GitHub lists the lock late.
                    down = subprocess.TimeoutExpired("gh", 60)
                    with (patch.object(gate.github, "api", side_effect=down),
                          patch.object(gate.github, "assets", side_effect=down)):
                        with self.assertRaises(subprocess.TimeoutExpired):
                            b.step()
                    for _ in range(listed_late):
                        with patch.object(gate.github, "assets", side_effect=lambda _: list(self.published)):
                            self.assertEqual(b.step()[0], "wait")
                        self.assertEqual(c.step(), ("wait", "run 2 at b builds"))
                    self.assertEqual(b.step(), ("wait", "run 3 at c is newer and builds first"))
                    self.assertEqual(self.deleted, ["2-1-build"])
                    self.assertEqual(c.step(), ("admitted", ""))
                    self.assertEqual(self.lock["label"], "3-1-build")
                    # B is still there until C is verified, and builds when C fails instead.
                    self.runs((2, "b", WAITING), (3, "c", BUILDING), (1, "a", PUBLISHED))
                    self.assertEqual(b.step()[0], "wait")
                    self.runs((2, "b", WAITING), (3, "c", PUBLISHED), (1, "a", PUBLISHED))
                    self.assertEqual(self.step("b", 2), ("superseded", "c"))
                    self.runs((2, "b", WAITING), (3, "c", BUILDING | dict(linux="failure", ready="failure")))
                    self.assertEqual(b.step(), ("admitted", ""))
        # The answer to giving it back got lost: it is asked again, and C still builds.
        self.hold(2)
        self.deleted.clear()
        b, c = gate.Admission("b", 2, 1), gate.Admission("c", 3, 1)
        self.runs((2, "b", WAITING), (3, "c", WAITING))
        b.lock = self.lock
        with patch.object(gate.github, "delete_asset", side_effect=subprocess.TimeoutExpired("gh", 30)):
            with self.assertRaises(subprocess.TimeoutExpired):
                b.step()
        self.assertEqual(b.step()[0], "wait")
        self.assertEqual(c.step(), ("admitted", ""))
        # Its upload broke off half way: B clears it away, and nobody has to wait until it counts as abandoned.
        self.lock = None
        b, c = gate.Admission("b", 2, 1), gate.Admission("c", 3, 1)
        self.runs((2, "b", WAITING), (3, "c", unchecked))

        def half(*request):
            self.upload_lock(*request)
            self.lock |= {"state": "starter", "digest": None}
            raise failures[0]
        with patch.object(gate.github, "upload_lock", side_effect=half):
            with self.assertRaises(subprocess.TimeoutExpired):
                b.step()
        self.runs((2, "b", WAITING), (3, "c", WAITING))
        self.assertEqual(b.step()[0], "wait")
        self.assertIsNone(self.lock)
        self.assertEqual(c.step(), ("admitted", ""))
        # Without an answer, and somebody else's lock is there: nothing of B's to give back.
        self.lock = None
        b = gate.Admission("b", 2, 1)
        with patch.object(gate.github, "upload_lock", side_effect=failures[0]):
            self.runs((2, "b", WAITING))
            with self.assertRaises(subprocess.TimeoutExpired):
                b.step()
        self.hold(3)
        self.deleted.clear()
        self.runs((2, "b", WAITING), (3, "c", BUILDING))
        self.assertEqual(b.step()[0], "wait")
        self.assertEqual((b.unsure, self.deleted), (False, []))

    def test_main_is_followed_by_first_parents_across_pages(self):
        self.main = [f"m{i}" for i in range(9)] + CHAIN
        self.page = 4
        self.assertEqual(gate.main_history(PARENT), ([*self.main[:9], HEAD], [PARENT, OLD]))
        self.assertEqual(gate.main_history("m0")[0], [])
        with self.assertRaisesRegex(gate.NotOnMain, "is not on main"):
            gate.main_history("side-m0")
        self.runs((1, "gone", WAITING))
        with self.assertRaisesRegex(SystemExit, "gone is not on main; it is never built"):
            self.admit("gone", 1)
        self.assertIsNone(self.lock)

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
            ("published, but not ready", PUBLISHED | dict(ready="failure"), over),
            ("cancelled run", CHECKED | dict(admission="cancelled"), over),
            ("over without an answer", CHECKED, over),
        ]:
            with self.subTest(label):
                self.lock = None
                self.runs((2, "b", WAITING), (3, "c", jobs, *fields))
                runs_on = not fields and jobs.get("admission") == "success" and jobs.get("linux") != "skipped"
                self.assertEqual(self.step("b", 2), ("wait", "run 3 at c builds") if runs_on else ("admitted", ""))
                self.lock = None
                self.runs((2, "b", WAITING), (3, "c", jobs | dict(ready="failure")))
                self.assertEqual(self.step("b", 2), ("admitted", ""))
        # While C's checks still run, B is the newest eligible push, and C does not build in its place.
        self.lock = None
        self.runs((2, "b", WAITING), (3, "c", PLANNED | dict(admission=None)))
        self.assertEqual(self.step("c", 3), ("wait", "run 2 at b already passed its checks"))
        self.assertIsNone(self.lock)
        self.assertEqual(self.step("b", 2), ("admitted", ""))

    def test_a_push_whose_own_checks_failed_is_refused(self):
        self.main = ["b", "a", OLD]
        for verdict in ("failure", "cancelled", "skipped"):
            self.runs((2, "b", PLANNED | dict(verdict=verdict, admission=None)), (1, "a", PUBLISHED))
            self.assertEqual(self.step("b", 2), ("refused", "its checks failed"))
            self.assertIsNone(self.lock)
        # A build starts beside the checks, as long as they have not failed.
        self.runs((2, "b", PLANNED | dict(verdict=None, admission=None)), (1, "a", PUBLISHED))
        self.assertEqual(self.step("b", 2), ("admitted", ""))

    def test_a_push_during_the_build_waits_and_builds_next(self):
        self.main = ["c", "b", "a", OLD]
        self.hold(2)
        self.runs((1, "a", PUBLISHED), (2, "b", BUILDING), (3, "c", WAITING))
        self.assertEqual(self.step("c", 3), ("wait", "run 2 at b builds"))
        self.runs((1, "a", PUBLISHED), (2, "b", PUBLISHED), (3, "c", WAITING))
        self.assertEqual(self.step("c", 3), ("admitted", ""))

    def test_the_wait_ends_with_the_build_before_it(self):
        self.main = ["b", "a", OLD]
        stages = [BUILDING, PUBLISHED | dict(ready=None), PUBLISHED]
        self.hold(1)
        self.runs((1, "a", lambda: ended(**stages[min(self.sleep.call_count, 2)])), (2, "b", WAITING))
        decision, log = self.admit("b", 2)
        self.assertEqual(decision, ("admitted", ""))
        self.assertEqual(self.sleep.call_args_list, [call(gate.ADMISSION_POLL_SECONDS)] * 2)
        self.assertIn("Waiting to build: run 1 at a", log)

    def test_a_waiting_push_ends_once_a_newer_one_is_verified(self):
        self.main = lambda: ["b", "a", OLD] if self.sleep.call_count < 2 else ["c", "b", "a", OLD]
        self.hold(1)
        self.runs((1, "a", BUILDING), (2, "b", WAITING),
                  (3, "c", lambda: ended(**(WAITING if self.sleep.call_count < 4 else PUBLISHED))))
        decision, log = self.admit("b", 2)
        self.assertEqual(decision, ("superseded", "c"))
        self.assertEqual(self.sleep.call_count, 4)
        self.assertIn("superseded by c, whose verified build covers b", log)

    def test_a_build_that_never_ends_is_never_permission(self):
        """A runner that is offline keeps A queued. B fails in the end, says why, and holds nothing."""
        self.main = ["b", "a", OLD]
        self.hold(1)
        self.runs((1, "a", BUILDING | dict(linux="success", darwin=None)), (2, "b", WAITING))
        with self.assertRaisesRegex(SystemExit, "b is not built: it still had to wait .*run 1 at a builds"):
            self.admit("b", 2)
        self.assertGreaterEqual(self.clock.return_value, gate.ADMISSION_WAIT_SECONDS)
        self.assertEqual(self.lock["label"], "1-1-build")
        # It is not lost either: the next push finds A gone, and builds both.
        self.main = ["c", "b", "a", OLD]
        self.runs((1, "a", CHECKED | dict(admission="success", darwin="cancelled"), {"status": "completed"}),
                  (2, "b", CHECKED | dict(admission="failure"), {"status": "completed"}), (3, "c", WAITING))
        self.assertEqual(self.step("c", 3), ("admitted", ""))

    def test_an_outage_is_never_permission(self):
        """B and C wait behind A when GitHub stops answering. However long that takes, neither builds. When it
        answers again they look at main as it is then: A still publishes, and after it only C builds."""
        failures = [("runs", "recent_runs", subprocess.CalledProcessError(1, "gh", stderr="gh: Forbidden (HTTP 403)")),
                    ("no list", "recent_runs", lambda: None),
                    ("history", "main", subprocess.CalledProcessError(1, "gh", stderr="gh: Bad Gateway (HTTP 502)")),
                    ("timeout", "main", subprocess.TimeoutExpired("gh", 60))]
        for label, name, failure in failures:
            with self.subTest(label):
                self.main = ["c", "b", "a", OLD]
                self.hold(1)
                self.deleted.clear()
                self.clock.return_value = 0
                a = lambda: ended(**(BUILDING if self.sleep.call_count < 70 else PUBLISHED))
                self.runs((1, "a", a), (2, "b", WAITING), (3, "c", WAITING))
                good, looks = getattr(self, name), []
                setattr(self, name, failure)
                self.sleep.reset_mock()

                def sleep(seconds):
                    self.advance(seconds)
                    self.assertEqual(self.lock["label"], "1-1-build")
                    looks.append(seconds)
                    if len(looks) == 60:
                        setattr(self, name, good)
                self.sleep.side_effect = sleep
                decision, log = self.admit("c", 3)
                self.assertEqual(decision, ("admitted", ""))
                self.assertGreaterEqual(len(looks), 70)
                self.assertIn("could not read the other main pushes", log)
                self.assertNotIn("Traceback", log)
                self.assertEqual(self.step("b", 2), ("wait", "run 3 at c is newer and builds first"))
                # An outage that lasts ends the push without a build.
                self.hold(1)
                self.clock.return_value = 0
                setattr(self, name, failure)
                self.sleep.side_effect = self.advance
                with self.assertRaisesRegex(SystemExit, "c is not built.*could not read"):
                    self.admit("c", 3)
                self.assertEqual(self.lock["label"], "1-1-build")
                setattr(self, name, good)

    def test_an_outage_after_the_lock_was_taken_keeps_everybody_out(self):
        """The second look fails. The push keeps the lock, and decides only once it has read everything."""
        self.main = ["b", "a", OLD]
        self.runs((2, "b", WAITING), (1, "a", PUBLISHED))
        push, reads = gate.Admission("b", 2, 1), []
        look = push.look

        def flaky(*, thorough=False):
            if thorough and not reads:
                reads.append(1)
                raise subprocess.TimeoutExpired("gh", 60)
            return look(thorough=thorough)
        with patch.object(push, "look", side_effect=flaky):
            with self.assertRaises(subprocess.TimeoutExpired):
                push.step()
            self.assertEqual(self.lock["label"], "2-1-build")
            self.main = ["c", *self.main]
            self.runs((3, "c", WAITING), (2, "b", WAITING))
            self.assertEqual(self.step("c", 3), ("wait", "run 2 at b builds"))
            self.assertEqual(push.step(), ("wait", "run 3 at c is newer and builds first"))
        self.assertEqual(self.step("c", 3), ("admitted", ""))

    def test_what_is_final_is_read_once_and_what_can_still_change_again(self):
        self.main = ["c", "b", "a", OLD]
        self.hold(1)
        self.runs((1, "a", BUILDING), (2, "b", CHECKED | dict(admission="failure", ready="failure")), (3, "c", WAITING),
                  (4, "old", PUBLISHED, {"status": "completed"}))
        waiting = gate.Admission("c", 3, 1)
        waiting.step()
        waiting.step()
        reads = lambda run: self.api_paths.count(f"actions/runs/{run}/attempts/1/jobs?per_page=100")
        self.assertEqual([reads(1), reads(4)], [2, 0])
        # C needs no build and is not ready yet. B must still see it become so.
        ready = [None, "success"]
        self.runs((2, "b", WAITING), (3, "c", lambda: ended(**NOT_BUILT | dict(ready=ready.pop(0)))), (1, "a", BUILDING))
        waiting = gate.Admission("b", 2, 1)
        self.assertEqual(waiting.step()[0], "wait")
        self.assertEqual(waiting.step(), ("superseded", "c"))

    def test_a_run_that_cannot_succeed_any_more_is_waited_for_until_its_last_job_ended(self):
        for jobs, over in [
            (dict(plan="failure"), None),
            (PLANNED | dict(verdict="failure"), None),
            (PLANNED | dict(verdict="cancelled", admission="success", linux=None), False),
            (BUILDING | dict(linux="failure"), False),
            (BUILDING | dict(linux="timed_out"), False),
            (BUILDING | dict(linux="skipped"), True),
            (BUILDING | dict(publish="failure"), False),
            # `publish` requires both agent builds to succeed or skip, so a failure in either blocks every binary.
            (BUILDING | dict(arm64="failure"), False),
            (BUILDING | dict(arm64="cancelled"), False),
            (BUILDING | dict(darwin="failure"), False),
            (BUILDING | dict(darwin="cancelled"), False),
            # Skipped agent-only builds are normal for a push that builds no Agent.
            (BUILDING | dict(arm64="skipped"), False),
            (BUILDING | dict(darwin="skipped"), False),
            # Admitted, and its builds are not listed yet.
            (CHECKED | dict(admission="success"), False),
            ({}, None),
        ]:
            for held in (True, False):
                with self.subTest(jobs=jobs, held=held):
                    self.lock = None
                    if held:
                        self.hold(15)
                    self.runs((15, PARENT, jobs), (16, HEAD, WAITING))
                    # Without the lock a run that has not been admitted is just one more that waits.
                    free = over or (over is None and not held)
                    self.assertEqual(self.step(HEAD, 16)[0], "admitted" if free else "wait")
                    # Linux deploy ready is the last job of the release, whatever became of the others.
                    self.runs((15, PARENT, jobs | dict(ready="failure")), (16, HEAD, WAITING))
                    self.assertEqual(self.step(HEAD, 16), ("admitted", ""))

    def test_an_active_run_the_branch_listing_left_out_is_found_by_its_commit(self):
        active = push_run(9, PARENT)
        self.runs((10, HEAD, WAITING))
        self.sha_runs = {PARENT: [active]}
        self.run_jobs[9, 1] = ended(**BUILDING)
        self.assertEqual(gate.Admission(HEAD, 10, 1).look(), ("free", ""))
        # No push builds on the listing alone.
        self.assertEqual(self.step(HEAD, 10), ("wait", f"run 9 at {PARENT} builds"))
        self.assertIsNone(self.lock)
        self.run_jobs[9, 1] = lambda: ended(**(PUBLISHED if self.sleep.call_count else BUILDING))
        decision, _ = self.admit(HEAD, 10)
        self.assertEqual((decision, self.sleep.call_count), (("admitted", ""), 1))
        # The same for a newer push, and a run in both answers is read once.
        self.lock = None
        self.main = ["newer", *CHAIN]
        self.sha_runs = {"newer": [push_run(11, "newer")], HEAD: list(self.recent_runs)}
        self.run_jobs[11, 1] = ended(**PUBLISHED)
        self.assertEqual(self.step(HEAD, 10), ("superseded", "newer"))

    def test_a_rerun_is_waited_for_until_it_is_over(self):
        # A partial rerun carries the first attempt's jobs over, and its publication refuses them.
        carried_over = PLANNED | dict(verdict=None, admission="success", linux="success", darwin="success")
        for jobs in (carried_over, BUILDING):
            with self.subTest(jobs=jobs):
                self.runs((18, PARENT, jobs, {"run_attempt": 2}), (19, HEAD, PLANNED | dict(admission=None)))
                self.assertEqual(self.step(HEAD, 19), ("wait", f"run 18 at {PARENT} builds"))
        self.runs((18, PARENT, carried_over | dict(verdict="success", publish="failure", ready="failure"), {"run_attempt": 2}), (19, HEAD, WAITING))
        self.assertEqual(self.step(HEAD, 19), ("admitted", ""))
        # A rerun of an old push finds the newer one that covers it.
        self.runs((18, PARENT, PLANNED | dict(admission=None), {"run_attempt": 2}), (19, HEAD, PUBLISHED, {"status": "completed"}))
        self.assertEqual(self.step(PARENT, 18, attempt=2), ("superseded", HEAD))

    def test_malformed_run_status_and_job_records_fail_closed(self):
        for status in ("queued", "in_progress", "waiting", "requested", "pending"):
            with self.subTest(active_status=status):
                self.assertTrue(gate.is_active_run({"status": status}))
        for bad_run in [None, "in_progress", 123, *({"id": 40, "run_attempt": 1, "head_sha": PARENT} | status for status in (
                {}, {"status": None}, {"status": ""}, {"status": 123}, {"status": "unknown"}, {"status": "completed"}))]:
            with self.subTest(bad_run=bad_run):
                self.assertFalse(gate.is_active_run(bad_run))
                self.lock = None
                self.runs((41, HEAD, WAITING))
                self.recent_runs.append(bad_run)
                self.sha_runs = {PARENT: [bad_run]}
                self.run_jobs[40, 1] = ended(**BUILDING)
                self.assertEqual(self.step(HEAD, 41), ("admitted", ""))
                self.published = OLD_PAIRS
                self.plan.side_effect = lambda sha, deadline: [HUB] if sha == OLD else []
                with self.assertRaisesRegex(SystemExit, "no compatible ancestor CI run active"):
                    self.wait()
        # Active, but without a usable ID there is nothing to follow. The lock still keeps its build apart.
        self.sha_runs = {}
        for ids in [{"id": None}, {"id": 0}, {"id": -1}, {"id": True}, {"id": "30"}, {"run_attempt": 0},
                    {"run_attempt": -1}, {"run_attempt": True}, {"run_attempt": "1"}, {"run_attempt": None}]:
            with self.subTest(ids=ids):
                self.lock = None
                self.runs((41, HEAD, WAITING))
                self.recent_runs.append(push_run(30, PARENT) | ids)
                self.assertEqual(self.step(HEAD, 41), ("admitted", ""))

    def test_an_unreadable_answer_decides_nothing(self):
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
                self.hold(41)
                # Unreadable once, then a build that is still going, then a newer push that is verified.
                self.runs((41, PARENT, lambda: ended(**BUILDING) if self.sleep.call_count else jobs), (42, HEAD, WAITING),
                          (43, "c", lambda: ended(**(PUBLISHED if self.sleep.call_count >= 2 else PLANNED))))
                decision, log = self.admit(HEAD, 42)
                self.assertEqual(decision, ("superseded", "c"))
                self.assertIn("could not read the other main pushes", log)
                self.assertEqual(self.sleep.call_count, 2)

    # ---- coverage: what an admitted push still has to build -------------------------------------------------------

    ENV = {"PLAN_RELEASES": "[]", "PLAN_RELEASE_PACKAGES": "{}", "GITHUB_SHA": HEAD}

    def test_a_red_publication_covers_nothing_it_uploaded(self):
        """A published its changed Hub, and then orbit-dns failed to upload, so Linux deploy ready is red and the Hub
        releases neither. The docs push after it builds both at its own commit."""
        self.real_releasable()
        self.main = chain = ["d", "c", "a", OLD]
        changed = {OLD: [HUB, "orbit-dns"]}
        self.plan.side_effect = lambda sha, deadline: [b for b in changed.get(sha, []) if b in gate.BINARIES]
        self.current_plan.side_effect = lambda sha, deadline: changed.get(sha, [])
        red = producer([HUB, "orbit-dns"], publish="failure", ready="failure")
        self.sha_runs = {OLD: [push_run(1, OLD, status="completed")], "a": [push_run(2, "a", status="completed")]}
        self.run_jobs = {(1, 1): producer(gate.SUPPLEMENT_BINARIES), (2, 1): red}
        assets = OLD_PAIRS + servers(OLD) + pair(HUB, "a") + pair("orbit-dns", "a")[:1]
        outputs, _ = self.emit_plan(assets, self.ENV | {"GITHUB_SHA": "c"}, chain=chain[1:])
        self.assertEqual(json.loads(outputs["releases"]), [HUB, "orbit-dns"])
        self.assertEqual((outputs["hub_changed"], outputs["dns_changed"], outputs["agent_changed"], outputs["bus_changed"]),
                         ("true", "true", "false", "false"))
        # C is verified: the next push builds neither again, and the Agent and orbit-bus of OLD were never rebuilt.
        self.sha_runs["c"] = [push_run(3, "c", status="completed")]
        self.run_jobs[3, 1] = producer([HUB, "orbit-dns"])
        assets += pair(HUB, "c") + pair("orbit-dns", "c")
        outputs, _ = self.emit_plan(assets, self.ENV | {"GITHUB_SHA": "d"}, chain=chain)
        self.assertEqual(json.loads(outputs["releases"]), [])
        # Published in full and still red, for whatever reason: the same.
        self.run_jobs[3, 1] = producer([HUB, "orbit-dns"], ready="failure")
        outputs, _ = self.emit_plan(assets, self.ENV | {"GITHUB_SHA": "d"}, chain=chain)
        self.assertEqual(json.loads(outputs["releases"]), [HUB, "orbit-dns"])

    def test_an_unreadable_baseline_owes_every_binary(self):
        """B changed only orbit-bus, or only orbit-dns, and gave way to docs-only C. C cannot read what is published."""
        forbidden = subprocess.CalledProcessError(1, "gh", stderr="gh: Forbidden (HTTP 403)")
        for server in ("orbit-bus", "orbit-dns"):
            for label in ("assets", "release", "runs", "slow"):
                with self.subTest(server=server, label=label):
                    self.current_plan.side_effect = lambda sha, deadline: [server] if sha == OLD else []
                    self.release_responses = [forbidden] if label == "release" else None
                    self.assets.side_effect = forbidden if label == "assets" else lambda _: list(self.published)
                    self.releasable.side_effect = {"runs": forbidden, "slow": SystemExit("timed out")}.get(
                        label, self.all_released)
                    outputs, log = self.emit_plan(OLD_PAIRS + servers(OLD), self.ENV)
                    self.assertEqual(json.loads(outputs["releases"]), list(gate.SUPPLEMENT_BINARIES))
                    self.assertEqual(json.loads(outputs["release_packages"]),
                                     {name: gate.plan.RELEASE_PACKAGES[name] for name in gate.SUPPLEMENT_BINARIES})
                    self.assertEqual({outputs[f"{name}_changed"] for name in ("hub", "agent", "dns", "bus")}, {"true"})
                    self.assertEqual((outputs["clean"], outputs["supplement_agent_base"]), ("true", OLD))
                    self.assertIn("building every binary", log)
        # One transient failure is only asked again.
        self.plan.side_effect = lambda sha, deadline: []
        self.current_plan.side_effect = lambda sha, deadline: ["orbit-dns"] if sha == OLD else []
        self.release_responses = [subprocess.TimeoutExpired("gh", 60), {"id": 42}]
        self.assets.side_effect = lambda _: list(self.published)
        self.releasable.side_effect = self.all_released
        outputs, _ = self.emit_plan(OLD_PAIRS + servers(OLD), self.ENV)
        self.assertEqual(json.loads(outputs["releases"]), ["orbit-dns"])
        self.release_responses = None
        # A planner that cannot answer selects the binary instead of dropping it.
        self.current_plan.side_effect = lambda sha, deadline: None
        outputs, _ = self.emit_plan(OLD_PAIRS + servers(OLD), self.ENV)
        self.assertEqual(json.loads(outputs["releases"]), ["orbit-dns"])
        self.plan.side_effect = lambda sha, deadline: list(gate.BINARIES)  # As releases() answers for a crash.
        outputs, _ = self.emit_plan(OLD_PAIRS + servers(OLD), self.ENV)
        self.assertEqual(json.loads(outputs["releases"]), list(gate.SUPPLEMENT_BINARIES))

    def test_readiness_covers_the_servers_too(self):
        """No push reports success while it leaves out an owed server."""
        for server in ("orbit-dns", "orbit-bus"):
            with self.subTest(server):
                self.current_plan.side_effect = lambda sha, deadline: [server] if sha == OLD else []
                self.plan.side_effect = lambda sha, deadline: [b for b in [server] if b in gate.BINARIES and sha == OLD]
                self.published = OLD_PAIRS + servers(OLD)
                with self.assertRaisesRegex(SystemExit, f"{server} at {HEAD}"):
                    gate.wait_for_builds(CHAIN, gate.SUPPLEMENT_BINARIES)
                self.published += pair(server, HEAD)
                gate.wait_for_builds(CHAIN, gate.SUPPLEMENT_BINARIES, own=[server])

    def test_a_deployment_needs_the_fleets_binaries_and_coverage_needs_all(self):
        env = {"GITHUB_SHA": HEAD, "GITHUB_RUN_ID": "5", "PUBLISHED": '["orbit-hub"]', "BUILT": '{"a":"b"}'}
        for arguments, binaries in (([], [HUB, AGENT, BUS]), (["--covered"], [HUB, AGENT, "orbit-dns", BUS])):
            with (self.subTest(arguments=arguments), patch.dict(gate.os.environ, env),
                  patch.object(gate.sys, "argv", ["main_deploy_ready.py", *arguments]),
                  patch.object(gate.publishing, "enabled", return_value=True),
                  patch.object(subprocess, "check_output", return_value="\n".join(CHAIN)),
                  patch.object(gate, "wait_for_builds") as wait):
                gate.main()
                wait.assert_called_once_with(CHAIN, tuple(binaries), own_run=5, own=[HUB], built={"a": "b"})

    def test_readiness_takes_this_runs_own_publication_and_nobody_elses_word(self):
        self.real_releasable()
        self.sha_runs = {OLD: [push_run(1, OLD, status="completed")], HEAD: [push_run(5, HEAD)]}
        self.run_jobs = {(1, 1): producer(gate.SUPPLEMENT_BINARIES), (5, 1): producer([HUB], ready=None)}
        self.published = OLD_PAIRS + servers(OLD) + pair(HUB, HEAD)
        gate.wait_for_builds(CHAIN, gate.SUPPLEMENT_BINARIES, own_run=5, own=[HUB])
        # Its publish job hands over the same without another request to GitHub.
        built = publication(HEAD, [HUB])
        self.notices = {row["id"]: [] for row in self.run_jobs[5, 1]}
        with self.assertRaisesRegex(SystemExit, "orbit-hub"):
            gate.wait_for_builds(CHAIN, gate.SUPPLEMENT_BINARIES, own_run=5, own=[HUB])
        gate.wait_for_builds(CHAIN, gate.SUPPLEMENT_BINARIES, own_run=5, own=[HUB], built=built)
        for lie in ({}, dict([*built.items()][:1]), built | {next(iter(built)): "sha256:" + "e" * 64}):
            with self.assertRaisesRegex(SystemExit, "orbit-hub"):
                gate.wait_for_builds(CHAIN, gate.SUPPLEMENT_BINARIES, own_run=5, own=[HUB], built=lie)
        self.sleep.assert_not_called()
        self.notices = {}
        with self.assertRaisesRegex(SystemExit, "orbit-hub"):
            gate.wait_for_builds(CHAIN, gate.SUPPLEMENT_BINARIES, own_run=5, own=[])
        # GitHub shows the digest of a fresh upload a moment late.
        late = [row | {"digest": None} for row in pair(HUB, HEAD)]
        self.assets.side_effect = [OLD_PAIRS + servers(OLD) + late, self.published]
        gate.wait_for_builds(CHAIN, gate.SUPPLEMENT_BINARIES, own_run=5, own=[HUB])
        self.sleep.assert_called_once_with(15)

    def foreign(self, binary, sha, platforms=None):
        """A whole pair of the right name and account, with digests that fit each other. No build ever made it."""
        rows = pair(binary, sha, platforms)
        for asset, checksum in zip(rows[::2], rows[1::2]):
            digest = hashlib.sha256(f"foreign {asset['name']}".encode()).hexdigest()
            asset["digest"] = f"sha256:{digest}"
            checksum["digest"] = f"sha256:{hashlib.sha256(f'{digest}  {asset["name"]}{chr(10)}'.encode()).hexdigest()}"
        return rows

    def test_an_unaccounted_pair_never_becomes_ready_wherever_it_sits(self):
        """At the commit that asks, whether it published, changed something, reverted or is docs only, and in front of
        a verified pair. Each time the push builds, no readiness check accepts the file, and the next commit heals."""
        self.real_releasable()
        for binary in gate.SUPPLEMENT_BINARIES:
            halves = [None] if binary != AGENT else [None, ("linux-x86_64",), ("linux-aarch64",)]
            for where, platforms, changed in product((HEAD, PARENT), halves, ([], [OLD])):
                with self.subTest(binary=binary, where=where, platforms=platforms, changed=changed):
                    self.sleep.reset_mock()
                    self.current_plan.side_effect = lambda sha, deadline: [binary] if sha in changed else []
                    self.plan.side_effect = lambda sha, deadline: [b for b in [binary] if b in gate.BINARIES and sha in changed]
                    self.sha_runs = {OLD: [push_run(1, OLD, status="completed")], PARENT: [push_run(3, PARENT, status="completed")],
                                     HEAD: [push_run(5, HEAD)]}
                    # The run at each commit is whole and green, and built other bytes, or something else.
                    self.run_jobs = {(1, 1): producer(gate.SUPPLEMENT_BINARIES), (3, 1): producer([binary]),
                                     (5, 1): producer([binary], ready=None)}
                    self.published = OLD_PAIRS + servers(OLD) + self.foreign(binary, where, platforms)
                    outputs, _ = self.emit_plan(self.published, self.ENV | {"GITHUB_RUN_ID": "5"})
                    self.assertEqual(json.loads(outputs["releases"]), [binary])
                    if where == HEAD:
                        # publish() keeps the file that is there. What this run built is then not on the release.
                        for own, built in (([binary], publication(HEAD, [binary])), ([binary], {}), ([], {})):
                            if platforms and own:
                                continue  # It would have added the missing half, and GitHub shows it later.
                            with self.assertRaisesRegex(SystemExit, f"{binary} at {HEAD}"):
                                gate.wait_for_builds(CHAIN, gate.SUPPLEMENT_BINARIES, own_run=5, own=own, built=built)
                        self.sleep.assert_not_called()
                        self.published += [row for row in pair(binary, HEAD) if platforms and platforms[0] not in row["name"]]
                        with self.assertRaisesRegex(SystemExit, f"{binary} at {HEAD}"):
                            gate.wait_for_builds(CHAIN, gate.SUPPLEMENT_BINARIES, own_run=5, own=[binary], built=publication(HEAD, [binary]))
                        # The next push builds at its own commit and is ready.
                        chain = ["next", *CHAIN]
                        self.sha_runs["next"] = [push_run(6, "next")]
                        self.run_jobs[5, 1] = producer([binary], ready="failure")
                        self.run_jobs[6, 1] = producer([binary], ready=None)
                        outputs, _ = self.emit_plan(self.published, self.ENV | {"GITHUB_SHA": "next", "GITHUB_RUN_ID": "6"}, chain=chain)
                        self.assertEqual(json.loads(outputs["releases"]), [binary])
                        self.published += pair(binary, "next")
                        gate.wait_for_builds(chain, gate.SUPPLEMENT_BINARIES, own_run=6, own=[binary], built=publication("next", [binary]))
                    else:
                        with self.assertRaisesRegex(SystemExit, f"{binary} at {HEAD}"):
                            gate.wait_for_builds(CHAIN, gate.SUPPLEMENT_BINARIES, own_run=5)
                        self.published += pair(binary, HEAD)
                        gate.wait_for_builds(CHAIN, gate.SUPPLEMENT_BINARIES, own_run=5, own=[binary], built=publication(HEAD, [binary]))

    def test_a_duplicate_goes_through_the_real_publisher_without_laundering_what_it_finds(self):
        """Run 2 of a commit finds a Hub that no build accounts for. It builds, publish() keeps the file as it keeps
        every published one, and Linux deploy ready is red. With run 1's own bytes there it builds nothing."""
        from test_github import TwoReleases
        sha, repo = "5" * 40, "hardimpactdev/orbit"
        chain, name = [sha, OLD], f"orbit-hub-{sha}-linux-x86_64.tar.gz"
        self.real_releasable()
        self.plan.side_effect = lambda commit, deadline: []
        self.current_plan.side_effect = lambda commit, deadline: []
        env = self.ENV | {"PLAN_RELEASES": '["orbit-hub"]', "PLAN_HUB_CHANGED": "true", "GITHUB_SHA": sha,
                          "GITHUB_RUN_ID": "2", "GITHUB_RUN_ATTEMPT": "1"}
        others = [row for row in OLD_PAIRS + servers(OLD) if not row["name"].startswith(HUB)]

        def publish(fake, data):
            """The real publish(): returns (what it says it built, its notice)."""
            out = io.StringIO()
            with tempfile.TemporaryDirectory() as folder:
                files, output = Path(folder) / "assets", Path(folder) / "output"
                files.mkdir()
                (files / name).write_bytes(data)
                (files / f"{name}.sha256").write_text(f"{hashlib.sha256(data).hexdigest()}  {name}\n")
                real = subprocess.run
                with (patch.dict(gate.os.environ, {"GITHUB_OUTPUT": str(output)}), patch.object(gate.github, "gh", fake.gh),
                      patch.object(gate.github, "api", REAL_API), patch.object(gate.github, "assets", REAL_ASSETS),
                      patch.object(gate.github, "delete_asset", REAL_DELETE),
                      patch.object(gate.github, "rolling_release", return_value=fake.release("builds-main")["id"]), contextlib.redirect_stdout(out),
                      patch.object(subprocess, "run", side_effect=lambda *a, **k: real(*a, **k | {"stdout": subprocess.DEVNULL}))):
                    gate.github.publish(files, sha, [HUB])
                built = json.loads(output.read_text().removeprefix("built="))
            [line] = [line for line in out.getvalue().splitlines() if line.startswith("::notice")]
            title, message = line.removeprefix("::notice title=").split("::", 1)
            return built, [{"title": title, "message": message}]

        def listed(fake):
            return others + [row | {"size": len(row["data"]), "uploader": {"login": gate.PUBLISHER}} for row in fake.snapshot("builds-main")]
        self.sha_runs = {OLD: [push_run(9, OLD, status="completed")], sha: [push_run(1, sha, status="completed"), push_run(2, sha)]}
        for label, first in (("unaccounted", None), ("run 1 built it", b"run 1")):
            with self.subTest(label):
                fake = TwoReleases(repo)
                fake.release("builds-main")
                self.run_jobs = {(9, 1): producer([AGENT, "orbit-dns", "orbit-bus"]), (1, 1): producer([]), (2, 1): producer([HUB], ready=None)}
                record = lambda run: next(row["id"] for row in self.run_jobs[run, 1] if row["name"] == gate.PUBLISH_JOB)
                self.notices = {record(1): [], record(2): []}
                if first:
                    _, self.notices[record(1)] = publish(fake, first)
                else:
                    publish(fake, b"somebody's bytes")
                outputs, _ = self.emit_plan(listed(fake), env, chain=chain)
                self.assertEqual(json.loads(outputs["releases"]), [] if first else [HUB])
                before = {row["name"]: row["digest"] for row in fake.snapshot("builds-main")}
                built, self.notices[record(2)] = publish(fake, b"run 2")
                self.assertEqual({row["name"]: row["digest"] for row in fake.snapshot("builds-main")}, before)
                self.assertNotEqual(built[name], before[name])
                self.published = listed(fake)
                if first:
                    gate.wait_for_builds(chain, gate.SUPPLEMENT_BINARIES, own_run=2, own=[HUB], built=built)
                    continue
                with self.assertRaisesRegex(SystemExit, f"{HUB} at {sha}"):
                    gate.wait_for_builds(chain, gate.SUPPLEMENT_BINARIES, own_run=2, own=[HUB], built=built)
                # Also if that check had passed for whatever reason, no later push takes the file for covered.
                self.run_jobs[2, 1] = [row | {"conclusion": "success"} for row in self.run_jobs[2, 1]
                                       if row["name"] not in (gate.LINUX_ARM64_AGENT_JOB, gate.DARWIN_AGENT_JOB)]
                self.assertNotIn(before[name], gate.releasable(sha).get(name, ()))
                outputs, _ = self.emit_plan(self.published, self.ENV | {"GITHUB_SHA": "next"}, chain=["next", *chain])
                self.assertEqual(json.loads(outputs["releases"]), [HUB])

    def test_a_later_attempt_finishes_what_an_earlier_one_built(self):
        """Attempt 1 uploaded its Hub and broke off. Attempt 2 builds other bytes, keeps the Hub, and is green."""
        self.real_releasable()
        self.plan.side_effect = lambda sha, deadline: []
        rerun = push_run(5, HEAD, run_attempt=2)
        first = producer([HUB], publish="failure", ready="failure")
        second = [row | {"run_attempt": 2} for row in producer([HUB])]
        [other] = [row["id"] for row in second if row["name"] == gate.PUBLISH_JOB]
        self.notices = {other: [notice(HEAD, {name: "sha256:" + "e" * 64 for name in publication(HEAD, [HUB])})]}
        self.sha_runs = {OLD: [push_run(1, OLD, status="completed")], HEAD: [rerun]}
        self.published = pair(HUB, HEAD) + pair(AGENT, OLD) + servers(OLD)
        self.run_jobs = {(1, 1): producer([AGENT, "orbit-dns", "orbit-bus"]), (5, 1): first, (5, 2): second}
        gate.wait_for_builds(CHAIN, gate.SUPPLEMENT_BINARIES, own_run=5, own=[HUB], built=json.loads(self.notices[other][0]["message"])["assets"])
        self.assertEqual(gate.releasable(HEAD)[f"orbit-hub-{HEAD}-linux-x86_64"],
                         {publication(HEAD, [HUB])[f"orbit-hub-{HEAD}-linux-x86_64"], "sha256:" + "e" * 64})
        # An attempt that did not build, or not on an allowed runner, accounts for nothing.
        for change in ({"conclusion": "failure"}, {"labels": ["self-hosted"]}, {"run_attempt": 2}):
            self.run_jobs[5, 1] = [row | change if row["name"] == gate.LINUX_JOB else row for row in first]
            with self.subTest(change=change), self.assertRaisesRegex(SystemExit, "orbit-hub"):
                gate.wait_for_builds(CHAIN, gate.SUPPLEMENT_BINARIES, own_run=5, own=[HUB], built={})
        for change in ({"labels": ["self-hosted"]}, {"labels": None}, {"run_attempt": 2}):
            self.run_jobs[5, 1] = [row | change if row["name"] == gate.PUBLISH_JOB else row for row in first]
            with self.subTest(publish=change), self.assertRaisesRegex(SystemExit, "orbit-hub"):
                gate.wait_for_builds(CHAIN, gate.SUPPLEMENT_BINARIES, own_run=5, own=[HUB], built={})
        self.run_jobs[5, 1] = [row | {"conclusion": "failure"} if row["name"] == gate.VERDICT_JOB else row for row in first]
        with self.assertRaisesRegex(SystemExit, "orbit-hub"):
            gate.wait_for_builds(CHAIN, gate.SUPPLEMENT_BINARIES, own_run=5, own=[HUB], built={})

    def test_readiness_never_waits_for_a_superseded_push(self):
        """PARENT gave way and still runs its other jobs. It never gets a pair, so waiting for one is pointless."""
        self.plan.side_effect = lambda sha, deadline: [HUB] if sha == OLD else []
        self.published = OLD_PAIRS
        self.runs((7, PARENT, NOT_BUILT))
        with self.assertRaisesRegex(SystemExit, "no compatible ancestor CI run active"):
            self.wait()
        self.sleep.assert_not_called()
        # One that builds is still waited for, also while its jobs cannot be read.
        for jobs in (BUILDING, WAITING, subprocess.CalledProcessError(1, "gh", stderr="Forbidden (HTTP 403)")):
            with self.subTest(jobs=jobs), contextlib.redirect_stderr(io.StringIO()):
                self.sleep.reset_mock()
                self.runs((7, PARENT, jobs))
                self.assets.side_effect = [OLD_PAIRS, OLD_PAIRS + pair(HUB, PARENT)]
                self.wait()
                self.sleep.assert_called_once_with(15)

    def test_latest_main_build_requires_provenance(self):
        """Only a pair the exact commit's accepted run built, published and verified spares a build. A pair of the
        right name does not, nor do matching digests alone, nor a tree proof."""
        self.real_releasable()
        self.plan.side_effect = lambda sha, deadline: []
        others = pair(AGENT, OLD) + servers(OLD)
        good = push_run(4, PARENT, status="completed")
        old = {OLD: [push_run(1, OLD, status="completed")]}

        def releases(rows=None, run=good, jobs=None, extra=()):
            self.sha_runs = old | {PARENT: [*([run] if run else []), *(r for r, _ in extra)]}
            jobs = producer([HUB]) if jobs is None else jobs
            self.run_jobs = {(1, 1): producer([AGENT, "orbit-dns", "orbit-bus"]), (4, 1): jobs, (4, 2): jobs}
            if run and run["run_attempt"] == 2:
                del self.run_jobs[4, 1]
            else:
                del self.run_jobs[4, 2]
            self.run_jobs |= {(r["id"], 1): j for r, j in extra}
            outputs, _ = self.emit_plan((pair(HUB, PARENT) if rows is None else rows) + others, self.ENV)
            self.assertEqual(outputs["hub_changed"], str(HUB in outputs["releases"]).lower())
            return json.loads(outputs["releases"])

        self.assertEqual(releases(), [])
        for label in ("ubuntu-24.04", "orbit-linux-release"):
            self.assertEqual(releases(jobs=[row | {"labels": [label]} if row["name"] == gate.LINUX_JOB else row
                                            for row in producer([HUB])]), [])

        def changed(index, **fields):
            rows = pair(HUB, PARENT)
            rows[index] |= fields
            return rows
        other = f"sha256:{'e' * 64}"
        for label, rows in [
            ("nothing published", []),
            ("no checksum", pair(HUB, PARENT)[:1]),
            ("only the checksum", pair(HUB, PARENT)[1:]),
            ("unfinished binary", changed(0, state="starter")),
            ("unfinished checksum", changed(1, state="starter")),
            ("empty binary", changed(0, size=0)),
            ("oversized checksum", changed(1, size=513)),
            ("checksum of other bytes", changed(0, digest=other)),
            ("rewritten checksum", changed(1, digest=other)),
            ("no digest", changed(0, digest=None)),
            ("no checksum digest", changed(1, digest=None)),
            ("malformed digest", changed(0, digest="sha256:short")),
            ("another algorithm", changed(0, digest="sha512:" + "a" * 64)),
            ("a person's upload", changed(0, uploader={"login": "someone"})),
            ("a person's checksum", changed(1, uploader={"login": "someone"})),
            ("nobody's upload", changed(0, uploader=None)),
            ("another commit", pair(HUB, "f" * 40)),
            ("another platform", pair(HUB, PARENT, platforms=("linux-aarch64",))),
            ("another binary", pair("orbit-hubs", PARENT)),
        ]:
            with self.subTest(label):
                self.assertEqual(releases(rows), [HUB])
        fork = {"full_name": "fork/orbit"}

        def attempts(number, **others):
            return [row | {"run_attempt": others.get(row["name"], number)} for row in producer([HUB])]
        without_labels = [{k: v for k, v in row.items() if k != "labels"} for row in producer([HUB])]
        for label, run, jobs in [
            ("no run", None, None),
            ("a pull request", good | {"event": "pull_request"}, None),
            ("a merge group, whose tree proof spares only checks", good | {"event": "merge_group"}, None),
            ("a manual run", good | {"event": "workflow_dispatch"}, None),
            ("another workflow", good | {"path": ".github/workflows/other.yml"}, None),
            ("another branch", good | {"head_branch": "topic"}, None),
            ("another commit", good | {"head_sha": OLD}, None),
            ("another repository", good | {"repository": fork}, None),
            ("a fork's branch", good | {"head_repository": fork}, None),
            ("no attempt", good | {"run_attempt": None}, None),
            ("published another binary", good, producer(["orbit-dns"])),
            ("published nothing", good, producer([])),
            ("a job without an ID", good, [row | {"id": None} for row in producer([HUB])]),
            ("built in an earlier attempt", good | {"run_attempt": 2}, attempts(2, **{gate.LINUX_JOB: 1})),
            ("published in an earlier attempt", good | {"run_attempt": 2}, attempts(2, **{gate.PUBLISH_JOB: 1})),
            ("no attempt on its jobs", good, attempts(None)),
            ("not ready", good, producer([HUB], ready="failure")),
            ("ready twice", good, [*producer([HUB]), *ended(ready="success")]),
            ("ready still runs", good, producer([HUB], ready=None)),
            ("failed checks", good, producer([HUB], verdict="failure")),
            ("failed build", good, producer([HUB], linux="failure")),
            ("failed publication", good, producer([HUB], publish="failure")),
            ("unknown runner", good, without_labels),
            ("another runner", good, [row | {"labels": ["self-hosted"]} for row in producer([HUB])]),
            ("one more label", good, [row | {"labels": [*row["labels"], "x"]} for row in producer([HUB])]),
        ]:
            with self.subTest(label):
                self.assertEqual(releases(run=run, jobs=jobs), [HUB])
        # A later attempt that built and published everything itself is as good as a first.
        self.assertEqual(releases(run=good | {"run_attempt": 2}, jobs=attempts(2)), [])
        # Other bytes than the run recorded, whole and with digests that fit each other, put there by another workflow.
        name = pair(HUB, PARENT)[0]["name"]
        line = hashlib.sha256(f"{'e' * 64}  {name}\n".encode()).hexdigest()
        replaced = pair(HUB, PARENT)
        replaced[0]["digest"], replaced[1]["digest"] = other, f"sha256:{line}"
        self.assertEqual(releases(replaced), [HUB])
        # What the publish job says about itself, and nothing else, is its record.
        record = publication(PARENT, [HUB])
        for label, notes in [
            ("none", []),
            ("another title", [notice(PARENT, record) | {"title": "Linux release plan"}]),
            ("two", [notice(PARENT, record)] * 2),
            ("no JSON", [notice(PARENT, record) | {"message": "orbit-hub"}]),
            ("no message", [notice(PARENT, record) | {"message": None}]),
            ("a list", [notice(PARENT, record) | {"message": "[]"}]),
            ("another commit", [notice(OLD, record)]),
            ("no commit", [notice(None, record)]),
            ("no checksum file", [notice(PARENT, dict([*record.items()][:1]))]),
            ("another digest", [notice(PARENT, record | {name: other})]),
            ("a digest that is none", [notice(PARENT, record | {name: None})]),
            ("a short digest", [notice(PARENT, record | {name: "sha256:ab"})]),
        ]:
            with self.subTest(record=label):
                jobs = producer([HUB])
                self.notices = {row["id"]: notes for row in jobs}
                self.assertEqual(releases(jobs=jobs), [HUB])
        self.notices = {}
        # The Hub takes no commit on which another run of the check is red, however good this one is.
        self.assertEqual(releases(extra=[(good | {"id": 6}, producer([HUB], ready="failure"))]), [HUB])
        self.assertEqual(releases(extra=[(good | {"id": 6}, ended(plan="cancelled"))]), [])
        # An Agent needs both of its other platforms from the same run.
        self.sha_runs = {PARENT: [good]}
        for change, expected in [({}, {AGENT, HUB}), ({"arm64": "skipped"}, {HUB}), ({"darwin": "failure"}, {HUB})]:
            self.run_jobs = {(4, 1): producer([HUB, AGENT], **change)}
            self.assertEqual(gate.releasable(PARENT), digests(publication(PARENT, sorted(expected))))
        self.assertEqual(gate.releasable(PARENT, own_run=4), {})

    def test_a_corrupt_newest_pair_is_replaced_and_compared_from_the_last_sound_one(self):
        self.plan.side_effect = lambda sha, deadline: []
        corrupt = pair(HUB, PARENT)
        corrupt[1]["digest"] = f"sha256:{'e' * 64}"
        # It is what the runtime would pick, so an older sound pair behind it does not count.
        self.assertEqual(gate.missing_pairs(CHAIN, corrupt + OLD_PAIRS, 900), {HUB: 2})
        # A sound pair that was never released does not count itself, but nothing speaks against it while it fits.
        self.unreleased = {PARENT}
        self.assertEqual(gate.missing_pairs(CHAIN, pair(HUB, PARENT) + OLD_PAIRS, 900), {})
        self.assertEqual(gate.missing_pairs(CHAIN, pair(HUB, PARENT) + pair(AGENT, OLD) + pair(BUS, OLD), 900), {HUB: 3})

    def test_a_red_pair_in_front_of_a_revert_is_replaced(self):
        """G is verified. A changed a binary and left its whole pair, but its check is red. B reverts that, and docs-only
        C covers B. A deployment of C stops at A's pair and refuses it, so C builds its own and the next push rests."""
        self.main = chain = ["d", "c", "b", "a", OLD]
        for binary in gate.SUPPLEMENT_BINARIES:
            for front in ([pair(binary, "a")] if binary != AGENT else [
                    pair(AGENT, "a"), pair(AGENT, "a", platforms=("linux-x86_64",)), pair(AGENT, "a", platforms=("linux-aarch64",))]):
                with self.subTest(binary=binary, files=len(front)):
                    changed = lambda sha, deadline: [binary] if sha == "a" else []
                    self.current_plan.side_effect = changed
                    self.plan.side_effect = lambda sha, deadline: [b for b in changed(sha, deadline) if b in gate.BINARIES]
                    self.unreleased = {"a"}
                    assets = OLD_PAIRS + servers(OLD) + front
                    self.published = assets
                    with self.assertRaisesRegex(SystemExit, f"{binary} at c"):
                        gate.wait_for_builds(chain[1:], gate.SUPPLEMENT_BINARIES)
                    outputs, _ = self.emit_plan(assets, self.ENV | {"GITHUB_SHA": "c"}, chain=chain[1:])
                    self.assertEqual(json.loads(outputs["releases"]), [binary])
                    # Changes are still counted from G, the last verified one, and never from the red commit.
                    self.assertEqual(outputs["supplement_agent_base"], OLD if binary == AGENT else "")
                    self.published = assets + pair(binary, "c")
                    gate.wait_for_builds(chain[1:], gate.SUPPLEMENT_BINARIES, own=[binary])
                    outputs, _ = self.emit_plan(self.published, self.ENV | {"GITHUB_SHA": "d"}, chain=chain)
                    self.assertEqual(json.loads(outputs["releases"]), [])
                    # Without the revert's older verified pair it is the same, and without a revert as well.
                    outputs, _ = self.emit_plan(front, self.ENV | {"GITHUB_SHA": "c"}, chain=chain[1:])
                    self.assertIn(binary, json.loads(outputs["releases"]))

    def test_readiness_agrees_with_what_a_deployment_takes(self):
        """The same cases run against the Agent's own candidate() in fleet/runtime.rs. Whatever it refuses there,
        readiness refuses here."""
        path = Path(__file__).resolve().parent.parent / "crates/agent/src/executor/instance/fleet/published_selection.json"
        cases = json.loads(path.read_text())
        self.assertGreater(len(cases), 10)
        served = 0
        for case in cases:
            with self.subTest(case["name"]):
                chain, binary = case["chain"], case["binary"]
                rows = []
                for commit, suffixes in case["assets"].items():
                    for suffix, size in suffixes.items():
                        name = f"{binary}-{commit}-{suffix}"
                        owner = name.removesuffix(".sha256")
                        digest = hashlib.sha256(owner.encode()).hexdigest()
                        if name != owner:
                            digest = hashlib.sha256(f"{digest}  {owner}\n".encode()).hexdigest()
                        rows.append({"name": name, "state": "uploaded", "size": size, "digest": f"sha256:{digest}",
                                     "uploader": {"login": gate.PUBLISHER}})
                self.published = rows
                self.unreleased = set(chain) - set(case["verified"])
                self.plan.side_effect = lambda sha, deadline: [binary] if sha in case["changed_since"] else []
                missing = gate.missing_pairs(chain, rows, 900, [binary])
                self.assertEqual(missing == {}, case["covered"])
                if missing == {}:
                    self.assertIsNotNone(case["served"], "ready, but a deployment is refused")
                    served += 1
        self.assertGreater(served, 2)

    def test_a_second_run_of_one_commit_builds_only_what_no_accepted_run_published(self):
        self.hold(1)
        self.runs((1, HEAD, BUILDING), (2, HEAD, WAITING))
        self.assertEqual(self.step(HEAD, 2), ("wait", f"run 1 at {HEAD} builds"))
        self.runs((1, HEAD, PUBLISHED), (2, HEAD, WAITING))
        self.assertEqual(self.step(HEAD, 2), ("admitted", ""))
        self.real_releasable()
        self.plan.side_effect = lambda sha, deadline: []
        env = {"PLAN_RELEASES": '["orbit-hub","orbit-agent"]', "PLAN_HUB_CHANGED": "true", "PLAN_AGENT_CHANGED": "true",
               "PLAN_RELEASE_PACKAGES": '{"orbit-hub":"orbit-hub","orbit-agent":"orbit-agent"}', "GITHUB_SHA": HEAD,
               "GITHUB_RUN_ID": "2", "GITHUB_RUN_ATTEMPT": "1"}
        assets = pair(HUB, HEAD) + pair(AGENT, HEAD) + servers(OLD)
        first, second = push_run(1, HEAD, status="completed"), push_run(2, HEAD)

        def builds(assets=assets, jobs=None, runs=(first, second), **change):
            self.sha_runs = {OLD: [push_run(9, OLD)], HEAD: list(runs)}
            self.run_jobs = {(9, 1): producer(gate.SUPPLEMENT_BINARIES), (2, 1): ended(**WAITING | dict(ready="success")),
                             (1, 1): jobs or producer([HUB, AGENT])}
            outputs, _ = self.emit_plan(assets, env | change)
            self.assertEqual((outputs["hub_changed"], outputs["agent_changed"]),
                             tuple(str(b in outputs["releases"]).lower() for b in (HUB, AGENT)))
            self.assertLessEqual(set(json.loads(outputs["releases"])), set(json.loads(outputs["release_packages"])))
            return json.loads(outputs["releases"])

        self.assertEqual(builds(), [])  # Verified: built once.
        no_digest = [row | {"digest": None} if row["name"].startswith(HUB) else row for row in assets]
        self.assertEqual(builds(no_digest), [HUB])
        self.assertEqual(builds([row | {"digest": "sha256:x"} for row in assets]), [HUB, AGENT, "orbit-dns", "orbit-bus"])
        # Pairs of the right names and digests, but no accepted run behind them. Its own run vouches for nothing.
        self.assertEqual(builds(runs=[second]), [HUB, AGENT])
        self.assertEqual(builds(runs=[first | {"event": "merge_group"}, second]), [HUB, AGENT])
        self.assertEqual(builds(jobs=producer([HUB, AGENT], ready="failure")), [HUB, AGENT])
        self.assertEqual(builds(jobs=producer([HUB])), [AGENT])
        self.assertEqual(builds(pair(HUB, HEAD) + pair(AGENT, HEAD, platforms=("linux-x86_64",)) + servers(OLD)), [AGENT])
        # HEAD reverts to what OLD already released. Its own unverified pair still does not stand in for its build.
        self.assertEqual(builds(assets + OLD_PAIRS, runs=[second]), [HUB, AGENT])
        # The same for a pair that a red run of this very commit built.
        self.assertEqual(builds(assets + OLD_PAIRS, jobs=producer([HUB, AGENT], ready="failure")), [HUB, AGENT])
        # Nor do bytes that somebody put in the place of those the accepted run published, however well they fit.
        name = assets[0]["name"]
        line = hashlib.sha256(f"{'e' * 64}  {name}\n".encode()).hexdigest()
        replaced = [assets[0] | {"digest": f"sha256:{'e' * 64}"}, assets[1] | {"digest": f"sha256:{line}"}, *assets[2:]]
        self.assertEqual(builds(replaced), [HUB])
        self.assertEqual(builds(replaced + OLD_PAIRS), [HUB])
        # A full rerun rebuilds everything: publication and signing take only artifacts of their own attempt.
        self.assertEqual(builds(GITHUB_RUN_ATTEMPT="2"), [HUB, AGENT])

    def test_self_heal_when_boundary_ancestor_failed_or_cancelled(self):
        self.plan.side_effect = lambda sha, deadline: [AGENT] if sha == OLD else []
        for conclusion in ("failure", "cancelled"):
            with self.subTest(conclusion=conclusion):
                self.hold(7)
                self.runs((7, PARENT, CHECKED | dict(admission="success", linux=conclusion),
                           {"status": "completed", "conclusion": conclusion}), (8, HEAD, WAITING))
                self.assertEqual(self.step(HEAD, 8), ("admitted", ""))
                outputs, _ = self.emit_plan(OLD_PAIRS + servers(HEAD), self.ENV)
                self.assertEqual(json.loads(outputs["releases"]), [AGENT])
                self.assertEqual((outputs["agent_changed"], outputs["supplement_agent_base"]), ("true", OLD))

    def test_a_verified_build_is_never_repeated(self):
        # PARENT built orbit-agent and orbit-dns. HEAD changed only orbit-hub.
        self.plan.side_effect = lambda sha, deadline: [AGENT] if sha == OLD else []
        self.current_plan.side_effect = lambda sha, deadline: ["orbit-dns"] if sha == OLD else []
        env = self.ENV | {"PLAN_RELEASES": '["orbit-hub"]', "PLAN_HUB_CHANGED": "true"}
        assets = OLD_PAIRS + servers(OLD) + pair(AGENT, PARENT) + pair("orbit-dns", PARENT)
        outputs, _ = self.emit_plan(assets, env)
        self.assertEqual(json.loads(outputs["releases"]), [HUB])
        self.assertEqual((outputs["agent_changed"], outputs["dns_changed"], outputs["supplement_agent_base"]), ("false", "false", ""))
        # orbit-dns is selected on its own: a compatible Hub and Agent stay as they are.
        outputs, _ = self.emit_plan(pair(HUB, HEAD) + pair(AGENT, HEAD) + servers(OLD), self.ENV)
        self.assertEqual((outputs["releases"], outputs["dns_changed"], outputs["hub_changed"], outputs["agent_changed"]),
                         ('["orbit-dns"]', "true", "false", "false"))

    def test_failed_ancestor_not_masked_by_a_later_push(self):
        # Chain: C (HEAD, docs-only) -> B -> A (changed Hub and already failed) -> OLD.
        c, b, a, old = "c0000001", "b0000001", "a0000001", OLD
        self.main = chain = [c, b, a, old]
        dns = servers(c)
        env = self.ENV | {"GITHUB_SHA": c}
        failed = (20, a, CHECKED | dict(admission="success", linux="failure"), {"status": "completed", "conclusion": "failure"})

        # Case 1: B is docs-only and lets C go first. A's Hub change still reaches C's build.
        self.plan.side_effect = lambda sha, deadline: [HUB] if sha == old else []
        self.runs((22, c, WAITING), (21, b, WAITING), failed)
        self.assertEqual(self.step(b, 21)[0], "wait")
        self.assertEqual(self.step(c, 22), ("admitted", ""))
        outputs, _ = self.emit_plan(OLD_PAIRS + dns, env, chain=chain)
        self.assertEqual((json.loads(outputs["releases"]), outputs["hub_changed"]), ([HUB], "true"))

        # Case 2: B changed Agent and published while A changed Hub and failed. C heals the Hub alone.
        changed = {old: [HUB, AGENT], a: [AGENT]}
        self.plan.side_effect = lambda sha, deadline: changed.get(sha, [])
        outputs, _ = self.emit_plan(OLD_PAIRS + pair(AGENT, b) + dns, env, chain=chain)
        self.assertEqual((json.loads(outputs["releases"]), outputs["supplement_agent_base"]), ([HUB], ""))
        # B let C go first instead: C builds both.
        outputs, _ = self.emit_plan(OLD_PAIRS + dns, env, chain=chain)
        self.assertEqual((json.loads(outputs["releases"]), outputs["supplement_agent_base"]), ([HUB, AGENT], old))

        # Case 3: Both A and B changed Hub; B failed after A published. A is incompatible with C.
        self.plan.side_effect = lambda sha, deadline: [HUB] if sha in (old, a) else []
        outputs, _ = self.emit_plan(OLD_PAIRS + pair(HUB, a) + dns, env, chain=chain)
        self.assertEqual(json.loads(outputs["releases"]), [HUB])

    def test_own_commit_changes_are_always_built_and_keep_the_agents_signing_base(self):
        dns = servers(HEAD)
        self.plan.side_effect = lambda sha, deadline: [HUB] if sha in (OLD, PARENT) else []
        env = self.ENV | {"PLAN_RELEASES": '["orbit-hub"]', "PLAN_HUB_CHANGED": "true"}
        outputs, _ = self.emit_plan(OLD_PAIRS + dns, env)
        self.assertEqual((json.loads(outputs["releases"]), outputs["hub_changed"]), ([HUB], "true"))
        # HEAD and the push it covers both changed the Agent. Signing compares from before both of them, and from
        # before a push whose Agent was published but never released.
        self.plan.side_effect = lambda sha, deadline: [AGENT] if sha in (OLD, PARENT) else []
        env = self.ENV | {"PLAN_RELEASES": '["orbit-agent"]', "PLAN_AGENT_CHANGED": "true"}
        self.unreleased = {PARENT}
        for assets in (OLD_PAIRS, OLD_PAIRS + pair(AGENT, PARENT)):
            outputs, _ = self.emit_plan(assets + dns, env)
            self.assertEqual((json.loads(outputs["releases"]), outputs["supplement_agent_base"]), ([AGENT], OLD))

    def test_a_cold_build_is_owed_until_it_happened(self):
        """A superseded push that asked for a clean build never made one. The build that covers it starts cold."""
        chain = ["c", "b", "a", OLD]
        for label, stdout, code, expected in [("clean", "clean=true\n", 0, True), ("warm", "clean=false\nrust=true\n", 0, False),
                                              ("failed planner", "", 1, True), ("no answer", "rust=true\n", 0, True)]:
            with (self.subTest(label), patch.dict(gate.os.environ, {"GH_TOKEN": "synthetic"}),
                  patch.object(subprocess, "run", return_value=subprocess.CompletedProcess([], code, stdout=stdout, stderr="")) as run):
                self.assertIs(REAL_NEEDS_CLEAN(chain, {HUB: 2, AGENT: 1}, 900), expected)
                self.assertEqual(run.call_args.args[0][-1], "a")  # From the last verified pair, over every push since.
                self.assertNotIn("GH_TOKEN", run.call_args.kwargs["env"])
        with patch.object(subprocess, "run", side_effect=AssertionError("planned")):
            self.assertIs(REAL_NEEDS_CLEAN(chain, {HUB: 1}, 900), False)
            self.assertIs(REAL_NEEDS_CLEAN(chain, {}, 900), False)
            self.assertIs(REAL_NEEDS_CLEAN(chain, {HUB: 4}, 900), True)  # Nothing to compare with.
        for planned, owed, expected in (("true", False, "true"), ("false", True, "true"), ("false", False, "false")):
            with patch.object(gate, "needs_clean_build", return_value=owed):
                outputs, _ = self.emit_plan(OLD_PAIRS + servers(OLD), self.ENV | {"PLAN_CLEAN": planned})
                self.assertEqual(outputs["clean"], expected)

    def test_the_release_policy_names_what_ci_does(self):
        """Runner labels and the publish step are read from GitHub's record of a run, so they must be ci.yml's own."""
        import yaml
        workflow = yaml.safe_load((Path(__file__).resolve().parent.parent / ".github/workflows/ci.yml").read_text())
        jobs = {job["name"]: job for job in workflow["jobs"].values()}
        for name, labels in gate.RELEASE_RUNNERS.items():
            with self.subTest(name):
                runner = " ".join(jobs[name]["runs-on"].split())
                found = {runner} if "${{" not in runner else set(re.search(r"&& '([^']+)' \|\| '([^']+)' }}$", runner).groups())
                self.assertEqual(found, labels)
        for name in ("admission", "linux-deploy-ready", "main-deploy-ready"):
            self.assertEqual(workflow["jobs"][name]["permissions"]["checks"], "read", name)  # For the publish notice.
        self.assertIn(f"'{gate.READY_JOB}'", workflow["jobs"]["linux-deploy-ready"]["name"])

    def test_supplement_plan_leaves_compatible_pairs_unchanged(self):
        dns_pair = servers(OLD)
        assets = OLD_PAIRS + dns_pair
        self.plan.side_effect = lambda sha, deadline: []
        with patch.object(gate, "all_releases", return_value=[]):
            rels, pkgs, gw, ag, dns, bus, agent_base = gate.supplement_plan(
                CHAIN, gate.missing_pairs(CHAIN, assets, 900, gate.SUPPLEMENT_BINARIES),
                [], {}, False, False, False, False,
            )
        self.assertEqual(rels, [])
        self.assertEqual(pkgs, {})
        self.assertFalse(gw or ag or dns or bus)
        self.assertEqual(agent_base, "")
