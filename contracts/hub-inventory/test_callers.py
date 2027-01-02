"""Tests for callers.py: the real tree passes, and each kind of new or changed call fails.

Each mutation edits a sparse temp copy (`callers.py files`) of the real sources, so the tests prove
the scanner on today's code, not on a synthetic tree. Run from the repository root:

    python3 -I contracts/hub-inventory/test_callers.py
"""

from __future__ import annotations

import contextlib
import importlib.util
import io
import json
import re
import shutil
import tempfile
import unittest
from functools import cache
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
spec = importlib.util.spec_from_file_location("callers", HERE / "callers.py")
callers = importlib.util.module_from_spec(spec)
spec.loader.exec_module(callers)


def line_of(rel: str, needle: str) -> int:
    """1-based line of the only line in the checked-in `rel` that contains `needle`."""
    lines = [n for n, text in enumerate((ROOT / rel).read_text().splitlines(), 1) if needle in text]
    if len(lines) != 1:
        raise AssertionError(f"expected one line containing {needle!r} in {rel}, found {lines}")
    return lines[0]


CLIENT = "conn/crates/conn-orbit/src/client.rs"
HUB_CLIENT = "conn/crates/conn-orbit/src/hub.rs"
TOOLBAR = "conn/apps/gpui/crates/conn-web-toolbar/src/orbit.rs"
MANIFEST = "conn/apps/gpui/panels/nodes-relay/conn-panel.json"
# 7D-9a: the Orbit Agents register the host Conn Server themselves; 7D-9b removed the registration shell.
AGENT_REGISTER = "crates/agent/src/conn_guest/register.rs"
# Removed in 2D-7; tests write it again to prove a returning upload is caught.
THREAD_PUSH = "conn/apps/server/crates/conn-server/src/thread_push.rs"
ORBIT_LINK = "conn/apps/server/crates/conn-server/src/orbit_link.rs"
# conn-orbit's test-only GET /api/v1/conn/panels helper is gone (3L). Mutations that prove `fn`
# limits, non-call classification and per-site Conn decisions plant a copy of it here.
PANELS = "conn/crates/conn-orbit/src/panels.rs"
PANELS_HELPER = """//! A test-only Hub helper, planted to exercise the inventory's rules.
use super::hub::HubRequest;

impl OrbitProfileClient {
    pub async fn list_panels(&self) -> ProfileResult<Value> {
        let request = HubRequest::get("/panels");
        self.send(request).await
    }
}

#[cfg(test)]
mod tests {
    async fn lists(c: &OrbitProfileClient) {
        let _ = c.list_panels().await;
    }
}
"""
PANELS_SITE = 6
PANELS_ROW = {
    "consumer": "conn-orbit", "file": PANELS,
    "site": {"kind": "hub-request", "method": "GET", "shape": "/api/v1/conn/panels",
             "fn": "list_panels"},
    "status": "test-only", "owner": "none: docs/openapi.json does not serve it",
    "retirement": {"owner": "Conn shared core (conn-orbit)", "decision": "a test fixture",
                   "reason": "only its own tests call it"}}
PANELS_UNSUPPORTED = {
    "caller": "conn-orbit", "file": PANELS, "method": "GET", "path": "/api/v1/conn/panels",
    "status": "test-only", "sites": 1, "why": "only its own tests call it"}
PANELS_DECISION = {
    "call": "conn-orbit", "method": "GET", "path": "/api/v1/conn/panels", "decision": "removal",
    "file": PANELS, "status": "test-only", "sites": 1, "owner": "Conn shared core (conn-orbit)",
    "adopted": False, "decide": "Nick", "impact": "only tests run the helper"}
PANELS_NON_CALLER = {
    "what": "OrbitProfileClient::list_panels", "file": PANELS, "status": "test-only",
    "only_in_tests": "list_panels",
    "holds": "pub async fn list_panels\\(&self\\)[^{]*\\{\\s*let request = "
             "HubRequest::get\\(\"/panels\"\\);",
    "note": "the planted GET /api/v1/conn/panels helper"}
# No iPhone call Hub does not serve is left since 2D-4 removed push registration. Tests of Swift
# joins, deferred gaps and Conn exclusions plant this synthetic caller of two such routes.
BEACON = "conn/apps/ios/Conn/BeaconRegistry.swift"
BEACON_CALLER = "iPhone BeaconRegistry (planted)"
BEACON_OWNER = "slice-beacon"
BEACON_SOURCE = """import Foundation

/// A planted iPhone caller of two routes Hub does not serve, to exercise the inventory's rules.
final class BeaconRegistry {
    private static let hubBase = URL(string: "https://hub.orbit/api/v1/conn")!

    // MARK: - Hub calls

    func unregister(id: String) async {
        var request = URLRequest(url: Self.hubBase.appending(path: "me/beacon/\\(id)"))
        request.httpMethod = "DELETE"
        await send(request)
    }

    func register() async {
        var request = URLRequest(url: Self.hubBase.appending(path: "me/beacon"))
        request.httpMethod = "PUT"
        await send(request)
    }

    private func send(_ request: URLRequest) async {}
}
"""
BEACON_DELETE_SITE = 10
BEACON_PUT_SITE = 16
BEACON_EXTRACTOR = {"file": "conn/apps/ios/Conn/BeaconRegistry\\.swift",
                    "pattern": "\\bhubBase\\b(?!\\s*=)", "join": "swift-url",
                    "prefix": "/api/v1/conn"}
BEACON_GAP = {"owner": "Conn iPhone", "decision": "a planted fixture",
              "reason": "a synthetic caller the tests plant; Hub serves neither route"}
BEACON_ROWS = [
    {"consumer": BEACON_CALLER, "file": BEACON,
     "site": {"kind": "literal", "method": "?", "shape": "/api/v1/conn", "count": 1},
     "status": "transport", "owner": "Conn", "note": "hubBase"},
    {"consumer": BEACON_CALLER, "file": BEACON,
     "site": {"kind": "relative", "method": "PUT", "shape": "/api/v1/conn/me/beacon"},
     "status": "deferred", "owner": "none: docs/openapi.json does not serve it",
     "retirement": BEACON_GAP},
    {"consumer": BEACON_CALLER, "file": BEACON,
     "site": {"kind": "relative", "method": "DELETE", "shape": "/api/v1/conn/me/beacon/{}"},
     "status": "deferred", "owner": "none: docs/openapi.json does not serve it",
     "retirement": BEACON_GAP}]
BEACON_UNSUPPORTED = [
    {"caller": BEACON_CALLER, "file": BEACON, "method": "PUT", "path": "/api/v1/conn/me/beacon",
     "status": "deferred", "sites": 1, "why": "a planted deferred call"},
    {"caller": BEACON_CALLER, "file": BEACON, "method": "DELETE",
     "path": "/api/v1/conn/me/beacon/{beacon}", "status": "deferred", "sites": 1,
     "why": "a planted deferred call"}]
BEACON_EXCLUDED = [
    {"caller": BEACON_CALLER, "method": "PUT", "path": "/api/v1/conn/me/beacon", "file": BEACON,
     "status": "deferred", "owner": BEACON_OWNER, "reason": "a planted exclusion"},
    {"caller": BEACON_CALLER, "method": "DELETE", "path": "/api/v1/conn/me/beacon/{beacon}",
     "file": BEACON, "status": "deferred", "owner": BEACON_OWNER, "reason": "a planted exclusion"}]
BEACON_EXCLUDABLE = {(BEACON_CALLER, "PUT", "/api/v1/conn/me/beacon"): BEACON_OWNER,
                     (BEACON_CALLER, "DELETE", "/api/v1/conn/me/beacon/{}"): BEACON_OWNER}
THREAD_START = "conn/crates/conn-orbit/src/thread_start.rs"
MODULE = "conn/apps/server/crates/conn-server/src/sleeper"
OPERATIONS = "conn/apps/server/crates/conn-hub-api/operations.txt"
INVENTORY = "contracts/hub-inventory/inventory.json"


def problems(root: Path) -> list[str]:
    calls, other, loose = callers.inventory(root, callers.document_from(root))
    return [p for r in calls + other for p in r["problems"]] + loose


@cache
def checkout():
    """Only read-only assertions share this scan. Mutations always scan their own tree."""
    doc = callers.document_from(ROOT)
    return doc, callers.inventory(ROOT, doc)


