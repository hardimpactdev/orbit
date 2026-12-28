"""Unit tests for check_naming_audit.py on small synthetic repositories, and its lists on this one."""

import contextlib
import io
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check_naming_audit as audit  # noqa: E402


class Tree(unittest.TestCase):
    """A Git repository in a temporary folder."""

    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        subprocess.run(["git", "init", "-q", self.root], check=True)

    def write(self, files):
        for path, text in files.items():
            file = self.root / path
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_bytes(text if isinstance(text, bytes) else text.encode())
        subprocess.run(["git", "add", "-A"], cwd=self.root, check=True)

    def audit(self, files, permitted=None, allowed=(), required=(), migrations=()):
        """The audit of `files`; `permitted` is {path: {symbol: uses}}."""
        self.write(files)
        exceptions = {"kept": {"reason": "a test", "files": permitted}} if permitted else {}
        return audit.Audit(self.root, allowed, required, exceptions, migrations)

    def refused(self, *args, **kwargs):
        return [v.split(" uses")[0] for v in self.audit(*args, **kwargs).new_names()]

    def rule(self, text):
        """The rule that refuses `text`, or None."""
        names = [audit.RULES[int(m.lastgroup[1:])] for m in audit.matches(text)]
        return names[0] if names else None


class RetiredNames(Tree):
    def test_every_retired_name_is_refused(self):
        for rule, texts in {
            "gateway": ("gateway", "Gateways", "orbit-gateway", "gateway.orbit", "GatewayError", "OrbitGateway",
                        "gateway_url", "ORBIT_GATEWAY_HOSTS", "/api/v1/gateway/status", "orbit-nats-user:gateway"),
            "station": ("station", "Stations", "agent-station", "AgentStation", "StationPin", "station_zip", "STATION_SHA"),
            "commander": ("Commander", "commander-ios", "Commander.app", "CommanderBundleOpts"),
            "technician": ("Technician", "technician-darwin-arm64", "DarwinTechnician"),
            "factory": ("Factory", "Factories", "FactoryPortal", "factory_portal", "factory-portal", "Factory Portal",
                        "ext-factory", "orbit-ext-factory", "factory_project_settings", "fold_factory_tables", "factory.finding_too_large",
                        "ORBIT_FACTORY_URL"),
            "t3": ("t3code", "T3CODE_HOME", "T3_ACP", "t3", "T3", "t3.service", "com.t3tools.x", "t3-thread://v2/a",
                   "t3code://x", "t3code-dev://x", "/.t3/", "x-t3-protocol"),
            "conn-bundle": ("com.nckrtl.conn", "com.nckrtl.conn.dev", "com.nckrtl.conn-server",
                            "com.nckrtl.remote-control", "com.nckrtl.ConnTests", "dev.conn.gpui"),
            "conn-screen": ("ConnScreen", "conn-screen", "CONN_SCREEN_SOCKET"),
            "conn-gpui": ("Conn GPUI", "conn_gpui_macos", "ConnApp"),
            "orbit-app": ("OrbitApp", "OrbitApp.swift"),
            "orbit-agent-bundle": ("dev.hardimpact.orbit-agent",),
        }.items():
            for text in texts:
                with self.subTest(text):
                    self.assertEqual(self.rule(f"x = {text};"), rule)
        self.assertEqual(set(audit.RETIRED), {
            "gateway", "station", "commander", "technician", "factory", "t3", "conn-bundle", "conn-screen", "conn-gpui",
            "orbit-app", "orbit-agent-bundle"})

    def test_words_that_only_contain_a_retired_name_pass(self):
        for text in ("attestation", "CleanupAttestation", "ATTESTATION", "workstation", "stationary", "uint32", "u32",
                     "utf32", "at3", "t30", "t3x", "default_factory", "cef_scheme_handler_factory_t", "message-factory", "satisfactory", "OrbitAppearance",
                     "FfiOrbitAppearanceMode", "commanded", "com.nckrtl.operator", "com.nckrtl.vault.mac", "VMPal",
                     "org.cef.framework", "hub.orbit", "orbit-agent", "dev.hardimpact.orbit.agent", "conn-server",
                     "ConnAppearance"):
            with self.subTest(text):
                self.assertIsNone(self.rule(f"x = {text};"))

    def test_a_new_name_names_its_file_line_and_rule(self):
        result = self.audit({"src/a.rs": "fn ok() {}\nlet station_pin = 1;\nlet b = station_pin;\n"})
        self.assertEqual(len(result.violations()), 1)
        self.assertIn("src/a.rs:2,3: `station_pin` uses a retired name (station)", result.violations()[0])

    def test_file_names_workflows_and_skills_are_read(self):
        found = self.audit({"src/gateway.rs": "", ".github/workflows/ci.yml": "name: Station",
                            ".agents/skills/x/SKILL.md": "Ask Technician"}).violations()
        self.assertEqual([v.split(":")[0] for v in found],
                         [".agents/skills/x/SKILL.md", ".github/workflows/ci.yml", "src/gateway.rs"])

    def test_a_name_after_other_bytes_is_found_and_a_binary_file_is_not_read(self):
        result = self.audit({"a.md": "İstanbul ünïcode → Commander\n", "b.bin": b"\0Commander"})
        self.assertEqual([v.split(" ")[0] for v in result.violations()], ["a.md:1:"])

    def test_the_name_of_a_symbolic_link_is_read_and_its_target_is_not(self):
        outside = self.root.parent / f"{self.root.name}-outside"
        outside.write_text("Station")
        self.addCleanup(outside.unlink)
        (self.root / "commander-guide.md").symlink_to("guide.md")
        (self.root / "notes.md").symlink_to(outside)
        (self.root / "lost-gateway.md").symlink_to("nowhere.md")
        self.assertEqual(self.refused({"guide.md": "fine"}), ["commander-guide.md: `commander-guide`", "lost-gateway.md: `lost-gateway`"])

    def test_a_file_with_an_open_merge_conflict_is_read_once(self):
        git = ["git", "-c", "user.name=t", "-c", "user.email=t@example.test"]
        self.write({"a.rs": "one\n"})
        subprocess.run([*git, "commit", "-qm", "base"], cwd=self.root, check=True)
        side = subprocess.run([*git, "commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "x"], cwd=self.root, check=True,
                              capture_output=True, text=True).stdout.strip()
        self.write({"a.rs": "two\n"})
        subprocess.run([*git, "commit", "-qm", "ours"], cwd=self.root, check=True)
        ours = subprocess.run(["git", "rev-parse", "HEAD"], cwd=self.root, check=True, capture_output=True, text=True).stdout.strip()
        subprocess.run([*git, "checkout", "-q", side], cwd=self.root, check=True)
        self.write({"a.rs": "Station\n"})
        subprocess.run([*git, "commit", "-qm", "theirs"], cwd=self.root, check=True)
        self.assertNotEqual(subprocess.run([*git, "merge", "-q", ours], cwd=self.root, capture_output=True).returncode, 0)
        self.assertEqual(audit.tracked(self.root), ["a.rs"])

    def test_untracked_non_ignored_files_fail_without_corrupting_debt_or_shrink(self):
        self.write({
            ".gitignore": "ignored/\n*.ignored\n",
            "a.md": "fine",
            audit.EXCEPTIONS: json.dumps({
                "kept": {"reason": "a test", "files": {"gone.rs": {"Commander": 1}}},
            }),
        })
        allow_exceptions = audit.Allow("exceptions file", paths=(audit.EXCEPTIONS,))
        # Gitignored files stay ignored.
        (self.root / "ignored").mkdir()
        (self.root / "ignored/commander.md").write_text("Commander Station")
        (self.root / "skip.ignored").write_text("Commander")
        self.assertEqual(audit.Audit(self.root, (allow_exceptions,), (), {}).violations(), [])

        # Non-ignored untracked files fail on retired names in content and path, while allowed symbols pass.
        (self.root / "gone.rs").write_text("Commander\nBAD_GATEWAY\n")
        (self.root / "station_new.rs").write_text("ok\n")
        http = (allow_exceptions, audit.Allow("HTTP", ("BAD_GATEWAY",)))
        result = audit.Audit(self.root, http, ())
        self.assertEqual([v.split(" uses")[0] for v in result.new_names()], [
            "gone.rs:1: `Commander`",
            "station_new.rs: `station_new`",
        ])
        # Untracked files never satisfy `ALLOWED` or `naming-exceptions.json` debt entries.
        self.assertEqual(len(result.stale()), 2)
        self.assertTrue(any("gone.rs has `Commander` 0 times, not 1" in s for s in result.stale()), result.stale())
        self.assertTrue(any('the exception "HTTP" matches nothing' in s for s in result.stale()), result.stale())

        # `--shrink` still drops stale tracked exceptions even when an untracked file has the same path and symbol.
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()) as err:
            code = audit.main(["--root", str(self.root), "--shrink"])
        self.assertEqual(code, 1)
        self.assertEqual(json.loads((self.root / audit.EXCEPTIONS).read_text()), {})
        self.assertIn("gone.rs:1: `Commander` uses a retired name (commander)", err.getvalue())
        self.assertIn("station_new.rs: `station_new` uses a retired name (station)", err.getvalue())


