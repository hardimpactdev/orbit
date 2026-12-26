"""Who gets past the proof runner's own check, run as the runner runs it: a program with an event file."""

import copy
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

HOOK = Path(__file__).resolve().parents[1] / "host/job-started-hook.sh"
REPOSITORY = "hardimpactdev/orbit"
NCKRTL = {"id": 18613261, "type": "User", "login": "nckrtl"}
TASKS = {"id": 331678173, "type": "Bot", "login": "orbit-nckrtl[bot]"}
MEMBER = {"id": 4242, "type": "User", "login": "member"}
OTHER_BOT = {"id": 49699333, "type": "Bot", "login": "dependabot[bot]"}


def job(event_name="pull_request", author=NCKRTL, actor=NCKRTL, again=None, head=REPOSITORY, association="OWNER", action="synchronize"):
    event = {"repository": {"full_name": REPOSITORY}, "sender": dict(actor)}
    if event_name.startswith("pull_request"):
        event["action"] = action
        event["pull_request"] = {"user": dict(author), "head": {"repo": {"full_name": head}}, "author_association": association}
    env = {
        "GITHUB_REPOSITORY": REPOSITORY,
        "GITHUB_EVENT_NAME": event_name,
        "GITHUB_ACTOR": actor["login"],
        "GITHUB_ACTOR_ID": str(actor["id"]),
        "GITHUB_TRIGGERING_ACTOR": (again or actor)["login"],
    }
    return event, env


