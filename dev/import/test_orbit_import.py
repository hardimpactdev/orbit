"""Tests of the import's decisions: run with `python3 -m unittest discover -s dev/import`."""
import json
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(__file__))
import orbit_import as oi  # noqa: E402

NODES = {9: "beast", 17: "services", 92: "beast-node"}


def project(**kw):
    p = {"id": 10, "slug": "dlf", "name": "DLF", "type": "laravel-app",
         "repository_url": "https://github.com/acme/dlf.git", "source_access": "github_app",
         "default_branch": "main", "root": "public", "node_id": None}
    p.update(kw)
    return p


def default(**kw):
    i = {"id": 27, "project_id": 10, "name": "default", "node_id": 9, "status": "active",
         "seed_commit": "3299c4da37b3b40b0bda289a2a8b5f8087c36a7e",
         "checkout_path": f"{oi.OLD_POOL_ROOT}27/rootfs/srv/workspace"}
    i.update(kw)
    return i


SNAP = {"seed-3299c4da37b3b40b0bda289a2a8b5f8087c36a7e"}


class Decision(unittest.TestCase):
    def test_an_active_container_default_with_its_seed_is_adopted(self):
        self.assertEqual(oi.default_decision(project(), default(), NODES, SNAP),
                         ("adopt", None, "seed-3299c4da37b3b40b0bda289a2a8b5f8087c36a7e"))

    def test_every_misfit_is_created_fresh_with_its_reason(self):
        cases = [
            (default(node_id=17), "runs on services"),
            (default(checkout_path="/fast/apps/ai-cli-proxy/default"), "host checkout"),
            (default(status="removing"), "is removing"),
            (default(seed_commit=None), "no seed snapshot"),
        ]
        for d, why in cases:
            mode, reason, snap = oi.default_decision(project(), d, NODES, SNAP)
            self.assertEqual((mode, snap), ("fresh", None), why)
            self.assertIn(why, reason)
        # A seed commit whose snapshot is gone.
        self.assertEqual(oi.default_decision(project(), default(), NODES, set())[0], "fresh")
        self.assertEqual(oi.default_decision(project(), None, NODES, SNAP)[:2],
                         ("fresh", "the running Orbit has no default Instance"))

    def test_a_generic_project_gets_no_instance(self):
        self.assertEqual(oi.default_decision(project(type="generic"), None, NODES, SNAP)[0], "none")


class Plan(unittest.TestCase):
    def plan(self, p=None, instances=None, routes=None, processes=None):
        return oi.plan_project(
            p or project(), instances if instances is not None else [default()], routes or [], NODES,
            [{"name": "composer", "command": "composer install", "timeout_seconds": 300}],
            [{"name": "build", "command": "npm run build", "timeout_seconds": 300, "required": True, "inputs": []}],
            processes or [], lambda _id: SNAP)

    def test_the_default_keeps_its_own_private_route_and_reports_the_rest(self):
        routes = [
            {"project_id": 10, "domain": "dlf.test", "publication": "private", "targets": [{"instance_id": 27}]},
            {"project_id": 10, "domain": "storybook.dlf.test", "publication": "private", "web_root": "storybook",
             "targets": [{"instance_id": 27}]},
            {"project_id": 10, "domain": "bookmark.dlf.test", "publication": "private",
             "targets": [{"instance_id": 3417}]},
            {"project_id": 11, "domain": "other.test", "publication": "private", "targets": [{"instance_id": 1}]},
        ]
        p = self.plan(routes=routes)
        self.assertEqual(p["default"]["domains"], ["dlf.test"])
        self.assertEqual(p["default"]["mode"], "adopt")
        gaps = "\n".join(p["gaps"])
        self.assertIn("storybook.dlf.test", gaps)
        self.assertIn("bookmark.dlf.test", gaps)
        self.assertNotIn("other.test", gaps)
        self.assertEqual(p["setup_steps"], [{"name": "composer", "command": "composer install",
                                             "timeout_seconds": 300}])
        self.assertEqual(p["project"]["root"], "public")
        self.assertNotIn("node", p["project"])

    def test_a_generic_project_names_its_node_and_no_repository(self):
        p = self.plan(p=project(type="generic", node_id=9, repository_url=None, root=None), instances=[])
        self.assertEqual(p["project"], {"slug": "dlf", "name": "DLF", "type": "generic", "node": "beast"})
        self.assertEqual(p["default"]["mode"], "none")
        self.assertEqual(p["gaps"], [])

    def test_a_process_that_cannot_run_in_a_container_is_a_gap(self):
        p = self.plan(processes=[
            {"name": "ssr", "environments": ["development"], "spec": {"runtime": "systemd", "command": ["node"]}},
            {"name": "redis", "environments": ["development"], "spec": {"runtime": "docker", "image": "redis"}},
        ])
        self.assertEqual(len(p["processes"]), 2)
        self.assertEqual([g for g in p["gaps"] if "process" in g],
                         ["process redis: runtime docker cannot run in an Instance container"])


