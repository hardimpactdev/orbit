"""Probe all ten database admissions through public PHP routes using absent targets."""

import json
import sys
from urllib.error import HTTPError
from urllib.request import ProxyHandler, Request, build_opener

opener = build_opener(ProxyHandler({}))
stock, candidate, missing_socket, slug = sys.argv[1:]
connection = f"/database-connections/{slug}"
server = f"/database-servers/{slug}"

cases = (
    ("database.create", "POST", "/database-connections", {}),
    ("database.read", "GET", f"{connection}/tables", None),
    ("database.write", "POST", f"{connection}/query", {"sql": "UPDATE public.fixture SET value=1 WHERE id=1", "write": True}),
    ("database.update", "PATCH", connection, {"database": "1"}),
    ("database.destroy", "DELETE", connection, None),
    ("database.import", "POST", f"{connection}/import", {"file": "/tmp/absent.sql"}),
    ("database_server.create", "POST", "/database-servers", {}),
    ("database_server.destroy", "DELETE", server, None),
    ("database_server.close", "PATCH", server, {"require_password": True}),
    ("database_user.create", "POST", f"{connection}/users", {"username": "absent", "access": "read"}),
)


def request(base, method, path, body):
    encoded = None if body is None else json.dumps(body).encode()
    message = Request(
        f"{base}/api/v1{path}", data=encoded, method=method,
        headers={"Accept": "application/json", "Content-Type": "application/json"},
    )
    try:
        with opener.open(message, timeout=15) as result:
            return result.status, None
    except HTTPError as error:
        with error:
            response = json.load(error)
            return error.code, response.get("error", {}).get("code")


results = {}
for kind, method, path, body in cases:
    results[kind] = {
        label: request(base, method, path, body)
        for label, base in (("stock", stock), ("candidate", candidate), ("missing_socket", missing_socket))
    }
print(json.dumps(results, sort_keys=True))
forwarded = {"database.create", "database.destroy", "database_server.create",
             "database_server.destroy", "database_server.close"}
for kind, result in results.items():
    expected_missing = (503, f"{kind.split('.')[0]}.gateway_unavailable") if kind in forwarded else (404, "http.404")
    if result["stock"] != result["candidate"] or not 400 <= result["candidate"][0] < 500:
        raise SystemExit(f"{kind}: stock and candidate rejection differed")
    if result["missing_socket"] != expected_missing:
        raise SystemExit(f"{kind}: unexpected unavailable-socket response")
print("absent-target-rejections=10 forwarded=5")
