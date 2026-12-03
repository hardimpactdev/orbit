"""Exercise record-only database removal through the public Gateway routes."""

import json
import re
import sys
from urllib.error import HTTPError
from urllib.request import ProxyHandler, Request, build_opener

phase, stock, routed, fixture = sys.argv[1:]
if not re.fullmatch(r"mdb-record-[a-f0-9]{12}", fixture):
    raise SystemExit("invalid fixture")
opener = build_opener(ProxyHandler({}))
collection = "/api/v1/database-connections"


def request(base, method, path, body=None):
    data = None if body is None else json.dumps(body).encode()
    message = Request(base + path, data=data, method=method, headers={
        "Accept": "application/json", "Content-Type": "application/json",
    })
    try:
        with opener.open(message, timeout=15) as result:
            return result.status, json.load(result)
    except HTTPError as error:
        with error:
            return error.code, json.load(error)


def require(condition, label):
    if not condition:
        raise SystemExit(label)


def path(label):
    return f"{collection}/{fixture}-{label}"


if phase == "exercise":
    projections = []
    for label, base in (("stock", stock), ("routed", routed)):
        slug = f"{fixture}-{label}"
        status, response = request(stock, "POST", collection, {
            "slug": slug, "driver": "redis", "host": "127.0.0.1",
            "port": 6379, "database": "0",
        })
        require(status == 201, f"{label} registration: {status} {response.get('error', {}).get('code')}")
        expected = response["data"]
        require(expected["server"] is None, f"{label} registered a managed record")
        status, response = request(base, "PATCH", path(label), {"port": 6380, "database": "1"})
        require(status == 202 and response["data"]["kind"] == "database.update", f"{label} record-only patch: {status}")
        status, response = request(stock, "GET", path(label))
        require(status == 200 and response["data"]["port"] == 6380 and response["data"]["database"] == "1",
                f"{label} record-only patch did not persist")
        expected = {key: value for key, value in response["data"].items() if key != "users_count"}
        status, response = request(base, "DELETE", path(label))
        require(status == 200 and response.get("data") == expected, f"{label} deletion: {status}")
        require(bool(response["meta"]["request_id"]), f"{label} missing request id")
        projections.append({key: value for key, value in expected.items() if key not in {"id", "slug", "created_at", "updated_at"}})
        require(request(stock, "GET", path(label))[0] == 404, f"{label} record remains")
    require(projections[0] == projections[1], "the projected connection fields differ")
    status, response = request(routed, "DELETE", path("routed"))
    require(status == 404 and response["error"]["code"] == "http.404",
            "PHP must report the absent connection despite the configured unavailable socket")
    print("paired-record-removal=passed routing-control=passed")
elif phase == "cleanup":
    for label in ("stock", "routed"):
        status, _ = request(stock, "DELETE", path(label))
        require(status in (200, 404), f"{label} cleanup: {status}")
        require(request(stock, "GET", path(label))[0] == 404, f"{label} cleanup left a record")
    print("left=0")
else:
    raise SystemExit("invalid phase")
