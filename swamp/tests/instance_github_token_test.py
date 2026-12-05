"""The container's public GitHub read token refresher (swamp/ansible/files/instance-github-token.py), which `agent` runs.

Most tests stub Composer's effective credential query. The runtime PHAR test uses a loopback proxy as the GitHub dist endpoint.
Every test runs with an explicit environment: no `COMPOSER_*` of the shell or the CI job reaches the refresher or Composer, and `HOME` is
the test's own.
"""

import datetime
import errno
import hashlib
import io
import json
import os
import runpy
import shutil
import subprocess
import tempfile
import threading
import unittest
import urllib.error
import zipfile
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from unittest.mock import patch

PROGRAM = Path(__file__).resolve().parents[1] / "ansible" / "files" / "instance-github-token.py"


def stamp(minutes):
    return (datetime.datetime.now(datetime.UTC) + datetime.timedelta(minutes=minutes)).strftime("%Y-%m-%dT%H:%M:%SZ")


class Response(io.BytesIO):
    def __enter__(self):
        return self

    def __exit__(self, *arguments):
        return False


class RefresherTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.home = self.root / "home" / "agent"
        self.home.mkdir(parents=True)
        self.composer = self.home / ".config" / "composer"
        self.module = runpy.run_path(str(PROGRAM))
        self.names = self.module["refresh"].__globals__
        self.names.update(HOME=str(self.home), STATE=str(self.home / ".local/state/orbit/github-token.json"),
                          MODEL_ENVIRONMENT=str(self.root / "model.env"), WORKSPACE=str(self.root / "srv" / "workspace"))
        self.state = Path(self.names["STATE"])
        (self.root / "model.env").write_text("ORBIT_GITHUB_KEY=" + "a" * 64 + "\nORBIT_GITHUB_API=http://10.253.0.1:8319/orbit/v1/github\n")
        self.calls = []
        environment = {name: value for name, value in os.environ.items() if not name.startswith(("COMPOSER", "XDG_"))}
        self.environment = patch.dict(os.environ, {**environment, "HOME": str(self.home), "XDG_CONFIG_HOME": str(self.home / ".config")}, clear=True)
        self.environment.start()
        self.patch = patch("subprocess.run", self.fake_composer)
        self.patch.start()

    def tearDown(self):
        self.patch.stop()
        self.environment.stop()

    def fake_composer(self, argv, **options):
        self.calls.append(argv)
        for name, keys in (("auth.json", ["github-oauth"]), ("config.json", ["config", "github-oauth"])):
            value = json.loads((self.composer / name).read_text()) if (self.composer / name).exists() else {}
            for key in keys + ["github.com"]:
                value = value.get(key) if isinstance(value, dict) else None
            if value is not None:
                return subprocess.CompletedProcess(argv, 0, value + "\n", "")
        return subprocess.CompletedProcess(argv, 1, "", '[RuntimeException]\n  Setting github-oauth.github.com does not exist or is not defined\n')

    def answer(self, data, during=None):
        def open_(_self, request, timeout):
            if during is not None:
                during()
            return Response(json.dumps({"data": data}).encode())

        return patch("urllib.request.build_opener", lambda *handlers: type("Opener", (), {"open": open_})())

    def refused(self):
        def fail(_self, request, timeout):
            raise urllib.error.HTTPError(request.full_url, 503, "unavailable", {}, None)

        return patch("urllib.request.build_opener", lambda *handlers: type("Opener", (), {"open": fail})())

    def refresh(self, data=None, fail=False, during=None):
        with self.refused() if fail else self.answer(data, during):
            try:
                self.module["refresh"]()
            except self.names["Refused"] as refusal:
                return str(refusal)
        return None

    def auth(self):
        path = self.composer / "auth.json"
        return json.loads(path.read_text()) if path.exists() else None

    def write(self, name, value):
        self.composer.mkdir(parents=True, exist_ok=True)
        (self.composer / name).write_text(json.dumps(value))

    def test_writes_the_token_where_composer_names_its_home_and_keeps_every_other_entry(self):
        self.write("auth.json", {"http-basic": {"repo.example": {"username": "u", "password": "p"}}})
        self.refresh({"token": "ghs_one", "expires_at": stamp(50)})
        self.assertEqual(self.auth(), {"http-basic": {"repo.example": {"username": "u", "password": "p"}},
                                       "github-oauth": {"github.com": "ghs_one"}})
        self.assertEqual((self.composer / "auth.json").stat().st_mode & 0o777, 0o600)
        # The state holds only the token's hash, never the token.
        self.assertNotIn("ghs_one", self.state.read_text())
        self.assertEqual(json.loads(self.state.read_text())["tokens"][0]["sha256"], hashlib.sha256(b"ghs_one").hexdigest())
        # No token is an argument of any command.
        self.assertFalse(any("ghs_one" in " ".join(call) for call in self.calls))

    def test_refuses_a_composer_home_inside_a_checkout_or_outside_agents_home(self):
        checkout = self.root / "srv" / "workspace"
        (checkout / ".git").mkdir(parents=True)
        for home in (checkout / "composer-home", self.root / "elsewhere", self.home / "project" / "vendor-home"):
            if home.parent.name == "project":
                (home.parent / ".git").mkdir(parents=True, exist_ok=True)
            with patch.dict(os.environ, {"COMPOSER_HOME": str(home)}):
                refusal = self.refresh({"token": "ghs_one", "expires_at": stamp(50)})
            self.assertIn("nothing is written", refusal)
            self.assertFalse((home / "auth.json").exists())
        # A link inside the home that leads out of it is refused too.
        (self.home / ".config").mkdir(exist_ok=True)
        (self.home / ".config" / "composer").symlink_to(checkout)
        self.composer = self.home / ".config" / "composer"
        self.assertIn("outside agent's home", self.refresh({"token": "ghs_one", "expires_at": stamp(50)}))
        self.assertFalse((checkout / "auth.json").exists())

    def test_refuses_when_agents_home_is_a_checkout_root_or_inside_one(self):
        self.composer = self.home / ".config" / "composer"
        for checkout in (self.home, self.root / "home"):
            (checkout / ".git").mkdir()
            refusal = self.refresh({"token": "ghs_one", "expires_at": stamp(50)})
            self.assertIn("inside a Git checkout", refusal)
            self.assertFalse((self.composer / "auth.json").exists())
            self.assertFalse(self.state.exists())
            (checkout / ".git").rmdir()

    def test_home_matches_composer_for_existing_and_new_linux_homes(self):
        self.patch.stop()
        legacy = self.home / ".composer"
        for folder in (None, legacy, self.composer):
            if folder:
                folder.mkdir(parents=True)
            found = self.names["composer_home"]()
            result = subprocess.run(["composer", "config", "--global", "home"], cwd=self.root, capture_output=True, text=True, check=True)
            self.assertEqual(found, result.stdout.strip())
            # Composer may create its chosen home during the query.
            shutil.rmtree(found, ignore_errors=True)

    def test_cleanup_precedes_the_first_composer_command_and_survives_a_failed_fetch(self):
        other = {"http-basic": {"repo.example": {"username": "u", "password": "p"}}}
        self.state.parent.mkdir(parents=True)
        for token, minutes in (("ghs_expired-with-hyphen", -1), ("invalid token", 50)):
            self.write("auth.json", {**other, "github-oauth": {"github.com": token}})
            self.state.write_text(json.dumps({"tokens": [{"sha256": self.names["digest"](token), "expires_at": stamp(minutes)}]}))

            def query(*args):
                self.assertEqual(self.auth(), other)
                return self.fake_composer(list(args))

            with patch.dict(self.names, {"composer": query}):
                self.assertIsNone(self.refresh(fail=True))
            self.assertEqual(self.auth(), other)

    def test_runtime_phar_loads_the_installation_token_and_authenticates_a_dist_download(self):
        self.patch.stop()
        recipe = PROGRAM.parents[3] / "apps/gateway/resources/machine-software/core.yaml"
        pin = json.loads(recipe.read_text())["instances"]["runtime"]["composer"]
        phar = Path(shutil.which("composer")).resolve()
        self.assertEqual(hashlib.sha256(phar.read_bytes()).hexdigest(), pin["artifacts"]["amd64"]["sha256"])
        os.environ["COMPOSER_HOME"] = str(self.composer)
        token = "ghs_synthetic-installation." + "a" * 48
        self.assertIsNone(self.refresh({"token": token, "expires_at": stamp(50)}))

        url = "http://api.github.com/repos/example/package/zipball/test"
        package = {"name": "example/package", "version": "1.0", "dist": {"type": "zip", "url": url}}
        (self.root / "composer.json").write_text(json.dumps({
            "repositories": [{"packagist.org": False}, {"type": "package", "package": package}],
            "require": {"example/package": "1.0"},
            "config": {"secure-http": False},
            "scripts": {"docs-build": "@php build.php"},
        }))
        (self.root / "build.php").write_text("<?php file_put_contents('built', 'ok');")
        archive = io.BytesIO()
        with zipfile.ZipFile(archive, "w") as dist:
            dist.writestr("package/README", "authenticated dist")

        class GitHubDist(BaseHTTPRequestHandler):
            def do_GET(handler):
                if handler.path != url or handler.headers.get("Authorization") != "token " + token:
                    handler.send_error(403)
                    return
                handler.send_response(200)
                handler.end_headers()
                handler.wfile.write(archive.getvalue())

            def log_message(handler, *args):
                pass

        with HTTPServer(("127.0.0.1", 0), GitHubDist) as proxy:
            worker = threading.Thread(target=proxy.serve_forever)
            worker.start()
            try:
                address = f"http://127.0.0.1:{proxy.server_port}"
                env = {**os.environ, "http_proxy": address, "HTTP_PROXY": address, "https_proxy": address,
                       "HTTPS_PROXY": address, "NO_PROXY": "", "no_proxy": ""}
                for command in (["dump-autoload"], ["config", "--global", "home"], ["docs-build"], ["install", "--prefer-dist"]):
                    with self.subTest(command=command):
                        result = subprocess.run([str(phar), "--no-interaction", *command], cwd=self.root, env=env,
                                                capture_output=True, text=True, timeout=30, check=False)
                        self.assertFalse(token in result.stdout or token in result.stderr, "Composer disclosed the credential")
                        self.assertEqual(result.returncode, 0)
            finally:
                proxy.shutdown()
                worker.join()
        self.assertEqual((self.root / "built").read_text(), "ok")
        self.assertEqual((self.root / "vendor/example/package/README").read_text(), "authenticated dist")

    def test_a_config_json_credential_set_after_orbits_token_stands_orbit_down_and_real_composer_uses_it(self):
        self.patch.stop()
        try:
            with patch.dict(os.environ, {"COMPOSER_HOME": str(self.composer)}):
                self.write("auth.json", {"http-basic": {"repo.example": {"username": "u", "password": "p"}}})
                self.assertIsNone(self.refresh({"token": "ghs_orbit", "expires_at": stamp(50)}))
                self.assertEqual(self.auth()["github-oauth"], {"github.com": "ghs_orbit"})
                self.write("config.json", {"config": {"github-oauth": {"github.com": "ghp_user"}}})
                self.refresh({"token": "ghs_next", "expires_at": stamp(60)})
                # Only Orbit's entry is gone, the stand-down is on record, and real Composer now selects the user's credential.
                self.assertEqual(self.auth(), {"http-basic": {"repo.example": {"username": "u", "password": "p"}}})
                self.assertIn("stood_down", json.loads(self.state.read_text()))
                shown = subprocess.run(["composer", "--no-interaction", "config", "--global", "github-oauth.github.com"],
                                       capture_output=True, text=True, timeout=60, cwd=self.root, check=True)
                self.assertEqual(shown.stdout.strip(), "ghp_user")
        finally:
            self.patch.start()

    def test_a_user_credential_set_during_the_fetch_stands_orbit_down_before_the_write(self):
        self.refresh({"token": "ghs_one", "expires_at": stamp(50)})
        self.refresh({"token": "ghs_two", "expires_at": stamp(60)},
                     during=lambda: self.write("config.json", {"config": {"github-oauth": {"github.com": "ghp_user"}}}))
        self.assertIsNone(self.auth())
        self.assertIn("stood_down", json.loads(self.state.read_text()))
        # A user entry in auth.json is never removed, even while Orbit stands down.
        self.write("auth.json", {"github-oauth": {"github.com": "ghp_in_auth"}})
        self.refresh({"token": "ghs_three", "expires_at": stamp(60)})
        self.assertEqual(self.auth(), {"github-oauth": {"github.com": "ghp_in_auth"}})

    def link_auth(self, value):
        target = self.home / "dotfiles" / "composer-auth.json"
        target.parent.mkdir()
        target.write_text(json.dumps(value))
        self.composer.mkdir(parents=True, exist_ok=True)
        (self.composer / "auth.json").symlink_to(target)
        return target

    def test_a_linked_auth_json_with_a_user_credential_in_the_global_home_stands_orbit_down(self):
        target = self.link_auth({"github-oauth": {"github.com": "ghs_left"}, "http-basic": {"r": {"username": "u", "password": "p"}}})
        self.write("config.json", {"config": {"github-oauth": {"github.com": "ghp_user"}}})
        # The user's config.json is read from the home Composer names, not from beside the link's target.
        self.assertTrue(self.module["user_credential"](str(self.composer)))
        self.state.parent.mkdir(parents=True)
        self.state.write_text(json.dumps({"tokens": [{"sha256": hashlib.sha256(b"ghs_left").hexdigest(), "expires_at": stamp(-1)}]}))
        self.refresh({"token": "ghs_one", "expires_at": stamp(50)})
        # Nothing is written or removed through the link, not even Orbit's own expired entry.
        self.assertTrue((self.composer / "auth.json").is_symlink())
        self.assertEqual(json.loads(target.read_text())["github-oauth"], {"github.com": "ghs_left"})
        self.assertEqual(json.loads(self.state.read_text())["stood_down"]["reason"], "agent's global auth.json is a link")

    def test_a_linked_auth_json_alone_stands_orbit_down_and_writes_no_token(self):
        target = self.link_auth({"bitbucket-oauth": {"x": "y"}})
        self.refresh({"token": "ghs_one", "expires_at": stamp(50)})
        self.assertTrue((self.composer / "auth.json").is_symlink())
        self.assertEqual(json.loads(target.read_text()), {"bitbucket-oauth": {"x": "y"}})
        state = json.loads(self.state.read_text())
        self.assertEqual(state["stood_down"]["reason"], "agent's global auth.json is a link")
        self.assertEqual(state["tokens"], [])

    def test_a_github_credential_in_agents_composer_auth_stands_orbit_down_and_removes_only_orbits_entry(self):
        # Composer ranks COMPOSER_AUTH above auth.json, so a github.com entry there is agent's own credential.
        self.write("auth.json", {"http-basic": {"repo.example": {"username": "u", "password": "p"}}})
        self.refresh({"token": "ghs_one", "expires_at": stamp(50)})
        self.assertEqual(self.auth()["github-oauth"], {"github.com": "ghs_one"})
        with patch.dict(os.environ, {"COMPOSER_AUTH": json.dumps({"github-oauth": {"github.com": "ghp_user"}})}):
            self.refresh({"token": "ghs_two", "expires_at": stamp(60)})
        self.assertEqual(self.auth(), {"http-basic": {"repo.example": {"username": "u", "password": "p"}}})
        self.assertEqual(json.loads(self.state.read_text())["stood_down"]["reason"],
                         "agent's own GitHub credential is set in config.json or COMPOSER_AUTH")
        # A COMPOSER_AUTH without a github.com entry is no credential for GitHub: Orbit writes again.
        with patch.dict(os.environ, {"COMPOSER_AUTH": json.dumps({"bearer": {"repo.example": "b"}})}):
            self.refresh({"token": "ghs_three", "expires_at": stamp(60)})
        self.assertEqual(self.auth()["github-oauth"], {"github.com": "ghs_three"})

    def test_never_overrides_agents_own_credential_from_auth_or_config(self):
        self.write("config.json", {"config": {"github-oauth": {"github.com": "ghp_in_config"}}})
        self.refresh({"token": "ghs_one", "expires_at": stamp(50)})
        self.assertIsNone(self.auth())
        (self.composer / "config.json").unlink()
        self.write("auth.json", {"github-oauth": {"github.com": "ghp_in_auth"}})
        self.refresh({"token": "ghs_one", "expires_at": stamp(50)})
        self.assertEqual(self.auth(), {"github-oauth": {"github.com": "ghp_in_auth"}})

    def test_an_update_made_during_the_fetch_wins(self):
        self.refresh({"token": "ghs_one", "expires_at": stamp(50)})
        self.refresh({"token": "ghs_two", "expires_at": stamp(60)},
                     during=lambda: self.write("auth.json", {"github-oauth": {"github.com": "ghp_set_meanwhile"}}))
        self.assertEqual(self.auth(), {"github-oauth": {"github.com": "ghp_set_meanwhile"}})

    def test_replaces_and_removes_only_its_own_expired_token_even_when_the_fetch_fails(self):
        self.write("auth.json", {"bitbucket-oauth": {"x": "y"}})
        self.refresh({"token": "ghs_one", "expires_at": stamp(50)})
        self.refresh({"token": "ghs_two", "expires_at": stamp(60)})
        self.assertEqual(self.auth()["github-oauth"], {"github.com": "ghs_two"})
        self.refresh(fail=True)
        self.assertEqual(self.auth()["github-oauth"], {"github.com": "ghs_two"})
        state = json.loads(self.state.read_text())
        state["tokens"][0]["expires_at"] = stamp(-1)
        self.state.write_text(json.dumps(state))
        self.refresh(fail=True)
        self.assertEqual(self.auth(), {"bitbucket-oauth": {"x": "y"}})

    def test_a_full_disk_on_the_state_write_writes_nothing_and_the_next_run_recovers(self):
        self.refresh({"token": "ghs_one", "expires_at": stamp(50)})
        real = os.open

        def full(path, flags, mode=0o777, **kwargs):
            if str(path).startswith(str(self.state)):
                raise OSError(errno.ENOSPC, "No space left on device")
            return real(path, flags, mode, **kwargs)

        with patch("os.open", full):
            self.refresh({"token": "ghs_two", "expires_at": stamp(60)})
        # The credential stays Orbit's last recorded token, and no partial state is left.
        self.assertEqual(self.auth(), {"github-oauth": {"github.com": "ghs_one"}})
        self.assertEqual([p.name for p in self.state.parent.iterdir()], ["github-token.json"])
        self.refresh({"token": "ghs_three", "expires_at": stamp(60)})
        self.assertEqual(self.auth(), {"github-oauth": {"github.com": "ghs_three"}})
        # A token whose hash is anywhere in the history is Orbit's: after an interrupted credential write, it still rotates.
        self.write("auth.json", {"github-oauth": {"github.com": "ghs_one"}})
        self.refresh({"token": "ghs_four", "expires_at": stamp(60)})
        self.assertEqual(self.auth(), {"github-oauth": {"github.com": "ghs_four"}})

    def test_refuses_an_answer_without_a_valid_unexpired_token(self):
        for data in ({"token": "ghs_x", "expires_at": stamp(-5)}, {"token": "bad token", "expires_at": stamp(50)}, None):
            self.refresh(data)
            self.assertIsNone(self.auth())
            self.assertFalse(self.state.exists())


if __name__ == "__main__":
    unittest.main()
