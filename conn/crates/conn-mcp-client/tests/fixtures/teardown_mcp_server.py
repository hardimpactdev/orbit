"""A stdio MCP server for teardown and process-lifetime tests.

`--pid-dir DIR` writes DIR/<pid> on start. `--ignore-term` ignores SIGTERM, so only SIGKILL
ends it. `--stall` makes every `tools/call` stop reading stdin for good, so a client writing a
large request blocks on a full pipe. Tools: `pid` answers with this process's pid, `cwd` with
its folder, `echo` with its `text` argument.
"""
import json
import os
import signal
import sys
import time

args = sys.argv[1:]
if "--ignore-term" in args:
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
if "--pid-dir" in args:
    open(os.path.join(args[args.index("--pid-dir") + 1], str(os.getpid())), "w").close()


def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()


def text(request_id, value):
    send({"jsonrpc": "2.0", "id": request_id,
          "result": {"content": [{"type": "text", "text": value}]}})


for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    request = json.loads(line)
    method, request_id = request.get("method"), request.get("id")
    if request_id is None:
        continue
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": request_id, "result": {
            "protocolVersion": request["params"]["protocolVersion"],
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "teardown-fixture", "version": "0.0.1"}}})
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": request_id, "result": {"tools": [
            {"name": name, "inputSchema": {"type": "object"}}
            for name in ("pid", "cwd", "echo")]}})
    elif method == "tools/call":
        if "--stall" in args:
            while True:
                time.sleep(3600)
        name = request["params"]["name"]
        if name == "pid":
            text(request_id, str(os.getpid()))
        elif name == "cwd":
            text(request_id, os.getcwd())
        else:
            text(request_id, str(request["params"].get("arguments", {}).get("text", "")))
    else:
        send({"jsonrpc": "2.0", "id": request_id,
              "error": {"code": -32601, "message": "Method not found"}})