class RealTree(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.doc, (cls.calls, cls.other, cls.loose) = checkout()

    def test_the_checked_in_tree_passes(self):
        found = [p for r in self.calls + self.other for p in r["problems"]] + self.loose
        self.assertEqual(found, [])

    def test_the_join_returns_one_record_per_call_and_no_problem(self):
        with mock.patch.object(callers, "inventory", return_value=(self.calls, self.other, self.loose)) as scan:
            records = callers.validate(ROOT, self.doc)
            scan.assert_called_once_with(ROOT, self.doc)
        self.assertTrue(records)
        self.assertEqual([r for r in records if r["problems"]], [])
        for r in records:
            self.assertTrue({"id", "method", "path", "client", "source", "problems"} <= set(r))
            self.assertRegex(r["source"], r"^(conn|apps|crates)/.+:\d+$")

    def assert_every_allowlist_arm_in_source_is_a_call_record(self, arms):
        """The arms parsed from conn-orbit's allowlist source, independently of callers.json, are exactly the sites
        the `allowlist` call records claim: a row reclassified as a non-call (`transport`, `not-a-call`, ...) drops
        its arm out of the calls and fails here instead of shrinking the count unseen."""
        scanned = [s for s in callers.scan(ROOT, callers.load(ROOT)) if s["kind"] == "allowlist" and not s["test"]]
        self.assertGreater(len(scanned), 0)
        self.assertEqual([s["shape"] for s in scanned if s["method"] == "?"], [])
        self.assertEqual([(o["client"], o["source"], o["status"]) for o in self.other if o["kind"] == "allowlist"], [])
        self.assertEqual(sum(c["sites"] for c in arms), len(scanned))
        in_source = {(f"{s['file']}:{s['line']}", s["method"]) for s in scanned}
        self.assertEqual(sorted({(c["source"], c["method"]) for c in arms} - in_source), [])

    def test_the_counts_separate_uses_from_permissions_and_conn_from_orbit(self):
        """This tree's counts, held to how they partition its call records rather than to live totals, so a new
        caller or Hub operation changes no number here. `Counts` pins the bucketing on synthetic records."""
        counts = callers.counts(self.calls, self.other)
        arms = [c for c in self.calls if c["kind"] == "allowlist"]
        uses = [c for c in self.calls if c["kind"] != "allowlist"]
        runs = [c for c in uses if c["status"] != "test-only"]
        served = [c for c in runs if c["status"] == "supported"]
        # The allowlist arms are permissions, kept apart from the use records; no use is test-only.
        self.assertGreater(len(arms), 0)
        self.assertEqual(counts["allowlist_arms"], len(arms))
        self.assert_every_allowlist_arm_in_source_is_a_call_record(arms)
        self.assertEqual(counts["use_records"], len(uses))
        self.assertEqual(counts["use_records_test_only"], 0)
        self.assertGreater(counts["use_records_in_shipped_code"], 0)
        self.assertEqual(counts["use_records_in_shipped_code"], len(runs))
        # Served ids, each counted once however many sites call it, split between Conn and Orbit's own clients.
        called = {c["id"] for c in served}
        by = counts["served_ids_called_by"]
        self.assertGreater(counts["served_ids_called"], 0)
        self.assertEqual(counts["served_ids_called"], len(called))
        self.assertEqual(by["conn"], len({c["id"] for c in served if c["source"].startswith("conn/")}))
        self.assertEqual(by["orbit"], len({c["id"] for c in served if not c["source"].startswith("conn/")}))
        self.assertEqual(by["orbit_local"], len({c["id"] for c in served
                                                 if not c["source"].startswith("conn/") and c["scope"] == "local"}))
        self.assertTrue(all(by[k] > 0 for k in ("conn", "orbit", "orbit_local")), by)
        self.assertLessEqual(by["orbit_local"], by["orbit"])
        self.assertLessEqual(max(by["conn"], by["orbit"]), counts["served_ids_called"])
        self.assertLessEqual(counts["served_ids_called"], by["conn"] + by["orbit"])
        # Every allowlist arm names a served id that shipped code also calls: no id counts as called on an arm alone.
        self.assertLessEqual({c["id"] for c in arms}, called)
        # 7D-9a: the Orbit Agents register the host Conn Server (conn-environment-register) from Orbit.
        # 7D-9b: Conn's registration shell is gone, so only Orbit calls it.
        registrations = sorted((c["source"].split(":")[0], c["method"], c["id"]) for c in self.calls
                               if c["id"] == "conn-environment-register")
        self.assertEqual(registrations, [(AGENT_REGISTER, "POST", "conn-environment-register")])
        # 3H-5a: Conn Server files threads and reads their filings on the Hub, all three served.
        # It also sets the thread that owns a task.
        filings = sorted((c["method"], c["id"]) for c in self.calls
                         if c["client"] == "conn-server thread_filings")
        self.assertEqual(filings, [("DELETE", "conn-thread-filing-delete"), ("GET", "conn-thread-filing-list"),
                                   ("PATCH", "task-update"),
                                   ("PUT", "conn-thread-filing-put")])
        # 8D-1a Pt2c-i: Conn Server's Hub annotation consumer, each route found twice (its literal and its self.call).
        annotations = sorted({(c["method"], c["id"]) for c in self.calls
                              if c["client"] == "conn-server orbit_link" and c["path"].startswith("/api/v1/annotations")})
        self.assertEqual(annotations, [("DELETE", "annotation-delete"), ("GET", "annotation-list"),
                                       ("GET", "annotation-screenshot-download"),
                                       ("PATCH", "annotation-update"), ("POST", "annotation-claim"),
                                       ("POST", "annotation-complete"), ("POST", "annotation-create"),
                                       ("POST", "annotation-reassign"), ("POST", "annotation-release"),
                                       ("PUT", "annotation-screenshot-upload")])
        # 8D-1b Pt2: the Mac's Move to… is conn-orbit's one Hub annotation call, through its own arm.
        moves = sorted({(c["client"], c["kind"], c["method"], c["id"]) for c in self.calls
                        if c["client"].startswith("conn-orbit") and c["path"].startswith("/api/v1/annotations")})
        self.assertEqual(moves, [("conn-orbit", "hub-request", "POST", "annotation-reassign"),
                                 ("conn-orbit allowlist", "allowlist", "POST", "annotation-reassign")])
        self.assertEqual(sorted({c["kind"] for c in self.calls if c["client"] == "conn-server orbit_link"
                                 and c["path"].startswith("/api/v1/annotations")}), ["literal", "relative"])
        self.assertNotIn("annotation-resolve-target", {c["id"] for c in self.calls})

    def test_the_known_gaps_and_their_states(self):
        state = {(c["method"], c["path"]): (c["status"], c["id"]) for c in self.calls
                 if c["kind"] != "allowlist"}
        self.assertEqual(state[("GET", "/api/v1/instances/resolve")], ("supported", "instance-resolve"))
        self.assertNotIn("repair", {s for s, _ in state.values()})
        # 2D-4 removed the iPhone's push registration: no deferred call is left.
        self.assertNotIn("deferred", {s for s, _ in state.values()})
        self.assertFalse([k for k in state if k[1].startswith("/api/v1/conn/me/push")])
        candidates = {k for k, (s, _) in state.items() if s == "retirement-candidate"}
        # A copy of a nested seed may keep an inner runtime from before the Hub's routes moved.
        self.assertEqual(candidates, {("GET", "/api/v1/gateway/status")})
        # 2D-7 removed Conn Server's thread title upload: nothing posts an environment's threads.
        self.assertNotIn(("POST", "/api/v1/conn/environments/{environment}/threads"), state)
        # 2B-7 retired Conn Server's pairing calls: no caller makes them any more.
        self.assertNotIn(("POST", "/api/v1/conn/environments/{environment}/pairings"), state)
        self.assertNotIn(("GET", "/api/v1/conn/environments/{environment}/pairings/{pairing}"), state)
        # 2D-3 removed managed mode: nothing posts to /conn/managed any more.
        self.assertFalse([k for k in state if k[1].startswith("/api/v1/conn/managed/")])
        # 3L removed conn-orbit's test-only panels helper: no test-only call or non-call is left.
        self.assertNotIn(("GET", "/api/v1/conn/panels"), state)
        self.assertNotIn("test-only", {s for s, _ in state.values()})
        self.assertEqual([o for o in self.other if o["kind"] == "classified"], [])
        arms = [c for c in self.calls if c["kind"] == "allowlist"]
        self.assertGreater(len(arms), 0)
        self.assertEqual(callers.counts(self.calls, self.other)["allowlist_arms"], len(arms))
        self.assertTrue(all(c["status"] == "supported" and c["id"] for c in arms))


class Counts(unittest.TestCase):
    """`callers.counts` on hand-made records: the exact bucketing the real tree's counts rely on."""

    @staticmethod
    def record(client, kind, method, path, status, id, source, scope=None):
        return {"client": client, "kind": kind, "method": method, "path": path, "status": status, "id": id,
                "source": source, "scope": scope}

    def test_each_record_lands_in_exactly_its_buckets(self):
        r = self.record
        calls = [
            # Conn: a served id called from two sites, and its allowlist arm, which is a permission, not a call.
            r("conn-orbit", "hub-request", "GET", "/api/v1/a", "supported", "op-a", "conn/crates/x.rs:1"),
            r("conn-server", "literal", "GET", "/api/v1/a", "supported", "op-a", "conn/apps/y.rs:2"),
            r("conn-orbit allowlist", "allowlist", "GET", "/api/v1/a", "supported", "op-a", "conn/crates/z.rs:3"),
            r("conn-server", "literal", "POST", "/api/v1/b", "supported", "op-b", "conn/apps/y.rs:4"),
            # Orbit: a Hub call on an id Conn also calls, and a nested fleet's local Hub call.
            r("orbit-cli", "literal", "POST", "/api/v1/b", "supported", "op-b", "crates/c.rs:5", "hub"),
            r("orbit-cli", "literal", "GET", "/api/v1/c", "supported", "op-c", "crates/c.rs:6", "local"),
            # Gaps: a deferred call with an id, a test-only use, and a call without an id.
            r("conn-ios", "relative", "PUT", "/api/v1/d", "deferred", "op-d", "conn/apps/ios/d.swift:7"),
            r("conn-server", "literal", "GET", "/api/v1/e", "test-only", "op-e", "conn/apps/y.rs:8"),
            r("conn-server", "literal", "GET", "/api/v1/f", "repair", None, "conn/apps/y.rs:9"),
        ]
        other = [{"kind": "classified"}, {"kind": "classified"}]
        counts = callers.counts(calls, other)
        self.assertEqual(counts["call_records"], 9)
        self.assertEqual(counts["by_status"], {"deferred": 1, "repair": 1, "supported": 6, "test-only": 1})
        self.assertEqual(counts["allowlist_arms"], 1)
        self.assertEqual(counts["use_records"], 8)
        self.assertEqual(counts["use_records_in_shipped_code"], 7)
        self.assertEqual(counts["use_records_test_only"], 1)
        self.assertEqual(counts["served_ids_called"], 3)
        self.assertEqual(counts["served_ids_called_by"], {"conn": 2, "orbit": 2, "orbit_local": 1})
        self.assertEqual(counts["historical_gap_ids_called"], ["op-d", "op-e"])
        self.assertEqual(counts["calls_without_id"], ["GET /api/v1/f"])
        self.assertEqual(counts["use_records_by_client"],
                         {"conn-ios": 1, "conn-orbit": 1, "conn-server": 4, "orbit-cli": 2})
        self.assertEqual(counts["unsupported_calls"], [
            "conn-ios PUT /api/v1/d (deferred) at conn/apps/ios/d.swift:7",
            "conn-server GET /api/v1/e (test-only) at conn/apps/y.rs:8",
            "conn-server GET /api/v1/f (repair) at conn/apps/y.rs:9",
        ])
        self.assertEqual(counts["classified_non_calls"], 2)


class Matching(unittest.TestCase):
    doc = callers.document_from(ROOT)

    def test_a_literal_segment_never_matches_a_template(self):
        served, _ = callers.lookup(self.doc, "GET", "/api/v1/instances/latest")
        self.assertIsNone(served)
        served, _ = callers.lookup(self.doc, "GET", "/api/v1/instances/resolve")
        self.assertEqual(served["id"], "instance-resolve")
        served, _ = callers.lookup(self.doc, "GET", "/api/v1/instances/{x}")
        self.assertEqual(served["id"], "instance-show")

    def test_the_method_decides(self):
        self.assertEqual(callers.lookup(self.doc, "GET", "/api/v1/instances")[0]["id"], "instance-list")
        self.assertEqual(callers.lookup(self.doc, "POST", "/api/v1/instances")[0]["id"], "instance-create")
        self.assertIsNone(callers.lookup(self.doc, "PUT", "/api/v1/instances")[0])

    def test_shapes_of_each_language(self):
        self.assertEqual(callers.shape("/api/v1/processes/{}/{}"), "/api/v1/processes/{}/{}")
        self.assertEqual(callers.shape("/api/v1/tasks/${taskId}?x=1"), "/api/v1/tasks/{}")
        self.assertEqual(callers.shape("/api/v1/conn/me/beacon/\\(beaconId)"),
                         "/api/v1/conn/me/beacon/{}")
        self.assertEqual(callers.shape("/api/v1{path}"), "/api/v1/{}")
        self.assertEqual(callers.shape("/api/v1/* is permitted)"), "/api/v1/*")


class _MutationTestBase(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls._input_files = [(rel, (ROOT / rel).read_bytes()) for rel in callers.inputs(ROOT)]

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="callers-"))
        for rel, content in self._input_files:
            dst = self.tmp / rel
            dst.parent.mkdir(parents=True, exist_ok=True)
            dst.write_bytes(content)

    def tearDown(self):
        shutil.rmtree(self.tmp)

    def edit(self, rel: str, old: str, new: str, count: int = 1) -> None:
        path = self.tmp / rel
        text = path.read_text()
        self.assertEqual(text.count(old), count, f"{old!r} in {rel}")
        path.write_text(text.replace(old, new))

    def add(self, rel: str, text: str) -> None:
        path = self.tmp / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def plant_panels_helper(self) -> None:
        """A test-only GET /api/v1/conn/panels helper with its row, baseline entry, Conn
        decision and non-call classification, as conn-orbit had before 3L removed it."""
        self.add(PANELS, PANELS_HELPER)
        path = self.tmp / callers.DATA
        data = json.loads(path.read_text())
        data["rows"].append(PANELS_ROW)
        data["unsupported"].append(PANELS_UNSUPPORTED)
        data["conn_client"]["decisions"].append(PANELS_DECISION)
        data["non_callers"].append(PANELS_NON_CALLER)
        path.write_text(json.dumps(data))

    def plant_beacon(self) -> None:
        """The synthetic iPhone caller of two deferred routes, with its extractor, rows, baseline
        entries, Conn client and exclusions, and its pair made excludable."""
        self.add(BEACON, BEACON_SOURCE)
        path = self.tmp / callers.DATA
        data = json.loads(path.read_text())
        data["extractors"].append(BEACON_EXTRACTOR)
        data["rows"].extend(BEACON_ROWS)
        data["unsupported"].extend(BEACON_UNSUPPORTED)
        data["conn_client"]["clients"].append(BEACON_CALLER)
        data["conn_client"]["excluded"].extend(BEACON_EXCLUDED)
        path.write_text(json.dumps(data))
        patcher = mock.patch.dict(callers.EXCLUDABLE, BEACON_EXCLUDABLE)
        patcher.start()
        self.addCleanup(patcher.stop)


