"""Unsupported Hub calls from Commander (Conn Desktop and iPhone) and Station (Conn Server).

Each case edits a sparse temp copy (`callers.py files`) of the real sources: a production-shaped
caller file inside a scanned root, never a test path or dev scope, gains or loses a call to the
Orbit Gateway, and callers.json gains a gap row with a valid retirement owner and reason. A row
alone must never admit a new unsupported call: only the reviewed, exact baseline of existing gaps
does, and it fails when one of its call sites disappears. Uses only callers.py's public functions
(`inputs`, `load`, `scan`, `in_scope`, `is_test_path`, `inventory`, `document_from`). Run from the
repository root:

    python3 -I contracts/gateway-inventory/test_production_hub.py
"""

from __future__ import annotations

import importlib.util
import json
import shutil
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
spec = importlib.util.spec_from_file_location("callers", HERE / "callers.py")
callers = importlib.util.module_from_spec(spec)
spec.loader.exec_module(callers)

MANAGED = "conn/apps/server/crates/conn-server/src/managed/gateway.rs"
PUSH = "conn/apps/ios/Conn/PushRegistration.swift"
TOOLBAR_PUSH = "conn/apps/gpui/crates/conn-web-toolbar/src/push.rs"
STATION_SLEEP = "conn/apps/server/crates/conn-server/src/sleeper.rs"
STATION_FIXTURE = "conn/apps/server/crates/conn-server/tests/fixtures/sleeper.rs"
LOADING = "conn/apps/gpui/panels/tasks/src/lib/loading.ts"
CONN_ORBIT_CLIENT = "conn/crates/conn-orbit/src/client.rs"
RETIREMENT = {"owner": "Conn Server (managed targets)", "decision": "a reviewer's guess",
              "reason": "a new call the Gateway does not serve, written down with a plausible owner"}


def problems(root: Path) -> list[str]:
    calls, other, loose = callers.inventory(root, callers.document_from(root))
    return [p for r in calls + other for p in r["problems"]] + loose