class Export(unittest.TestCase):
    def test_only_the_old_orbits_unit_files_and_their_drop_ins_go(self):
        kinds = {"t3.service": "file", "t3.service.d": "directory", "syslog.service": "symlink",
                 "multi-user.target.wants": "directory", "timers.target.d": "directory",
                 "orbit-mail-1025.socket": "file", "ctrl-alt-del.target": "symlink"}
        units, dropins = oi.old_units(list(kinds), kinds.get)
        self.assertEqual(units, ["orbit-mail-1025.socket", "t3.service"])
        self.assertEqual(dropins, ["t3.service.d"])


class Apply(unittest.TestCase):
    def test_old_domains_move_to_omegas_suffix(self):
        self.assertEqual(oi.map_domain("dlf.test", "omega"), "dlf.omega")
        self.assertEqual(oi.map_domain("recall.orbit", "omega"), "recall.omega")
        self.assertEqual(oi.map_domain("storybook.conn-panel-ui.test", "orbit"), "storybook.conn-panel-ui.orbit")
        self.assertIsNone(oi.map_domain("localhost", "omega"))

    def test_the_dry_run_line_names_the_seed_decision(self):
        p = Plan().plan(routes=[{"project_id": 10, "domain": "dlf.test", "publication": "private",
                                 "targets": [{"instance_id": 27}]}])
        line = oi.describe(p, "omega", "shark")
        self.assertIn("ADOPTED from instance-27/seed-3299c4da", line)
        self.assertIn("Route dlf.omega", line)
        p["default"].update(mode="fresh", reason="the default is a host checkout, not a container")
        self.assertIn("FRESH (the default is a host checkout", oi.describe(p, "omega", "shark"))

    def test_a_dry_run_writes_nothing(self):
        calls = []

        class Fake(oi.Omega):
            def call(self, method, path, body=None, raw=None, timeout=60):
                calls.append((method, path))
                return 404, {}

        p = Plan().plan()
        with tempfile.TemporaryDirectory() as d:
            plan = os.path.join(d, "plan.json")
            token = os.path.join(d, "token")
            json.dump({"projects": [p], "missing": []}, open(plan, "w"))
            open(token, "w").write("t")
            a = oi.main.__globals__["argparse"].Namespace(
                plan=plan, token_file=token, api="http://x/api/v1", node="shark", domain_suffix="omega",
                archives=d, only=None, dry_run=True, records_only=False)
            orig = oi.Omega
            oi.Omega = Fake
            try:
                self.assertEqual(oi.cmd_apply(a), 0)
            finally:
                oi.Omega = orig
        self.assertTrue(calls)
        self.assertTrue(all(m == "GET" for m, _ in calls), calls)


if __name__ == "__main__":
    unittest.main()
