"""The container's public GitHub read token refresher (swamp/ansible/files/instance-github-token.py)."""

import datetime
import io
import json
import os
import pwd
import runpy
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
        self.home = self.root / "home"
        self.home.mkdir()
        self.module = runpy.run_path(str(PROGRAM))
        me = pwd.getpwuid(os.getuid())
        user = pwd.struct_passwd((me.pw_name, "x", me.pw_uid, me.pw_gid, "", str(self.home), "/bin/sh"))
        globals_ = self.module["refresh"].__globals__
        globals_["STATE"] = str(self.root / "state" / "github-token.json")
        globals_["MODEL_ENVIRONMENT"] = str(self.root / "model.env")
        globals_["SHARED_HOMES"] = (str(self.root / "shared"),)
        globals_["USERS"] = ("orbit-test",)
        self.patches = [patch.object(pwd, "getpwnam", lambda name: user), patch("shutil.which", lambda name: None)]
        for active in self.patches:
            active.start()
        (self.root / "model.env").write_text("ORBIT_GITHUB_KEY=" + "a" * 64 + "\nORBIT_GITHUB_API=http://10.253.0.1:8319/orbit/v1/github\n")

    def tearDown(self):
        for active in self.patches:
            active.stop()

    def answer(self, data):
        opener = type("Opener", (), {"open": lambda _self, request, timeout: Response(json.dumps({"data": data}).encode())})()
        return patch("urllib.request.build_opener", lambda *handlers: opener)

    def refused(self):
        def fail(_self, request, timeout):
            raise urllib.error.HTTPError(request.full_url, 503, "unavailable", {}, None)
        return patch("urllib.request.build_opener", lambda *handlers: type("Opener", (), {"open": fail})())

    def auth(self, folder):
        return json.loads((self.home / folder / "auth.json").read_text())

    def test_writes_the_token_into_each_global_composer_home_beside_the_users_own_entries(self):
        (self.home / ".composer").mkdir()
        (self.home / ".composer" / "auth.json").write_text(json.dumps({"http-basic": {"repo.example": {"username": "u", "password": "p"}}}))
        with self.answer({"token": "ghs_one", "expires_at": stamp(50)}):
            self.module["refresh"]()
        self.assertEqual(self.auth(".config/composer"), {"github-oauth": {"github.com": "ghs_one"}})
        self.assertEqual(self.auth(".composer"), {"http-basic": {"repo.example": {"username": "u", "password": "p"}},
                                                  "github-oauth": {"github.com": "ghs_one"}})
        self.assertEqual(oct((self.home / ".config/composer/auth.json").stat().st_mode & 0o777), "0o600")
        self.assertEqual(oct(Path(self.module["refresh"].__globals__["STATE"]).stat().st_mode & 0o777), "0o600")
        # A shared Composer home that does not exist is not made.
        self.assertFalse((self.root / "shared").exists())

    def test_a_failed_refresh_keeps_the_token_until_it_expires_then_removes_only_orbits_entry(self):
        (self.home / ".composer").mkdir()
        (self.home / ".composer" / "auth.json").write_text(json.dumps({"bitbucket-oauth": {"x": "y"}}))
        with self.answer({"token": "ghs_one", "expires_at": stamp(50)}):
            self.module["refresh"]()
        with self.refused():
            self.module["refresh"]()
        self.assertEqual(self.auth(".config/composer"), {"github-oauth": {"github.com": "ghs_one"}})
        state = Path(self.module["refresh"].__globals__["STATE"])
        state.write_text(json.dumps({"token": "ghs_one", "expires_at": stamp(-1)}))
        with self.refused():
            self.module["refresh"]()
        self.assertFalse((self.home / ".config/composer/auth.json").exists())
        self.assertEqual(self.auth(".composer"), {"bitbucket-oauth": {"x": "y"}})
        self.assertFalse(state.exists())

    def test_refuses_an_answer_without_a_valid_unexpired_token(self):
        for data in ({"token": "ghs_x", "expires_at": stamp(-5)}, {"token": "bad token", "expires_at": stamp(50)}, None):
            with self.answer(data):
                self.module["refresh"]()
            self.assertFalse((self.home / ".config/composer/auth.json").exists())


if __name__ == "__main__":
    unittest.main()
