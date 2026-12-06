"""A running container whose manager lacks the environment file's assignments reloads systemd, so units that start from then on take them
(instance_container_files.py, MANAGER_ENVIRONMENT; docs/reference/development-containers.md#egress-and-dns): the egress proxy's address
of a container that was made from another Node's seed. The manager is asked, not the write, so a container that was frozen at the write or
whose reload failed is reloaded by the next converge that finds it running. A stopped container reads the file at its next boot, and a
frozen one refuses `exec`. Real systemd 255 re-reads `DefaultEnvironment` on `daemon-reload`, from every drop-in in name order with a later
assignment winning; this fake manager does the same. A nested fleet's Instance has a longer `NO_PROXY` in `99-orbit-node-services.conf`,
so its manager holds that value and is current."""

import importlib.util
import subprocess
import unittest
from pathlib import Path
from unittest.mock import patch

SOURCE = Path(__file__).resolve().parents[1] / "ansible/instance_container_files.py"
SPEC = importlib.util.spec_from_file_location("instance_container_files_manager_environment", SOURCE)
FILES = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(FILES)

PROJECT = "orbit-instances"
WRONG = ("# Managed by Orbit.\n[Manager]\nDefaultEnvironment=PATH=/bin HTTP_PROXY=http://10.253.0.1:3128 NO_PROXY=localhost,10.253.0.1 "
         "no_proxy=localhost,10.253.0.1\n")
RIGHT = ("# Managed by Orbit.\n[Manager]\nDefaultEnvironment=PATH=/bin HTTP_PROXY=http://10.253.4.1:3128 NO_PROXY=localhost,10.253.4.1 "
         "no_proxy=localhost,10.253.4.1\n")
NODE_SERVICES = "/etc/systemd/system.conf.d/99-orbit-node-services.conf"
# The nested fleet's bypass (instance_node_services.py, proxy_files): it names the Node services beside what RIGHT names.
OVERRIDE = ("# Managed by Orbit.\n[Manager]\nDefaultEnvironment=NO_PROXY=localhost,10.253.4.1,10.44.0.7 "
            "no_proxy=localhost,10.253.4.1,10.44.0.7\n")
APT = "// Managed by Orbit.\nAcquire::http::Proxy \"http://10.253.4.1:3128\";\n"


def assignments(content):
    return content.partition("DefaultEnvironment=")[2].split("\n")[0].split()


def manager(held):
    """What systemd holds after reading every drop-in in name order: a later assignment of a variable wins."""
    environment = {}
    for path in sorted(path for path in held if path.startswith("/etc/systemd/system.conf.d/") and path.endswith(".conf")):
        environment.update(assignment.split("=", 1) for assignment in assignments(held[path]))
    return [f"{key}={value}" for key, value in environment.items()]


class Containers:
    """A container's files by path and the environment its manager holds: `daemon-reload` makes the manager read the file again, as
    systemd does, and `show-environment` lists what it holds."""

    def __init__(self, held, manager, running=True):
        self.held, self.manager, self.running, self.calls = held, list(manager), running, []

    def __call__(self, *args, stdin=None, ok=(0,), timeout=None):
        self.calls.append(args)
        if args[:2] == ("file", "pull"):
            content = self.held.get(args[4][len("app"):])
            return subprocess.CompletedProcess(args, 0 if content is not None else 1, content or "", "")
        if args[:2] == ("file", "push"):
            self.held[args[-1][len("app"):]] = stdin
        if args[0] == "exec":
            command = args[args.index("--") + 1:]
            if command == ("systemctl", "show-environment"):
                return subprocess.CompletedProcess(args, 0, "\n".join(self.manager) + "\n", "")
            if command == ("systemctl", "daemon-reload"):
                self.manager = manager(self.held)
            if command[:2] == ("ls", "-1"):
                folder = command[2] + "/"
                listed = sorted(path[len(folder):] for path in self.held if path.startswith(folder) and "/" not in path[len(folder):])
                return subprocess.CompletedProcess(args, 0 if listed else 2, "\n".join(listed) + "\n" if listed else "", "")
        return subprocess.CompletedProcess(args, 0, "", "")

    def execs(self):
        return [list(call[call.index("--") + 1:]) for call in self.calls if call[0] == "exec"]

    def reloads(self):
        return [call for call in self.execs() if call == ["systemctl", "daemon-reload"]]


