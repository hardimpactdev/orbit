"""Public relay regressions shared by the three Conn paired workflows."""
from http.client import HTTPConnection
import json
from uuid import uuid4


def check_rejections(host, db, path, subject, subject_id, node_id):
    for content_type, payload, expected in [
        ("multipart/form-data; boundary=orbit", b"", 422),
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
        response.read()
        client.close()
        assert response.status == expected, (path, response.status, expected)
        rows = db.execute(
            "select status, subject_type, subject_id, target_node_id, properties from activity_log where request_id=?",
            (request_id,),
        ).fetchall()
        assert len(rows) == 1 and rows[0][:4] == ("failed", subject, subject_id, node_id), (path, request_id)
        assert json.loads(rows[0][4])["input"]["probe"] == "query", (path, request_id)
        assert not db.execute("select 1 from operations where idempotency_key=?", (key,)).fetchone()
