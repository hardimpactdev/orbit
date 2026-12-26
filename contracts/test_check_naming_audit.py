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

    def audit(self, files, debt=None, allowed=(), required=()):
        self.write(files)
        return audit.Audit(self.root, allowed=allowed, required=required, debt=debt or {})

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
        self.assertIn("src/a.rs:2: `station_pin` uses a retired name (station)", result.violations()[0])

    def test_file_names_workflows_and_skills_are_read(self):
        found = self.audit({"src/gateway.rs": "", ".github/workflows/ci.yml": "name: Station",
                            ".agents/skills/x/SKILL.md": "Ask Technician"}).violations()
        self.assertEqual([v.split(":")[0] for v in found],
                         [".agents/skills/x/SKILL.md", ".github/workflows/ci.yml", "src/gateway.rs"])

    def test_a_name_after_other_bytes_is_found_and_a_binary_file_is_not_read(self):
        result = self.audit({"a.md": "İstanbul ünïcode → Commander\n", "b.bin": b"\0Commander"})
        self.assertEqual([v.split(" ")[0] for v in result.violations()], ["a.md:1:"])

    def test_untracked_files_are_not_read(self):
        result = self.audit({"a.md": "fine"})
        (self.root / "b.md").write_text("Commander")
        self.assertEqual(audit.Audit(self.root, allowed=(), required=(), debt={}).violations(), result.violations())


class Exceptions(Tree):
    def test_an_exception_holds_for_its_symbol_and_its_file_alone(self):
        allowed = (audit.Allow("route", ("a.rs",), "gateway", audit.only("gateway")),
                   audit.Allow("bridge", symbol="bridge_gateway", rules=audit.only("gateway")))
        files = {"a.rs": "gateway", "b.rs": "bridge_gateway"}
        self.assertEqual(self.audit(files, allowed=allowed).violations(), [])
        files = {"a.rs": "gateway Station", "b.rs": "bridge_gateway gateway"}
        self.assertEqual([v.split(" uses")[0] for v in self.audit(files, allowed=allowed).violations()],
                         ["a.rs:1: `Station`", "b.rs:1: `gateway`"])

    def test_an_exception_that_matches_nothing_is_refused(self):
        found = self.audit({"a.rs": "hub"}, allowed=(audit.Allow("old", ("a.rs",)),)).violations()
        self.assertEqual(len(found), 1)
        self.assertIn('the exception "old" matches nothing', found[0])

    def test_a_reference_to_a_migration_passes_only_while_that_migration_exists(self):
        stem = "2026_12_09_960000_factory_settings"
        reference = {"src/db.rs": f'run("{stem}")'}
        self.assertEqual(self.audit({**reference, f"x/migrations/{stem}.rs": ""}).new_names(), [])
        (self.root / f"x/migrations/{stem}.rs").unlink()
        self.assertEqual(len(self.audit({"src/db.rs": 'run("2026_12_09_960000_factory.other")'}).new_names()), 1)

    def test_no_exception_covers_a_folder(self):
        recordings = {"conn/apps/server/fixtures/sessions/*.ndjson", *(
            f"conn/apps/server/crates/conn-provider-{p}/testdata/*" for p in ("acp", "codex", "claude"))}
        paths = {path for allowed in audit.ALLOWED for path in allowed.paths}
        self.assertEqual({path for path in paths if "*" in path}, recordings)
        for path in sorted(paths - recordings):
            self.assertTrue((audit.ROOT / path).is_file(), path)


class Debt(Tree):
    FILES = {"a.rs": "let gateway_url = 1; let gateway_url2 = 2;"}

    def test_a_listed_symbol_passes_in_its_file_alone(self):
        debt = {"a.rs": ["gateway_url", "gateway_url2"]}
        self.assertEqual(self.audit(self.FILES, debt).violations(), [])
        self.assertEqual([v.split(" uses")[0] for v in self.audit({"b.rs": "gateway_url"}, debt).violations()],
                         ["b.rs:1: `gateway_url`"])

    def test_the_list_shrinks_and_never_grows(self):
        self.write({**self.FILES, audit.DEBT: json.dumps({"a.rs": ["gateway_url", "gone_gateway"], "gone.rs": ["Station"]})})
        self.assertEqual(len(audit.Audit(self.root, allowed=(), required=()).stale()), 2)
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()) as err:
            code = audit.main(["--root", str(self.root), "--shrink"])
        self.assertEqual(json.loads((self.root / audit.DEBT).read_text()), {"a.rs": ["gateway_url"]})
        # The name that was never listed is still refused.
        self.assertEqual(code, 1)
        self.assertIn("a.rs:1: `gateway_url2` uses a retired name", err.getvalue())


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
                self.assertIn(name.rstrip("/."), text)
                source = audit.read_text(audit.ROOT / path)
                self.write({path: source.replace(text, "")})
                self.assertEqual(len(audit.Audit(self.root, (), ((name, path, text),), {}).missing()), 1)
                self.write({path: source})
                self.assertEqual(audit.Audit(self.root, (), ((name, path, text),), {}).missing(), [])
                (self.root / path).unlink()

    def test_orbit_agent_and_conn_are_required_and_not_retired(self):
        self.assertEqual({name for name, _, _ in audit.REQUIRED}, {
            "orbit-agent", "dev.hardimpact.orbit.agent", "/nodes/{node}/agent", "orbit.agent.", "ORBIT_AGENT_",
            "conn-server", "dev.hardimpact.conn", "/api/v1/conn/", "ext-conn", "conn-panel.json", "mcp__conn__",
            "conn://thread/", "orbit://document/", "orbit://task/"})
        for name, _, _ in audit.REQUIRED:
            self.assertIsNone(self.rule(name), name)


if __name__ == "__main__":
    unittest.main()
