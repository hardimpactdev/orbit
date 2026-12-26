"""Unsupported Hub calls from Conn (Conn Desktop and iPhone) and Station (Conn Server).

Each case edits a sparse temp copy (`callers.py files`) of the real sources: a production-shaped
caller file inside a scanned root, never a test path or dev scope, gains or loses a call to the
Orbit Hub, and callers.json gains a gap row with a valid retirement owner and reason. A row
alone must never admit a new unsupported call: only the reviewed, exact baseline of existing gaps
does, and it fails when one of its call sites disappears. Uses only callers.py's public functions
(`inputs`, `load`, `scan`, `in_scope`, `is_test_path`, `inventory`, `document_from`). Run from the
repository root:

    python3 -I contracts/hub-inventory/test_production_hub.py
"""

from __future__ import annotations

import importlib.util
import json
import shutil
import tempfile
import unittest
from unittest import mock
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
spec = importlib.util.spec_from_file_location("callers", HERE / "callers.py")
callers = importlib.util.module_from_spec(spec)
spec.loader.exec_module(callers)
# 3L removed conn-orbit's test-only panels helper; the stale-exception test plants test_callers'
# copy of it with its row, baseline entry, Conn decision and non-call classification.
if __package__:
    from . import test_callers as fixture
else:  # Running this file directly under python3 -I.
    fixture_spec = importlib.util.spec_from_file_location("test_callers_fixture", HERE / "test_callers.py")
    fixture = importlib.util.module_from_spec(fixture_spec)
    fixture_spec.loader.exec_module(fixture)

ORBIT_LINK = "conn/apps/server/crates/conn-server/src/orbit_link.rs"
PANELS = "conn/crates/conn-orbit/src/panels.rs"
TOOLBAR_BEACON = "conn/apps/gpui/crates/conn-web-toolbar/src/beacon.rs"
CONN_SERVER_SLEEP = "conn/apps/server/crates/conn-server/src/sleeper.rs"
CONN_SERVER_FIXTURE = "conn/apps/server/crates/conn-server/tests/fixtures/sleeper.rs"
CONN_ORBIT_CLIENT = "conn/crates/conn-orbit/src/client.rs"
RETIREMENT = {"owner": "Conn Server (Conn Server retirements)", "decision": "a reviewer's guess",
              "reason": "a new call the Hub does not serve, written down with a plausible owner"}


def problems(root: Path) -> list[str]:
    calls, other, loose = callers.inventory(root, callers.document_from(root))
    return [p for r in calls + other for p in r["problems"]] + loose


class Production(unittest.TestCase):
    """The checked-in tree: real supported callers pass, and the existing gaps are exactly these."""

    @classmethod
    def setUpClass(cls):
        cls.doc, (cls.calls, cls.other, cls.loose) = fixture.checkout()

    def test_the_real_tree_passes_with_a_supported_caller(self):
        found = [p for r in self.calls + self.other for p in r["problems"]] + self.loose
        self.assertEqual(found, [])
        resolve = [c for c in self.calls if (c["method"], c["path"]) == ("GET", "/api/v1/instances/resolve")
                   and c["kind"] != "allowlist"]
        self.assertEqual([(c["client"], c["status"], c["id"]) for c in resolve],
                         [("Desktop web toolbar", "supported", "instance-resolve")])

    def test_the_existing_gaps_and_their_call_sites(self):
        gaps = sorted((c["client"], c["method"], callers.shape(c["path"]), c["status"],
                       c["source"].rsplit(":", 1)[0])
                      for c in self.calls if c["status"] in callers.GAP_STATUSES)
        # 2D-4 removed the iPhone's push registration, the last gap of a Hub client. The one left reads the status of
        # a nested fleet whose kept inner runtime is from before the Hub's routes moved.
        self.assertEqual(gaps, [("orbit-agent nested fleet (inner Hub)", "GET", "/api/v1/gateway/status",
                                 "retirement-candidate", "crates/agent/src/executor/instance/fleet.rs")])
        self.assertFalse([c for c in self.calls if c["path"].startswith("/api/v1/conn/me/push")])
        self.assertEqual(callers.lookup(self.doc, "GET", "/api/v1/instances/resolve")[0]["id"],
                         "instance-resolve")


