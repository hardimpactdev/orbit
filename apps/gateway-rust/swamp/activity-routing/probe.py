"""Public Activity parity through one TLS address. All mutable paths belong to run's private fixture."""
import hashlib
import http.client
import json
import os
from pathlib import Path
import signal
import sqlite3
import ssl
import subprocess
import time
import uuid
from urllib.parse import urlsplit

B = Path(__file__).resolve().parent
D = Path(os.environ["D"])
URL = urlsplit(os.environ["APP_URL"])
TLS = ssl.create_default_context(cafile=D / "tls/cert")
DB = sqlite3.connect(D / "gateway.sqlite")
DB.row_factory = sqlite3.Row
API = "/api/v1/activities"
EDGE = "127.0.10.2"
GATEWAY = "127.0.0.1"
ORIGIN = "2b9a4c1e-3f2d-4e5a-8b6c-7d8e9f0a1b2c"
EXCLUDED = "c3000000-0000-4000-8000-000000000120"
cases = []
reloads = []
properties = {}
stock = {}
phase = "stock"


def require(condition, message):
    if not condition:
        raise AssertionError(f"{phase}: {message}")


def digest(value):
    return hashlib.sha256(json.dumps(value, separators=(",", ":"), sort_keys=True).encode()).hexdigest()


def request(path, peer=EDGE, *, headers=None, body=None, method="GET"):
    connection = http.client.HTTPSConnection(URL.hostname, URL.port, context=TLS, timeout=15, source_address=(peer, 0))
    try:
        connection.request(method, path, body=body, headers={"Accept": "application/json", **(headers or {})})
        response = connection.getresponse()
        return response.status, dict((k.lower(), v) for k, v in response.getheaders()), response.read().decode()
    finally:
        connection.close()


def rpc(path, method, params, peer=EDGE):
    message = {"jsonrpc": "2.0", "id": 13, "method": method, "params": params}
    status, _, text = request(path, peer, method="POST", body=json.dumps(message),
                              headers={"Content-Type": "application/json"})
    require(status == 200, f"{path} HTTP {status}")
    if text.startswith("data:"):
        frames = [json.loads(line[5:]) for line in text.splitlines() if line.startswith("data:")]
        reply = next(frame for frame in frames if frame.get("id") == 13 and "result" in frame)
        streamed = True
    else:
        reply, streamed = json.loads(text), False
    require(reply["id"] == 13 and reply["jsonrpc"] == "2.0", "JSON-RPC envelope")
    return reply["result"], streamed


def tool(name, args, search=False, peer=EDGE, error=False):
    if search:
        result, streamed = rpc("/mcp/search", "tools/call", {"name": "execute_tools", "arguments": {
            "calls": [{"name": name, "arguments": args}]}}, peer)
        require(streamed, "search stream missing")
        result = json.loads(result["content"][0]["text"])["results"][0]
        require(result["name"] == name, "search result name")
    else:
        result, _ = rpc("/mcp", "tools/call", {"name": name, "arguments": args}, peer)
    require(bool(result.get("isError")) == error and result["content"][0]["type"] == "text", f"{name} MCP envelope")
    return json.loads(result["content"][0]["text"])


def traces(log="rust.log"):
    return [json.loads(line[15:]) for line in (D / log).read_text().splitlines() if line.startswith("family-ingress ")]


def observe(label, action, forwarded=(), *, audits=None, parity=True):
    before = len(traces())
    last_id = DB.execute("select max(id) from activity_log").fetchone()[0]
    ops = DB.execute("select count(*) from operations").fetchone()[0]
    value = action()
    actual = traces()[before:]
    expected = list(forwarded) if phase == "rust" else []
    require(actual == expected, f"{label} handoffs {actual} expected {expected}")
    require(DB.execute("select count(*) from operations").fetchone()[0] == ops == 1, f"{label} Operation count")
    rows = [dict(row) for row in DB.execute("""
        select command,status,error_code,caller_node_id,caller_ip,request_id from activity_log where id>? order by id
        """, (last_id,))]
    if audits is not None:
        require([(row["command"], row["status"], row["error_code"]) for row in rows] == audits, f"{label} audit {rows}")
    fingerprint = digest(value)
    if parity:
        if phase == "stock":
            stock[label] = fingerprint
        else:
            require(stock[label] == fingerprint, f"{label} response differs from stock PHP")
    cases.append(dict(phase=phase, case=label, response_sha256=fingerprint, rust_trace=actual,
                      operation_count=ops, audits=rows))
    return value


def trace_for(path=API, peer=EDGE):
    return [["GET", path, peer, 200]]