class JobStartedHookTests(unittest.TestCase):
    def run_hook(self, event, env, hook=HOOK):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "event.json"
            if event is not None:
                path.write_text(event if isinstance(event, str) else json.dumps(event), encoding="utf-8")
            # A real one would find the worker of the runner that runs this test.
            kill = Path(folder) / "pkill"
            kill.write_text('#!/bin/sh\necho "$*" >"$0.log"\n', encoding="utf-8")
            kill.chmod(0o755)
            env = {"PATH": f"{folder}:{os.environ['PATH']}", "GITHUB_EVENT_PATH": str(path), **env}
            result = subprocess.run(["sh", str(hook)], env=env, capture_output=True, text=True, check=False)
            log = Path(folder) / "pkill.log"
            result.killed = log.read_text(encoding="utf-8").strip() if log.exists() else ""
            return result

    def refused(self, event, env, reason):
        result = self.run_hook(event, env)
        self.assertEqual((result.returncode, result.stdout), (1, ""), result.stderr)
        self.assertIn(reason, result.stderr)
        self.assertNotIn("Traceback", result.stderr)
        # Steps marked always() would still run after a failed hook.
        self.assertEqual(result.killed, f"-KILL -u {os.getuid()} -x Runner.Worker")

    def test_the_two_allowed_authors_get_in(self):
        for name, allowed in {
            "nckrtl opens a pull request": job(action="opened"),
            "nckrtl pushes to it": job(),
            "a task opens a pull request": job(author=TASKS, actor=TASKS, action="opened"),
            "a task's pull request": job(author=TASKS, actor=TASKS, association="NONE"),
            "nckrtl pushes to a task's pull request": job(author=TASKS),
            "a task pushes to nckrtl's pull request": job(actor=TASKS),
            "nckrtl runs a task's job again": job(author=TASKS, actor=TASKS, again=NCKRTL),
            "nckrtl starts it by hand": job("workflow_dispatch"),
        }.items():
            with self.subTest(name):
                result = self.run_hook(*allowed)
                self.assertEqual((result.returncode, result.stderr, result.killed), (0, "", ""))

    def test_the_earlier_hook_runs_for_an_accepted_job_only(self):
        with tempfile.TemporaryDirectory() as folder:
            for name in ("job-started-hook.sh", "job-started-hook.py"):
                shutil.copy(HOOK.with_name(name), folder)
            earlier = Path(folder) / "earlier-hook.sh"
            earlier.write_text('#!/bin/sh\necho reset\nexit 3\n', encoding="utf-8")
            earlier.chmod(0o755)
            hook = Path(folder) / "job-started-hook.sh"
            accepted = self.run_hook(*job(), hook=hook)
            self.assertEqual((accepted.returncode, accepted.stdout.splitlines()[1:], accepted.killed), (3, ["reset"], ""))
            refused = self.run_hook(*job(author=MEMBER), hook=hook)
            self.assertEqual((refused.returncode, refused.stdout), (1, ""))

    def test_everyone_else_is_refused(self):
        for name, (event, env), reason in (
            ("a fork of nckrtl's own", job(head="nckrtl/orbit"), "from another repository"),
            ("a member's pull request", job(author=MEMBER, actor=MEMBER, association="MEMBER"), "by someone else"),
            ("a collaborator's pull request that nckrtl touched", job(author=MEMBER, association="COLLABORATOR"), "by someone else"),
            ("another bot's pull request", job(author=OTHER_BOT, actor=OTHER_BOT), "by someone else"),
            ("a member pushes to nckrtl's pull request", job(actor=MEMBER), "sent by someone else"),
            ("a member runs nckrtl's job again", job(again=MEMBER), "again by someone else"),
            ("a member starts it by hand", job("workflow_dispatch", actor=MEMBER), "sent by someone else"),
            ("a member starts nckrtl's manual run again", job("workflow_dispatch", again=MEMBER), "again by someone else"),
            ("a task starts it by hand", job("workflow_dispatch", actor=TASKS), "sent by someone else"),
        ):
            with self.subTest(name):
                self.refused(event, env, reason)

    def test_every_other_event_is_refused_even_from_nckrtl(self):
        for name in ("push", "pull_request_target", "pull_request_review", "schedule", "merge_group", "workflow_run",
                     "workflow_call", "repository_dispatch", "issue_comment", "release", ""):
            with self.subTest(name):
                self.refused(*job(name), f"the event {name}")

    def test_every_other_pull_request_action_is_refused_even_from_nckrtl(self):
        for action in ("closed", "reopened", "edited", "labeled", "unlabeled", "assigned", "ready_for_review",
                       "converted_to_draft", "review_requested", "auto_merge_enabled", "enqueued", "Opened", "", None):
            for author in (NCKRTL, TASKS):
                with self.subTest(action=action, author=author["login"]):
                    self.refused(*job(author=author, action=action), f"the pull request action {action}")
        event, env = job()
        del event["action"]
        self.refused(event, env, "the pull request action None")

    def test_one_borrowed_name_or_number_is_not_enough(self):
        for account in (NCKRTL, TASKS):
            for key, value in (("id", 4242), ("id", str(account["id"])), ("type", "Organization"), ("login", "member")):
                fake = {**account, key: value}
                with self.subTest(fake):
                    event, env = job(author=account, actor=account)
                    author = copy.deepcopy(event)
                    author["pull_request"]["user"] = fake
                    self.refused(author, env, "by someone else")
                    self.refused({**event, "sender": fake}, env, "sent by someone else")
        event, env = job()
        self.refused(event, {**env, "GITHUB_ACTOR_ID": "4242"}, "someone else's run")
        self.refused(event, {**env, "GITHUB_ACTOR": "member"}, "someone else's run")
        self.refused(event, {**env, "GITHUB_ACTOR": "orbit-nckrtl[bot]"}, "someone else's run")

    def test_another_repository_is_refused_whichever_side_names_it(self):
        event, env = job()
        self.refused(event, {**env, "GITHUB_REPOSITORY": "member/orbit"}, "another repository")
        self.refused({**event, "repository": {"full_name": "member/orbit"}}, env, "another repository")

    def test_missing_or_broken_details_are_refused(self):
        event, env = job()
        for broken in (None, "", "{", "[]", "null", {}, {"repository": None}):
            self.refused(broken, env, "unreadable job details")
        self.refused({**event, "sender": None}, env, "unreadable job details")
        # GitHub sends no head repository once a fork is deleted.
        gone = copy.deepcopy(event)
        gone["pull_request"]["head"]["repo"] = None
        self.refused(gone, env, "unreadable job details")
        for name in env:
            with self.subTest(name):
                self.refused(event, {key: value for key, value in env.items() if key != name}, "unreadable job details")


if __name__ == "__main__":
    unittest.main()