class Mutations(_MutationTestBase):
    def test_the_sparse_copy_passes(self):
        self.assertEqual(problems(self.tmp), [])

    def test_the_planted_panels_helper_passes(self):
        self.plant_panels_helper()
        self.assertEqual(problems(self.tmp), [])

    def test_the_planted_beacon_passes(self):
        self.plant_beacon()
        self.assertEqual(problems(self.tmp), [])

    def test_a_new_call_in_an_existing_file(self):
        self.edit(CLIENT, "let mut request = HubRequest::get(\"/tasks\").at_root();",
                  "let _ = HubRequest::get(\"/nodes/whoami\").at_root();\n"
                  "        let mut request = HubRequest::get(\"/tasks\").at_root();")
        self.assertEqual(problems(self.tmp), [
            f"undocumented Hub call: GET /api/v1/nodes/whoami at {CLIENT}:199"])

    def test_a_path_join_in_a_new_file(self):
        self.add("conn/apps/server/crates/conn-server/src/sleeper.rs",
                 'pub fn url(base: &str, id: &str) -> String {\n'
                 '    reqwest_post(format!("{base}/api/v1/instances/{id}/sleep"))\n}\n')
        found = problems(self.tmp)
        self.assertEqual(found, ["undocumented Hub call: ? /api/v1/instances/{}/sleep at "
                                 "conn/apps/server/crates/conn-server/src/sleeper.rs:2"])

    def test_a_new_allowlist_arm(self):
        anchor = '(Get, Some(["environments", id, "session"])) => is_key(id),'
        # The planted arm lands on the line after the anchor; derive it so edits above the
        # allowlist in hub.rs do not move a hard-coded line number.
        site = line_of(HUB_CLIENT, anchor) + 1
        self.edit(HUB_CLIENT, anchor,
                  anchor + '\n'
                  '        (Delete, Some(["profiles", id])) => is_orbit_id(id),')
        self.assertEqual(problems(self.tmp), [
            f"undocumented Hub call: DELETE /api/v1/conn/profiles/{{}} at {HUB_CLIENT}:{site}"])

    def test_a_changed_method_is_a_new_call(self):
        self.edit(TOOLBAR, 'HubRequest::get("/instances/resolve")',
                  'HubRequest::post("/instances/resolve")')
        found = problems(self.tmp)
        self.assertIn(f"undocumented Hub call: POST /api/v1/instances/resolve at {TOOLBAR}:500", found)
        self.assertIn("stale caller row: GET /api/v1/instances/resolve (Desktop web toolbar) "
                      f"not found in {TOOLBAR}", found)

    def test_a_relative_call_in_swift(self):
        self.plant_beacon()
        self.edit(BEACON, 'appending(path: "me/beacon"))',
                  'appending(path: "me/beacon"))\n'
                  '        let x = Self.hubBase.appending(path: "me/devices")')
        found = problems(self.tmp)
        self.assertEqual(len(found), 1, found)
        self.assertIn(f"undocumented Hub call: PUT /api/v1/conn/me/devices at {BEACON}:{BEACON_PUT_SITE + 1}", found)

    def test_a_new_panel_capability_grant(self):
        self.add("conn/apps/gpui/panels/notes/conn-panel.json",
                 '{"id": "notes", "capabilities": ["api.send"]}\n')
        self.edit(MANIFEST, '"capabilities": ["api.send"]',
                  '"capabilities": ["api.send"], "also": ["api.send"]')
        found = problems(self.tmp)
        self.assertIn("undocumented Hub call: * api.send at "
                      "conn/apps/gpui/panels/notes/conn-panel.json:1", found)
        self.assertTrue(any(f.startswith(f"{MANIFEST} has 2 capability sites") for f in found), found)

    def test_comments_and_tests_are_not_calls(self):
        self.edit(CLIENT, "let mut request = HubRequest::get(\"/tasks\").at_root();",
                  "// HubRequest::get(\"/nope\") and \"/api/v1/nope\"\n"
                  "        let mut request = HubRequest::get(\"/tasks\").at_root();")
        path = self.tmp / CLIENT
        path.write_text(path.read_text() + '\n#[cfg(test)]\nmod more {\n    fn t() {\n'
                        '        let _ = "/api/v1/instances/9/sleep";\n    }\n}\n')
        self.assertEqual(problems(self.tmp), [])

    def test_a_route_gone_from_the_document(self):
        path = self.tmp / callers.OPENAPI
        doc = json.loads(path.read_text())
        del doc["paths"]["/api/v1/conn/me"]["get"]
        path.write_text(json.dumps(doc))
        found = problems(self.tmp)
        self.assertIn("not served: GET /api/v1/conn/me (conn-orbit allowlist) is marked supported", found)
        self.assertIn("not served: GET /api/v1/conn/me (conn-orbit) is marked supported", found)

    def test_a_gap_the_document_now_serves(self):
        self.plant_beacon()
        path = self.tmp / callers.OPENAPI
        doc = json.loads(path.read_text())
        doc["paths"]["/api/v1/conn/me/beacon"] = {"put": {"operationId": "conn-beacon-set"}}
        path.write_text(json.dumps(doc))
        self.assertEqual(problems(self.tmp), [
            "now served: PUT /api/v1/conn/me/beacon is conn-beacon-set; mark it supported"])

    def test_the_panels_helper_called_outside_tests(self):
        self.plant_panels_helper()
        self.add("conn/crates/conn-orbit/src/use_panels.rs",
                 "pub async fn load(c: &Client) { let _ = c.list_panels().await; }\n")
        self.assertEqual(problems(self.tmp), [
            "classification broken: OrbitProfileClient::list_panels is called outside tests at "
            "conn/crates/conn-orbit/src/use_panels.rs:1; add a caller row"])

    def test_a_gap_needs_an_owner_and_a_reason(self):
        self.plant_beacon()
        path = self.tmp / callers.DATA
        data = json.loads(path.read_text())
        row = next(r for r in data["rows"] if r["site"]["shape"] == "/api/v1/conn/me/beacon")
        row["retirement"] = {"owner": "", "reason": "later"}
        path.write_text(json.dumps(data))
        self.assertEqual(problems(self.tmp), [
            "gap without a retirement owner and a concrete reason: "
            f"PUT /api/v1/conn/me/beacon ({BEACON_CALLER})"])

    def test_a_deleted_call_leaves_a_stale_row(self):
        self.edit(TOOLBAR, 'format!("/instances/{}/logs"', 'format!("/instances/{}/log-tail"')
        found = problems(self.tmp)
        self.assertIn("stale caller row: GET /api/v1/instances/{}/logs (Desktop web toolbar) "
                      f"not found in {TOOLBAR}", found)
        self.assertTrue(any(re.match(r"undocumented Hub call: GET /api/v1/instances/\{\}/log-tail", f)
                            for f in found), found)