def check_redaction(row):
    props = row["properties"]
    require(props["api_token"] == props["apiKey"] == props["nested"]["password"] == "[REDACTED]", "secret keys")
    require(props["nested"]["list"] == [{"secret": "[REDACTED]", "name": "ok"}, "Bearer [REDACTED]", "plain"]
            and props["nested"]["url"] == "https://[REDACTED]@example.test/x", "nested properties")
    require(props["environment"] == {"A": "[REDACTED]", "[INVALID_ENVIRONMENT_NAME]": "[REDACTED]", "B_C": "[REDACTED]"}
            and props["child_phases"] == [{"key": "build.step-1"}, {"key": "[REDACTED]"}], "environment or child phase")
    require(props["token_count"] == 3 and props["public_key"] == "ssh-ed25519 AAAAspike"
            and props["map"] == ["a", "b"] and props["empty"] == [] and "0" not in props, "public fields and PHP arrays")


def http_case(label, suffix, *, peer=EDGE, ids=None, limit=None, show=None, status=200, error=None,
              rid=None, headers=None, body=None, audit=None, parity=True):
    path = API + suffix
    rid = rid or str(uuid.uuid5(uuid.NAMESPACE_URL, "activity-proof/" + label))
    def read():
        code, hs, raw = request(path, peer, headers={"X-Orbit-Request-Id": rid, **(headers or {})}, body=body)
        require(code == status and hs.get("x-orbit-request-id") == rid, f"{label}: HTTP {code}, request id")
        require(hs["content-type"].startswith("application/json") and "x-orbit-spike-handler" not in hs, f"{label} headers")
        doc = json.loads(raw)
        if error:
            require(set(doc) == {"error"} and set(doc["error"]) == {"code", "details", "message"}
                    and doc["error"]["code"] == error and isinstance(doc["error"]["details"], dict), f"{label} error {doc}")
        else:
            require(set(doc) == {"data", "meta"} and doc["meta"]["request_id"] == rid, f"{label} success envelope")
            if ids is not None:
                require([row["id"] for row in doc["data"]] == ids and doc["meta"] == {
                    "limit": limit, "count": len(ids), "request_id": rid}, f"{label} ids or metadata")
                for row in doc["data"]:
                    if row["id"] == 2:
                        check_redaction(row)
            else:
                require(doc["data"]["id"] == show and doc["meta"] == {"request_id": rid}, f"{label} show")
                if show == 2:
                    check_redaction(doc["data"])
        return doc
    command = "activity:show" if "/" in suffix.split("?")[0] else "activity:list"
    required = [(command, "failed", error)] if error else audit
    doc = observe(label, read, trace_for(path.split("?")[0], peer) if status == 200 else [], audits=required, parity=parity)
    cases[-1].update(http=status, expected_ids=ids if ids is not None else show, error=error)
    for row in cases[-1]["audits"]:
        require(row["request_id"] == rid and row["caller_ip"] == peer, f"{label} audit attribution")
    return doc


def clean_id(data, field):
    uuid.UUID(data[field])
    data[field] = "<request UUID>"


def cli(show):
    command = ["activity:show", "2"] if show else ["activity:list", "--request-id=" + ORIGIN]
    response = subprocess.run(["php", B / "stock/apps/cli/orbit", *command, "--json"], env={
        "PATH":os.environ["PATH"], "HOME":str(D), "ORBIT_HOME": str(D / "cli-home")}, capture_output=True, text=True, timeout=30)
    require(response.returncode == 0, f"CLI {command[0]}: {response.stderr[:120]} {response.stdout[:150]}")
    value = json.loads(response.stdout)
    clean_id(value, "gateway_request_id" if show else "request_id")
    row = value if show else value["activities"][0]
    require(row["id"] == 2 and row["request_id"] == ORIGIN and row["properties"]["nested"]["password"] == "[REDACTED]", "CLI row")
    return value


def mixed():
    calls = [{"name": "activity-show", "arguments": {"activity": 2}}, {"name": "operation-show", "arguments": {"operation": 10}}]
    result, streamed = rpc("/mcp/search", "tools/call", {"name": "execute_tools", "arguments": {"calls": calls}})
    rows = json.loads(result["content"][0]["text"])["results"]
    require(streamed and [r["name"] for r in rows] == [c["name"] for c in calls], "mixed stream")
    out = []
    for row, expected in zip(rows, (2, 10)):
        require(not row.get("isError"), "mixed error")
        doc = json.loads(row["content"][0]["text"])
        require(doc["data"]["id"] == expected, "mixed result")
        clean_id(doc["meta"], "request_id")
        out.append(doc)
    return out


