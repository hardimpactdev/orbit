"""Tests for callers.py: the real tree passes, and each kind of new or changed call fails.

Each mutation edits a sparse temp copy (`callers.py files`) of the real sources, so the tests prove
the scanner on today's code, not on a synthetic tree. Run from the repository root:

    python3 -I contracts/gateway-inventory/test_callers.py
"""

from __future__ import annotations

import importlib.util
import json
import re
import shutil
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
spec = importlib.util.spec_from_file_location("callers", HERE / "callers.py")
callers = importlib.util.module_from_spec(spec)
spec.loader.exec_module(callers)

CLIENT = "conn/crates/conn-orbit/src/client.rs"
GATEWAY = "conn/crates/conn-orbit/src/gateway.rs"
TOOLBAR = "conn/apps/gpui/crates/conn-web-toolbar/src/orbit.rs"
ATTENTION = "conn/apps/server/crates/conn-server/src/attention.rs"
PUSH = "conn/apps/ios/Conn/PushRegistration.swift"
LOADING = "conn/apps/gpui/panels/tasks/src/lib/loading.ts"
MANIFEST = "conn/apps/gpui/panels/nodes-relay/conn-panel.json"
APP = "conn/apps/gpui/panels/tasks/src/App.tsx"
BRIDGE = "conn/apps/gpui/panels/tasks/src/bridge.ts"
REGISTER = "conn/apps/server/orbit/t3-orbit-register"
THREAD_PUSH = "conn/apps/server/crates/conn-server/src/thread_push.rs"
ORBIT_LINK = "conn/apps/server/crates/conn-server/src/orbit_link.rs"
PANELS = "conn/crates/conn-orbit/src/panels.rs"
THREAD_START = "conn/crates/conn-orbit/src/thread_start.rs"
MANAGED = "conn/apps/server/crates/conn-server/src/managed"


def problems(root: Path) -> list[str]:
    calls, other, loose = callers.inventory(root, callers.document_from(root))
    return [p for r in calls + other for p in r["problems"]] + loose