class Regressions(_MutationTestBase):
    """Changes that an independent review found passing: each must now fail, and say where."""

    def json_row(self, rel: str, shape: str, **site) -> None:
        path = self.tmp / callers.DATA
        data = json.loads(path.read_text())
        next(r for r in data["rows"] if r["file"] == rel and r["site"]["shape"] == shape)["site"] \
            .update(site)
        path.write_text(json.dumps(data))

    def test_a_new_process_action_word(self):
        self.edit(TOOLBAR, "    Restart,\n}", "    Restart,\n    Kill,\n}")
        self.edit(TOOLBAR, 'Self::Restart => "restart",', 'Self::Restart => "restart",\n            Self::Kill => "kill",')
        self.assertEqual(problems(self.tmp), [
            f"ProcessAction::word in {TOOLBAR} sends POST /api/v1/processes/{{}}/kill, which its row "
            "(Desktop web toolbar) does not name: add the call"])

    def test_an_action_word_that_is_not_a_literal(self):
        self.edit(TOOLBAR, 'Self::Restart => "restart",', "Self::Restart => RESTART,")
        found = problems(self.tmp)
        self.assertIn(f"ProcessAction::word has an arm that is not a literal word at {TOOLBAR}:63: "
                      "RESTART", found)
        self.assertIn("Desktop web toolbar names POST /api/v1/processes/{}/restart, which "
                      f"ProcessAction::word in {TOOLBAR} no longer sends", found)

    def test_a_returning_thread_title_upload_is_undocumented(self):
        """2D-7 removed Conn Server's thread title upload. Code that posts an environment's threads
        again is an undocumented call: no row and no baseline entry admit it."""
        self.add(THREAD_PUSH, "use crate::services::http_client::Method;\n\n"
                 "pub async fn record(base: &str, id: &str, body: String) {\n"
                 "    let url = format!(\"{base}/api/v1/conn/environments/{id}/threads\");\n"
                 "    let _ = crate::orbit_link::send_json(Method::POST, url, Some(body), TIMEOUT).await;\n}\n")
        self.assertEqual(problems(self.tmp), [
            f"undocumented Hub call: POST /api/v1/conn/environments/{{}}/threads at {THREAD_PUSH}:4"])

    def test_orbit_link_uses_of_a_listed_path(self):
        text = (self.tmp / ORBIT_LINK).read_text()
        line = text[:text.index("    pub(crate) async fn environments(&self)")].count("\n") + 1
        self.edit(ORBIT_LINK, "    pub(crate) async fn environments(&self)",
                  "    async fn forget(&self) {\n"
                  "        let path = String::from(\"/api/v1/instances\");\n"
                  "        let _ = (self.transport)(VERB, path).await;\n"
                  "        let _ = self.list(\"/api/v1/nodes\").await;\n    }\n\n"
                  "    pub(crate) async fn environments(&self)")
        found = problems(self.tmp)
        self.assertEqual(len(found), 2, found)
        self.assertIn(f"undocumented Hub call: ? /api/v1/instances at {ORBIT_LINK}:{line + 1}", found)
        self.assertTrue(found[0].startswith(f"{ORBIT_LINK} has 2 literal sites GET /api/v1/nodes"), found)

    def test_a_renamed_panels_helper_called_from_shipped_code(self):
        self.plant_panels_helper()
        self.edit(PANELS, "pub async fn list_panels(&self)", "pub async fn fetch_panels(&self)")
        self.edit(CLIENT, "    pub async fn list_tasks(&self",
                  "    pub async fn panels(&self) { let _ = self.profiles.fetch_panels().await; }\n\n"
                  "    pub async fn list_tasks(&self")
        found = problems(self.tmp)
        self.assertIn("stale caller row: GET /api/v1/conn/panels (conn-orbit) not found in "
                      f"{PANELS} fn list_panels", found)
        self.assertIn(f"undocumented Hub call: GET /api/v1/conn/panels at {PANELS}:{PANELS_SITE}",
                      found)
        self.assertIn("classification broken: OrbitProfileClient::list_panels "
                      f"({PANELS}) no longer holds; add a caller row", found)

    def test_a_second_panels_request(self):
        self.plant_panels_helper()
        self.edit(PANELS, "        let request = HubRequest::get(\"/panels\");",
                  "        let request = HubRequest::get(\"/panels\");\n"
                  "        let _again = HubRequest::get(\"/panels\");")
        self.assertEqual(problems(self.tmp), [
            f"{PANELS} has 2 hub-request sites GET /api/v1/conn/panels "
            f"(lines {PANELS_SITE}, {PANELS_SITE + 1}), its row names 1: document the new one",
            # The Conn decision names one site too.
            "Conn call GET /api/v1/conn/panels (conn-orbit) has 2 sites in "
            f"{PANELS}; its entry names 1: {PANELS}:{PANELS_SITE}"])

    def test_a_swift_component_chain_and_a_late_http_method(self):
        self.plant_beacon()
        self.edit(BEACON, "    // MARK: - Hub calls",
                  "    func clearBadge() async {\n"
                  "        var request = URLRequest(url: Self.hubBase.appending(component: \"me\")"
                  ".appending(component: \"badge\"))\n"
                  "        request.setValue(\"application/json\", forHTTPHeaderField: \"Accept\")\n"
                  "        request.setValue(\"1\", forHTTPHeaderField: \"X-One\")\n"
                  "        request.setValue(\"2\", forHTTPHeaderField: \"X-Two\")\n"
                  "        request.httpMethod = \"DELETE\"\n"
                  "        await send(request)\n    }\n\n"
                  "    // MARK: - Hub calls")
        self.assertEqual(problems(self.tmp), [
            f"undocumented Hub call: DELETE /api/v1/conn/me/badge at {BEACON}:8"])

    def test_an_allowlist_helper_and_a_retargeted_variable_path(self):
        self.edit(HUB_CLIENT, "            | (Post, Some([\"profiles\"]))\n    ) || match",
                  "            | (Post, Some([\"profiles\"]))\n    ) || is_push_call(request) || match")
        self.edit(THREAD_START, 'let path = "/instances";', 'let path = "/instances/batch";')
        found = problems(self.tmp)
        self.assertEqual(len(found), 1, found)
        self.assertRegex(found[0], r"^allowlist is_allowed_conn_method calls is_push_call at "
                                   + re.escape(HUB_CLIENT) + r":\d+, which callers.json does not list")

    def test_an_allowlist_condition_outside_an_arm(self):
        self.edit(HUB_CLIENT, "    use HubMethod::*;\n    matches!(",
                  "    use HubMethod::*;\n    (request.method == Post && request.path == \"/batch\") || matches!(")
        found = problems(self.tmp)
        self.assertEqual(len(found), 1, found)
        self.assertRegex(found[0], r"^allowlist is_allowed_conn_method admits Post outside a")

    def test_a_raised_gap_count_needs_the_baseline_too(self):
        self.plant_panels_helper()
        self.edit(PANELS, "        let request = HubRequest::get(\"/panels\");",
                  "        let request = HubRequest::get(\"/panels\");\n"
                  "        let _again = HubRequest::get(\"/panels\");")
        self.json_row(PANELS, "/api/v1/conn/panels", count=2)
        found = problems(self.tmp)
        self.assertIn("unsupported Hub call conn-orbit GET /api/v1/conn/panels (test-only) has 2 call sites "
                      f"in {PANELS} (lines {PANELS_SITE}, {PANELS_SITE + 1}), its baseline entry names 1",
                      found)

    def test_baseline_entries_are_exact_and_unique(self):
        self.plant_beacon()
        path = self.tmp / callers.DATA
        data = json.loads(path.read_text())
        beacon = next(e for e in data["unsupported"] if e["caller"] == BEACON_CALLER)
        data["unsupported"].append(dict(beacon))
        data["unsupported"].append({**beacon, "method": "FETCH"})
        path.write_text(json.dumps(data))
        found = problems(self.tmp)
        self.assertEqual(len(found), 2, found)
        self.assertTrue(found[1].startswith(f"bad unsupported baseline entry: {BEACON_CALLER} FETCH"))
        self.assertTrue(found[0].startswith(f"two unsupported baseline entries for {BEACON_CALLER} "
                                            "PUT /api/v1/conn/me/beacon"))

    def test_the_check_counts_calls_by_client_and_lists_each_gap(self):
        self.plant_beacon()
        calls, other, _ = callers.inventory(self.tmp, callers.document_from(self.tmp))
        counts = callers.counts(calls, other)
        self.assertEqual(counts["use_records_by_client"][BEACON_CALLER], 2)
        self.assertEqual(sum(counts["use_records_by_client"].values()), counts["use_records"])
        self.assertEqual(len(counts["unsupported_calls"]), len(callers.load(self.tmp)["unsupported"]))
        self.assertIn(f"{BEACON_CALLER} PUT /api/v1/conn/me/beacon (deferred) at "
                      f"{BEACON}:{BEACON_PUT_SITE}", counts["unsupported_calls"])

    def test_cfg_test_module_files_are_test_code(self):
        self.add(f"{MODULE}/mod.rs", 'pub fn s() {}\n\n#[cfg(test)]\nmod tests;\n'
                 '#[cfg(any(test, feature = "lab"))]\nmod lab;\n')
        self.add(f"{MODULE}/tests.rs", 'fn t() { let _ = "/api/v1/conn/sleeper/nope"; }\n')
        self.add(f"{MODULE}/lab.rs", 'pub fn u() -> &\'static str { "/api/v1/conn/sleeper/lab" }\n')
        self.assertEqual(problems(self.tmp), [
            f"undocumented Hub call: ? /api/v1/conn/sleeper/lab at {MODULE}/lab.rs:1"])

    def test_dev_scope_is_reported_not_scanned(self):
        self.add("conn/tools/design-labs/lab-gpui/mock.ts", 'fetch("/api/v1/instances/1/sleep");\n')
        self.assertEqual(problems(self.tmp), [])
        scope = {e["path"]: e["files_naming_api_v1"]
                 for e in callers.dev_scope(self.tmp, callers.load(self.tmp))}
        self.assertEqual(scope["conn/tools/design-labs"], 1)
        self.assertTrue(all(e["reason"] for e in callers.load(self.tmp)["dev_scope"]))


