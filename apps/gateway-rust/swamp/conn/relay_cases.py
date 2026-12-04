"""Public relay regressions shared by the three Conn paired workflows."""
from http.client import HTTPConnection
import json
from uuid import uuid4


def check_changed_retry(host, db, path, key, op_id, body):
    client = HTTPConnection(host, 18080, timeout=15)
    client.request("POST", path, body, {
        "Content-Type": "application/json", "Accept": "application/json", "Idempotency-Key": key,
    })
    response = client.getresponse()
    reply = json.loads(response.read())
    client.close()
    assert response.status == 409 and reply == {"error": {
        "code": "operation.idempotency_conflict",
        "message": "This operation kind already has the Idempotency-Key with another target or input.",
        "details": {},
    }}, (path, response.status, reply)
    assert db.execute("select id from operations where idempotency_key=?", (key,)).fetchall() == [(op_id,)]


def check_rejections(host, db, path, subject, subject_id, node_id):
    form = b'--orbit\r\nContent-Disposition: form-data; name="name"\r\n\r\nclone\r\n--orbit--\r\n'
    for content_type, payload, expected in [
        ("multipart/form-data; boundary=orbit", form, 422),
        ("multipart/form-data; boundary=orbit", b"", 422),
        ("application/json", b'{"value":', 422),
        ("application/json", b"{}x", 422),
        ("application/json", b" " * (2 * 1024 * 1024 + 1), 413),
    ]:
        key = str(uuid4())
        request_id = str(uuid4())
        client = HTTPConnection(host, 18080, timeout=15)
        client.request("POST", path + "?probe=query", payload, {
            "Content-Type": content_type, "Accept": "application/json",
            "X-Orbit-Request-Id": request_id, "Idempotency-Key": key,
        })
        response = client.getresponse()
        body = response.read()
        client.close()
        assert response.status == expected, (path, response.status, expected)
        if expected == 422:
            assert json.loads(body)["error"]["details"]["body"], (path, request_id)
        if content_type == "application/json" and expected == 422:
            error = json.loads(body)["error"]
            assert error["code"] == "validation.failed"
            assert error["details"] == {"body": ["The request body must be a valid JSON object."]}
        rows = db.execute(
            "select status, subject_type, subject_id, target_node_id, properties from activity_log where request_id=?",
            (request_id,),
        ).fetchall()
        assert len(rows) == 1 and rows[0][:4] == ("failed", subject, subject_id, node_id), (path, request_id)
        assert json.loads(rows[0][4])["input"]["probe"] == "query", (path, request_id)
        assert not db.execute("select 1 from operations where idempotency_key=?", (key,)).fetchone()