class NewUnsupportedCalls(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls._input_files = [(rel, (ROOT / rel).read_bytes()) for rel in callers.inputs(ROOT)]

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="production-hub-"))
        for rel, content in self._input_files:
            dst = self.tmp / rel
            dst.parent.mkdir(parents=True, exist_ok=True)
            dst.write_bytes(content)

    def tearDown(self):
        shutil.rmtree(self.tmp)

    def edit(self, rel: str, old: str, new: str) -> None:
        path = self.tmp / rel
        text = path.read_text()
        self.assertEqual(text.count(old), 1, f"{old!r} in {rel}")
        path.write_text(text.replace(old, new))

    def add(self, rel: str, text: str) -> None:
        path = self.tmp / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def rows(self, change) -> None:
        path = self.tmp / callers.DATA
        data = json.loads(path.read_text())
        change(data["rows"])
        path.write_text(json.dumps(data))

    def gap_row(self, consumer: str, rel: str, kind: str, method: str, shape: str,
                status: str = "retirement-candidate") -> None:
        row = {"consumer": consumer, "file": rel,
               "site": {"kind": kind, "method": method, "shape": shape}, "status": status,
               "owner": "none: docs/openapi.json does not serve it", "retirement": RETIREMENT}
        self.rows(lambda rows: rows.append(row))

    def assert_production_site(self, rel: str, method: str, shape: str) -> None:
        """The caller is real evidence: a scanned, shipped file whose new site the scanner reads."""
        data = callers.load(self.tmp)
        self.assertFalse(callers.is_test_path(rel), rel)
        self.assertTrue(callers.in_scope(rel, [{"path": r} for r in data["roots"]]), rel)
        self.assertFalse(callers.in_scope(rel, data["dev_scope"]), rel)
        sites = [s for s in callers.scan(self.tmp, data)
                 if s["file"] == rel and s["method"] == method and s["shape"] == shape]
        self.assertTrue(sites, f"{method} {shape} not discovered in {rel}")
        self.assertFalse(any(s["test"] for s in sites), sites)

    def assert_rejected(self, consumer: str, method: str, path: str, rel: str) -> None:
        found = problems(self.tmp)
        named = [p for p in found if consumer in p and f"{method} {path}" in p and rel in p]
        self.assertTrue(named, f"no problem names {consumer} {method} {path} at {rel}: {found}")

    def test_the_sparse_copy_passes(self):
        self.assertEqual(problems(self.tmp), [])

    def test_a_helper_built_conn_server_call_with_a_retirement_row(self):
        # OrbitLink::list reads its argument with GET (callers.json `methods`).
        self.edit(ORBIT_LINK, 'self.list("/api/v1/instances"))?;',
                  'self.list("/api/v1/instances"), self.list("/api/v1/sleepers"))?;')
        self.assert_production_site(ORBIT_LINK, "GET", "/api/v1/sleepers")
        self.gap_row("conn-server orbit_link", ORBIT_LINK, "literal", "GET", "/api/v1/sleepers")
        self.assert_rejected("conn-server orbit_link", "GET", "/api/v1/sleepers", ORBIT_LINK)

    def test_a_new_unknown_literal_in_a_new_conn_server_file(self):
        self.add(CONN_SERVER_SLEEP, 'pub async fn sleep(link: &Link, id: &str) {\n'
                 '    let _ = link.send("POST", format!("/api/v1/instances/{id}/hibernate")).await;\n}\n')
        self.assert_production_site(CONN_SERVER_SLEEP, "POST", "/api/v1/instances/{}/hibernate")
        self.gap_row("conn-server sleeper", CONN_SERVER_SLEEP, "literal", "POST",
                     "/api/v1/instances/{}/hibernate")
        self.assert_rejected("conn-server sleeper", "POST", "/api/v1/instances/{}/hibernate",
                             CONN_SERVER_SLEEP)

    def test_a_wrong_method_on_a_served_path(self):
        # GET and POST /api/v1/instances are served; DELETE is not, and is not collapsed into them.
        self.add(CONN_SERVER_SLEEP, 'pub async fn purge(link: &Link) {\n'
                 '    let _ = link.send("DELETE", "/api/v1/instances").await;\n}\n')
        self.assert_production_site(CONN_SERVER_SLEEP, "DELETE", "/api/v1/instances")
        self.gap_row("conn-server sleeper", CONN_SERVER_SLEEP, "literal", "DELETE", "/api/v1/instances")
        self.assert_rejected("conn-server sleeper", "DELETE", "/api/v1/instances", CONN_SERVER_SLEEP)

    def test_a_literal_segment_where_the_api_has_a_parameter(self):
        # GET /api/v1/tasks/{task} is served; `latest` is a literal, not a task id.
        self.add(CONN_SERVER_SLEEP, 'pub async fn latest(link: &Link) {\n'
                 '    let _ = link.send("GET", "/api/v1/tasks/latest/summary").await;\n}\n')
        self.assert_production_site(CONN_SERVER_SLEEP, "GET", "/api/v1/tasks/latest/summary")
        self.gap_row("conn-server sleeper", CONN_SERVER_SLEEP, "literal", "GET", "/api/v1/tasks/latest/summary")
        self.assert_rejected("conn-server sleeper", "GET", "/api/v1/tasks/latest/summary", CONN_SERVER_SLEEP)

    def test_a_parameterized_route_the_api_lacks(self):
        # A templated segment is a parameter: `/api/v1/tasks/{task}` is served task-show, while a
        # new parameterized route the API lacks is rejected.
        self.add(CONN_SERVER_SLEEP, 'pub async fn attempt(link: &Link, task: i64, attempt: i64) {\n'
                 '    let _ = link.send("GET", format!("/api/v1/tasks/{task}/attempts/{attempt}")).await;\n}\n')
        self.assert_production_site(CONN_SERVER_SLEEP, "GET", "/api/v1/tasks/{}/attempts/{}")
        self.gap_row("conn-server sleeper", CONN_SERVER_SLEEP, "literal", "GET", "/api/v1/tasks/{}/attempts/{}")
        self.assert_rejected("conn-server sleeper", "GET", "/api/v1/tasks/{}/attempts/{}", CONN_SERVER_SLEEP)

    def test_an_unclassified_dynamic_route(self):
        # The scanner cannot read the path: a gap row naming no calls must not admit it.
        self.edit(CONN_ORBIT_CLIENT, "    pub async fn list_tasks(&self",
                  "    pub async fn raw(&self, path: &str) { let _ = HubRequest::post(path).at_root(); }\n\n"
                  "    pub async fn list_tasks(&self")
        self.assert_production_site(CONN_ORBIT_CLIENT, "POST", "/api/v1/{}")
        self.gap_row("conn-orbit", CONN_ORBIT_CLIENT, "hub-request", "POST", "/api/v1/{}")
        self.assert_rejected("conn-orbit", "POST", "/api/v1/{}", CONN_ORBIT_CLIENT)

    def plant_beacon(self) -> None:
        """test_callers' synthetic iPhone caller of two deferred, excluded routes."""
        self.add(fixture.BEACON, fixture.BEACON_SOURCE)
        path = self.tmp / callers.DATA
        data = json.loads(path.read_text())
        data["extractors"].append(fixture.BEACON_EXTRACTOR)
        data["rows"].extend(fixture.BEACON_ROWS)
        data["unsupported"].extend(fixture.BEACON_UNSUPPORTED)
        data["conn_client"]["clients"].append(fixture.BEACON_CALLER)
        data["conn_client"]["excluded"].extend(fixture.BEACON_EXCLUDED)
        path.write_text(json.dumps(data))
        patcher = mock.patch.dict(callers.EXCLUDABLE, fixture.BEACON_EXCLUDABLE)
        patcher.start()
        self.addCleanup(patcher.stop)

    def test_the_same_gap_from_a_new_conn_mac_caller(self):
        # PUT /api/v1/conn/me/beacon is an accepted gap for the planted iPhone caller only.
        self.plant_beacon()
        self.assertEqual(problems(self.tmp), [])
        self.add(TOOLBAR_BEACON, 'pub async fn register(client: &Client) {\n'
                 '    let _ = client.send("PUT", "/api/v1/conn/me/beacon").await;\n}\n')
        self.assert_production_site(TOOLBAR_BEACON, "PUT", "/api/v1/conn/me/beacon")
        self.gap_row("Desktop web toolbar", TOOLBAR_BEACON, "literal", "PUT",
                     "/api/v1/conn/me/beacon", status="deferred")
        self.assert_rejected("Desktop web toolbar", "PUT", "/api/v1/conn/me/beacon", TOOLBAR_BEACON)

    def plant_panels_helper(self) -> None:
        self.add(PANELS, fixture.PANELS_HELPER)
        path = self.tmp / callers.DATA
        data = json.loads(path.read_text())
        data["rows"].append(fixture.PANELS_ROW)
        data["unsupported"].append(fixture.PANELS_UNSUPPORTED)
        data["conn_client"]["decisions"].append(fixture.PANELS_DECISION)
        data["non_callers"].append(fixture.PANELS_NON_CALLER)
        path.write_text(json.dumps(data))

    def test_the_planted_panels_helper_passes(self):
        self.plant_panels_helper()
        self.assertEqual(problems(self.tmp), [])

    def test_a_removed_caller_and_its_row_leave_a_stale_exception(self):
        self.plant_panels_helper()
        self.edit(PANELS, 'HubRequest::get("/panels");', "HubRequest::get(PANELS_PATH);")
        self.rows(lambda rows: rows.remove(next(
            r for r in rows if r["site"]["shape"] == "/api/v1/conn/panels")))
        found = problems(self.tmp)
        self.assertTrue(any("stale" in p and "GET /api/v1/conn/panels" in p
                            and PANELS in p for p in found), found)

    def test_fixtures_and_other_services_are_not_hub_calls(self):
        self.add(CONN_SERVER_FIXTURE, 'fn t() { let _ = ("POST", "/api/v1/instances/1/hibernate"); }\n')
        self.assertTrue(callers.is_test_path(CONN_SERVER_FIXTURE))
        self.add(CONN_SERVER_SLEEP, 'pub fn other() -> [&\'static str; 2] {\n'
                 '    ["https://api.github.com/user", "http://127.0.0.1:4318/v1/traces"]\n}\n')
        self.assertEqual(problems(self.tmp), [])


if __name__ == "__main__":
    unittest.main()