class Exceptions(Tree):
    HTTP = (audit.Allow("HTTP", ("GATEWAY_TIMEOUT", "Bad Gateway", "icon=gateway", "bridge_gateway")),)

    def test_a_symbol_exception_is_the_whole_identifier(self):
        for text in ("StatusCode::GATEWAY_TIMEOUT", '"502 Bad Gateway"', "%% lane G icon=gateway pill=x", "s.bridge_gateway()"):
            with self.subTest(text):
                self.assertEqual(self.refused({"a.rs": text}, allowed=self.HTTP), [])
        for text, symbol in (("ORBIT_GATEWAY_TIMEOUT_MS", "ORBIT_GATEWAY_TIMEOUT_MS"), ("GATEWAY_TIMEOUT_MS", "GATEWAY_TIMEOUT_MS"),
                             ("my_bridge_gateway", "my_bridge_gateway"), ("bridge_gateway-url", "bridge_gateway-url"),
                             ("Bad GatewayError", "GatewayError"), ("icon=gateway-2", "gateway-2")):
            with self.subTest(text):
                self.assertEqual(self.refused({"a.rs": text}, allowed=self.HTTP), [f"a.rs:1: `{symbol}`"])

    def test_the_permanent_symbols_are_whole_identifiers_too(self):
        for text in ("ORBIT_GATEWAY_TIMEOUT_MS", "HUB_BAD_GATEWAY", "OrbitAppCommits", "com.nckrtl.conn.iosx", "bridge_gateways",
                     "factory.generateLocators", "factory.clone", "T3KYIzoZg2"):
            with self.subTest(text):
                self.assertEqual(len(self.refused({"a.rs": text}, allowed=audit.ALLOWED)), 1)

    def test_provenance_samples_and_fixtures_have_no_exceptions(self):
        """A former name in one of them is refused under the real lists; only the third-party symbols pass."""
        exceptions = audit.load_exceptions(audit.ROOT)
        self.assertEqual(set(exceptions) & {"sources", "data", "samples"}, set())
        files = {
            "conn/tools/design-labs/lab-ios/src/data/taskDetails.ts": 'workspace: "orbit-gateway"',
            "docs/flows/instance/wake.mmd": "%% source: feat/gateway-rust-migration",
            "tools/sequence-diagram/test/fixtures/flowchart/real1.mmd": 'subgraph sg1["Gateway"]',
        }
        third_party = {"injected.js": "factory.generateLocator(base); factory.chainLocators(tokens)",
                       "bun.lock": '"sha512-K5/T3KYIzoZg+9V1Eiu0zuA=="'}
        self.write({**files, **third_party})
        found = audit.Audit(self.root, audit.ALLOWED, (), exceptions, ()).new_names()
        self.assertEqual([v.split(" uses")[0] for v in found], [
            "conn/tools/design-labs/lab-ios/src/data/taskDetails.ts:1: `orbit-gateway`",
            "docs/flows/instance/wake.mmd:1: `gateway-rust-migration`",
            "tools/sequence-diagram/test/fixtures/flowchart/real1.mmd:1: `Gateway`"])

    def test_an_exception_that_matches_nothing_is_refused(self):
        found = self.audit({"a.rs": "hub"}, allowed=(audit.Allow("old", paths=("a.rs",)),)).violations()
        self.assertEqual(len(found), 1)
        self.assertIn('the exception "old" matches nothing', found[0])

    def test_no_exception_covers_a_folder(self):
        recordings = {"conn/apps/server/fixtures/sessions/*.ndjson", *(
            f"conn/apps/server/crates/conn-provider-{p}/testdata/*" for p in ("acp", "codex", "claude"))}
        paths = {path for allowed in audit.ALLOWED for path in allowed.paths}
        self.assertEqual({path for path in paths if "*" in path}, recordings)
        for path in sorted(paths - recordings):
            self.assertTrue((audit.ROOT / path).is_file(), path)

    def test_only_the_listed_migrations_may_carry_a_former_name(self):
        folder = "crates/ext-tasks/database/migrations"
        old, new = "2026_12_09_960000_factory_settings", "2026_12_27_960000_factory_jobs"
        listed = (f"{folder}/{old}.rs",)
        allowed = (audit.Allow("migrations", paths=listed),)
        files = {f"{folder}/{old}.rs": "create table factory_settings", "src/db.rs": f'run("{old}")'}
        self.assertEqual(self.refused(files, allowed=allowed, migrations=listed), [])
        # A new one follows the names around it: its file and each reference to it fail, with a clean body.
        files = {f"{folder}/{new}.rs": "create table jobs", "src/app.rs": f'run("{new}")'}
        self.assertEqual(self.refused(files, allowed=allowed, migrations=listed), [
            f"{folder}/{new}.rs: `{new}`", f"src/app.rs:1: `{new}`"])
        self.assertNotIn(f"{folder}/{new}.rs", audit.MIGRATIONS)


