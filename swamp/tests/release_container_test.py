"""Exercise the identity checks on a release container and its immutable snapshot."""

import importlib.util
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import call, patch


def load(name, relative):
    location = Path(__file__).resolve().parents[1] / relative
    spec = importlib.util.spec_from_file_location(name, location)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


release = load("release_container", "scripts/release-container.py")
power = load("instance_power", "ansible/files/instance-container-power.py")
SHA = "a" * 40
DIGEST = "sha256:" + "f" * 64


def record(name, role, operation="13", status="Running", **tags):
    identity = {"role": role, "target": "instance-8", "operation": operation, **tags}
    return {"name": name, "status": status, "config": {release.PREFIX + k: v for k, v in identity.items()}}


def addressed_candidate(**interfaces):
    return {
        **record("instance-8-" + SHA[:12], "candidate", commit=SHA),
        "expanded_devices": {"eth0": {"type": "nic", "network": "orbitgw0", "ipv4.address": "10.2.3.4"}},
        "state": {"network": {
            interface: {"addresses": [
                {"family": "inet", "scope": "global", "address": ip} for ip in addresses
            ]} for interface, addresses in interfaces.items()
        }},
    }


def cgroup(group, anon=0, shmem=0, kernel=0, cache=0, sock=0, locked=0, swap=0):
    """A cgroup v2 memory.current, memory.stat and memory.swap.current. The kernel counts shmem and locked file pages
    inside file, but only the file cache sits on the file LRUs; socket buffers are charged apart from kernel memory."""
    path = "/sys/fs/cgroup/" + group
    return {path + "/memory.current": f"{anon + shmem + kernel + cache + sock + locked}\n",
            path + "/memory.swap.current": f"{swap}\n",
            path + "/memory.stat": (f"anon {anon}\nfile {cache + shmem + locked}\nkernel {kernel}\nsock {sock}\nshmem {shmem}\n"
                                    f"active_file {cache // 2}\ninactive_file {cache - cache // 2}\nunevictable {locked}\n")}


def node_files(files):
    """Path.read_text over these files; any other path is missing, as on a host without that cgroup."""
    def read(path):
        if str(path) not in files:
            raise FileNotFoundError(str(path))
        return files[str(path)]
    return patch.object(Path, "read_text", autospec=True, side_effect=read)