class Production(unittest.TestCase):
    """The checked-in tree: real supported callers pass, and the existing gaps are exactly these."""

    @classmethod
    def setUpClass(cls):
        cls.doc = callers.document_from(ROOT)
        cls.calls, cls.other, cls.loose = callers.inventory(ROOT, cls.doc)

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
        managed = "conn-server managed target"
        self.assertEqual(gaps, sorted([
            (managed, "POST", "/api/v1/conn/managed/authority", "retirement-candidate", MANAGED),
            (managed, "POST", "/api/v1/conn/managed/introspect", "retirement-candidate", MANAGED),
            (managed, "POST", "/api/v1/conn/managed/ack", "retirement-candidate", MANAGED),
            (managed, "POST", "/api/v1/conn/managed/realtime", "retirement-candidate", MANAGED),
            (managed, "POST", "/api/v1/conn/managed/attention", "retirement-candidate", MANAGED),
            ("conn-server orbit_link", "POST", "/api/v1/conn/environments/{}/pairings",
             "retirement-candidate", "conn/apps/server/crates/conn-server/src/orbit_link.rs"),
            ("conn-server orbit_link", "GET", "/api/v1/conn/environments/{}/pairings/{}",
             "retirement-candidate", "conn/apps/server/crates/conn-server/src/orbit_link.rs"),
            ("conn-server thread_push", "POST", "/api/v1/conn/environments/{}/threads",
             "retirement-candidate", "conn/apps/server/crates/conn-server/src/thread_push.rs"),
            ("iPhone PushRegistration", "PUT", "/api/v1/conn/me/push-device", "deferred", PUSH),
            ("iPhone PushRegistration", "DELETE", "/api/v1/conn/me/push-device/{}", "deferred", PUSH),
            ("conn-orbit", "GET", "/api/v1/conn/panels", "test-only", "conn/crates/conn-orbit/src/panels.rs"),
        ]))
        # None of them is served, by method and literal path, and GET /instances/resolve is.
        for _, method, path, _, _ in gaps:
            self.assertIsNone(callers.lookup(self.doc, method, path)[0], (method, path))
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

    def test_a_helper_built_station_call_with_a_retirement_row(self):
        # HttpsGateway::post joins its argument below /api/v1/conn/managed.
        self.edit(MANAGED, '        self.post("/ack", body)\n',
                  '        self.post("/ack", body)\n    }\n\n'
                  '    fn sleep(&self) -> BoxFuture<\'static, Result<Value, GatewayError>> {\n'
                  '        self.post("/sleep", json!({}))\n')
        self.assert_production_site(MANAGED, "POST", "/api/v1/conn/managed/sleep")
        self.gap_row("conn-server managed target", MANAGED, "relative", "POST",
                     "/api/v1/conn/managed/sleep")
        self.assert_rejected("conn-server managed target", "POST", "/api/v1/conn/managed/sleep",
                             MANAGED)

    def test_a_new_unknown_literal_in_a_new_station_file(self):
        self.add(STATION_SLEEP, 'pub async fn sleep(link: &Link, id: &str) {\n'
                 '    let _ = link.send("POST", format!("/api/v1/instances/{id}/hibernate")).await;\n}\n')
        self.assert_production_site(STATION_SLEEP, "POST", "/api/v1/instances/{}/hibernate")
        self.gap_row("conn-server sleeper", STATION_SLEEP, "literal", "POST",
                     "/api/v1/instances/{}/hibernate")
        self.assert_rejected("conn-server sleeper", "POST", "/api/v1/instances/{}/hibernate",
                             STATION_SLEEP)

    def test_a_wrong_method_on_a_served_path(self):
        # GET and POST /api/v1/instances are served; DELETE is not, and is not collapsed into them.
        self.add(STATION_SLEEP, 'pub async fn purge(link: &Link) {\n'
                 '    let _ = link.send("DELETE", "/api/v1/instances").await;\n}\n')
        self.assert_production_site(STATION_SLEEP, "DELETE", "/api/v1/instances")
        self.gap_row("conn-server sleeper", STATION_SLEEP, "literal", "DELETE", "/api/v1/instances")
        self.assert_rejected("conn-server sleeper", "DELETE", "/api/v1/instances", STATION_SLEEP)

    def test_a_literal_segment_where_the_api_has_a_parameter(self):
        # GET /api/v1/tasks/{task} is served; `latest` is a literal, not a task id. Built through the
        # tasks panel's `get` helper.
        self.edit(LOADING, "const res = await get(`/tasks?${qs.toString()}`);",
                  "const res = await get(`/tasks?${qs.toString()}`);\n"
                  "      await get(`/tasks/latest/summary`);")
        self.assert_production_site(LOADING, "GET", "/api/v1/tasks/latest/summary")
        self.gap_row("tasks panel (bundled)", LOADING, "relative", "GET", "/api/v1/tasks/latest/summary")
        self.assert_rejected("tasks panel (bundled)", "GET", "/api/v1/tasks/latest/summary", LOADING)

    def test_a_parameterized_route_through_a_commander_helper(self):
        # A templated segment is a parameter: App.tsx's `/tasks/${taskId}` is served task-show and
        # passes, while a new parameterized route the API lacks is rejected.
        self.edit(LOADING, "const res = await get(`/tasks?${qs.toString()}`);",
                  "const res = await get(`/tasks?${qs.toString()}`);\n"
                  "      await get(`/tasks/${taskId}/attempts/${attempt}`);")
        self.assert_production_site(LOADING, "GET", "/api/v1/tasks/{}/attempts/{}")
        self.gap_row("tasks panel (bundled)", LOADING, "relative", "GET", "/api/v1/tasks/{}/attempts/{}")
        self.assert_rejected("tasks panel (bundled)", "GET", "/api/v1/tasks/{}/attempts/{}", LOADING)

    def test_an_unclassified_dynamic_route(self):
        # The scanner cannot read the path: a gap row naming no calls must not admit it.
        self.edit(CONN_ORBIT_CLIENT, "    pub async fn list_tasks(&self",
                  "    pub async fn raw(&self, path: &str) { let _ = GatewayRequest::post(path).at_root(); }\n\n"
                  "    pub async fn list_tasks(&self")
        self.assert_production_site(CONN_ORBIT_CLIENT, "POST", "/api/v1/{}")
        self.gap_row("conn-orbit", CONN_ORBIT_CLIENT, "gateway-request", "POST", "/api/v1/{}")
        self.assert_rejected("conn-orbit", "POST", "/api/v1/{}", CONN_ORBIT_CLIENT)

    def test_the_same_gap_from_a_new_commander_caller(self):
        # PUT /api/v1/conn/me/push-device is an accepted gap for the iPhone only.
        self.add(TOOLBAR_PUSH, 'pub async fn register(client: &Client) {\n'
                 '    let _ = client.send("PUT", "/api/v1/conn/me/push-device").await;\n}\n')
        self.assert_production_site(TOOLBAR_PUSH, "PUT", "/api/v1/conn/me/push-device")
        self.gap_row("Desktop web toolbar", TOOLBAR_PUSH, "literal", "PUT",
                     "/api/v1/conn/me/push-device", status="deferred")
        self.assert_rejected("Desktop web toolbar", "PUT", "/api/v1/conn/me/push-device", TOOLBAR_PUSH)

    def test_a_removed_caller_and_its_row_leave_a_stale_exception(self):
        self.edit(MANAGED, '        self.post_with("/attention", body, Envelope::Any)\n',
                  '        let _ = body;\n        Box::pin(async { Ok(Value::Null) })\n')
        self.rows(lambda rows: rows.remove(next(
            r for r in rows if r["site"]["shape"] == "/api/v1/conn/managed/attention")))
        found = problems(self.tmp)
        self.assertTrue(any("stale" in p and "POST /api/v1/conn/managed/attention" in p
                            and MANAGED in p for p in found), found)

    def test_fixtures_and_other_services_are_not_hub_calls(self):
        self.add(STATION_FIXTURE, 'fn t() { let _ = ("POST", "/api/v1/instances/1/hibernate"); }\n')
        self.assertTrue(callers.is_test_path(STATION_FIXTURE))
        self.add(STATION_SLEEP, 'pub fn other() -> [&\'static str; 2] {\n'
                 '    ["https://api.github.com/user", "http://127.0.0.1:4318/v1/traces"]\n}\n')
        self.assertEqual(problems(self.tmp), [])


if __name__ == "__main__":
    unittest.main()