class RealTree(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.doc = callers.document_from(ROOT)
        cls.calls, cls.other, cls.loose = callers.inventory(ROOT, cls.doc)

    def test_the_checked_in_tree_passes(self):
        found = [p for r in self.calls + self.other for p in r["problems"]] + self.loose
        self.assertEqual(found, [])

    def test_the_join_returns_one_record_per_call_and_no_problem(self):
        records = callers.validate(ROOT, self.doc)
        self.assertTrue(records)
        self.assertEqual([r for r in records if r["problems"]], [])
        for r in records:
            self.assertTrue({"id", "method", "path", "client", "source", "problems"} <= set(r))
            self.assertRegex(r["source"], r"^(conn|apps|crates)/.+:\d+$")

    def test_the_counts_separate_uses_from_permissions_and_conn_from_orbit(self):
        counts = callers.counts(self.calls, self.other)
        self.assertEqual((counts["allowlist_arms"], counts["use_records_in_shipped_code"],
                          counts["use_records_test_only"]), (18, 59, 1))
        self.assertEqual(counts["served_ids_called"], 31)
        self.assertEqual(counts["served_ids_called_by"], {"conn": 27, "orbit": 4, "orbit_local": 2})

    def test_the_known_gaps_and_their_states(self):
        state = {(c["method"], c["path"]): (c["status"], c["id"]) for c in self.calls
                 if c["kind"] != "allowlist"}
        self.assertEqual(state[("GET", "/api/v1/instances/resolve")], ("supported", "instance-resolve"))
        self.assertNotIn("repair", {s for s, _ in state.values()})
        self.assertEqual(state[("PUT", "/api/v1/conn/me/push-device")], ("deferred", None))
        self.assertEqual(state[("POST", "/api/v1/conn/managed/attention")],
                         ("retirement-candidate", None))
        candidates = {k for k, (s, _) in state.items() if s == "retirement-candidate"}
        self.assertEqual(len(candidates), 8)
        self.assertEqual(state[("GET", "/api/v1/conn/environments/{environment}/pairings/{pairing}")],
                         ("retirement-candidate", "conn-pairing-show"))
        self.assertEqual(state[("GET", "/api/v1/conn/panels")], ("test-only", None))
        self.assertEqual({o["consumer"]: o["status"] for o in self.other
                          if o["kind"] == "classified"},
                         {"native attention sender": "inactive",
                          "OrbitProfileClient::list_panels": "test-only"})
        arms = [c for c in self.calls if c["kind"] == "allowlist"]
        self.assertEqual(len(arms), 18)
        self.assertTrue(all(c["status"] == "supported" and c["id"] for c in arms))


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
        self.assertEqual(callers.shape("/api/v1/conn/me/push-device/\\(deviceId)"),
                         "/api/v1/conn/me/push-device/{}")
        self.assertEqual(callers.shape("/api/v1{path}"), "/api/v1/{}")
        self.assertEqual(callers.shape("/api/v1/* is permitted)"), "/api/v1/*")


class Mutations(unittest.TestCase):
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

    def test_the_sparse_copy_passes(self):
        self.assertEqual(problems(self.tmp), [])

    def test_a_new_call_in_an_existing_file(self):
        self.edit(CLIENT, "let mut request = GatewayRequest::get(\"/tasks\").at_root();",
                  "let _ = GatewayRequest::get(\"/nodes/whoami\").at_root();\n"
                  "        let mut request = GatewayRequest::get(\"/tasks\").at_root();")
        self.assertEqual(problems(self.tmp), [
            f"undocumented Gateway call: GET /api/v1/nodes/whoami at {CLIENT}:198"])

    def test_a_path_join_in_a_new_file(self):
        self.add("conn/apps/server/crates/conn-server/src/sleeper.rs",
                 'pub fn url(base: &str, id: &str) -> String {\n'
                 '    reqwest_post(format!("{base}/api/v1/instances/{id}/sleep"))\n}\n')
        found = problems(self.tmp)
        self.assertEqual(found, ["undocumented Gateway call: ? /api/v1/instances/{}/sleep at "
                                 "conn/apps/server/crates/conn-server/src/sleeper.rs:2"])

    def test_a_new_allowlist_arm(self):
        self.edit(GATEWAY, '(Get, Some(["environments", id, "session"])) => is_key(id),',
                  '(Get, Some(["environments", id, "session"])) => is_key(id),\n'
                  '        (Delete, Some(["profiles", id])) => is_orbit_id(id),')
        self.assertEqual(problems(self.tmp), [
            f"undocumented Gateway call: DELETE /api/v1/conn/profiles/{{}} at {GATEWAY}:424"])

    def test_a_changed_method_is_a_new_call(self):
        self.edit(TOOLBAR, '"GET",\n                    "/api/v1/instances/resolve"',
                  '"POST",\n                    "/api/v1/instances/resolve"')
        found = problems(self.tmp)
        self.assertIn(f"undocumented Gateway call: POST /api/v1/instances/resolve at {TOOLBAR}:513", found)
        self.assertIn("stale caller row: GET /api/v1/instances/resolve (Desktop web toolbar) "
                      f"not found in {TOOLBAR}", found)

    def test_a_relative_call_in_swift_and_in_a_panel(self):
        self.edit(PUSH, 'appending(path: "me/push-device"))',
                  'appending(path: "me/push-device"))\n'
                  '        let x = Self.gatewayBase.appending(path: "me/devices")')
        self.edit(LOADING, "const res = await get(`/tasks?${qs.toString()}`);",
                  "const res = await get(`/tasks?${qs.toString()}`);\n"
                  "      await get(`/projects/${id}/documents`);")
        found = problems(self.tmp)
        self.assertEqual(len(found), 2, found)
        self.assertIn(f"undocumented Gateway call: PUT /api/v1/conn/me/devices at {PUSH}:126", found)
        self.assertIn("undocumented Gateway call: GET /api/v1/projects/{}/documents at "
                      f"{LOADING}:46", found)

    def test_a_new_panel_capability_grant(self):
        self.add("conn/apps/gpui/panels/notes/conn-panel.json",
                 '{"id": "notes", "capabilities": ["api.send"]}\n')
        self.edit(MANIFEST, '"capabilities": ["api.send"]',
                  '"capabilities": ["api.send"], "also": ["api.send"]')
        found = problems(self.tmp)
        self.assertIn("undocumented Gateway call: * api.send at "
                      "conn/apps/gpui/panels/notes/conn-panel.json:1", found)
        self.assertTrue(any(f.startswith(f"{MANIFEST} has 2 capability sites") for f in found), found)

    def test_comments_and_tests_are_not_calls(self):
        self.edit(CLIENT, "let mut request = GatewayRequest::get(\"/tasks\").at_root();",
                  "// GatewayRequest::get(\"/nope\") and \"/api/v1/nope\"\n"
                  "        let mut request = GatewayRequest::get(\"/tasks\").at_root();")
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
        path = self.tmp / callers.OPENAPI
        doc = json.loads(path.read_text())
        doc["paths"]["/api/v1/conn/me/push-device"] = {"put": {"operationId": "conn-push-device-set"}}
        path.write_text(json.dumps(doc))
        self.assertEqual(problems(self.tmp), [
            "now served: PUT /api/v1/conn/me/push-device is conn-push-device-set; mark it supported"])

    def test_the_native_attention_sender_starts_sending(self):
        self.edit(ATTENTION, "pub fn native_sender() -> Option<Arc<dyn AttentionSender>> {\n    None\n}",
                  "pub fn native_sender() -> Option<Arc<dyn AttentionSender>> {\n    Some(build())\n}")
        self.assertEqual(problems(self.tmp), [
            f"classification broken: native attention sender ({ATTENTION}) no longer holds; "
            "add a caller row"])

    def test_the_panels_helper_called_outside_tests(self):
        self.add("conn/crates/conn-orbit/src/use_panels.rs",
                 "pub async fn load(c: &Client) { let _ = c.list_panels().await; }\n")
        self.assertEqual(problems(self.tmp), [
            "classification broken: OrbitProfileClient::list_panels is called outside tests at "
            "conn/crates/conn-orbit/src/use_panels.rs:1; add a caller row"])

    def test_a_gap_needs_an_owner_and_a_reason(self):
        path = self.tmp / callers.DATA
        data = json.loads(path.read_text())
        row = next(r for r in data["rows"] if r["site"]["shape"] == "/api/v1/conn/me/push-device")
        row["retirement"] = {"owner": "", "reason": "later"}
        path.write_text(json.dumps(data))
        self.assertEqual(problems(self.tmp), [
            "gap without a retirement owner and a concrete reason: "
            "PUT /api/v1/conn/me/push-device (iPhone PushRegistration)"])

    def test_a_deleted_call_leaves_a_stale_row(self):
        self.edit(TOOLBAR, '"/api/v1/instances/{}/logs"', '"/api/v1/instances/{}/log-tail"')
        found = problems(self.tmp)
        self.assertIn("stale caller row: GET /api/v1/instances/{}/logs (Desktop web toolbar) "
                      f"not found in {TOOLBAR}", found)
        self.assertTrue(any(re.match(r"undocumented Gateway call: GET /api/v1/instances/\{\}/log-tail", f)
                            for f in found), found)


class Regressions(Mutations):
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
        self.assertIn(f"ProcessAction::word has an arm that is not a literal word at {TOOLBAR}:58: "
                      "RESTART", found)
        self.assertIn("Desktop web toolbar names POST /api/v1/processes/{}/restart, which "
                      f"ProcessAction::word in {TOOLBAR} no longer sends", found)

    def test_a_post_helper_in_the_tasks_panel(self):
        self.add(BRIDGE, (self.tmp / BRIDGE).read_text() +
                 "export async function orbitGatewayPost(bridge: ConnPanelBridgeConfig, url: string) {\n"
                 "  return fetch(`${bridge.url}/api/send`, { method: \"POST\", body: JSON.stringify({ method: \"POST\", url }) });\n}\n")
        self.edit(APP, "await orbitGatewayGet(activeBridge, `${ORBIT_BASE}/task-insights",
                  "await orbitGatewayPost(activeBridge, `${ORBIT_BASE}/task-insights")
        self.assertEqual(problems(self.tmp), [
            f"stale caller row: GET /api/v1/task-insights (tasks panel (bundled)) not found in {APP}",
            f"undocumented Gateway call: ? /api/v1/task-insights via orbitGatewayPost at {APP}:154",
            f"boundary changed: the tasks panel has one Gateway send, and it is a GET ({BRIDGE}) "
            "matches 2 times, not 1; review the calls it lets through and update callers.json"])

    def test_a_wrapped_post_with_a_raised_count(self):
        self.edit(APP, "/** A Gateway read below `/api/v1` as JSON",
                  "function gatewayPost(bridge: ConnPanelBridgeConfig, path: string) {\n"
                  "  return orbitGatewayPost(bridge, `${ORBIT_BASE}${path}`);\n}\n\n"
                  "/** A Gateway read below `/api/v1` as JSON")
        self.edit(APP, "    let res: GatewayAnswer;\n",
                  "    let res: GatewayAnswer;\n    await gatewayPost(activeBridge, `/tasks/${taskId}/cancel`);\n")
        self.json_row(APP, "/api/v1/{}", count=2)
        self.assertEqual(problems(self.tmp), [
            f"{APP} has 1 relative sites GET /api/v1/{{}} (lines 53), its row names 2: document the new one",
            f"undocumented Gateway call: ? /api/v1/{{}} via orbitGatewayPost at {APP}:57",
            f"undocumented Gateway call: ? /api/v1/tasks/{{}}/cancel via gatewayPost at {APP}:195"])

    def test_curl_methods_in_the_registration_shell(self):
        self.edit(REGISTER, '--data-binary @- "$gateway/api/v1/conn/environments")',
                  '-X DELETE --data-binary @- "$gateway/api/v1/conn/environments")')
        self.add(REGISTER, (self.tmp / REGISTER).read_text() +
                 'curl -sS -o /dev/null "$gateway/api/v1/conn/environments"\n')
        found = problems(self.tmp)
        self.assertEqual(len(found), 3, found)
        self.assertIn(f"undocumented Gateway call: DELETE /api/v1/conn/environments at {REGISTER}:104", found)
        self.assertTrue(any(f.startswith("undocumented Gateway call: GET /api/v1/conn/environments")
                            for f in found), found)
        self.assertTrue(any(f.startswith("stale caller row: POST /api/v1/conn/environments") for f in found))

    def test_a_second_threads_request_in_thread_push(self):
        self.edit(THREAD_PUSH, "fn request(base: &str, thread: &NewThread)",
                  "pub async fn forget(base: &str, id: &str) {\n"
                  "    let url = format!(\"{base}/api/v1/conn/environments/{id}/threads\");\n"
                  "    let _ = crate::orbit_link::send_json(Method::DELETE, url, None, SEND_TIMEOUT).await;\n}\n\n"
                  "fn request(base: &str, thread: &NewThread)")
        found = problems(self.tmp)
        self.assertEqual(len(found), 2, found)
        self.assertIn(f"undocumented Gateway call: DELETE /api/v1/conn/environments/{{}}/threads at {THREAD_PUSH}:120", found)
        self.assertIn(f"boundary changed: thread_push sends one method, POST ({THREAD_PUSH}) matches 2 times, "
                      "not 1; review the calls it lets through and update callers.json", found)

    def test_a_far_threads_url_without_a_method(self):
        self.edit(THREAD_PUSH, "fn request(base: &str, thread: &NewThread)",
                  "pub fn other(base: &str) -> String {\n"
                  "    format!(\"{base}/api/v1/conn/environments/{}/threads\", \"x\")\n}\n\n"
                  "fn request(base: &str, thread: &NewThread)")
        found = problems(self.tmp)
        self.assertEqual(len(found), 1, found)
        self.assertRegex(found[0], r"thread_push.rs has 2 literal sites \? /api/v1/conn/environments/\{\}/threads "
                                   r"\(lines 120, 125\), its row names 1")

    def test_orbit_link_uses_of_a_listed_path(self):
        self.edit(ORBIT_LINK, "    async fn pair(&self, environment_id: &str)",
                  "    async fn forget(&self) {\n"
                  "        let path = String::from(\"/api/v1/instances\");\n"
                  "        let _ = (self.transport)(VERB, path).await;\n"
                  "        let _ = self.list(\"/api/v1/nodes\").await;\n    }\n\n"
                  "    async fn pair(&self, environment_id: &str)")
        found = problems(self.tmp)
        self.assertEqual(len(found), 2, found)
        self.assertIn(f"undocumented Gateway call: ? /api/v1/instances at {ORBIT_LINK}:368", found)
        self.assertTrue(found[0].startswith(f"{ORBIT_LINK} has 2 literal sites GET /api/v1/nodes"), found)

    def test_a_renamed_panels_helper_called_from_shipped_code(self):
        self.edit(PANELS, "pub async fn list_panels(&self)", "pub async fn fetch_panels(&self)")
        self.edit(CLIENT, "    pub async fn list_tasks(&self",
                  "    pub async fn panels(&self) { let _ = self.profiles.fetch_panels().await; }\n\n"
                  "    pub async fn list_tasks(&self")
        found = problems(self.tmp)
        self.assertIn("stale caller row: GET /api/v1/conn/panels (conn-orbit) not found in "
                      f"{PANELS} fn list_panels", found)
        self.assertIn(f"undocumented Gateway call: GET /api/v1/conn/panels at {PANELS}:201", found)
        self.assertIn("classification broken: OrbitProfileClient::list_panels "
                      f"({PANELS}) no longer holds; add a caller row", found)

    def test_a_second_panels_request(self):
        self.edit(PANELS, "        let request = GatewayRequest::get(\"/panels\");",
                  "        let request = GatewayRequest::get(\"/panels\");\n"
                  "        let _again = GatewayRequest::get(\"/panels\");")
        self.assertEqual(problems(self.tmp), [
            f"{PANELS} has 2 gateway-request sites GET /api/v1/conn/panels (lines 201, 202), "
            "its row names 1: document the new one"])

    def test_a_swift_component_chain_and_a_late_http_method(self):
        self.edit(PUSH, "    // MARK: - Gateway calls",
                  "    func clearBadge() async {\n"
                  "        var request = URLRequest(url: Self.gatewayBase.appending(component: \"me\")"
                  ".appending(component: \"badge\"))\n"
                  "        request.setValue(\"application/json\", forHTTPHeaderField: \"Accept\")\n"
                  "        request.setValue(\"1\", forHTTPHeaderField: \"X-One\")\n"
                  "        request.setValue(\"2\", forHTTPHeaderField: \"X-Two\")\n"
                  "        request.httpMethod = \"DELETE\"\n"
                  "        await send(request, what: \"badge\")\n    }\n\n"
                  "    // MARK: - Gateway calls")
        self.assertEqual(problems(self.tmp), [
            f"undocumented Gateway call: DELETE /api/v1/conn/me/badge at {PUSH}:112"])

    def test_an_allowlist_helper_and_a_retargeted_variable_path(self):
        self.edit(GATEWAY, "            | (Post, Some([\"profiles\"]))\n    ) || match",
                  "            | (Post, Some([\"profiles\"]))\n    ) || is_push_call(request) || match")
        self.edit(THREAD_START, 'let path = "/instances";', 'let path = "/instances/batch";')
        found = problems(self.tmp)
        self.assertEqual(len(found), 1, found)
        self.assertRegex(found[0], r"^allowlist is_allowed_conn_method calls is_push_call at "
                                   + re.escape(GATEWAY) + r":\d+, which callers.json does not list")

    def test_an_allowlist_condition_outside_an_arm(self):
        self.edit(GATEWAY, "    use GatewayMethod::*;\n    matches!(",
                  "    use GatewayMethod::*;\n    (request.method == Post && request.path == \"/batch\") || matches!(")
        found = problems(self.tmp)
        self.assertEqual(len(found), 1, found)
        self.assertRegex(found[0], r"^allowlist is_allowed_conn_method admits Post outside a")

    def test_a_raised_gap_count_needs_the_baseline_too(self):
        self.edit(THREAD_PUSH, "fn request(base: &str, thread: &NewThread)",
                  "pub fn other(base: &str) -> String {\n"
                  "    format!(\"{base}/api/v1/conn/environments/{}/threads\", \"x\")\n}\n\n"
                  "fn request(base: &str, thread: &NewThread)")
        self.json_row(THREAD_PUSH, "/api/v1/conn/environments/{}/threads", count=2)
        found = problems(self.tmp)
        self.assertEqual(len(found), 1, found)
        self.assertRegex(found[0], r"^unsupported Hub call conn-server thread_push POST "
                                   r"/api/v1/conn/environments/\{environment\}/threads \(retirement-candidate\) "
                                   r"has 2 call sites .* \(lines 120, 125\), its baseline entry names 1$")

    def test_baseline_entries_are_exact_and_unique(self):
        path = self.tmp / callers.DATA
        data = json.loads(path.read_text())
        data["unsupported"].append(dict(data["unsupported"][0]))
        data["unsupported"].append({**data["unsupported"][0], "method": "FETCH"})
        path.write_text(json.dumps(data))
        found = problems(self.tmp)
        self.assertEqual(len(found), 2, found)
        self.assertTrue(found[1].startswith("bad unsupported baseline entry: conn-server managed target FETCH"))
        self.assertTrue(found[0].startswith("two unsupported baseline entries for conn-server managed target "
                                            "POST /api/v1/conn/managed/authority"))

    def test_the_check_counts_calls_by_client_and_lists_each_gap(self):
        calls, other, _ = callers.inventory(ROOT, callers.document_from(ROOT))
        counts = callers.counts(calls, other)
        self.assertEqual(counts["use_records_by_client"]["iPhone PushRegistration"], 2)
        self.assertEqual(sum(counts["use_records_by_client"].values()), counts["use_records"])
        self.assertEqual(len(counts["unsupported_calls"]), len(callers.load(ROOT)["unsupported"]))
        self.assertIn("iPhone PushRegistration PUT /api/v1/conn/me/push-device (deferred) at "
                      f"{PUSH}:125", counts["unsupported_calls"])

    def test_cfg_test_module_files_are_test_code(self):
        real = ROOT / MANAGED / "mod.rs"
        self.add(f"{MANAGED}/mod.rs", real.read_text() +
                 '#[cfg(any(test, feature = "lab"))]\nmod lab;\n')
        self.add(f"{MANAGED}/tests.rs", 'fn t() { let _ = "/api/v1/conn/managed/nope"; }\n')
        self.add(f"{MANAGED}/lab.rs", 'pub fn u() -> &\'static str { "/api/v1/conn/managed/lab" }\n')
        self.assertEqual(problems(self.tmp), [
            f"undocumented Gateway call: ? /api/v1/conn/managed/lab at {MANAGED}/lab.rs:1"])

    def test_dev_scope_is_reported_not_scanned(self):
        self.add("conn/tools/design-labs/lab-gpui/mock.ts", 'fetch("/api/v1/instances/1/sleep");\n')
        self.assertEqual(problems(self.tmp), [])
        scope = {e["path"]: e["files_naming_api_v1"]
                 for e in callers.dev_scope(self.tmp, callers.load(self.tmp))}
        self.assertEqual(scope["conn/tools/design-labs"], 1)
        self.assertTrue(all(e["reason"] for e in callers.load(self.tmp)["dev_scope"]))


if __name__ == "__main__":
    unittest.main()