UNSUPPORTED_NOT_GAP = [
    "conn-environment-cleanup", "conn-environment-list", "conn-environment-renew",
    "conn-instance-create", "conn-instance-destroy", "conn-instance-name-check",
    "conn-instance-work", "conn-managed-ack", "conn-managed-authority",
    "conn-managed-broadcasting-auth", "conn-managed-introspect", "conn-managed-realtime",
    "conn-managed-token-create",
    "conn-pairing-create", "conn-pairing-list", "conn-pairing-revoke", "conn-pairing-show",
    "conn-profile-settings-update",
    "conn-project-branches", "conn-project-list", "conn-realtime-show", "conn-reservation-create",
    "conn-reservation-finalize", "conn-reservation-release", "conn-reservation-show",
    "conn-task-list", "conn-task-show", "conn-thread-list", "conn-thread-record",
    "instance-complete"]
# 2D-7 removed the last caller of an unsupported release 2214 id (conn-thread-record).
GAP_IDS: list[str] = []
COUNTS = {"unresolved": 0, "replaced": 7, "removal": 10, "excluded": 0, "conn_server": 13,
          "conn_server_gap": 0, "replaced_with_loss": 5}
NOT_DECIDED = ("release 2214 id {} ({} {}) is unsupported and has no Conn decision, conn_server "
               "entry or GAP retirement")


def run(*argv: str) -> tuple[int, str]:
    out = io.StringIO()
    with contextlib.redirect_stdout(out):
        code = callers.main(list(argv))
    return code, out.getvalue()


class ConnMacReal(unittest.TestCase):
    """The checked-in tree: every Conn request Hub does not serve has a decision."""

    @classmethod
    def setUpClass(cls):
        cls.doc, (cls.calls, _, _) = checkout()
        cls.view = callers.conn_mac_view(ROOT, callers.load(ROOT), cls.calls, cls.doc)

    def run_checkout(self, *argv):
        with mock.patch.object(callers, "inventory", return_value=checkout()[1]) as scan:
            result = run(*argv)
            scan.assert_called_once_with(ROOT, self.doc)
            return result

    def test_no_request_is_unresolved_and_the_counts_are_exact(self):
        self.assertEqual(self.view["problems"], [])
        self.assertEqual(self.view["counts"], COUNTS)
        self.assertEqual(len(self.view["requests"]), 30)
        by = {}
        for r in self.view["requests"]:
            by.setdefault(r["status"], []).append(r["request"] or f"{r['method']} {r['path']}")
        self.assertEqual(sorted(by["conn_server"]), sorted(GAP_IDS + [
            "conn-environment-cleanup", "conn-environment-renew", "conn-managed-ack",
            "conn-managed-authority", "conn-managed-broadcasting-auth", "conn-managed-introspect",
            "conn-managed-realtime", "conn-managed-token-create", "conn-pairing-create", "conn-pairing-list", "conn-pairing-revoke",
            "conn-pairing-show", "conn-thread-record"]))
        # 2D-4 removed the iPhone push pair, the last exclusion.
        self.assertNotIn("excluded", by)
        self.assertEqual(sorted(by["replaced"]), [
            "conn-environment-list", "conn-instance-create", "conn-profile-settings-update",
            "conn-project-list", "conn-realtime-show", "conn-task-list", "conn-task-show"])
        # 3L removed the test-only panels call; every removal left is a release 2214 id.
        self.assertTrue(all(r in UNSUPPORTED_NOT_GAP for r in by["removal"]), by["removal"])

    def test_every_unsupported_release_id_and_live_gap_is_accounted_for_once(self):
        ids = [r["request"] for r in self.view["requests"] if r["request"]]
        self.assertEqual(sorted(ids), sorted(UNSUPPORTED_NOT_GAP + GAP_IDS))
        self.assertEqual(len(ids), len(set(ids)))
        unsupported = [h["id"] for h in self.doc["historical"] if h["support"] == "unsupported"]
        self.assertEqual(sorted(unsupported), sorted(ids))

    def test_every_replacement_is_served_and_every_removal_waits_for_nick(self):
        data = callers.load(ROOT)["conn_client"]
        for d in data["decisions"]:
            if d["decision"] == "replaced":
                for op in d["with"]:
                    served, _ = callers.lookup(self.doc, op["method"], op["path"])
                    self.assertEqual(served["id"], op["operationId"], op)
                self.assertTrue(d["equivalence"])
                if "lost" in d:
                    self.assertEqual((d["lost"]["adopted"], d["lost"]["decide"]), (False, "Nick"))
                    self.assertTrue(d["lost"]["what"] and d["lost"]["owner"] and d["lost"]["impact"])
            else:
                self.assertEqual((d["adopted"], d["decide"]), (False, "Nick"))
                self.assertTrue(d["owner"] and d["impact"])

    def test_the_subcommand_lists_every_request_and_exits_zero(self):
        code, out = self.run_checkout("conn_client")
        self.assertEqual(code, 0, out)
        self.assertIn("conn_client: unresolved 0, replaced 7 (5 with loss), removal 10, excluded 0, conn_server 13 "
                      "(0 GAP)", out)
        self.assertEqual(len([l for l in out.splitlines() if not l.startswith("conn_client:")]), 30)
        self.assertNotIn("UNRESOLVED", out)
        self.assertNotIn("FAIL", out)
        code, out = self.run_checkout("conn_client", "--json", "-")
        self.assertEqual(code, 0)
        self.assertEqual(json.loads(out)["counts"], {**COUNTS, "inventory_problems": 0})

    def test_the_check_summary_carries_the_conn_mac_counts(self):
        code, out = self.run_checkout("check")
        self.assertEqual(code, 0, out)
        self.assertEqual(json.loads(out.removeprefix("callers: "))["conn_client"], COUNTS)


# Orbit document 245 (version 897): its historical /api/v1/conn gaps, as the migration lead read
# them from the document. Its other two, the iPhone's push registration pair, left with 2D-4.
DOC_245 = [("POST", "/api/v1/conn/managed/realtime"), ("POST", "/api/v1/conn/managed/authority"),
           ("POST", "/api/v1/conn/managed/introspect"), ("POST", "/api/v1/conn/managed/ack"),
           ("POST", "/api/v1/conn/environments/{environment}/pairings"),
           ("GET", "/api/v1/conn/environments/{environment}/pairings/{pairing}"),
           ("POST", "/api/v1/conn/environments/{environment}/threads"),
           ("POST", "/api/v1/conn/managed/attention")]


class Document245(unittest.TestCase):
    """The guard's baseline against document 245: every gap it names has left the baseline, and
    nothing outside it has joined, since 2D-4 removed the iPhone's push registration."""

    def test_the_baseline_is_within_245(self):
        data = callers.load(ROOT)
        baseline = {(e["method"], callers.shape(e["path"])): e for e in data["unsupported"]}
        doc = {(m, callers.shape(p)) for m, p in DOC_245}
        self.assertEqual(len(doc), 8)
        # The one entry outside it goes to a nested fleet's own, possibly older Hub, never to the Hub.
        self.assertEqual(sorted(set(baseline) - doc), [("GET", "/api/v1/gateway/status")])
        # 245's two Conn Server pairing gaps left the baseline when 2B-7 removed their only caller, its
        # five managed gaps when 2D-3 removed managed mode, and the threads POST when 2D-7 removed
        # the thread title upload.
        self.assertEqual(sorted(doc - set(baseline)), [
            ("GET", "/api/v1/conn/environments/{}/pairings/{}"),
            ("POST", "/api/v1/conn/environments/{}/pairings"),
            ("POST", "/api/v1/conn/environments/{}/threads"),
            ("POST", "/api/v1/conn/managed/ack"), ("POST", "/api/v1/conn/managed/attention"),
            ("POST", "/api/v1/conn/managed/authority"), ("POST", "/api/v1/conn/managed/introspect"),
            ("POST", "/api/v1/conn/managed/realtime")])
        self.assertEqual(sorted(set(baseline) & doc), [])
        self.assertEqual(data["conn_client"]["excluded"], [])
        self.assertEqual(callers.EXCLUDABLE, {})