class InstanceContainerManagerEnvironmentTest(unittest.TestCase):
    def run_container(self, status, incus, tolerate=False):
        summary = {key: [] for key in ["written", "removed", "ldconfig", "ca_bundle", "cache_dropped", "reload", "frozen", "skipped",
                                       "browser_trust", "gone", "failed"]}
        trust = {"path": "/usr/local/share/ca-certificates/orbit.crt", "content": "pem", "body": "", "hash": "0a1b2c3d", "directory": "/etc/ssl/certs",
                 "files": [], "links": []}
        files = [{"path": "/etc/apt/apt.conf.d/90orbit-egress", "content": APT, "mode": "0644"},
                 {"path": FILES.MANAGER_ENVIRONMENT, "content": RIGHT, "mode": "0644"}]
        with patch.object(FILES, "incus", incus), patch.object(FILES, "browser_trust"), patch.object(FILES, "subject_hash", return_value=None), \
                patch.object(FILES, "confirmed_state", return_value="Running"):
            FILES.container(PROJECT, {"name": "app", "status": status}, files, trust, {}, "/opt/orbit-runtime/current/lib", [], False, summary)
        return summary

    def test_a_running_container_whose_manager_holds_the_old_address_reloads_systemd_once_after_the_write(self):
        incus = Containers({FILES.MANAGER_ENVIRONMENT: WRONG}, assignments(WRONG))
        summary = self.run_container("Running", incus)
        self.assertEqual(summary["reload"], [f"{PROJECT}/app"])
        self.assertEqual(len(incus.reloads()), 1)
        self.assertEqual(incus.held[FILES.MANAGER_ENVIRONMENT], RIGHT)
        self.assertEqual(incus.manager, assignments(RIGHT))
        written = [index for index, call in enumerate(incus.calls) if call[:2] == ("file", "push") and call[-1].endswith(FILES.MANAGER_ENVIRONMENT)]
        reloaded = [index for index, call in enumerate(incus.calls) if call[0] == "exec" and "daemon-reload" in call]
        self.assertLess(written[0], reloaded[0])

    def test_a_container_whose_manager_holds_the_file_is_not_reloaded(self):
        incus = Containers({FILES.MANAGER_ENVIRONMENT: RIGHT, "/etc/apt/apt.conf.d/90orbit-egress": APT}, assignments(RIGHT) + ["LANG=C"])
        summary = self.run_container("Running", incus)
        self.assertEqual((summary["reload"], summary["written"], incus.reloads()), ([], [], []))

    def test_a_container_that_held_the_file_but_not_in_its_manager_is_reloaded_by_the_next_converge(self):
        # Frozen at the write, or its reload failed: the file is current, the manager is not.
        incus = Containers({FILES.MANAGER_ENVIRONMENT: RIGHT, "/etc/apt/apt.conf.d/90orbit-egress": APT}, assignments(WRONG))
        summary = self.run_container("Running", incus)
        self.assertEqual((summary["written"], summary["reload"], len(incus.reloads())), ([], [f"{PROJECT}/app"], 1))
        self.assertEqual(incus.manager, assignments(RIGHT))
        self.run_container("Running", incus)
        self.assertEqual(len(incus.reloads()), 1)

    def test_a_nested_fleet_instance_keeps_its_node_services_bypass_and_reloads_only_while_its_proxy_is_stale(self):
        # The incident review of 4 December 2026: the later drop-in's longer NO_PROXY wins, so a current manager never equals this file.
        incus = Containers({FILES.MANAGER_ENVIRONMENT: WRONG, NODE_SERVICES: OVERRIDE}, [])
        incus.manager = manager(incus.held)
        summary = self.run_container("Running", incus)
        self.assertEqual((summary["reload"], len(incus.reloads())), ([f"{PROJECT}/app"], 1))
        self.assertEqual(incus.held[NODE_SERVICES], OVERRIDE)
        self.assertIn("HTTP_PROXY=http://10.253.4.1:3128", incus.manager)
        self.assertIn("NO_PROXY=localhost,10.253.4.1,10.44.0.7", incus.manager)
        self.assertIn("no_proxy=localhost,10.253.4.1,10.44.0.7", incus.manager)
        self.run_container("Running", incus)
        self.assertEqual(len(incus.reloads()), 1)

    def test_a_stopped_container_gets_the_file_and_reads_it_at_its_boot_and_a_frozen_one_runs_nothing(self):
        for status in ("Stopped", "Frozen"):
            with self.subTest(status=status):
                incus = Containers({FILES.MANAGER_ENVIRONMENT: WRONG}, assignments(WRONG))
                summary = self.run_container(status, incus)
                self.assertEqual(incus.held[FILES.MANAGER_ENVIRONMENT], RIGHT)
                self.assertEqual((summary["reload"], incus.execs()), ([], []))

    def test_a_failed_reload_fails_the_container_and_no_other(self):
        class Refuses(Containers):
            def __call__(self, *args, **kwargs):
                if args[0] == "exec" and "daemon-reload" in args:
                    raise FILES.IncusFailure("incus exec: systemd is not running")
                return super().__call__(*args, **kwargs)

        incus = Refuses({FILES.MANAGER_ENVIRONMENT: WRONG}, assignments(WRONG))
        summary = self.run_container("Running", incus)
        self.assertEqual(len(summary["failed"]), 1)
        self.assertIn("systemd is not running", summary["failed"][0])


if __name__ == "__main__":
    unittest.main()
