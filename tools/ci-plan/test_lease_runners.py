"""Unit tests for tools/ci-plan/lease_runners.py (OIDC runner lease client + fail-closed fallback)."""

import http.server
import io
import json
import threading
import unittest
from urllib.parse import parse_qs, urlparse

import lease_runners as lr


class _StubServer:
    def __init__(self, handler_cls):
        self.httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler_cls)
        # shutdown() waits for the next poll, which defaults to half a second per stub.
        self.thread = threading.Thread(target=self.httpd.serve_forever, kwargs={"poll_interval": 0.01}, daemon=True)
        self.thread.start()
        host, port = self.httpd.server_address
        self.base_url = f"http://{host}:{port}"

    def close(self):
        self.httpd.shutdown()
        self.httpd.server_close()


class LeaseRunnersTests(unittest.TestCase):
    def test_disabled_or_proved_skips_http_and_defaults_to_hosted(self):
        log = io.StringIO()
        out = lr.resolve_outputs(
            {"rust", "rust-clippy", "nats"},
            conn_gpui_core=False,
            conn_gateway_api=False,
            conn_decode_check=False,
            conn_contracts=False,
            conn_ios=False,
            proved=False,
            enabled=False,
            lease_url="http://127.0.0.1:1/unreachable",
            audience="orbit-ci-lease",
            oidc_request_url="http://127.0.0.1:1/oidc",
            oidc_request_token="secret",
            log=log,
        )
        self.assertEqual(set(out.values()), {"ubuntu-24.04"})
        self.assertEqual(log.getvalue(), "")

        out_proved = lr.resolve_outputs(
            {"rust"},
            conn_gpui_core=False,
            conn_gateway_api=False,
            conn_decode_check=False,
            conn_contracts=False,
            conn_ios=False,
            proved=True,
            enabled=True,
            lease_url="http://127.0.0.1:1/unreachable",
            audience="orbit-ci-lease",
            oidc_request_url="http://127.0.0.1:1/oidc",
            oidc_request_token="secret",
            log=log,
        )
        self.assertEqual(set(out_proved.values()), {"ubuntu-24.04"})

    def test_select_linux_jobs_prioritizes_slowest_first(self):
        jobs = lr.select_linux_jobs(
            {"rust", "rust-clippy", "nats", "conn-server-checks", "conn-server-ci", "conn-checks", "conn-gpui", "conn-ios"},
            conn_gpui_core=True,
            conn_gateway_api=True,
            conn_decode_check=False,
            conn_contracts=True,
            conn_ios=True,
        )
        ids = [j["id"] for j in jobs]
        self.assertEqual(
            ids,
            [
                "rust",
                "conn-server-test",
                "conn-checks-api",
                "conn-server-musl",
                "nats",
                "conn-server-lint",
                "conn-server-flows",
                "conn-gpui-core",
                "rust-clippy",
                "conn-ios-bindings",
                "conn-checks-contracts",
            ],
        )

    def test_leases_and_overflows_via_oidc_and_sanitizes_unknown_labels(self):
        seen = {}

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_GET(self):
                parsed = urlparse(self.path)
                seen["oidc_auth"] = self.headers.get("Authorization")
                seen["oidc_aud"] = parse_qs(parsed.query).get("audience")
                body = json.dumps({"value": "fake.oidc.jwt"}).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(body)

            def do_POST(self):
                seen["lease_auth"] = self.headers.get("Authorization")
                length = int(self.headers.get("Content-Length", "0"))
                seen["lease_body"] = json.loads(self.rfile.read(length).decode())
                reply = {
                    "data": {
                        "pool": "orbit-linux",
                        "capacity": 3,
                        "leased": 2,
                        "active_after": 3,
                        "ttl_seconds": 900,
                        "replayed": False,
                        "assignments": {
                            "conn-server-musl": "orbit-linux",
                            "rust": "orbit-linux",
                            "nats": "ubuntu-24.04",
                            "rust-clippy": "evil-runner",
                        },
                    }
                }
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(json.dumps(reply).encode())

        srv = _StubServer(Handler)
        try:
            log = io.StringIO()
            out = lr.resolve_outputs(
                {"rust", "rust-clippy", "nats", "conn-server-ci"},
                conn_gpui_core=False,
                conn_gateway_api=False,
                conn_decode_check=False,
                conn_contracts=False,
                conn_ios=False,
                proved=False,
                enabled=True,
                lease_url=f"{srv.base_url}/api/v1/ci/runner-lease",
                audience="orbit-ci-lease",
                oidc_request_url=f"{srv.base_url}/oidc?sig=abc",
                oidc_request_token="gh-oidc-req-token",
                log=log,
                allow_loopback=True,
            )
        finally:
            srv.close()

        self.assertEqual(seen["oidc_auth"], "Bearer gh-oidc-req-token")
        self.assertEqual(seen["oidc_aud"], ["orbit-ci-lease"])
        self.assertEqual(seen["lease_auth"], "Bearer fake.oidc.jwt")
        self.assertEqual(seen["lease_body"]["pool"], "orbit-linux")
        self.assertEqual(out["runner_conn_server_musl"], "orbit-linux")
        self.assertEqual(out["runner_rust"], "orbit-linux")
        self.assertEqual(out["runner_nats"], "ubuntu-24.04")
        # Unknown runner label from server is sanitized fail-closed to ubuntu-24.04.
        self.assertEqual(out["runner_rust_clippy"], "ubuntu-24.04")
        self.assertIn("2/4 leased", log.getvalue())
        self.assertNotIn("fake.oidc.jwt", log.getvalue())
        self.assertNotIn("gh-oidc-req-token", log.getvalue())

    def test_endpoint_http_error_fails_closed_to_hosted(self):
        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_GET(self):
                self.send_response(200)
                self.end_headers()
                self.wfile.write(json.dumps({"value": "fake.oidc.jwt"}).encode())

            def do_POST(self):
                self.send_response(404)
                self.end_headers()

        srv = _StubServer(Handler)
        try:
            log = io.StringIO()
            out = lr.resolve_outputs(
                {"rust", "nats"},
                conn_gpui_core=False,
                conn_gateway_api=False,
                conn_decode_check=False,
                conn_contracts=False,
                conn_ios=False,
                proved=False,
                enabled=True,
                lease_url=f"{srv.base_url}/api/v1/ci/runner-lease",
                audience="orbit-ci-lease",
                oidc_request_url=f"{srv.base_url}/oidc",
                oidc_request_token="tok",
                log=log,
                allow_loopback=True,
            )
        finally:
            srv.close()

        self.assertEqual(set(out.values()), {"ubuntu-24.04"})
        self.assertIn("::warning::orbit-linux lease", log.getvalue())
        self.assertIn("HTTP 404", log.getvalue())
        self.assertNotIn("fake.oidc.jwt", log.getvalue())

    def test_malformed_json_roots_redirects_and_non_https_fail_closed(self):
        # Non-HTTPS production URL is refused when allow_loopback=False.
        log = io.StringIO()
        out = lr.resolve_outputs(
            {"rust"},
            conn_gpui_core=False,
            conn_gateway_api=False,
            conn_decode_check=False,
            conn_contracts=False,
            conn_ios=False,
            proved=False,
            enabled=True,
            lease_url="http://127.0.0.1:1/api/v1/ci/runner-lease",
            audience="orbit-ci-lease",
            oidc_request_url="http://127.0.0.1:1/oidc",
            oidc_request_token="tok",
            log=log,
            allow_loopback=False,
        )
        self.assertEqual(set(out.values()), {"ubuntu-24.04"})
        self.assertIn("::warning::", log.getvalue())

        # JSON null/array replies and HTTP 302 redirects never raise out of resolve_outputs.
        for mode in ("null-oidc", "list-lease", "redirect", "bad-status"):
            class Handler(http.server.BaseHTTPRequestHandler):
                def log_message(self, *args):
                    pass

                def do_GET(self):
                    if mode == "null-oidc":
                        self.send_response(200)
                        self.end_headers()
                        self.wfile.write(b"null")
                        return
                    self.send_response(200)
                    self.end_headers()
                    self.wfile.write(json.dumps({"value": "fake.oidc.jwt"}).encode())

                def do_POST(self):
                    if mode == "list-lease":
                        self.send_response(200)
                        self.end_headers()
                        self.wfile.write(b"[]")
                    elif mode == "redirect":
                        self.send_response(302)
                        self.send_header("Location", "https://evil.example/steal")
                        self.end_headers()
                    elif mode == "bad-status":
                        self.wfile.write(b"NOT_HTTP\r\n\r\n")

            srv = _StubServer(Handler)
            try:
                log = io.StringIO()
                out = lr.resolve_outputs(
                    {"rust"},
                    conn_gpui_core=False,
                    conn_gateway_api=False,
                    conn_decode_check=False,
                    conn_contracts=False,
                    conn_ios=False,
                    proved=False,
                    enabled=True,
                    lease_url=f"{srv.base_url}/api/v1/ci/runner-lease",
                    audience="orbit-ci-lease",
                    oidc_request_url=f"{srv.base_url}/oidc",
                    oidc_request_token="tok",
                    log=log,
                    allow_loopback=True,
                )
            finally:
                srv.close()
            self.assertEqual(set(out.values()), {"ubuntu-24.04"}, mode)
            self.assertIn("::warning::", log.getvalue(), mode)


if __name__ == "__main__":
    unittest.main()