class Conn(_MutationTestBase):
    """Each Conn rule fails with its exact line, on a disposable sparse copy."""

    def block(self, change) -> None:
        path = self.tmp / callers.DATA
        data = json.loads(path.read_text())
        change(data["conn_client"])
        path.write_text(json.dumps(data))

    @staticmethod
    def decision(block: dict, request: str) -> dict:
        return next(d for d in block["decisions"] if d.get("request") == request)

    def test_the_sparse_copy_passes_with_the_block(self):
        self.assertEqual(problems(self.tmp), [])
        self.assertTrue(callers.load(self.tmp)["conn_client"]["decisions"])

    def test_baseline_without_decisions_the_exact_unresolved_list(self):
        def empty(block):
            block["decisions"], block["excluded"], block["conn_server"] = [], [], []
        self.block(empty)
        found = problems(self.tmp)
        old = {h["id"]: h for h in callers.document_from(self.tmp)["historical"]}
        expected = [NOT_DECIDED.format(i, old[i]["method"], old[i]["path"])
                    for i in UNSUPPORTED_NOT_GAP]
        self.assertEqual(found, expected)
        self.assertEqual(len(found), 30)
        code, out = run("conn_client", "--root", str(self.tmp))
        self.assertEqual(code, 1)
        self.assertIn("conn_client: unresolved 30, replaced 0 (0 with loss), removal 0, excluded 0, conn_server 0 "
                      "(0 GAP)", out)
        self.assertEqual(out.count("UNRESOLVED"), 30)

    def test_a_live_gap_without_an_exclusion_is_unclassified(self):
        self.plant_beacon()
        self.block(lambda b: b.update(excluded=[]))
        self.assertEqual(problems(self.tmp), [
            f"unclassified Conn call: PUT /api/v1/conn/me/beacon ({BEACON_CALLER}) "
            f"at {BEACON}:{BEACON_PUT_SITE}",
            f"unclassified Conn call: DELETE /api/v1/conn/me/beacon/{{}} ({BEACON_CALLER}) "
            f"at {BEACON}:{BEACON_DELETE_SITE}"])

    def test_without_the_block_nothing_passes_and_nothing_crashes(self):
        self.plant_beacon()
        path = self.tmp / callers.DATA
        data = json.loads(path.read_text())
        del data["conn_client"]
        path.write_text(json.dumps(data))
        found = problems(self.tmp)
        self.assertEqual(found[0], "callers.json has no `conn_client` block: every Conn request "
                                   "Hub does not serve needs a decision")
        self.assertEqual(sum(f.startswith("release 2214 id ") for f in found), 30)
        self.assertEqual(sum(f.startswith("unclassified client for an unsupported call: ")
                             for f in found), 2)
        self.assertEqual(len(found), 1 + 30 + 2)
        self.assertEqual(run("conn_client", "--root", str(self.tmp))[0], 1)

    def test_an_invented_unmapped_conn_mac_call_is_rejected(self):
        # A row and a baseline entry admit the call to the other checks; only conn_client catches it.
        path = self.tmp / TOOLBAR
        text = path.read_text()
        path.write_text(text + '\npub fn widgets() -> (&\'static str, &\'static str) {\n'
                        '    ("GET", "/api/v1/conn/widgets")\n}\n')
        line = (text + '\npub fn widgets() -> (&\'static str, &\'static str) {\n').count("\n") + 1
        data = json.loads((self.tmp / callers.DATA).read_text())
        data["rows"].append({
            "consumer": "Desktop web toolbar", "file": TOOLBAR, "owner": "none: not served",
            "site": {"kind": "literal", "method": "GET", "shape": "/api/v1/conn/widgets"},
            "status": "retirement-candidate",
            "retirement": {"owner": "Desktop", "decision": "a reviewer's note",
                           "reason": "a new call the Hub does not serve, with an owner"}})
        data["unsupported"].append({
            "caller": "Desktop web toolbar", "file": TOOLBAR, "method": "GET",
            "path": "/api/v1/conn/widgets", "status": "retirement-candidate", "sites": 1,
            "why": "an invented call for the test"})
        (self.tmp / callers.DATA).write_text(json.dumps(data))
        self.assertEqual(problems(self.tmp), [
            f"unclassified Conn call: GET /api/v1/conn/widgets (Desktop web toolbar) at "
            f"{TOOLBAR}:{line}"])
        code, out = run("conn_client", "--root", str(self.tmp))
        self.assertEqual(code, 1)
        self.assertIn(f"UNRESOLVED Desktop web toolbar (live call at {TOOLBAR}:{line}): GET "
                      "/api/v1/conn/widgets  no decision", out)

    def test_the_conn_mac_report_fails_on_a_call_no_row_covers(self):
        # Without a row the call is not a gap yet; the report must still not claim coverage.
        path = self.tmp / TOOLBAR
        text = path.read_text()
        path.write_text(text + '\npub fn widgets() -> (&\'static str, &\'static str) {\n'
                        '    ("GET", "/api/v1/conn/widgets")\n}\n')
        found = problems(self.tmp)
        self.assertEqual(len(found), 1, found)
        self.assertIn("/api/v1/conn/widgets", found[0])
        code, out = run("conn_client", "--root", str(self.tmp))
        self.assertEqual(code, 1, out)
        self.assertIn("conn_client: unresolved 0, replaced 7 (5 with loss), removal 10, excluded 0, "
                      "conn_server 13 (0 GAP); coverage incomplete: 1 inventory problems", out)
        self.assertIn(f"FAIL {found[0]}", out)
        code, out = run("conn_client", "--root", str(self.tmp), "--json", "-")
        self.assertEqual(code, 1)
        self.assertEqual(json.loads(out)["counts"]["inventory_problems"], 1)

    def test_a_gap_call_from_an_unlisted_client_is_rejected(self):
        self.plant_beacon()
        self.block(lambda b: b["clients"].remove(BEACON_CALLER))
        found = problems(self.tmp)
        self.assertEqual(found[:2], [
            f"unclassified client for an unsupported call: {BEACON_CALLER} PUT "
            f"/api/v1/conn/me/beacon at {BEACON}:{BEACON_PUT_SITE}; list it in conn_client.clients or "
            "conn_client.conn_server_clients",
            f"unclassified client for an unsupported call: {BEACON_CALLER} DELETE "
            f"/api/v1/conn/me/beacon/{{}} at {BEACON}:{BEACON_DELETE_SITE}; list it in "
            "conn_client.clients or conn_client.conn_server_clients"])
        self.assertEqual(len(found), 4, found)  # and both exclusions are now stale
        self.assertTrue(all(f.startswith("stale Conn exclusion") for f in found[2:]), found)

    def test_a_replacement_that_is_not_served_fails(self):
        def change(block):
            self.decision(block, "conn-task-list")["with"] = [
                {"operationId": "task-search", "method": "GET", "path": "/api/v1/tasks/search"}]
        self.block(change)
        self.assertEqual(problems(self.tmp), [
            "conn_client decision conn-task-list: replacement task-search GET /api/v1/tasks/search is "
            "not served by docs/openapi.json",
            f"conn_client decision conn-task-list: fn list_page in {CLIENT} makes no shipped "
            "supported call GET /api/v1/tasks/search"])

    def test_a_replacement_with_the_wrong_operation_id_fails(self):
        def change(block):
            self.decision(block, "conn-task-list")["with"][0]["operationId"] = "task-index"
        self.block(change)
        self.assertEqual(problems(self.tmp), [
            "conn_client decision conn-task-list: replacement GET /api/v1/tasks is served as "
            "task-list, not task-index"])

    def test_a_replacement_that_the_route_lost_fails(self):
        path = self.tmp / callers.OPENAPI
        doc = json.loads(path.read_text())
        del doc["paths"]["/api/v1/realtime"]["get"]
        path.write_text(json.dumps(doc))
        found = problems(self.tmp)
        self.assertIn("conn_client decision conn-realtime-show: replacement realtime-show GET "
                      "/api/v1/realtime is not served by docs/openapi.json", found)

    def test_a_replacement_whose_call_site_does_not_call_it_fails(self):
        def change(block):
            self.decision(block, "conn-task-show")["call_site"] = {"file": THREAD_START,
                                                                   "fn": "create_thread_instance"}
        self.block(change)
        self.assertEqual(problems(self.tmp), [
            f"conn_client decision conn-task-show: fn create_thread_instance in {THREAD_START} makes "
            "no shipped supported call GET /api/v1/tasks/{task}"])

    def test_a_call_site_in_the_right_file_but_the_wrong_function_fails(self):
        # list_page makes a supported call in the same file, but not the one task-show names.
        def change(block):
            self.decision(block, "conn-task-show")["call_site"]["fn"] = "list_page"
        self.block(change)
        self.assertEqual(problems(self.tmp), [
            f"conn_client decision conn-task-show: fn list_page in {CLIENT} makes no shipped "
            "supported call GET /api/v1/tasks/{task}"])

    def test_a_call_site_in_test_code_fails(self):
        # The test calls get_task, which makes the call; only shipped code may be the call site.
        def change(block):
            self.decision(block, "conn-task-show")["call_site"] = {
                "file": CLIENT, "fn": "reads_omega_board_and_detail_with_attention_deliverables_and_pr",
                "via": ["get_task"]}
        self.block(change)
        self.assertEqual(problems(self.tmp), [
            "conn_client decision conn-task-show: fn "
            "reads_omega_board_and_detail_with_attention_deliverables_and_pr not found in shipped "
            f"code of {CLIENT}"])

    def test_a_commented_out_via_call_fails(self):
        path = self.tmp / THREAD_START
        text = path.read_text()
        old = "            self.instances(None),\n"
        self.assertEqual(text.count(old), 1)
        path.write_text(text.replace(old, "            // self.instances(None),\n"
                                          "            async { Ok(Vec::new()) },\n"))
        self.assertEqual(problems(self.tmp), [
            "conn_client decision conn-project-list: fn conn_projects_including_unavailable does "
            "not call its via helper instances",
            "conn_client decision conn-project-list: fn conn_projects_including_unavailable in "
            f"{THREAD_START} makes no shipped supported call GET /api/v1/instances"])

    def test_an_inline_block_commented_via_call_fails(self):
        path = self.tmp / THREAD_START
        text = path.read_text()
        old = "            self.instances(None),\n"
        self.assertEqual(text.count(old), 1)
        path.write_text(text.replace(
            old, "            async { Ok(Vec::new()) }, /* self.instances(None), */\n"))
        self.assertEqual(problems(self.tmp), [
            "conn_client decision conn-project-list: fn conn_projects_including_unavailable does "
            "not call its via helper instances",
            "conn_client decision conn-project-list: fn conn_projects_including_unavailable in "
            f"{THREAD_START} makes no shipped supported call GET /api/v1/instances"])

    def test_a_comment_marker_inside_a_string_keeps_the_call(self):
        path = self.tmp / THREAD_START
        text = path.read_text()
        old = "            self.instances(None),\n"
        path.write_text(text.replace(
            old, '            { let _glob = "src/*/x"; let _q = \'"\'; self.instances(None) },\n'))
        self.assertEqual(problems(self.tmp), [])

    def test_block_comments_are_blanked_outside_strings_only(self):
        strip = callers.strip_block_comments
        comment = "/* self.instances(None), */"
        self.assertEqual(strip(f"a, {comment}\nb"), "a, " + " " * len(comment) + "\nb")
        self.assertEqual(strip('let s = "a/*b"; f()'), 'let s = "a/*b"; f()')
        self.assertEqual(strip('let s = "q\\"/*"; f()'), 'let s = "q\\"/*"; f()')
        self.assertEqual(strip("x(/* a\nb */ 1)"), "x(    \n     1)")
        nested = "/* a /* nested */ still */"
        self.assertEqual(strip(nested + " f()"), " " * len(nested) + " f()")

    def test_a_missing_call_site_is_reported_not_raised(self):
        def change(block):
            del self.decision(block, "conn-task-show")["call_site"]
        self.block(change)
        self.assertEqual(problems(self.tmp), [
            "conn_client decision conn-task-show: call_site needs file and fn"])
        code, out = run("conn_client", "--root", str(self.tmp))
        self.assertEqual(code, 1, out)
        self.assertIn("conn-task-show: GET /api/v1/conn/tasks/{task}  with task-show GET "
                      "/api/v1/tasks/{task} (no call_site fn ?)", out)
        self.assertIn("FAIL conn_client decision conn-task-show: call_site needs file and fn", out)

    def test_a_new_production_caller_of_a_test_only_gap_is_unclassified(self):
        # Its own row and baseline entry admit it elsewhere; the test-only decision must not.
        path = self.tmp / CLIENT
        text = path.read_text()
        anchor = "    pub async fn list_tasks("
        self.assertEqual(text.count(anchor), 1)
        before = text[:text.index(anchor)]
        line = before.count("\n") + 2
        path.write_text(before + '    pub async fn panels(&self) -> TasksResult<Value> {\n'
                        '        self.call(HubRequest::get("/panels")).await\n    }\n\n'
                        + text[text.index(anchor):])
        data = json.loads((self.tmp / callers.DATA).read_text())
        data["rows"].append({
            "consumer": "conn-orbit", "file": CLIENT, "owner": "none: not served",
            "site": {"kind": "hub-request", "method": "GET", "shape": "/api/v1/conn/panels"},
            "status": "retirement-candidate",
            "retirement": {"owner": "Conn shared core", "decision": "a reviewer's note",
                           "reason": "a production panels read the Hub does not serve"}})
        data["unsupported"].append({
            "caller": "conn-orbit", "file": CLIENT, "method": "GET", "path": "/api/v1/conn/panels",
            "status": "retirement-candidate", "sites": 1, "why": "an invented call for the test"})
        (self.tmp / callers.DATA).write_text(json.dumps(data))
        self.assertEqual(problems(self.tmp), [
            f"unclassified Conn call: GET /api/v1/conn/panels (conn-orbit) at {CLIENT}:{line}"])

    def test_two_real_sites_under_one_row_need_a_decision_for_two(self):
        # One row (count 2) and a baseline entry (sites 2) admit both sites; a decision for one
        # site must not cover the second.
        path = self.tmp / TOOLBAR
        text = path.read_text()
        path.write_text(text + '\npub fn widgets() -> (&\'static str, &\'static str) {\n'
                        '    ("GET", "/api/v1/conn/widgets")\n}\n'
                        '\npub fn more_widgets() -> (&\'static str, &\'static str) {\n'
                        '    ("GET", "/api/v1/conn/widgets")\n}\n')
        first = text.count("\n") + 3
        data = json.loads((self.tmp / callers.DATA).read_text())
        data["rows"].append({
            "consumer": "Desktop web toolbar", "file": TOOLBAR, "owner": "none: not served",
            "site": {"kind": "literal", "method": "GET", "shape": "/api/v1/conn/widgets",
                     "count": 2},
            "status": "retirement-candidate",
            "retirement": {"owner": "Desktop", "decision": "a reviewer's note",
                           "reason": "a new call the Hub does not serve, with an owner"}})
        data["unsupported"].append({
            "caller": "Desktop web toolbar", "file": TOOLBAR, "method": "GET",
            "path": "/api/v1/conn/widgets", "status": "retirement-candidate", "sites": 2,
            "why": "an invented call for the test"})
        decision = {"call": "Desktop web toolbar", "method": "GET", "path": "/api/v1/conn/widgets",
                    "decision": "removal", "file": TOOLBAR, "status": "retirement-candidate",
                    "sites": 1, "owner": "Desktop", "adopted": False, "decide": "Nick",
                    "impact": "an invented call for the test"}
        data["conn_client"]["decisions"].append(decision)
        (self.tmp / callers.DATA).write_text(json.dumps(data))
        self.assertEqual(problems(self.tmp), [
            "Conn call GET /api/v1/conn/widgets (Desktop web toolbar) has 2 sites in "
            f"{TOOLBAR}; its entry names 1: {TOOLBAR}:{first}"])
        decision["sites"] = 2
        (self.tmp / callers.DATA).write_text(json.dumps(data))
        self.assertEqual(problems(self.tmp), [])

    def test_a_via_helper_must_be_named_and_called(self):
        def drop(block):
            del self.decision(block, "conn-project-list")["call_site"]["via"]
        self.block(drop)
        self.assertEqual(problems(self.tmp), [
            "conn_client decision conn-project-list: fn conn_projects_including_unavailable in "
            f"{THREAD_START} makes no shipped supported call GET /api/v1/instances"])

        def stray(block):
            self.decision(block, "conn-project-list")["call_site"]["via"] = ["branches"]
        self.block(stray)
        self.assertEqual(problems(self.tmp), [
            "conn_client decision conn-project-list: fn conn_projects_including_unavailable does "
            "not call its via helper branches",
            "conn_client decision conn-project-list: fn conn_projects_including_unavailable in "
            f"{THREAD_START} makes no shipped supported call GET /api/v1/instances"])

    def test_a_call_site_function_that_is_missing_or_calls_nothing_fails(self):
        def change(block):
            self.decision(block, "conn-task-show")["call_site"]["fn"] = "no_such_fn"
            self.decision(block, "conn-project-list")["call_site"]["fn"] = "is_startable"
        self.block(change)
        self.assertEqual(problems(self.tmp), [
            "conn_client decision conn-project-list: fn is_startable does not call its via helper "
            "instances",
            f"conn_client decision conn-project-list: fn is_startable in {THREAD_START} makes no "
            "shipped supported call GET /api/v1/projects",
            f"conn_client decision conn-project-list: fn is_startable in {THREAD_START} makes no "
            "shipped supported call GET /api/v1/instances",
            f"conn_client decision conn-task-show: fn no_such_fn not found in shipped code of "
            f"{CLIENT}"])

    def test_a_replacement_needs_an_equivalence(self):
        def change(block):
            self.decision(block, "conn-task-show")["equivalence"] = " "
        self.block(change)
        self.assertEqual(problems(self.tmp), [
            "conn_client decision conn-task-show: a replacement needs a concrete `equivalence`"])

    def test_a_removal_that_is_adopted_fails(self):
        def change(block):
            self.decision(block, "conn-thread-list")["adopted"] = True
            self.decision(block, "conn-instance-work")["decide"] = "someone"
        self.block(change)
        self.assertEqual(problems(self.tmp), [
            "conn_client removal conn-instance-work: decide must be Nick",
            "conn_client removal conn-thread-list: adopted must be false until Nick decides"])

    def test_a_replacement_that_loses_fields_waits_for_nick(self):
        def change(block):
            self.decision(block, "conn-task-show")["lost"]["adopted"] = True
            lost = self.decision(block, "conn-task-list")["lost"]
            lost["owner"], lost["decide"] = "", "the lead"
        self.block(change)
        self.assertEqual(problems(self.tmp), [
            "conn_client decision conn-task-list: `lost` needs an owner",
            "conn_client decision conn-task-list: `lost` decide must be Nick",
            "conn_client decision conn-task-show: `lost` adopted must be false until Nick decides"])

    def test_a_removal_without_an_owner_or_impact_fails(self):
        def change(block):
            d = self.decision(block, "conn-thread-list")
            d["owner"], d["impact"] = "", "   "
        self.block(change)
        self.assertEqual(problems(self.tmp), [
            "conn_client removal conn-thread-list: needs an owner",
            "conn_client removal conn-thread-list: needs an impact"])

    def test_a_removal_with_an_unserved_partial_fails(self):
        def change(block):
            self.decision(block, "conn-instance-destroy")["partial"][0]["path"] = \
                "/api/v1/instances/{instance}/destroy"
        self.block(change)
        self.assertEqual(problems(self.tmp), [
            "conn_client decision conn-instance-destroy: partial instance-destroy DELETE "
            "/api/v1/instances/{instance}/destroy is not served by docs/openapi.json"])

    def test_a_decision_for_a_served_path_fails(self):
        path = self.tmp / callers.OPENAPI
        doc = json.loads(path.read_text())
        doc["paths"]["/api/v1/conn/projects"] = {"get": {"operationId": "conn-project-list-v2"}}
        path.write_text(json.dumps(doc))
        self.assertEqual(problems(self.tmp), [
            "conn_client decision conn-project-list: GET /api/v1/conn/projects is served "
            "(conn-project-list-v2); it is not a gap"])

    def test_a_live_call_that_the_document_now_serves_fails_both_ways(self):
        self.plant_panels_helper()
        path = self.tmp / callers.OPENAPI
        doc = json.loads(path.read_text())
        doc["paths"]["/api/v1/conn/panels"] = {"get": {"operationId": "conn-panel-list"}}
        path.write_text(json.dumps(doc))
        self.assertEqual(problems(self.tmp), [
            "now served: GET /api/v1/conn/panels is conn-panel-list; mark it supported",
            "conn_client decision conn-orbit GET /api/v1/conn/panels: GET /api/v1/conn/panels is "
            "served (conn-panel-list); it is not a gap"])

    def test_a_decision_for_a_call_that_is_gone_is_stale(self):
        def change(block):
            block["decisions"].append({
                "call": "conn-orbit", "method": "GET", "path": "/api/v1/conn/gone",
                "decision": "removal", "file": PANELS, "status": "test-only", "owner": "Conn shared core (conn-orbit)", "adopted": False,
                "decide": "Nick", "impact": "a call that no client makes any more"})
        self.block(change)
        self.assertEqual(problems(self.tmp), [
            "stale conn_client decision: conn-orbit GET /api/v1/conn/gone is not an unsupported "
            "call any Conn client makes"])

    def test_an_unknown_release_id_fails_and_leaves_the_real_one_undecided(self):
        def change(block):
            self.decision(block, "conn-thread-list")["request"] = "conn-thread-listing"
        self.block(change)
        self.assertEqual(problems(self.tmp), [
            "conn_client decision conn-thread-listing: not an unsupported release 2214 id",
            NOT_DECIDED.format("conn-thread-list", "GET", "/api/v1/conn/threads")])

    def test_a_missing_release_id_fails(self):
        self.block(lambda b: b["decisions"].remove(self.decision(b, "instance-complete")))
        self.assertEqual(problems(self.tmp), [
            NOT_DECIDED.format("instance-complete", "POST", "/api/v1/instances/{instance}/complete")])

    def test_a_decision_with_another_methods_path_than_release_2214_fails(self):
        def change(block):
            self.decision(block, "conn-thread-list")["method"] = "POST"
        self.block(change)
        self.assertEqual(problems(self.tmp), [
            "conn_client decision conn-thread-list: POST /api/v1/conn/threads differs from release "
            "2214's GET /api/v1/conn/threads"])

    def test_a_request_decided_twice_or_also_in_conn_server_or_gap_fails(self):
        # No id is a GAP since 2D-7. Make conn-thread-record one again in the copy: a GAP reason in
        # operations.txt and a retirement owner in inventory.json, and no conn_server entry.
        self.edit(OPERATIONS, "unsupported conn-thread-record      # RETIRED: conn-server no longer calls it; "
                  "thread title uploads were removed in 2D-7",
                  "unsupported conn-thread-record      # GAP: a caller for this test")
        path = self.tmp / INVENTORY
        inventory = json.loads(path.read_text())
        inventory["retirement"] = {"conn-thread-record": {"owner": "conn-server", "caller": ORBIT_LINK}}
        path.write_text(json.dumps(inventory))

        def change(block):
            block["conn_server"] = [e for e in block["conn_server"] if e["request"] != "conn-thread-record"]
            block["decisions"].append(dict(self.decision(block, "conn-thread-list")))
            block["decisions"].append({"request": "conn-thread-record", "method": "POST",
                                       "path": "/api/v1/conn/environments/{environment}/threads",
                                       "decision": "removal",
                                       "owner": "x", "impact": "y", "adopted": False,
                                       "decide": "Nick"})
            block["conn_server"].append({"request": "conn-task-show", "owner": "Conn Server",
                                     "reason": "a conn_server id that is also decided"})
            block["conn_server"].append({"request": "conn-thread-record", "owner": "Conn Server",
                                     "reason": "a GAP id that inventory.json already owns"})
        self.block(change)
        self.assertEqual(problems(self.tmp), [
            "conn_client decision conn-thread-list: decided more than once",
            "conn_client decision conn-thread-record: a GAP id is owned by its inventory.json "
            "retirement, not by a decision",
            "conn_client conn_server entry conn-task-show: listed or decided more than once",
            "conn_client conn_server entry conn-thread-record: listed or decided more than once",
            "conn_client conn_server entry conn-thread-record: a GAP id is owned by its inventory.json "
            "retirement, not here"])

    def test_a_conn_server_entry_needs_an_owner_a_reason_and_a_real_id(self):
        def change(block):
            block["conn_server"][0]["owner"] = ""
            block["conn_server"].append({"request": "conn-me", "owner": "Conn Server", "reason": "x"})
        self.block(change)
        self.assertEqual(problems(self.tmp), [
            "conn_client conn_server entry conn-environment-cleanup: needs an owner",
            "conn_client conn_server entry conn-me: not an unsupported release 2214 id"])

    def test_no_call_is_excludable_in_the_real_tree(self):
        # The beacon pair, planted without patching EXCLUDABLE: the empty list admits neither.
        self.add(BEACON, BEACON_SOURCE)
        path = self.tmp / callers.DATA
        data = json.loads(path.read_text())
        data["extractors"].append(BEACON_EXTRACTOR)
        data["rows"].extend(BEACON_ROWS)
        data["unsupported"].extend(BEACON_UNSUPPORTED)
        data["conn_client"]["clients"].append(BEACON_CALLER)
        data["conn_client"]["excluded"].extend(BEACON_EXCLUDED)
        path.write_text(json.dumps(data))
        self.assertEqual(problems(self.tmp), [
            f"Conn exclusion not allowed: {BEACON_CALLER} PUT /api/v1/conn/me/beacon; only a "
            "call listed in EXCLUDABLE may be excluded, under its owning slice",
            f"Conn exclusion not allowed: {BEACON_CALLER} DELETE "
            "/api/v1/conn/me/beacon/{beacon}; only a call listed in EXCLUDABLE may be excluded, "
            "under its owning slice"])

    def test_excluding_a_call_that_is_not_excludable_fails(self):
        self.plant_beacon()
        self.plant_panels_helper()
        def change(block):
            block["excluded"].append({"caller": "conn-orbit", "method": "GET",
                                      "path": "/api/v1/conn/panels", "file": PANELS,
                                      "status": "test-only", "owner": BEACON_OWNER,
                                      "reason": "an exclusion that nobody owns"})
        self.block(change)
        self.assertEqual(problems(self.tmp), [
            "Conn exclusion not allowed: conn-orbit GET /api/v1/conn/panels; only a call "
            "listed in EXCLUDABLE may be excluded, under its owning slice",
            "Conn call GET /api/v1/conn/panels (conn-orbit) is both decided and excluded"])

    def test_excluding_an_excludable_call_under_another_owner_fails(self):
        self.plant_beacon()
        def change(block):
            block["excluded"][0]["owner"] = "Conn iPhone"
        self.block(change)
        self.assertEqual(problems(self.tmp), [
            f"Conn exclusion not allowed: {BEACON_CALLER} PUT /api/v1/conn/me/beacon; only a "
            "call listed in EXCLUDABLE may be excluded, under its owning slice"])

    def test_an_exclusion_for_a_call_nobody_makes_is_stale(self):
        # Drop the DELETE call's row and baseline entry: no record is left for its exclusion.
        self.plant_beacon()
        path = self.tmp / callers.DATA
        data = json.loads(path.read_text())
        data["rows"] = [r for r in data["rows"]
                        if r["site"]["shape"] != "/api/v1/conn/me/beacon/{}"]
        data["unsupported"] = [u for u in data["unsupported"]
                               if u["path"] != "/api/v1/conn/me/beacon/{beacon}"]
        path.write_text(json.dumps(data))
        found = problems(self.tmp)
        self.assertIn(f"stale Conn exclusion: {BEACON_CALLER} DELETE "
                      "/api/v1/conn/me/beacon/{beacon} is not called any more; remove the "
                      "entry", found)

    def test_a_duplicate_exclusion_fails(self):
        self.plant_beacon()
        self.block(lambda b: b["excluded"].append(dict(b["excluded"][0])))
        self.assertEqual(problems(self.tmp), [
            f"Conn exclusion {BEACON_CALLER} PUT /api/v1/conn/me/beacon: listed "
            "more than once"])

    def test_a_decision_naming_a_call_without_method_and_path_fails(self):
        def change(block):
            block["decisions"].append({"request": "conn-thread-list", "call": "conn-orbit",
                                       "method": "GET", "path": "/api/v1/conn/threads"})
        self.block(change)
        self.assertEqual(problems(self.tmp), [
            "conn_client decision needs exactly one of request and call: {'request': "
            "'conn-thread-list', 'call': 'conn-orbit', 'method': 'GET', 'path': "
            "'/api/v1/conn/threads'}"])


if __name__ == "__main__":
    unittest.main()
