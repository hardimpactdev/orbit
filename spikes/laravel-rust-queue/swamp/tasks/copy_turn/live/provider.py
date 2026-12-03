"""A deterministic Responses endpoint for the real guest Codex process."""
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
import time
from pathlib import Path


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        if self.path != "/v1/responses":
            self.send_error(404)
            return
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert body["model"] == "gpt-5.2"
        assert "Reply with the proof phrase." in json.dumps(body["input"])
        with Path("/home/agent/turn-fixture/provider-calls").open("a") as calls:
            calls.write("matched\n")

        part = {"type": "output_text", "text": "Paired continuation.", "annotations": []}
        item = {"id": "message_fixture", "type": "message", "role": "assistant", "status": "in_progress", "content": []}
        response = {"id": "resp_fixture", "model": body["model"], "object": "response",
                    "status": "in_progress", "created_at": 1767225600, "output": []}
        events = [
            ("response.created", {"response": response}),
            ("response.output_item.added", {"output_index": 0, "item": item}),
            ("response.content_part.added", {"output_index": 0, "content_index": 0, "item_id": item["id"],
                                             "part": {**part, "text": ""}}),
            ("response.output_text.delta", {"output_index": 0, "content_index": 0, "item_id": item["id"],
                                            "delta": part["text"]}),
            ("response.output_text.done", {"output_index": 0, "content_index": 0, "item_id": item["id"],
                                           "text": part["text"]}),
            ("response.content_part.done", {"output_index": 0, "content_index": 0, "item_id": item["id"],
                                            "part": part}),
            ("response.output_item.done", {"output_index": 0,
                                           "item": {**item, "status": "completed", "content": [part]}}),
            ("response.completed", {"response": {**response, "status": "completed",
                "output": [{**item, "status": "completed", "content": [part]}],
                "usage": {"input_tokens": 23, "input_tokens_details": {"cached_tokens": 0},
                          "output_tokens": 4, "output_tokens_details": {"reasoning_tokens": 0},
                          "total_tokens": 27}}}),
        ]
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        if os.environ.get("COPY_TURN_PROOF_MODE") == "timeout":
            time.sleep(95)
        for sequence, (name, data) in enumerate(events):
            self.wfile.write(f"event: {name}\ndata: ".encode() +
                             json.dumps({"type": name, "sequence_number": sequence, **data}).encode() + b"\n\n")
        self.wfile.flush()
        Path("/home/agent/turn-fixture/provider-completed").touch()


HTTPServer(("127.0.0.1", 49188), Provider).serve_forever()