def matrix():
    protected = http_case("http-show", "/2", show=2)
    properties[phase] = protected["data"]["properties"]
    process = http_case("process-subject", "/3", show=3)
    require(process["data"]["subject_type"] == "process" and process["data"]["subject_id"] == 9, "public subject")
    http_case("http-list", "?request_id=" + ORIGIN, ids=[2], limit=25)
    for search in (False, True):
        for show in (False, True):
            name, args = ("activity-show", {"activity": 2}) if show else ("activity-list", {"request_id": ORIGIN})
            def read():
                doc = tool(name, args, search)
                clean_id(doc["meta"], "request_id")
                row = doc["data"] if show else doc["data"][0]
                require(row["id"] == 2 and (show or doc["meta"]["count"] == 1), "MCP row")
                check_redaction(row)
                return doc
            observe(("search-" if search else "direct-") + name, read, trace_for(API + ("/2" if show else "")))
    for show in (True, False):
        observe("cli-" + ("show" if show else "list"), lambda: cli(show), trace_for(API + ("/2" if show else ""), GATEWAY))
    http_case("first-page", "?before_id=141&limit=3", ids=[140,139,138], limit=3)
    http_case("next-page", "?before_id=138&limit=3", ids=[137,136,135], limit=3)
    http_case("combined-filters", "?before_id=141&status=failed&command=node:list&caller_node_id=2&target_node_id=1", ids=[112], limit=25)
    http_case("origin-with-two-attempts", "?request_id=b2000000-0000-4000-8000-000000000110", ids=[111,110], limit=25)
    http_case("exclude-own-origin", "?request_id=" + EXCLUDED, rid=EXCLUDED, ids=[], limit=25)
    http_case("exclude-own-on-page", "?before_id=122&limit=3", rid=EXCLUDED, ids=[121,119,118], limit=3)
    http_case("json-body-before-query", "?before_id=141&limit=201&status=failed", body='{"limit":2,"command":" node:list "}',
              headers={"Content-Type":"application/json"}, ids=[140,133], limit=2)
    http_case("text-body-ignored", "?limit=1&before_id=141", body='{"limit":0}', headers={"Content-Type":"text/plain"},
              ids=[140], limit=1)
    http_case("invalid-filters", "?limit[]=0&request_id=bad&command=&status=invalid", status=422, error="validation.failed")
    http_case("unknown-peer-with-forged-headers", "/2", peer="127.0.10.9", headers={
        "X-Orbit-Ingress-Peer":EDGE, "X-Forwarded-For":EDGE}, status=403, error="peer.identity_unknown")
    http_case("inactive-peer", "?limit=1", peer="127.0.10.4", status=403, error="peer.identity_unknown")
    http_case("denied-before-validation", "?limit=0", peer="127.0.10.3", status=403, error="node_access.required")
    http_case("denied-existing-row", "/2", peer="127.0.10.3", status=403, error="node_access.required")
    http_case("binding-before-access", "/99999", peer="127.0.10.3", status=404, error="http.404")
    http_case("missing-row", "/absent", status=404, error="http.404")
    for search in (False, True):
        def denied():
            value = tool("activity-show", {"activity":2}, search, "127.0.10.3", error=True)
            require(value["status"] == 403 and value["error"]["code"] == "node_access.required", "MCP error")
            return value
        observe(("search" if search else "direct") + "-denied", denied, audits=[("activity:show","failed","node_access.required")])
    def discovery():
        result, _ = rpc("/mcp", "tools/list", {})
        names = sorted(t["name"] for t in result["tools"] if t["name"].startswith("activity-"))
        require(names == ["activity-list","activity-show"], "Activity catalogue")
        return names
    observe("discovery", discovery)
    observe("mixed-search", mixed, trace_for(API + "/2"))


def switch(owner, firewall=False):
    global phase
    link = D / "next-gateway"
    link.symlink_to(B / "candidate/apps/gateway")
    link.replace(D / "gateway")
    families = [family for family, enabled in (("activity", owner == "rust"), ("firewall", firewall)) if enabled]
    subprocess.run(["php", D / "gateway/artisan", "config:cache", "-q"], env={
        **os.environ, "ORBIT_RUST_FAMILIES": ",".join(families),
        "ORBIT_RUST_SOCKET": str(D / "activity.sock")}, check=True)
    master = int((D / "fpm.pid").read_text())
    old = subprocess.check_output(["pgrep", "-P", str(master)], text=True).split()
    os.kill(master, signal.SIGUSR2)
    require(len(old) == 2, "expected two original FPM workers")
    for _ in range(150):
        result = subprocess.run(["pgrep", "-P", str(master)], text=True, capture_output=True)
        require(result.returncode in (0, 1), "could not read FPM children")
        new = result.stdout.split()
        if (len(new) == 2 and all(not Path("/proc", pid).exists() for pid in old)
                and (D / "fpm.sock").is_socket()):
            break
        time.sleep(.05)
    else:
        raise AssertionError(f"FPM reload did not finish: old={old}, current={new}")
    reloads.append(dict(owner=owner, master=master, old_workers=old, replacement_workers=new,
                        inflight_operations=DB.execute("select count(*) from operations where status!='succeeded'").fetchone()[0]))
    phase = owner


