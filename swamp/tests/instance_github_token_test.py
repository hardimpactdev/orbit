"""The container's public GitHub read token refresher (swamp/ansible/files/instance-github-token.py), which `agent` runs."""

import datetime
import io
import json
import runpy
import subprocess
import tempfile
import unittest
import urllib.error
from pathlib import Path
from unittest.mock import patch

PROGRAM = Path(__file__).resolve().parents[1] / "ansible" / "files" / "instance-github-token.py"


def stamp(minutes):
    return (datetime.datetime.now(datetime.timezone.utc) + datetime.timedelta(minutes=minutes)).strftime("%Y-%m-%dT%H:%M:%SZ")


class Response(io.BytesIO):
    def __enter__(self):
        return self

    def __exit__(self, *arguments):
        return False


class RefresherTest(unittest.TestCase):
    def setUp(self):
        self.root = Path(tempfile.mkdtemp())
        self.composer = self.root / "composer-home"
        self.module = runpy.run_path(str(PROGRAM))
        names = self.module["refresh"].__globals__
        names["STATE"] = str(self.root / "state" / "github-token.json")
        names["MODEL_ENVIRONMENT"] = str(self.root / "model.env")
        self.state = Path(names["STATE"])
        (self.root / "model.env").write_text("ORBIT_GITHUB_KEY=" + "a" * 64 + "\nORBIT_GITHUB_API=http://10.253.0.1:8319/orbit/v1/github\n")
        self.calls = []

        def run(argv, **options):
            self.calls.append(argv)
            return subprocess.CompletedProcess(argv, 0, str(self.composer) + "\n", "")

        self.patch = patch("subprocess.run", run)
        self.patch.start()

    def tearDown(self):
        self.patch.stop()

    def answer(self, data):
        opener = type("Opener", (), {"open": lambda _self, request, timeout: Response(json.dumps({"data": data}).encode())})()
        return patch("urllib.request.build_opener", lambda *handlers: opener)

    def refused(self):
        def fail(_self, request, timeout):
            raise urllib.error.HTTPError(request.full_url, 503, "unavailable", {}, None)

        return patch("urllib.request.build_opener", lambda *handlers: type("Opener", (), {"open": fail})())

    def refresh(self, data=None, fail=False):
        with self.refused() if fail else self.answer(data):
            self.module["refresh"]()

    def auth(self):
        path = self.composer / "auth.json"
        return json.loads(path.read_text()) if path.exists() else None

    def test_writes_the_token_where_composer_names_its_home_and_keeps_every_other_entry(self):
        self.composer.mkdir()
        (self.composer / "auth.json").write_text(json.dumps({"http-basic": {"repo.example": {"username": "u", "password": "p"}}}))
        self.refresh({"token": "ghs_one", "expires_at": stamp(50)})
        self.assertEqual(self.auth(), {"http-basic": {"repo.example": {"username": "u", "password": "p"}},
                                       "github-oauth": {"github.com": "ghs_one"}})
        self.assertEqual((self.composer / "auth.json").stat().st_mode & 0o777, 0o600)
        self.assertEqual(self.state.stat().st_mode & 0o777, 0o600)
        # Composer names the file; no token is an argument of any command.
        self.assertEqual(self.calls, [["composer", "config", "--global", "home"]])

    def test_replaces_its_own_token_and_never_an_agents_own_credential(self):
        self.refresh({"token": "ghs_one", "expires_at": stamp(50)})
        self.refresh({"token": "ghs_two", "expires_at": stamp(60)})
        self.assertEqual(self.auth(), {"github-oauth": {"github.com": "ghs_two"}})
        (self.composer / "auth.json").write_text(json.dumps({"github-oauth": {"github.com": "ghp_agents_own"}}))
        self.refresh({"token": "ghs_three", "expires_at": stamp(60)})
        self.assertEqual(self.auth(), {"github-oauth": {"github.com": "ghp_agents_own"}})

    def test_removes_its_expired_token_on_a_tick_whose_fetch_fails_but_never_an_agents_own(self):
        self.composer.mkdir()
        (self.composer / "auth.json").write_text(json.dumps({"bitbucket-oauth": {"x": "y"}}))
        self.refresh({"token": "ghs_one", "expires_at": stamp(50)})
        self.refresh(fail=True)
        self.assertEqual(self.auth()["github-oauth"], {"github.com": "ghs_one"})
        self.state.write_text(json.dumps({"token": "ghs_one", "expires_at": stamp(-1)}))
        self.refresh(fail=True)
        self.assertEqual(self.auth(), {"bitbucket-oauth": {"x": "y"}})
        self.assertFalse(self.state.exists())
        # An expired state never removes a credential that agent set since.
        (self.composer / "auth.json").write_text(json.dumps({"github-oauth": {"github.com": "ghp_agents_own"}}))
        self.state.write_text(json.dumps({"token": "ghs_one", "expires_at": stamp(-1)}))
        self.refresh(fail=True)
        self.assertEqual(self.auth(), {"github-oauth": {"github.com": "ghp_agents_own"}})

    def test_refuses_an_answer_without_a_valid_unexpired_token(self):
        for data in ({"token": "ghs_x", "expires_at": stamp(-5)}, {"token": "bad token", "expires_at": stamp(50)}, None):
            self.refresh(data)
            self.assertIsNone(self.auth())
            self.assertFalse(self.state.exists())


if __name__ == "__main__":
    unittest.main()