class Counted(Tree):
    FILES = {"ci.yml": "name: Conn GPUI checks\n"}
    PERMITTED = {"ci.yml": {"Conn GPUI": 1}}

    def test_a_further_use_in_a_listed_file_fails(self):
        self.assertEqual(self.audit(self.FILES, self.PERMITTED).violations(), [])
        found = self.audit({"ci.yml": "name: Conn GPUI checks\n  - name: Conn GPUI build\n"}, self.PERMITTED).violations()
        self.assertEqual(len(found), 1)
        self.assertIn("ci.yml:1,2: `Conn GPUI` uses a retired name (conn-gpui) 2 times where 1 may stay", found[0])

    def test_a_listed_symbol_holds_for_its_file_and_itself(self):
        self.assertEqual(self.refused({**self.FILES, "b.yml": "Conn GPUI"}, self.PERMITTED), ["b.yml:1: `Conn GPUI`"])
        (self.root / "b.yml").unlink()
        self.assertEqual(self.refused({"ci.yml": "Conn GPUI Station"}, self.PERMITTED), ["ci.yml:1: `Station`"])

    def test_a_count_shrinks_and_never_grows(self):
        self.write({"a.rs": "gateway_url; gateway_url; Station; Station", audit.EXCEPTIONS: json.dumps({"kept": {
            "reason": "a test", "files": {"a.rs": {"gateway_url": 3, "Station": 1, "gone_gateway": 1}, "gone.rs": {"T3": 1}}}})})
        self.assertEqual(len(audit.Audit(self.root, (), ()).stale()), 3)
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()) as err:
            code = audit.main(["--root", str(self.root), "--shrink"])
        kept = json.loads((self.root / audit.EXCEPTIONS).read_text())
        self.assertEqual(kept, {"kept": {"reason": "a test", "files": {"a.rs": {"Station": 1, "gateway_url": 2}}}})
        # The use beyond its count is still refused.
        self.assertEqual(code, 1)
        self.assertIn("a.rs:1,1: `Station` uses a retired name (station) 2 times where 1 may stay", err.getvalue())

    def test_every_listed_exception_has_a_reason_and_an_exact_file(self):
        for key, group in audit.load_exceptions(audit.ROOT).items():
            self.assertGreater(len(group["reason"]), 20, key)
            for path, symbols in group["files"].items():
                self.assertNotIn("*", path)
                self.assertTrue(all(isinstance(n, int) and n > 0 for n in symbols.values()), path)