class ReleaseTest(unittest.TestCase):
    def setUp(self):
        # The Gateway inventory names live and old; nothing else is owned.
        state = Path(tempfile.mkdtemp())
        self.addCleanup(lambda: __import__("shutil").rmtree(state))
        (state / "inventory.json").write_text(json.dumps({"version": 2, "live": SHA, "old": "b" * 40}))
        for name, value in (("GATEWAY_INVENTORY", state / "inventory.json"), ("GATEWAY_CANDIDATE", state / "candidate")):
            patcher = patch.object(release, name, value)
            patcher.start()
            self.addCleanup(patcher.stop)

    def test_capacity_refuses_each_shortage_before_mutating_a_release(self):
        gib, mib = 1024**3, 1024**2
        prep = {"name": "prepare-instance-8", "status": "Frozen", "expanded_config": {},
                "state": {"memory": {"usage": mib, "swap_usage": 0}},
                "expanded_devices": {"root": {"pool": "selected-pool"}}}
        # Incus's usage counts live's file cache and reports no preparer swap; the cgroups say what each holds.
        live = {"name": "instance-8-" + SHA[:12], "status": "Running", "expanded_config": {"limits.memory": "2GiB"},
                "state": {"memory": {"usage": 4 * gib, "swap_usage": 0, "total": 2 * gib}}}
        args = ["capacity", "instance-8", "--live", SHA[:12]]
        for ram, swap, disk, shortage in [(6, 1, 10, None), (5, 1, 10, "ram"), (6, 0, 10, "swap"), (6, 1, 3, "pool")]:
            files = {"/proc/meminfo": f"MemAvailable: {ram * gib // 1024} kB\nSwapFree: {swap * gib // 1024} kB",
                     "/proc/swaps": "Filename\tType\tSize\tUsed\tPriority\n/swap.img\tfile\t1\t0\t-2\n",
                     **cgroup("lxc.payload.orbit-releases_" + prep["name"], kernel=mib, swap=gib),
                     **cgroup("lxc.payload.orbit-releases_" + live["name"], anon=gib - mib, kernel=mib, cache=3 * gib)}
            pool = json.dumps({"space": {"total": disk * gib, "used": 0}})
            with self.subTest(shortage=shortage), patch.object(release, "preparer", return_value=prep), \
                    patch.object(release, "release", return_value=live), node_files(files), \
                    patch("subprocess.check_output", return_value=pool) as query, patch.object(release, "power") as power, \
                    patch.object(release, "datasets", return_value="tank"), patch.object(release, "zfs", return_value=f"{3 * gib}\n"):
                if shortage:
                    with self.assertRaisesRegex(ValueError, f"deployment.node_capacity: {shortage} needs"):
                        release.main(args)
                else:
                    self.assertEqual(release.main(args)["required_bytes"], {"ram": 6 * gib - mib, "swap": gib, "pool": 4 * gib})
                self.assertEqual(query.call_args.args[0][-1], "/1.0/storage-pools/selected-pool/resources")
                power.assert_not_called()

    def test_container_memory_is_its_cgroup_charge_less_the_file_cache(self):
        gib, mib = 1024**3, 1024**2
        group = "lxc.payload.orbit-releases_gateway-" + SHA[:12]
        container = {"name": "gateway-" + SHA[:12], "status": "Running", "expanded_config": {},
                     "state": {"memory": {"usage": 3 * gib + 800 * mib, "swap_usage": 0, "total": 8 * gib}}}
        with node_files(cgroup(group, anon=700 * mib, shmem=20 * mib, kernel=80 * mib, cache=3 * gib, swap=100 * mib)):
            self.assertEqual(release.memory_use(container), (900 * mib, 800 * mib, 100 * mib))
            # A configured limit stays the larger figure.
            limited = {**container, "expanded_config": {"limits.memory": "2GiB"},
                       "state": {"memory": {**container["state"]["memory"], "total": 2 * gib}}}
            self.assertEqual(release.memory_use(limited), (2 * gib, 800 * mib, 100 * mib))
        # Queued socket buffers and locked file pages are charged and cannot be dropped, so they count.
        with node_files(cgroup(group, anon=700 * mib, sock=25 * mib, locked=6 * mib, cache=3 * gib, swap=100 * mib)):
            self.assertEqual(release.memory_use(container)[1], 731 * mib)
        # A frozen preparer that swapped its work out still holds its kernel memory; a measured zero swap is genuine.
        frozen = {**container, "status": "Frozen", "state": None}
        with node_files(cgroup(group, kernel=30 * mib, swap=18153472)):
            self.assertEqual(release.memory_use(frozen), (30 * mib + 18153472, 30 * mib, 18153472))
        with node_files(cgroup(group, kernel=30 * mib)):
            self.assertEqual(release.memory_use(frozen), (30 * mib, 30 * mib, 0))
        # A stopped container has no cgroup and holds nothing.
        with node_files({}):
            self.assertEqual(release.memory_use({**container, "status": "Stopped", "state": None}), (0, 0, 0))

    def test_container_memory_refuses_an_unreadable_or_empty_cgroup(self):
        group = "lxc.payload.orbit-releases_gateway-" + SHA[:12]
        files = cgroup(group, anon=1024**2)
        current, swap, stat = (key for key in files)
        for status in ("Running", "Frozen"):
            # Incus reads its usage and swap counters separately; neither is read, so they cannot hide a failed read.
            container = {"name": "gateway-" + SHA[:12], "status": status, "expanded_config": {},
                         "state": {"memory": {"usage": 442368, "swap_usage": 0}}}
            for case, read in (("no memory.current", {swap: files[swap], stat: files[stat]}),
                               ("no memory.stat", {current: files[current], swap: files[swap]}),
                               ("no memory.swap.current", {current: files[current], stat: files[stat]}),
                               ("no file LRU field", {current: files[current], swap: files[swap], stat: "anon 5\nfile 0\n"}),
                               ("garbled", {current: "many\n", swap: files[swap], stat: files[stat]}),
                               ("garbled swap", {current: files[current], swap: "max\n", stat: files[stat]}),
                               ("only file cache", cgroup(group, cache=1024**3))):
                with self.subTest(status=status, case=case), node_files(read), self.assertRaisesRegex(ValueError, "cannot measure"):
                    release.memory_use(container)

    def test_a_configured_limit_must_be_resolved_and_an_unlimited_container_needs_no_incus_memory_state(self):
        gib, mib = 1024**3, 1024**2
        group = "lxc.payload.orbit-releases_gateway-" + SHA[:12]
        with node_files(cgroup(group, anon=18 * mib)):
            for status in ("Running", "Frozen"):
                limited = {"name": "gateway-" + SHA[:12], "status": status, "expanded_config": {"limits.memory": "2GiB"}}
                for case, state in (("no state", None), ("no memory", {}), ("zero total", {"memory": {"total": 0}})):
                    with self.subTest(status=status, case=case), self.assertRaisesRegex(ValueError, "cannot measure gateway-"):
                        release.memory_use({**limited, "state": state})
                self.assertEqual(release.memory_use({**limited, "state": {"memory": {"total": 2 * gib}}}), (2 * gib, 18 * mib, 0))
                unlimited = {**limited, "expanded_config": {}, "state": None}
                self.assertEqual(release.memory_use(unlimited), (18 * mib, 18 * mib, 0))

    def test_first_gateway_build_counts_host_fpm_and_gateway_processes_without_file_cache(self):
        services = [
            ("php8.5-fpm.service", "", "active", "/system.slice/php8.5-fpm.service"),
            ("orbit-process-4.service", "/home/orbit/orbit/apps/gateway", "active", "/system.slice/orbit-process-4.service"),
            ("orbit-process-5.service", "/other/app", "active", "/system.slice/orbit-process-5.service"),
            ("orbit-process-6.service", "/home/orbit/orbit/apps/gateway", "inactive", ""),
        ]
        output = "\n\n".join(f"Id={name}\nWorkingDirectory={cwd}\nActiveState={active}\nControlGroup={group}"
                               for name, cwd, active, group in services)
        files = {**cgroup("system.slice/php8.5-fpm.service", 5000, 600, 400, cache=90000),
                 **cgroup("system.slice/orbit-process-4.service", 1000, 0, 200, cache=5000, sock=30, locked=4),
                 **cgroup("system.slice/orbit-process-5.service", 15000)}
        with patch("subprocess.check_output", return_value=output) as show, node_files(files):
            self.assertEqual(release.host_gateway_memory(), (7234, 7234, 0))
        self.assertIn("Id,WorkingDirectory,ActiveState,ControlGroup", show.call_args.args[0])

    def first_move(self, units, prep):
        """Node 14 on 2026-11-29: 4829 MiB available, and a host Gateway whose units hold the given cgroup files."""
        mib = 1024**2
        record = {"name": "prepare-gateway", "status": "Running", "expanded_config": {},
                  "state": {"memory": {"usage": 227 * mib, "swap_usage": 0}}, "expanded_devices": {"root": {"pool": "releases"}}}
        show = "\n\n".join(f"Id={name}\nWorkingDirectory=/home/orbit/orbit/apps/gateway\nActiveState=active\n"
                             f"ControlGroup=/system.slice/{name}" for name in units)
        files = {"/proc/meminfo": f"MemAvailable: {4829 * 1024} kB\nSwapFree: 0 kB",
                 **cgroup("lxc.payload.orbit-releases_prepare-gateway", **prep),
                 **{path: text for files in units.values() for path, text in files.items()}}
        pool = json.dumps({"space": {"total": 50 * 1024**3, "used": 0}})
        stack = __import__("contextlib").ExitStack()
        stack.enter_context(patch.object(release, "preparer", return_value=record))
        stack.enter_context(patch.object(release, "host_gateway_usage", return_value=200 * mib))
        stack.enter_context(node_files(files))
        stack.enter_context(patch("subprocess.check_output", side_effect=lambda argv, **_: show if argv[0] == "systemctl" else pool))
        return stack, stack.enter_context(patch.object(release, "power"))

    def test_a_host_gateway_held_mostly_in_file_cache_is_admitted_but_anon_memory_counts_in_full(self):
        mib = 1024**2
        args = ["capacity", "gateway", "--host-gateway"]
        prep = {"anon": 150 * mib, "kernel": 50 * mib, "cache": 27 * mib}
        fpm, process = "system.slice/php8.5-fpm.service", "system.slice/orbit-process-4.service"
        # 3350 MiB in MemoryCurrent, 1784 MiB of it file cache: the old rule asked 7497 MiB and refused the move.
        cached = {"php8.5-fpm.service": cgroup(fpm, anon=1100 * mib, shmem=16 * mib, kernel=150 * mib, cache=1584 * mib),
                  "orbit-process-4.service": cgroup(process, anon=250 * mib, kernel=50 * mib, cache=200 * mib)}
        stack, power = self.first_move(cached, prep)
        with stack:
            # One extra 1566 MiB working copy - 200 MiB preparation + 1 GiB: the preparer becomes the candidate.
            self.assertEqual(release.main(args)["required_bytes"]["ram"], (1566 - 200 + 1024) * mib)
        power.assert_not_called()
        # 4316 MiB of anonymous memory counts in full and one extra copy of it does not fit.
        held = {"php8.5-fpm.service": cgroup(fpm, anon=3400 * mib, shmem=16 * mib, kernel=150 * mib),
                "orbit-process-4.service": cgroup(process, anon=700 * mib, kernel=50 * mib)}
        stack, power = self.first_move(held, prep)
        with stack, self.assertRaisesRegex(ValueError, f"gateway.release_node_capacity: ram needs {(4316 - 200 + 1024) * mib} bytes"):
            release.main(args)
        power.assert_not_called()

    def test_a_host_gateway_unit_without_a_readable_or_positive_figure_refuses_before_anything_wakes(self):
        mib = 1024**2
        args = ["capacity", "gateway", "--host-gateway"]
        group = "system.slice/orbit-process-4.service"
        whole = cgroup(group, anon=mib)
        current, _swap, stat = (key for key in whole)
        for case, files in (("unreadable", {}), ("no memory.current", {stat: whole[stat]}),
                            ("no file LRU field", {current: whole[current], stat: "anon 5\nshmem 0\n"}),
                            ("only file cache", cgroup(group, cache=mib))):
            units = {"php8.5-fpm.service": cgroup("system.slice/php8.5-fpm.service", anon=mib, kernel=mib), "orbit-process-4.service": files}
            stack, power = self.first_move(units, {"anon": 150 * mib, "kernel": 50 * mib})
            with self.subTest(case), stack, self.assertRaisesRegex(ValueError, "gateway.release_node_capacity: cannot measure"):
                release.main(args)
            power.assert_not_called()

    def test_address_is_reserved_once_and_cannot_silently_drift_after_boot(self):
        ip = "10.123.45.67"
        nic = {"type": "nic", "network": "orbitgw0"}
        item = {"name": "gateway-" + SHA[:12], "state": {"network": {"eth0": {
            "addresses": [{"family": "inet", "scope": "global", "address": ip}]}}},
            "devices": {}, "expanded_devices": {"eth0": nic}}
        with patch.object(release, "incus") as incus:
            self.assertEqual(release.address(item), ip)
            incus.assert_called_once_with("config", "device", "override", item["name"], "eth0", "ipv4.address=" + ip)
            incus.reset_mock()
            nic["ipv4.address"] = ip
            self.assertEqual(release.address(item), ip)
            nic["ipv4.address"] = "10.123.45.68"
            with self.assertRaisesRegex(ValueError, "address_changed"):
                release.address(item)
            incus.assert_not_called()

    def test_cold_resume_waits_for_eth0_when_another_interface_gets_ipv4_first(self):
        waiting = addressed_candidate(docker0=["172.17.0.1"])
        stopped = {**waiting, "status": "Stopped", "state": None}
        ready = addressed_candidate(docker0=["172.17.0.1"], eth0=["10.2.3.4"])
        name = stopped["name"]
        with patch.object(release, "instance", side_effect=[stopped, waiting, ready]) as lookup, \
                patch.object(release, "wake", return_value=name), \
                patch("time.monotonic", return_value=0), patch.object(release, "incus") as incus:
            self.assertEqual(release.main(["resume", "instance-8", SHA[:12], "14"]), name)
        self.assertEqual(lookup.call_args_list, [call(name), call(name, timeout=15), call(name, timeout=15)])
        incus.assert_called_once_with("exec", name, "--", "/usr/lib/systemd/systemd-networkd-wait-online",
                                     "--interface=eth0:routable", "--ipv4", "--timeout=15", timeout=15)

    def test_missing_eth0_address_uses_one_deadline_for_wait_and_reads(self):
        waiting = addressed_candidate(docker0=["172.17.0.1"])
        elapsed = 0

        def advance(seconds):
            nonlocal elapsed
            elapsed += seconds

        def read_instance(*args, **kwargs):
            advance(0.5)
            return waiting

        def wait_online(*args, **kwargs):
            advance(1)

        with patch.object(release, "ADDRESS_TIMEOUT", 2.75), \
                patch.object(release, "instance", side_effect=read_instance) as lookup, \
                patch("time.monotonic", side_effect=lambda: elapsed), \
                patch.object(release, "incus", side_effect=wait_online) as incus, \
                self.assertRaisesRegex(ValueError, r"^release\.container_address_unavailable$"):
            release.wait_address(waiting, refresh=True)
        self.assertEqual(lookup.call_args_list, [
            call(waiting["name"], timeout=2.75),
            call(waiting["name"], timeout=1.25),
        ])
        incus.assert_called_once_with("exec", waiting["name"], "--", "/usr/lib/systemd/systemd-networkd-wait-online",
                                     "--interface=eth0:routable", "--ipv4", "--timeout=3", timeout=2.25)
        self.assertEqual(elapsed, 2.0)

    def test_incus_read_timeout_reports_address_unavailable(self):
        waiting = addressed_candidate()
        run = subprocess.run

        def stalled_command(_command, **kwargs):
            return run([sys.executable, "-c", "import time; time.sleep(30)"], **kwargs)

        with patch.object(release, "ADDRESS_TIMEOUT", 0.1), \
                patch.object(release.subprocess, "run", side_effect=stalled_command) as command, \
                self.assertRaisesRegex(ValueError, "^release\\.container_address_unavailable$"):
            release.wait_address(waiting, refresh=True)
        command.assert_called_once()

    def test_non_timeout_incus_failure_remains_a_command_failure(self):
        waiting = addressed_candidate()
        error = subprocess.CalledProcessError(7, ["incus", "list"])
        with patch.object(release.subprocess, "run", side_effect=error) as command, \
                self.assertRaises(subprocess.CalledProcessError) as raised:
            release.wait_address(waiting, refresh=True)
        self.assertIs(raised.exception, error)
        command.assert_called_once()

    def test_wrong_or_ambiguous_eth0_addresses_refuse_immediately(self):
        for addresses, error in ((["10.2.3.5"], "address_changed"),
                                 (["10.2.3.4", "10.2.3.5"], "address_unavailable")):
            with self.subTest(addresses=addresses), patch.object(release, "incus") as incus, \
                    patch.object(release, "instance") as lookup, \
                    self.assertRaisesRegex(ValueError, "^release\\.container_" + error + "$"):
                release.wait_address(addressed_candidate(eth0=addresses))
            incus.assert_not_called()
            lookup.assert_not_called()

    def test_ready_eth0_returns_the_reserved_address_without_waiting(self):
        ready = addressed_candidate(docker0=["172.17.0.1"], eth0=["10.2.3.4"])
        with patch.object(release, "instance") as lookup, patch.object(release, "incus") as incus:
            self.assertEqual(release.wait_address(ready), "10.2.3.4")
        lookup.assert_not_called()
        incus.assert_not_called()

    def test_one_operation_uses_the_same_candidate_without_a_second_copy(self):
        owner = "instance-8"
        name = owner + "-" + SHA[:12]
        prep = record("prepare-" + owner, "prepare")
        built = record(name, "candidate", commit=SHA, artifact=DIGEST)
        with patch.object(release, "instance", side_effect=[prep, built]), patch.object(release, "incus", return_value="[]") as incus:
            self.assertEqual(release.candidate(owner, "13", SHA, DIGEST), name)
            incus.assert_called_once_with("snapshot", "list", prep["name"], "--format", "json")

    def test_existing_candidate_from_another_operation_is_untouched(self):
        prep = record("prepare-instance-8", "prepare")
        built = record("instance-8-" + SHA[:12], "candidate", operation="12", commit=SHA, artifact=DIGEST)
        with patch.object(release, "instance", side_effect=[prep, built]), patch.object(release, "incus", return_value="[]") as incus:
            with self.assertRaisesRegex(ValueError, "identity_mismatch"):
                release.candidate("instance-8", "13", SHA, DIGEST)
            incus.assert_called_once()

    def test_an_existing_snapshot_must_match_the_entire_commit_and_artifact(self):
        prep = record("prepare-instance-8", "prepare")
        wrong = record("built-13", "prepare", commit=SHA, artifact="sha256:" + "0" * 64)
        with patch.object(release, "instance", side_effect=[prep, None]), patch.object(release, "datasets", return_value=None), \
                patch.object(release, "incus", return_value=json.dumps([wrong])) as incus:
            with self.assertRaisesRegex(ValueError, "identity_mismatch"):
                release.candidate("instance-8", "13", SHA, DIGEST)
            self.assertTrue(all(call.args[0] == "snapshot" and call.args[1] == "list" for call in incus.call_args_list))

    def test_gateway_clone_requires_the_exact_frozen_preparer_and_snapshot(self):
        receipt = f"13/{SHA}/{DIGEST}"
        identity = {"target": "gateway", "commit": SHA, "artifact": DIGEST, "parked-seal": receipt}
        snapshot = record("built-13", "prepare", status="Frozen", **identity)
        clone = record("gateway-" + SHA[:12], "candidate", status="Stopped", **identity)
        for status, marker, expected in (("Running", receipt, "not_frozen"), ("Frozen", "different", "identity_mismatch")):
            prep = record("prepare-gateway", "prepare", status=status, **{**identity, "parked-seal":marker})
            with patch.object(release, "instance", side_effect=[prep, None]), patch.object(release, "incus", return_value="[]") as incus:
                with self.assertRaisesRegex(ValueError, expected):
                    release.candidate("gateway", "13", SHA, DIGEST)
                incus.assert_called_once_with("snapshot", "list", "prepare-gateway", "--format", "json")
        prep = record("prepare-gateway", "prepare", status="Frozen", **identity)
        with patch.object(release, "instance", side_effect=[prep, None, clone]), patch.object(release, "datasets", return_value=None), patch.object(
            release, "incus", side_effect=["[]", "", json.dumps([snapshot]), "", "", ""]
        ) as incus:
            self.assertEqual(release.candidate("gateway", "13", SHA, DIGEST), clone["name"])
            self.assertEqual([call.args[0] for call in incus.call_args_list], ["snapshot", "snapshot", "snapshot", "copy", "snapshot", "start"])


    def test_retire_stops_the_former_live_without_freezing_or_swap(self):
        name = "instance-8-" + SHA[:12]
        running = {**record(name, "candidate", commit=SHA), "config": {**record(name, "candidate", commit=SHA)["config"], "boot.autostart": "true"}}
        stopped = {**running, "status": "Stopped"}
        with patch.object(release, "instance", side_effect=[running, stopped]), patch.object(release, "incus") as incus, \
                patch.object(release, "power") as power_call, patch.object(release, "Path") as path:
            self.assertEqual(release.main(["retire", "instance-8", SHA[:12], "14"]), {"name": name, "outcome": "stopped"})
        self.assertEqual(incus.call_args_list, [call("config", "set", name, "boot.autostart=false"),
                                                call("stop", name, "--timeout", "120", timeout=180)])
        power_call.assert_not_called()
        path.assert_not_called()

    def test_retire_thaws_a_frozen_release_and_forces_a_stuck_shutdown(self):
        name = "gateway-" + SHA[:12]
        frozen = {**record(name, "candidate", status="Frozen", commit=SHA, target="gateway")}
        frozen["config"]["boot.autostart"] = "false"
        error = subprocess.CalledProcessError(1, ["incus", "stop"])
        with patch.object(release, "instance", side_effect=[frozen, {**frozen, "status": "Stopped"}]), \
                patch.object(release, "incus", side_effect=[error, ""]) as incus, patch.object(release, "power") as power_call:
            release.main(["retire", "gateway", SHA[:12], "14"])
        power_call.assert_called_once_with(name, "restore", "14")
        self.assertEqual(incus.call_args_list, [call("stop", name, "--timeout", "120", timeout=180), call("stop", name, "--force", timeout=180)])

    def test_resume_cold_starts_a_stopped_retained_release(self):
        stopped = {**record("instance-8-" + SHA[:12], "candidate", status="Stopped", commit=SHA)}
        with patch.object(release, "incus") as incus, patch.object(release, "power", return_value={"outcome": "restored", "state_after": "running"}) as power_call:
            self.assertEqual(release.wake(stopped, "14"), stopped["name"])
        incus.assert_called_once_with("start", stopped["name"])
        self.assertEqual(power_call.call_count, 2)

    def gateway(self, name, role, status="Stopped", **tags):
        item = record(name, role, status=status, target="gateway", **tags)
        item.setdefault("devices", {})
        return item

    def test_gateway_preparer_itself_becomes_the_candidate_without_a_copy(self):
        seal = {"operation": "13", "commit": SHA, "artifact": DIGEST}
        prep = self.gateway("prepare-gateway", "prepare", status="Running", **seal, **{"parked-seal": f"13/{SHA}/{DIGEST}"})
        name = "gateway-" + SHA[:12]
        renamed = {**prep, "name": name, "status": "Stopped"}
        promoted = {**renamed, "config": {**renamed["config"], release.PREFIX + "role": "candidate"}}
        with patch.object(release, "instance", side_effect=[None, prep, renamed, None, promoted]), \
                patch.object(release, "incus") as incus, patch.object(release, "power") as power_call:
            self.assertEqual(release.main(["promote", "gateway", "13", SHA, DIGEST]), name)
        self.assertEqual([c.args[0] for c in incus.call_args_list], ["stop", "rename", "config", "start"])
        self.assertNotIn("copy", [c.args[0] for c in incus.call_args_list])
        self.assertIn("raw.lxc=" + release.GATEWAY_MOUNTS, incus.call_args_list[2].args)
        power_call.assert_called_once_with("prepare-gateway", "discard")
        with self.assertRaisesRegex(ValueError, "gateway_only"):
            release.promote("instance-8", "13", SHA, DIGEST)

    def test_a_candidate_that_never_served_returns_to_the_preparation_slot(self):
        name = "gateway-" + SHA[:12]
        candidate = self.gateway(name, "candidate", status="Running", operation="13", commit=SHA)
        candidate["config"]["boot.autostart"] = "false"
        candidate["config"]["raw.lxc"] = release.GATEWAY_MOUNTS
        with patch.object(release, "instance", side_effect=[candidate, None]), patch.object(release, "incus") as incus, \
                patch.object(release, "power"), patch.object(release, "clear_wanted") as clear:
            self.assertEqual(release.main(["demote", "gateway", "13", SHA]), "prepare-gateway")
        actions = [c.args[:2] for c in incus.call_args_list]
        self.assertEqual(actions[0], ("stop", name))
        clear.assert_called_once_with(name)
        self.assertIn(("config", "unset"), actions)
        self.assertEqual(actions[-1], ("rename", name))
        # A retry after the unset and the role change only renames.
        done = {**candidate, "status": "Stopped", "config": {**{k: v for k, v in candidate["config"].items() if k != "raw.lxc"},
                                                              release.PREFIX + "role": "prepare"}}
        with patch.object(release, "instance", side_effect=[done, None]), patch.object(release, "incus") as incus, \
                patch.object(release, "power"), patch.object(release, "clear_wanted"):
            release.demote("gateway", "13", SHA)
        self.assertEqual([c.args[0] for c in incus.call_args_list], ["rename"])
        # A retry after the rename only discards the candidate's power records.
        with patch.object(release, "instance", return_value=None), patch.object(release, "power") as power_call:
            self.assertEqual(release.demote("gateway", "13", SHA), "")
        power_call.assert_called_once_with(name, "discard")
        serving = {**candidate, "config": {**candidate["config"], "boot.autostart": "true"}}
        with patch.object(release, "instance", return_value=serving), self.assertRaisesRegex(ValueError, "still_active"):
            release.demote("gateway", "13", SHA)

    def test_seed_recreates_a_stopped_preparer_from_live_without_its_address_or_work(self):
        live = self.gateway("gateway-" + SHA[:12], "candidate", status="Running", commit=SHA)
        seeded = self.gateway("prepare-gateway", "prepare", **{"seeded-from": SHA, "commit": SHA})
        seeded["config"]["raw.lxc"] = "x"
        seeded["devices"] = {"eth0": {"ipv4.address": "10.2.3.4"}}
        outputs = {("snapshot", "list"): ["[]", json.dumps([{"name": "seed-14"}])]}
        link = "/etc/systemd/system/multi-user.target.wants/orbit-gateway-horizon.service"

        def run(*args, **kwargs):
            for key, values in outputs.items():
                if args[:len(key)] == key:
                    return values.pop(0)
            return ""
        with patch.object(release, "instance", side_effect=[live, None, seeded]), patch.object(release, "incus", side_effect=run) as incus, \
                patch.object(release, "wanted_links", side_effect=[[link], []]), patch.object(release, "detach") as detach, \
                patch.object(release, "gateway_slots") as slots, patch.object(release, "require_clone_copy") as clone_copy:
            self.assertEqual(release.main(["seed", "gateway", SHA[:12], "14"]), "prepare-gateway")
        detach.assert_called_once_with(live, "prepare-gateway")
        slots.assert_called_once_with("gateway")
        clone_copy.assert_called_once_with(live)
        self.assertIn(call("config", "set", "prepare-gateway", release.PREFIX + "seed-ready=true"), incus.call_args_list)
        copy = next(c.args for c in incus.call_args_list if c.args[0] == "copy")
        self.assertIn("eth0,ipv4.address=", copy)
        self.assertIn("boot.autostart=false", copy)
        unset = [c.args for c in incus.call_args_list if c.args[:2] == ("config", "unset")]
        self.assertIn(("config", "unset", "prepare-gateway", "raw.lxc"), unset)
        self.assertIn(("config", "device", "unset", "prepare-gateway", "eth0", "ipv4.address"), [c.args for c in incus.call_args_list])
        self.assertIn(call("file", "delete", "prepare-gateway" + link, timeout=60), incus.call_args_list)
        self.assertEqual(incus.call_args_list[-2].args, ("snapshot", "delete", live["name"], "seed-14"))

    def zfs_calls(self, outputs):
        calls = []

        def run(command, **kwargs):
            calls.append(command[1:])
            key = "own" if "-d" in command else command[1]
            return subprocess.CompletedProcess(command, 0, stdout=outputs.get(key, ""))
        return calls, run

    def test_detach_promotes_the_preparer_so_live_no_longer_keeps_the_release_before_it(self):
        live = {"name": "gateway-" + SHA[:12], "expanded_devices": {"root": {"pool": "orbit-releases"}}}
        root = "tank/gateway-releases/containers/orbit-releases_"
        listing = "\n".join([
            root + "gateway-" + SHA[:12] + "@deleted-old\t-",
            root + "prepare-gateway@deleted-seed\t" + root + "gateway-" + SHA[:12],
            root + "gateway-bbbbbbbbbbbb@snapshot-kept\t-",
            root + "other@deleted-foreign\t-",
        ])
        own = "\n".join([root + "gateway-" + SHA[:12] + "@deleted-old\t5", root + "gateway-" + SHA[:12] + "@deleted-seed\t9",
                         root + "gateway-" + SHA[:12] + "@snapshot-later\t12"])
        calls, run = self.zfs_calls({"get": root + "gateway-" + SHA[:12] + "@deleted-seed\n", "list": listing, "own": own})
        pool = json.dumps({"driver": "zfs", "config": {"source": "tank/gateway-releases"}})
        with patch.object(release.subprocess, "run", side_effect=run), patch.object(release.subprocess, "check_output", return_value=pool):
            release.detach(live, "prepare-gateway")
        self.assertIn(["promote", root + "prepare-gateway"], calls)
        # Only an orphaned deleted-* release snapshot goes: one a clone needs, a recorded one and a foreign one stay.
        self.assertEqual([c for c in calls if c[0] == "destroy"], [["destroy", root + "gateway-" + SHA[:12] + "@deleted-old"]])

    def test_a_candidate_on_a_dir_release_pool_refuses_before_the_snapshot_and_the_copy(self):
        prep = {"name": "prepare-instance-4", "status": "Running", "config": {}, "expanded_devices": {"root": {"pool": "orbit-releases"}}}
        with patch.object(release, "preparer", return_value=prep), patch.object(release, "instance", return_value=None), \
                patch.object(release, "incus", return_value="[]") as incus, \
                patch.object(release.subprocess, "check_output", return_value=json.dumps({"driver": "dir", "config": {}})), \
                self.assertRaisesRegex(ValueError, "pool_driver_unsupported"):
            release.candidate("instance-4", "op-1", "a" * 40, "b" * 64)
        self.assertFalse([c for c in incus.call_args_list if c.args[:2] != ("snapshot", "list")])

    def test_detach_refuses_a_seed_snapshot_that_incus_still_records_skips_btrfs_and_refuses_dir(self):
        live = {"name": "gateway-" + SHA[:12], "expanded_devices": {"root": {"pool": "orbit-releases"}}}
        root = "tank/r/containers/orbit-releases_"
        calls, run = self.zfs_calls({"get": root + "gateway-" + SHA[:12] + "@snapshot-seed-14\n"})
        pool = json.dumps({"driver": "zfs", "config": {"source": "tank/r"}})
        with patch.object(release.subprocess, "run", side_effect=run), patch.object(release.subprocess, "check_output", return_value=pool), \
                self.assertRaisesRegex(ValueError, "still_recorded"):
            release.detach(live, "prepare-gateway")
        self.assertNotIn("promote", [c[0] for c in calls])
        with patch.object(release.subprocess, "run") as run_btrfs, \
                patch.object(release.subprocess, "check_output", return_value=json.dumps({"driver": "btrfs", "config": {}})):
            release.detach(live, "prepare-gateway")
        run_btrfs.assert_not_called()
        with patch.object(release.subprocess, "run") as run_dir, \
                patch.object(release.subprocess, "check_output", return_value=json.dumps({"driver": "dir", "config": {}})), \
                self.assertRaisesRegex(ValueError, "pool_driver_unsupported: the release pool uses the dir driver"):
            release.detach(live, "prepare-gateway")
        run_dir.assert_not_called()

    def test_detach_refuses_to_move_a_snapshot_incus_still_records(self):
        live = {"name": "gateway-" + SHA[:12], "expanded_devices": {"root": {"pool": "orbit-releases"}}}
        root = "tank/r/containers/orbit-releases_gateway-" + SHA[:12]
        own = root + "@snapshot-backup\t3\n" + root + "@deleted-seed\t9"
        calls, run = self.zfs_calls({"get": root + "@deleted-seed\n", "own": own})
        pool = json.dumps({"driver": "zfs", "config": {"source": "tank/r"}})
        with patch.object(release.subprocess, "run", side_effect=run), patch.object(release.subprocess, "check_output", return_value=pool), \
                self.assertRaisesRegex(ValueError, "recorded_snapshot_would_move"):
            release.detach(live, "prepare-gateway")
        self.assertNotIn("promote", [c[0] for c in calls])

    def test_a_seed_refuses_a_pool_that_would_copy_files_and_a_fourth_container(self):
        live = {"name": "gateway-" + SHA[:12], "expanded_devices": {"root": {"pool": "orbit-releases"}}}
        for pool in ({"driver": "zfs", "config": {"source": "tank/r", "zfs.clone_copy": "false"}},
                     {"driver": "zfs", "config": {"source": "tank/r", "zfs.clone_copy": "rebase"}},
                     {"driver": "dir", "config": {"source": "/var/lib/incus/storage-pools/r"}}):
            with patch.object(release.subprocess, "check_output", return_value=json.dumps(pool)), \
                    self.assertRaisesRegex(ValueError, "copies_files"):
                release.require_clone_copy(live)
        with patch.object(release.subprocess, "check_output", return_value=json.dumps({"driver": "zfs", "config": {"source": "t"}})):
            release.require_clone_copy(live)
        three = [{"name": n, "config": {}} for n in ("gateway-" + SHA[:12], "gateway-" + "b" * 12, "gateway-" + "c" * 12)]
        with patch.object(release, "incus", return_value=json.dumps(three)), self.assertRaisesRegex(ValueError, "container_limit"):
            release.gateway_slots("gateway")
        with patch.object(release, "incus", return_value=json.dumps(three[:2])):
            release.gateway_slots("gateway")

    def test_a_release_is_deleted_only_after_its_dependent_clones_are_promoted_off_it(self):
        prep = {"name": "prepare-gateway", "expanded_devices": {"root": {"pool": "orbit-releases"}}}
        root = "tank/r/containers/orbit-releases_"
        live, old = root + "gateway-" + SHA[:12], root + "gateway-" + "b" * 12
        listings = [
            # The preparer is the origin of live (newer snapshot) and old (older snapshot).
            f"{root}prepare-gateway@deleted-old\t5\t{old}\n{root}prepare-gateway@deleted-seed\t9\t{live}\n",
            # Promoting live moved both snapshots onto it; nothing depends on the preparer any more.
            "",
        ]
        calls = []

        def run(command, **kwargs):
            calls.append(command[1:])
            stdout = listings.pop(0) if command[1] == "list" else ""
            return subprocess.CompletedProcess(command, 0, stdout=stdout)
        pool = json.dumps({"driver": "zfs", "config": {"source": "tank/r"}})
        with patch.object(release.subprocess, "run", side_effect=run), patch.object(release.subprocess, "check_output", return_value=pool), \
                patch.object(release, "incus") as incus, patch.object(release, "power") as power_call:
            release.remove(prep, "gateway")
        self.assertEqual([c for c in calls if c[0] == "promote"], [["promote", live]])
        incus.assert_called_once_with("delete", "prepare-gateway")
        power_call.assert_called_once_with("prepare-gateway", "discard")

    def test_removal_refuses_to_move_a_recorded_snapshot_or_feed_a_foreign_clone(self):
        prep = {"name": "prepare-gateway", "expanded_devices": {"root": {"pool": "orbit-releases"}}}
        root = "tank/r/containers/orbit-releases_"
        pool = json.dumps({"driver": "zfs", "config": {"source": "tank/r"}})
        for listing, error in ((f"{root}prepare-gateway@snapshot-backup\t3\t{root}gateway-{SHA[:12]}\n", "recorded_snapshot_would_move"),
                               (f"{root}prepare-gateway@deleted-x\t3\ttank/other/clone\n", "foreign_clone")):
            def run(command, listing=listing, **kwargs):
                return subprocess.CompletedProcess(command, 0, stdout=listing)
            with self.subTest(error=error), patch.object(release.subprocess, "run", side_effect=run), \
                    patch.object(release.subprocess, "check_output", return_value=pool), patch.object(release, "incus") as incus, \
                    self.assertRaisesRegex(ValueError, error):
                release.remove(prep, "gateway")
            incus.assert_not_called()

    def test_removal_checks_every_clone_of_every_moving_snapshot_by_exact_name(self):
        prep = {"name": "prepare-gateway", "expanded_devices": {"root": {"pool": "orbit-releases"}}}
        root = "tank/r/containers/orbit-releases_"
        pool = json.dumps({"driver": "zfs", "config": {"source": "tank/r"}})
        # live is owned; an older snapshot also feeds a release name the inventory does not hold, and one feeds a look-alike.
        for stranger in ("gateway-" + "d" * 12, "gateway-" + SHA[:12] + "-copy"):
            listing = (f"{root}prepare-gateway@deleted-old\t5\t{root}{stranger}\n"
                       f"{root}prepare-gateway@deleted-seed\t9\t{root}gateway-{SHA[:12]}\n")

            def run(command, listing=listing, **kwargs):
                return subprocess.CompletedProcess(command, 0, stdout=listing if command[1] == "list" else "")
            with self.subTest(stranger=stranger), patch.object(release.subprocess, "run", side_effect=run) as zfs_run, \
                    patch.object(release.subprocess, "check_output", return_value=pool), patch.object(release, "incus") as incus, \
                    self.assertRaisesRegex(ValueError, "foreign_clone"):
                release.remove(prep, "gateway")
            incus.assert_not_called()
            self.assertNotIn("promote", [c.args[0][1] for c in zfs_run.call_args_list])

    def test_a_preparer_with_an_unfinished_seed_never_wakes(self):
        prep = self.gateway("prepare-gateway", "prepare", operation="13", **{"seeded-from": SHA, "seed-ready": "false"})
        with patch.object(release, "instance", return_value=prep), patch.object(release, "power") as power_call, \
                self.assertRaisesRegex(ValueError, "seed_unfinished"):
            release.main(["wake", "gateway", "14"])
        power_call.assert_not_called()

    def test_a_promoted_preparer_is_detached_once_and_prune_runs_after_an_old_is_deleted(self):
        live = {"name": "gateway-" + SHA[:12], "expanded_devices": {"root": {"pool": "orbit-releases"}}}
        calls, run = self.zfs_calls({"get": "tank/r/containers/orbit-releases_gateway-cccccccccccc@deleted-x\n"})
        pool = json.dumps({"driver": "zfs", "config": {"source": "tank/r"}})
        with patch.object(release.subprocess, "run", side_effect=run), patch.object(release.subprocess, "check_output", return_value=pool):
            release.detach(live, "prepare-gateway")
        self.assertNotIn("promote", [c[0] for c in calls])
        self.assertIn("list", [c[0] for c in calls])

    def test_seed_refuses_a_preparer_whose_units_stay_enabled(self):
        live = self.gateway("gateway-" + SHA[:12], "candidate", status="Running", commit=SHA)
        seeded = self.gateway("prepare-gateway", "prepare", **{"seeded-from": SHA})
        link = "/etc/systemd/system/timers.target.wants/orbit-runtime-hibernator.timer"
        with patch.object(release, "instance", side_effect=[live, seeded]), patch.object(release, "incus", return_value="[]"), \
                patch.object(release, "wanted_links", side_effect=[[link], [link]]), self.assertRaisesRegex(ValueError, "units_enabled"):
            release.seed("gateway", SHA[:12], "14")

    def test_wanted_links_reads_the_stopped_copy(self):
        def pull(*args, **kwargs):
            wants = Path(args[-1]) / "system" / "multi-user.target.wants"
            wants.mkdir(parents=True)
            (wants / "orbit-process-4-horizon.service").touch()
            (wants / "ssh.service").touch()
        with patch.object(release, "incus", side_effect=pull):
            self.assertEqual(release.wanted_links("prepare-gateway"),
                             ["/etc/systemd/system/multi-user.target.wants/orbit-process-4-horizon.service"])

    def test_gateway_capacity_reserves_no_swap_for_a_preparer_that_is_never_frozen(self):
        gib = 1024**3
        meminfo = f"MemAvailable: {6 * gib // 1024} kB\nSwapFree: 0 kB"
        pool = json.dumps({"space": {"total": 20 * gib, "used": 0}})
        with patch.object(Path, "read_text", return_value=meminfo), patch("subprocess.check_output", return_value=pool):
            self.assertEqual(release.capacity_estimate((0, 0, 0), (2 * gib, gib, 0), "pool", gib, promoted=True)["required_bytes"]["swap"], 0)

    def gateway_node(self, *, pool_used, referenced="270000000\n", root="tank/releases"):
        """A swap-less Gateway Node with a 5 GiB pool, a live release, and a host that serves the Gateway itself."""
        gib = 1024**3
        prep = {"name": "prepare-gateway", "status": "Running", "expanded_config": {},
                "state": {"memory": {"usage": gib, "swap_usage": 0}}, "expanded_devices": {"root": {"pool": "releases"}}}
        # Incus reports the used size of a clone, which leaves out what it shares with its origin. It is not read.
        live = {"name": "gateway-" + SHA[:12], "status": "Running", "expanded_config": {},
                "state": {"memory": {"usage": gib, "swap_usage": 0}, "disk": {"root": {"usage": 1}}}}
        pool = json.dumps({"space": {"total": 5 * gib, "used": pool_used}})
        resolved = {"/home/orbit/orbit": "/home/orbit/releases/r1", "/home/orbit/web/current": "/home/orbit/web/releases/r1"}
        outputs = {"du": "150000000\t/home/orbit/releases/r1\n30000000\t/home/orbit/web/releases/r1\n180000000\ttotal\n",
                   "git": "count: 0\nsize: 40\nin-pack: 9000\npacks: 1\nsize-pack: 110000\nprune-packable: 0\ngarbage: 0\nsize-garbage: 0\n"}
        stack = __import__("contextlib").ExitStack()
        stack.enter_context(patch.object(release, "preparer", return_value=prep))
        stack.enter_context(patch.object(release, "release", return_value=live))
        stack.enter_context(patch.object(release, "datasets", return_value=root))
        zfs = stack.enter_context(patch.object(release, "zfs", return_value=referenced))
        stack.enter_context(patch.object(release, "host_gateway_memory", return_value=(gib, gib, 0)))
        stack.enter_context(patch.object(Path, "resolve", autospec=True, side_effect=lambda path: Path(resolved[str(path)])))
        stack.enter_context(node_files({"/proc/meminfo": f"MemAvailable: {6 * gib // 1024} kB\nSwapFree: 0 kB",
                                        **cgroup("lxc.payload.orbit-releases_" + prep["name"], anon=gib),
                                        **cgroup("lxc.payload.orbit-releases_" + live["name"], anon=gib)}))
        power = stack.enter_context(patch.object(release, "power"))
        query = stack.enter_context(patch("subprocess.check_output", side_effect=lambda argv, **_: outputs.get(argv[0], pool)))
        return stack, {"zfs": zfs, "query": query, "power": power}

    def node_14(self, target, held):
        """Node 14 at release 2292: 4718944256 bytes available, no swap, a stopped preparer and a live that holds held bytes."""
        prep = {"name": "prepare-" + target, "status": "Stopped", "expanded_config": {},
                "state": {"memory": {"usage": 0, "swap_usage": 0}}, "expanded_devices": {"root": {"pool": "releases"}}}
        live = {"name": target + "-" + SHA[:12], "status": "Running", "expanded_config": {}, "state": {"memory": {"usage": held}}}
        stack = __import__("contextlib").ExitStack()
        stack.enter_context(patch.object(release, "preparer", return_value=prep))
        stack.enter_context(patch.object(release, "release", return_value=live))
        stack.enter_context(patch.object(release, "datasets", return_value="tank/releases"))
        stack.enter_context(patch.object(release, "zfs", return_value="270000000\n"))
        stack.enter_context(node_files({"/proc/meminfo": f"MemAvailable: {4718944256 // 1024} kB\nSwapFree: 0 kB",
                                        "/proc/swaps": "Filename\tType\tSize\tUsed\tPriority\n",
                                        **cgroup("lxc.payload.orbit-releases_" + live["name"], anon=held)}))
        stack.enter_context(patch("subprocess.check_output", return_value=json.dumps({"space": {"total": 50 * 1024**3, "used": 0}})))
        return stack, stack.enter_context(patch.object(release, "power"))

    def test_the_gateway_needs_one_extra_copy_where_an_instance_deploy_needs_two(self):
        gib = 1024**3
        # Release 2292 was refused for 2 x 1978587136 bytes + 1 GiB. The promoted preparer is the only copy beside live.
        working = 1978587136
        stack, power = self.node_14("gateway", working)
        with stack:
            self.assertEqual(release.main(["capacity", "gateway", "--live", SHA[:12]])["required_bytes"]["ram"], working + gib)
        power.assert_not_called()
        # A Gateway whose one extra copy and 1 GiB do not fit is refused before anything wakes.
        stack, power = self.node_14("gateway", 3700 * 1024**2)
        with stack, self.assertRaisesRegex(ValueError, f"gateway.release_node_capacity: ram needs {3700 * 1024**2 + gib} bytes, 4718944256 available"):
            release.main(["capacity", "gateway", "--live", SHA[:12]])
        power.assert_not_called()
        # An Instance deploy runs preparation and a separate hot beside live, so the same figures still need twice.
        stack, power = self.node_14("instance-8", working)
        with stack, self.assertRaisesRegex(ValueError, "deployment.node_capacity: ram needs 5030916096 bytes, 4718944256 available"):
            release.main(["capacity", "instance-8", "--live", SHA[:12]])
        power.assert_not_called()

    def test_gateway_admission_sizes_the_pool_by_the_referenced_live_release(self):
        gib = 1024**3
        args = ["capacity", "gateway", "--live", SHA[:12]]
        stack, mocks = self.gateway_node(pool_used=gib // 2)
        with stack:
            self.assertEqual(release.main(args)["required_bytes"]["pool"], 270000000 + gib)
        mocks["zfs"].assert_called_once_with("get", "-Hp", "-o", "value", "referenced", "tank/releases/containers/orbit-releases_gateway-" + SHA[:12])
        # A pool without room for the release refuses before anything wakes.
        stack, mocks = self.gateway_node(pool_used=4 * gib)
        with stack, self.assertRaisesRegex(ValueError, f"gateway.release_node_capacity: pool needs {270000000 + gib} bytes"):
            release.main(args)
        mocks["power"].assert_not_called()

    def test_zfs_referenced_measurement_decides_the_forward_deploy_at_pool_limit(self):
        gib = 1024**3
        args = ["capacity", "gateway", "--live", SHA[:12]]
        # zfs get -Hp returns one byte count and a newline. At the boundary, one byte changes admission.
        referenced = 270000000
        for reading in ("270000000\n", "270000001\n"):
            with self.subTest(reading=reading):
                stack, mocks = self.gateway_node(pool_used=4 * gib - referenced, referenced=reading)
                with stack:
                    if reading == "270000000\n":
                        self.assertEqual(release.main(args)["required_bytes"]["pool"], gib + referenced)
                    else:
                        with self.assertRaisesRegex(ValueError, "gateway.release_node_capacity: pool needs"):
                            release.main(args)
                mocks["zfs"].assert_called_once_with(
                    "get", "-Hp", "-o", "value", "referenced",
                    "tank/releases/containers/orbit-releases_gateway-" + SHA[:12],
                )
                mocks["power"].assert_not_called()

    def test_gateway_admission_refuses_without_a_positive_release_measurement(self):
        args = ["capacity", "gateway", "--live", SHA[:12]]
        for case, reading, root in (("missing", "-\n", "tank"), ("negative", "-1\n", "tank"), ("zero", "0\n", "tank"),
                                    ("no zfs", "270000000\n", None)):
            stack, mocks = self.gateway_node(pool_used=0, referenced=reading, root=root)
            with self.subTest(case), stack, self.assertRaisesRegex(ValueError, "gateway.release_node_capacity: (cannot measure|invalid literal)"):
                release.main(args)
            mocks["power"].assert_not_called()

    def test_first_gateway_move_sizes_the_pool_by_what_preparation_writes(self):
        gib = 1024**3
        # The checkout with its dependencies and the web build, plus the mirror's packed and loose objects in KiB.
        written = 180000000 + (110000 + 40) * 1024
        args = ["capacity", "gateway", "--host-gateway"]
        stack, mocks = self.gateway_node(pool_used=0)
        with stack:
            self.assertEqual(release.main(args)["required_bytes"]["pool"], written + gib)
        self.assertIn(call(["du", "-scxb", "--", "/home/orbit/releases/r1", "/home/orbit/web/releases/r1"], text=True, timeout=120),
                      mocks["query"].call_args_list)
        mirror = "/home/orbit/shared/orbit.git"
        self.assertIn(call(["git", "--no-replace-objects", "-c", "safe.directory=" + mirror, "-C", mirror, "count-objects", "-v"],
                           text=True, timeout=30), mocks["query"].call_args_list)
        stack, mocks = self.gateway_node(pool_used=4 * gib)
        with stack, self.assertRaisesRegex(ValueError, f"gateway.release_node_capacity: pool needs {written + gib} bytes"):
            release.main(args)
        mocks["power"].assert_not_called()

    def node(self, *, swap, pool_total, pool_used=0, ram=6):
        """A Node whose files say how much memory and swap it has, and a pool of the given size."""
        gib = 1024**3
        files = {"/proc/meminfo": f"MemAvailable: {ram * gib // 1024} kB\nSwapFree: {swap // 1024} kB",
                 "/proc/swaps": "Filename\tType\tSize\tUsed\tPriority\n" + ("/swap.img\tfile\t1\t0\t-2\n" if swap else "")}
        # Incus omits a zero used count, as for an empty pool.
        pool = json.dumps({"space": {"total": pool_total, **({"used": pool_used} if pool_used else {})}})
        stack = __import__("contextlib").ExitStack()
        stack.enter_context(patch.object(Path, "read_text", autospec=True, side_effect=lambda path: files[str(path)]))
        stack.enter_context(patch("subprocess.check_output", return_value=pool))
        return stack

    def test_a_small_release_fits_a_small_pool_on_a_node_without_swap(self):
        gib, mib = 1024**3, 1024**2
        # A 10 GiB file pool with 9.5 GiB usable and 0.5 GiB used, and a 700 MiB release.
        with self.node(swap=0, pool_total=19 * gib // 2, pool_used=gib // 2):
            result = release.capacity_estimate((gib, 0, 0), (gib, gib, 0), "pool", release=700 * mib)
        self.assertEqual(result["required_bytes"], {"ram": 3 * gib, "swap": 0, "pool": 700 * mib + gib})

    def test_an_empty_pool_counts_as_unused(self):
        gib = 1024**3
        with self.node(swap=0, pool_total=10 * gib):
            available = release.capacity_estimate((gib, 0, 0), (gib, gib, 0), "pool", release=gib)["available_bytes"]
        self.assertEqual(available["pool"], 10 * gib)

    def test_a_release_that_does_not_fit_the_pool_is_refused(self):
        gib = 1024**3
        with self.node(swap=0, pool_total=19 * gib // 2, pool_used=gib // 2), \
                self.assertRaisesRegex(ValueError, "pool needs"):
            release.capacity_estimate((gib, 0, 0), (gib, gib, 0), "pool", release=17 * gib // 2)

    def test_the_pool_keeps_a_tenth_free_on_a_large_pool(self):
        gib = 1024**3
        with self.node(swap=8 * gib, pool_total=100 * gib):
            required = release.capacity_estimate((gib, 0, 0), (gib, gib, 0), "pool", release=gib)["required_bytes"]
        self.assertEqual((required["pool"], required["swap"]), (11 * gib, gib))

    def test_a_node_with_swap_still_needs_swap_for_the_parked_preparation(self):
        gib = 1024**3
        with self.node(swap=gib // 2, pool_total=20 * gib), self.assertRaisesRegex(ValueError, "swap needs"):
            release.capacity_estimate((gib, 0, 0), (gib, gib, 0), "pool", release=gib)

    def test_delayed_wake_cannot_claim_the_preparer_from_a_newer_build(self):
        with patch.object(release, "instance", return_value=record("prepare-instance-8", "prepare")), patch.object(release, "power") as power_call:
            with self.assertRaisesRegex(ValueError, "preparation_changed"):
                release.main(["wake", "instance-8", "12"])
            power_call.assert_not_called()

    def test_power_target_must_match_the_fixed_project_and_complete_container_name(self):
        for name in ("prepare-gateway", "prepare-instance-8", "gateway-" + SHA[:12], "instance-8-" + SHA[:12]):
            with self.subTest(name=name):
                self.assertEqual(power.parse_args(["prepare", "--release", name, "--operation", "2"]), ("prepare", name, 2, False))
                intent = {"schema_version": 1, "operation_id": 2, "instance_id": name, "incus_project": "orbit-releases", "incus_name": name, "web": None}
                self.assertEqual(power.parse_intent(json.dumps(intent), name, 2), intent)
                for key, invalid in (("incus_project", "default"), ("incus_name", "other-container")):
                    with self.assertRaises(power.Refused):
                        power.parse_intent(json.dumps({**intent, key: invalid}), name, 2)
        with self.assertRaises(power.Refused):
            power.parse_args(["discard", "--release", "../instances/8"])

    def test_an_instance_and_its_preparer_have_independent_receipts(self):
        host = power.Host(state="/state")
        self.assertEqual(host.instance_dir(8), "/state/instances/8")
        self.assertEqual(host.instance_dir("prepare-instance-8"), "/state/releases/prepare-instance-8")


if __name__ == "__main__":
    unittest.main()
