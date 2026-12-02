#!/usr/bin/env python3
"""Drive a single disposable stock Gateway fixture. Print only allowlisted observations."""

import json
import os
import re
import shlex
import ssl
import subprocess
import sys
import time
from pathlib import Path
from urllib.error import HTTPError
from urllib.request import HTTPSHandler, ProxyHandler, Request, build_opener


def require(condition, label):
    if not condition:
        raise RuntimeError(label)


class Proof:
    def __init__(self, base, ca, node, guest, fixture, port):
        require(bool(re.fullmatch(r"https://10\.45\.0\.1(?::[0-9]+)?", base)), "nested Gateway required")
        require(guest in ("nested-app-dev", "nested-app-prod"), "nested Docker guest required")
        require(bool(re.fullmatch(r"p1db-[rwu]-[a-f0-9]{12}", fixture)), "invalid fixture")
        self.base = base + "/api/v1/"
        self.opener = build_opener(ProxyHandler({}), HTTPSHandler(context=ssl.create_default_context(cafile=ca)))
        self.node = int(node)
        self.guest = guest
        self.fixture = fixture
        self.port = int(port)
        self.server = "database-servers/" + fixture
        self.connection = "database-connections/" + fixture
        self.volume = "orbit-" + fixture + "-data"
        self.lease = Path(os.environ["LEASE"]) / fixture

    def request(self, method, path, body=None, expected=200):
        encoded = None if body is None else json.dumps(body).encode()
        request = Request(self.base + path, data=encoded, method=method,
                          headers={"Accept": "application/json", "Content-Type": "application/json"})
        try:
            with self.opener.open(request, timeout=15) as response:
                status, payload = response.status, response.read()
        except HTTPError as error:
            status, payload = error.code, b""
            error.close()
        if status != expected:
            raise RuntimeError(f"{method} {path.split('/')[0]} HTTP {status}, expected {expected}")
        return json.loads(payload)["data"] if payload else None

    def operation(self, method, path, kind, body=None, failure=None):
        operation = self.request(method, path, body, expected=202)
        require(operation["kind"] == kind, "operation kind")
        deadline = time.monotonic() + 150
        while time.monotonic() < deadline:
            operation = self.request("GET", "operations/" + str(operation["id"]))
            status = operation["status"]
            if status in ("succeeded", "failed", "cancelled", "interrupted"):
                result = operation.get("result") or {}
                code = result.get("error_code") or operation.get("error_code")
                safe_code = code if isinstance(code, str) and re.fullmatch(r"[a-z0-9_.]{1,80}", code) else "none"
                require(status == ("failed" if failure else "succeeded") and (not failure or code == failure),
                        f"{kind} operation {operation['id']} terminal {status} {safe_code}")
                return result, operation["id"]
            time.sleep(1)
        raise RuntimeError(f"{kind} operation {operation['id']} timed out")

    def docker(self, *args):
        if self.node in (3, 4) and Path("/etc/orbit/swamp-role-worker").is_dir():
            target = {"nested-app-dev": "10.45.0.2", "nested-app-prod": "10.45.0.3"}[self.guest]
            keys = Path.home() / ".orbit/ssh"
            command = ["ssh", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes", "-o", "ConnectTimeout=5",
                       "-o", f"UserKnownHostsFile={keys / 'known_hosts'}", "-i", str(keys / "id_ed25519"),
                       f"orbit@{target}", shlex.join(["sudo", "-n", "docker", *args])]
        else:
            command = ["sudo", "-n", "incus", "exec", self.guest, "--", "docker", *args]
        process = subprocess.run(command,
                                 stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, timeout=20)
        require(process.returncode == 0, "nested Docker command failed")
        return process.stdout.strip()

    def run_identity(self):
        names = self.docker("ps", "--filter", "volume=" + self.volume, "--format", "{{.ID}}")
        require(bool(re.fullmatch(r"[a-f0-9]{12}", names)), "exactly one running fixture container")
        return self.docker("inspect", "--format", "{{.Id}} {{.State.StartedAt}}", names)

    def query(self, sql, write=False, failure=None):
        return self.operation("POST", self.connection + "/query", "database.write" if write else "database.read",
                              {"sql": sql, "write": write}, failure)

    def setup(self, case):
        # Check guest/Node mapping before creating anything. API and Docker fixtures use one exact slug.
        node = self.request("GET", "nodes/" + str(self.node))
        require("nested-" + node["name"] == self.guest, "fixture guest does not match Node")
        self.request("GET", self.server, expected=404)
        self.request("GET", self.connection, expected=404)
        require(not self.docker("volume", "ls", "--filter", "name=^" + self.volume + "$", "-q"), "fixture volume exists")
        self.lease.mkdir()
        self.operation("POST", "database-servers", "database_server.create",
                       {"slug": self.fixture, "node_id": self.node, "port": self.port,
                        "driver": "redis" if case == "update" else "pgsql"})
        body = {"slug": self.fixture, "server": self.fixture}
        if case == "update":
            body.update(database=0, patterns=[self.fixture + ":*"], allow=["@read"])
        self.operation("POST", "database-connections", "database.create", body)
        if case == "read":
            for sql in ("CREATE TABLE public.zebra (id int)", "CREATE TABLE public.alpha (id int)",
                        "CREATE VIEW public.hidden_view AS SELECT 1 AS id", "CREATE SCHEMA other",
                        "CREATE TABLE other.hidden_table (id int)"):
                self.query(sql, write=True)
        if case == "write":
            self.query("CREATE TABLE public.items (id int PRIMARY KEY, qty int)", write=True)
            self.query("INSERT INTO public.items VALUES (1, 2), (2, 3)", write=True)
        print("ready=true")

    def observe(self, case):
        before = self.request("GET", self.connection)
        identity = self.run_identity()
        if case == "read":
            result, operation = self.operation("GET", self.connection + "/tables", "database.read")
            require(result == {"tables": ["alpha", "zebra"]}, "ordered current-schema tables")
            expected = before
            observation = {"tables": result["tables"]}
        elif case == "write":
            sql = "SELECT id, qty FROM public.items ORDER BY id"
            prior, _ = self.query(sql)
            require(prior["rows"] == [{"id": "1", "qty": "2"}, {"id": "2", "qty": "3"}], "initial rows")
            result, operation = self.query("UPDATE public.items SET qty = 7 WHERE id = 1", write=True)
            require(result == {"backend": "active", "row_count": 1, "truncated": False}, "effective update count")
            same, _ = self.query("UPDATE public.items SET qty = 7 WHERE id = 1", write=True)
            require(same == result, "matched unchanged update count")
            miss, _ = self.query("UPDATE public.items SET qty = 7 WHERE id = 9", write=True)
            require(miss == {**result, "row_count": 0}, "missing key count")
            rows, _ = self.query(sql)
            require(rows["rows"] == [{"id": "1", "qty": "7"}, {"id": "2", "qty": "3"}], "selected row changed and control row retained")
            expected = before
            observation = {"row_count": 1, "same_value_count": 1, "missing_key_count": 0,
                           "truncated": False, "selective_effect": True}
        else:
            require(str(before["database"]) == "0", "initial index")
            result, operation = self.operation("PATCH", self.connection, "database.update", {"database": "1"})
            require(result == {"backend": "active"}, "active update result")
            after = self.request("GET", self.connection)
            require(str(after["database"]) == "1", "changed index")
            self.operation("PATCH", self.connection, "database.update", {"database": "999"},
                           failure="database.index_invalid")
            expected = {**before, "database": after["database"]}
            observation = {"index": 1, "range_refusal": "database.index_invalid"}
        for row in (before, expected):
            row.pop("updated_at", None)
        current = self.request("GET", self.connection)
        current.pop("updated_at", None)
        require(current == expected and self.run_identity() == identity, "record and exact container run")
        print(json.dumps({"asserted": True, "operation_id": operation, "http": 202, **observation}, sort_keys=True))

    def cleanup(self):
        if not self.lease.is_dir():
            print("left=0")
            return
        for path, kind in ((self.connection, "database.destroy"), (self.server, "database_server.destroy")):
            try:
                self.request("GET", path, expected=404)
            except RuntimeError as error:
                if "HTTP 200" not in str(error):
                    raise
                self.operation("DELETE", path, kind)
                self.request("GET", path, expected=404)
        require(not self.docker("ps", "-a", "--filter", "volume=" + self.volume, "--format", "{{.ID}}"),
                "fixture container still present")
        if self.docker("volume", "ls", "--filter", "name=^" + self.volume + "$", "-q"):
            self.docker("volume", "rm", self.volume)
        require(not self.docker("volume", "ls", "--filter", "name=^" + self.volume + "$", "-q"), "fixture volume remains")
        self.lease.rmdir()
        print("left=0")


if __name__ == "__main__":
    try:
        phase, case = sys.argv[1:]
        require(case in ("read", "write", "update"), "unknown case")
        proof = Proof(*(os.environ[key] for key in ("BASE", "CA", "NODE", "GUEST", "FIXTURE", "PORT")))
        if phase == "cleanup":
            proof.cleanup()
        else:
            {"setup": proof.setup, "observe": proof.observe}[phase](case)
    except RuntimeError as error:
        sys.exit(str(error))
    except Exception as error:
        sys.exit(type(error).__name__)