class CurrentNames(Tree):
    def test_a_lost_identifier_is_refused(self):
        required = (("dev.hardimpact.conn", "a.rs", 'id: "dev.hardimpact.conn"'),)
        self.assertEqual(self.audit({"a.rs": 'id: "dev.hardimpact.conn"'}, required=required).violations(), [])
        # Neither a longer name nor a comment stands in for it.
        for text in ('id: "dev.hardimpact.conn.server"', '// dev.hardimpact.conn\nid: "x"'):
            with self.subTest(text):
                found = self.audit({"a.rs": text}, required=required).violations()
                self.assertEqual(len(found), 1)
                self.assertIn("a.rs: the current identifier `dev.hardimpact.conn` is gone", found[0])
        subprocess.run(["git", "rm", "-qf", "a.rs"], cwd=self.root, check=True)
        self.assertEqual(len(self.audit({}, required=required).violations()), 1)

    def test_every_required_identifier_is_noticed_when_it_goes(self):
        for name, path, text in audit.REQUIRED:
            with self.subTest(name):
                if name != "orbit.agent.":  # built from two parts, tested below
                    self.assertIn(name.rstrip("/."), text)
                source = audit.read_text(audit.ROOT / path)
                self.write({path: source.replace(text, "")})
                self.assertEqual(len(audit.Audit(self.root, (), ((name, path, text),), {}).missing()), 1)
                self.write({path: source})
                self.assertEqual(audit.Audit(self.root, (), ((name, path, text),), {}).missing(), [])
                (self.root / path).unlink()

    def test_the_default_subject_needs_its_prefix_and_its_formatter(self):
        """Either part alone changes `orbit.agent.`, also when the expected subjects in the crate's tests change with it."""
        parts = tuple(r for r in audit.REQUIRED if r[0] == "orbit.agent.")
        (path,) = {path for _, path, _ in parts}
        source = audit.read_text(audit.ROOT / path)
        self.assertEqual(self.audit({path: source}, required=parts).missing(), [])
        for old, new in (('DEFAULT_SUBJECT_PREFIX: &str = "orbit"', 'DEFAULT_SUBJECT_PREFIX: &str = "fleet"'),
                         ("{prefix}.agent.{node}.orders", "{prefix}.node.{node}.orders")):
            with self.subTest(new):
                self.assertIn(old, source)
                changed = source.replace(old, new).replace('"orbit.agent.local.orders"', '"fleet.agent.local.orders"')
                found = self.audit({path: changed}, required=parts).missing()
                self.assertEqual(len(found), 1)
                self.assertIn("the current identifier `orbit.agent.` is gone", found[0])

    def test_the_task_link_is_required_where_the_hub_writes_it(self):
        """The Mac app's tests hold the link as well: they stay as they are when the Hub stops writing it."""
        (link,) = [r for r in audit.REQUIRED if r[0] == "orbit://task/"]
        self.assertEqual(link[1], "crates/ext-tasks/src/tasks.rs")
        source = audit.read_text(audit.ROOT / link[1])
        opened = {"conn/apps/gpui/crates/conn-app/src/ui_tests/panels_takeover.rs": 'handle_deep_link("orbit://task/42")'}
        self.assertEqual(self.audit({**opened, link[1]: source}, required=(link,)).missing(), [])
        cut = source.replace("(orbit://task/{id})", "(https://hub.orbit/tasks/{id})")
        self.assertEqual(len(self.audit({**opened, link[1]: cut}, required=(link,)).missing()), 1)

    def test_orbit_agent_and_conn_are_required_and_not_retired(self):
        self.assertEqual({name for name, _, _ in audit.REQUIRED}, {
            "orbit-agent", "dev.hardimpact.orbit.agent", "/nodes/{node}/agent", "orbit.agent.", "ORBIT_AGENT_",
            "conn-server", "dev.hardimpact.conn", "/api/v1/conn/", "ext-conn", "conn-panel.json", "mcp__conn__",
            "conn://thread/", "orbit://document/", "orbit://task/"})
        for name, _, _ in audit.REQUIRED:
            self.assertIsNone(self.rule(name), name)


if __name__ == "__main__":
    unittest.main()