def operation():
    status, _, raw = request("/api/v1/operations/10")
    obj = json.loads(raw)
    require(status == 200 and obj["data"]["status"] == "succeeded" and obj["data"]["id"] == 10, "unrelated PHP read")
    clean_id(obj["meta"], "request_id")
    return obj


def family_batch():
    calls = [{"name": "firewall-list", "arguments": {"node": 1}},
             {"name": "activity-show", "arguments": {"activity": 2}}]
    result, streamed = rpc("/mcp/search", "tools/call", {"name": "execute_tools", "arguments": {"calls": calls}})
    rows = json.loads(result["content"][0]["text"])["results"]
    require(streamed and [r["name"] for r in rows] == [c["name"] for c in calls], "mixed firewall and Activity tools")
    docs = []
    for row in rows:
        require(not row.get("isError"), f"{row['name']} failed: {row}")
        doc = json.loads(row["content"][0]["text"])
        clean_id(doc["meta"], "request_id")
        docs.append(doc)
    require(len(docs[0]["data"]) == 1 and docs[1]["data"]["id"] == 2, "mixed batch payload")
    check_redaction(docs[1]["data"])
    return digest(docs)


def compare_family_switches():
    observations = []
    for activity, firewall in ((False, False), (True, False), (True, True), (False, True)):
        switch("rust" if activity else "php", firewall)
        trace_start = len(traces())
        response = family_batch()
        rows = traces()[trace_start:]
        activity_rows = [row for row in rows if row[1] == API + "/2"]
        firewall_rows = [row for row in rows if row[1] == "/api/v1/firewall-rules"]
        require(activity_rows == (trace_for(API + "/2") if activity else []), "wrong Activity handler")
        require(firewall_rows == (trace_for("/api/v1/firewall-rules") if firewall else []), "wrong firewall handler")
        require(DB.execute("select count(*) from operations").fetchone()[0] == 1, "read batch created an Operation")
        if observations:
            require(response == observations[0]["response_sha256"], "mixed batch differed from PHP")
        observations.append(dict(activity_rust=activity, firewall_rust=firewall, response_sha256=response,
                                 activity_handoffs=activity_rows, firewall_handoffs=firewall_rows, operation_count=1))
    return observations


sock = D / "activity.sock"
require(sock.stat().st_mode & 0o777 == 0o600 and D.stat().st_mode & 0o777 == 0o700, "private socket permissions")
matrix()
observe("php-operation", operation)
switch("rust")
matrix()
observe("php-operation", operation)
for path, command in (("?request_id=" + ORIGIN, "activity:list"), ("/2", "activity:show")):
    kwargs = {"show":2} if path == "/2" else {"ids":[2], "limit":25}
    for i, wanted in enumerate(([(command, "succeeded", None)], [])):
        http_case(f"sample-{command}-{i+1}", path, peer="127.0.10.5", audit=wanted, parity=False, **kwargs)
        for row in cases[-1]["audits"]:
            require(row["caller_node_id"] == 5, "sampled read caller")
offline = D / "offline.sock"
sock.rename(offline)
for path in ("", "/2"):
    http_case("offline-" + ("show" if path else "list"), path, status=503, error="activity.gateway_unavailable", parity=False)
observe("php-operation", operation)
switch("rollback")
# The socket is still unavailable. These two responses must come from the restored PHP controllers.
http_case("http-show", "/2", show=2)
http_case("http-list", "?request_id=" + ORIGIN, ids=[2], limit=25)
offline.rename(sock)
family_switches = compare_family_switches()
log = (D / "fpm-access.log").read_text().splitlines()
scripts = sorted({line.split(" ")[0] for line in log})
require(scripts == sorted(str(B / phase / "apps/gateway/public/index.php") for phase in ("stock","candidate")), f"front controllers {scripts}")
manifest = dict(cases=cases, family_switches=family_switches, reloads=reloads, stock_properties=properties["stock"],
                properties_sha256={owner:digest(props) for owner, props in properties.items()}, front_controllers=scripts, socket_mode="0600", directory_mode="0700",
                web_uid=os.getuid(), database=str(D / "gateway.sqlite"), socket=str(sock),
                cache=str(D / "storage/framework/cache/data"), bus=None, workers=2, php_entry_count=len(log))
(B / "observations.json").write_text(json.dumps(manifest, indent=2) + "\n")
print(f"{len(cases)} cases: stock parity and rollback passed; {len(family_switches)} mixed family configurations passed; observations.sha256={hashlib.sha256((B/'observations.json').read_bytes()).hexdigest()}")
