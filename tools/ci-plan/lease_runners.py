#!/usr/bin/env python3
"""Request atomic warm orbit-linux runner leases from Orbit Gateway with hosted overflow.

Called from ci.yml's `plan` job. Authenticates to Orbit Gateway's OIDC lease endpoint
(`POST /api/v1/ci/runner-lease`) using GitHub's short-lived Actions OIDC token, and prints
`key=value` runner outputs (`orbit-linux` or `ubuntu-24.04`) for `$GITHUB_OUTPUT`.

Fail-closed by design: if the feature flag is off, the run is already proved, OIDC is
unavailable, or the Gateway lease endpoint returns any error/timeout, every job falls back
cleanly to GitHub-hosted `ubuntu-24.04`. Never logs or prints raw OIDC tokens.
"""

from __future__ import annotations

import argparse
import http.client
import json
import os
import signal
import sys
import urllib.error
import urllib.parse
import urllib.request

DEFAULT_AUDIENCE = "orbit-ci-lease"
LEASE_URL_ENV_VARS = ("ORBIT_RUNNER_LEASE_URL", "ORBIT_CI_LEASE_URL")
POOL = "orbit-linux"
HOSTED_FALLBACK = "ubuntu-24.04"
ALLOWED_RUNNERS = frozenset({POOL, HOSTED_FALLBACK})
WALL_CLOCK_TIMEOUT_SECS = 10

# (github_output_key, lease_job_id, priority) — highest-speedup / critical-path jobs first.
# `rust`, `conn-server-test`, and `conn-checks-api` decide most PR/merge-group runs and benefit
# most from warm caches; `conn-server-musl` gains ~1.2m warm and ranks behind them.
LINUX_JOBS = (
    ("runner_rust", "rust", 100),
    ("runner_conn_server_test", "conn-server-test", 95),
    ("runner_conn_checks_api", "conn-checks-api", 90),
    ("runner_conn_server_musl", "conn-server-musl", 80),
    ("runner_nats", "nats", 60),
    ("runner_conn_server_lint", "conn-server-lint", 50),
    ("runner_conn_server_flows", "conn-server-flows", 40),
    ("runner_conn_gpui_core", "conn-gpui-core", 30),
    ("runner_rust_clippy", "rust-clippy", 20),
    ("runner_conn_ios_bindings", "conn-ios-bindings", 10),
    ("runner_conn_checks_contracts", "conn-checks-contracts", 5),
)


class _NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Refuse HTTP redirects so Bearer tokens are never forwarded to another origin."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        raise ValueError(f"HTTP redirect {code} refused")


_NO_REDIRECT_OPENER = urllib.request.build_opener(_NoRedirectHandler)


def _validate_url(url: str, *, allow_loopback: bool) -> None:
    parsed = urllib.parse.urlsplit(url)
    if parsed.scheme == "https" and parsed.netloc:
        return
    if allow_loopback and parsed.scheme == "http" and parsed.hostname in ("127.0.0.1", "::1"):
        return
    raise ValueError(f"unsupported URL scheme: {parsed.scheme or 'missing'}")


def _truthy(value: str | None) -> bool:
    return (value or "").strip().lower() == "true"


def select_linux_jobs(
    selected: set[str],
    *,
    conn_gpui_core: bool,
    conn_gateway_api: bool,
    conn_decode_check: bool,
    conn_contracts: bool,
    conn_ios: bool,
) -> list[dict[str, object]]:
    """Return prioritized lease request items for the selected Linux check jobs."""
    wanted_ids: set[str] = set()
    if "rust" in selected:
        wanted_ids.add("rust")
    if "rust-clippy" in selected:
        wanted_ids.add("rust-clippy")
    if "nats" in selected:
        wanted_ids.add("nats")
    if "conn-server-checks" in selected:
        wanted_ids.update({"conn-server-lint", "conn-server-test", "conn-server-flows"})
    if "conn-server-ci" in selected:
        wanted_ids.add("conn-server-musl")
    if "conn-checks" in selected:
        if conn_gateway_api or conn_decode_check:
            wanted_ids.add("conn-checks-api")
        if conn_contracts:
            wanted_ids.add("conn-checks-contracts")
    if "conn-gpui" in selected and conn_gpui_core:
        wanted_ids.add("conn-gpui-core")
    if "conn-ios" in selected and conn_ios:
        wanted_ids.add("conn-ios-bindings")

    return [
        {"id": job_id, "priority": priority}
        for _, job_id, priority in LINUX_JOBS
        if job_id in wanted_ids
    ]


def fetch_oidc_token(
    request_url: str,
    request_token: str,
    audience: str,
    timeout: float = 3.0,
    *,
    allow_loopback: bool = False,
) -> str:
    _validate_url(request_url, allow_loopback=allow_loopback)
    sep = "&" if "?" in request_url else "?"
    url = f"{request_url}{sep}audience={urllib.parse.quote(audience, safe='')}"
    req = urllib.request.Request(
        url,
        headers={
            "Authorization": f"Bearer {request_token}",
            "Accept": "application/json",
            "User-Agent": "orbit-ci-plan",
        },
        method="GET",
    )
    with _NO_REDIRECT_OPENER.open(req, timeout=timeout) as resp:
        payload = json.loads(resp.read(65536).decode("utf-8"))
    if not isinstance(payload, dict):
        raise ValueError("OIDC response is not a JSON object")
    token = payload.get("value")
    if not isinstance(token, str) or not token:
        raise ValueError("OIDC response missing value")
    return token


def request_leases(
    lease_url: str,
    oidc_token: str,
    jobs: list[dict[str, object]],
    timeout: float = 4.0,
    *,
    allow_loopback: bool = False,
) -> dict[str, object]:
    _validate_url(lease_url, allow_loopback=allow_loopback)
    body = json.dumps({"pool": POOL, "jobs": jobs}).encode("utf-8")
    req = urllib.request.Request(
        lease_url,
        data=body,
        headers={
            "Authorization": f"Bearer {oidc_token}",
            "Content-Type": "application/json",
            "Accept": "application/json",
            "User-Agent": "orbit-ci-plan",
        },
        method="POST",
    )
    with _NO_REDIRECT_OPENER.open(req, timeout=timeout) as resp:
        parsed = json.loads(resp.read(65536).decode("utf-8"))
    if not isinstance(parsed, dict):
        raise ValueError("lease response is not a JSON object")
    data = parsed.get("data")
    if not isinstance(data, dict) or not isinstance(data.get("assignments"), dict):
        raise ValueError("lease response missing data.assignments")
    return data


def _warn_fallback(message: str, *, log=sys.stderr, summary_path: str | None = None) -> None:
    print(f"::warning::{message}", file=log)
    if summary_path:
        try:
            with open(summary_path, "a", encoding="utf-8") as fh:
                fh.write(f"> **Warning:** {message}\n")
        except OSError:
            pass


def resolve_outputs(
    selected: set[str],
    *,
    conn_gpui_core: bool,
    conn_gateway_api: bool,
    conn_decode_check: bool,
    conn_contracts: bool,
    conn_ios: bool,
    proved: bool,
    enabled: bool,
    lease_url: str,
    audience: str,
    oidc_request_url: str | None,
    oidc_request_token: str | None,
    log=sys.stderr,
    allow_loopback: bool = False,
    wall_clock_timeout: int = WALL_CLOCK_TIMEOUT_SECS,
    summary_path: str | None = None,
) -> dict[str, str]:
    outputs = {out_key: HOSTED_FALLBACK for out_key, _, _ in LINUX_JOBS}
    if not enabled or proved:
        return outputs

    jobs = select_linux_jobs(
        selected,
        conn_gpui_core=conn_gpui_core,
        conn_gateway_api=conn_gateway_api,
        conn_decode_check=conn_decode_check,
        conn_contracts=conn_contracts,
        conn_ios=conn_ios,
    )
    if not jobs:
        return outputs

    if not (lease_url or "").strip():
        _warn_fallback(
            "orbit-linux lease: lease URL is not configured (set --url/--lease-url or ORBIT_RUNNER_LEASE_URL); "
            f"falling back to {HOSTED_FALLBACK}",
            log=log,
            summary_path=summary_path,
        )
        return outputs

    if not oidc_request_url or not oidc_request_token:
        _warn_fallback(
            "orbit-linux lease: OIDC request env unavailable; falling back to ubuntu-24.04",
            log=log,
            summary_path=summary_path,
        )
        return outputs

    prev_handler = None
    alarm_armed = False
    if wall_clock_timeout > 0 and hasattr(signal, "SIGALRM"):
        def _on_alarm(_signum, _frame):
            raise TimeoutError("wall-clock deadline exceeded")

        try:
            prev_handler = signal.signal(signal.SIGALRM, _on_alarm)
            signal.alarm(wall_clock_timeout)
            alarm_armed = True
        except ValueError:
            # Non-main thread (e.g. unit test thread); rely on socket timeouts.
            alarm_armed = False

    try:
        oidc_token = fetch_oidc_token(
            oidc_request_url,
            oidc_request_token,
            audience,
            allow_loopback=allow_loopback,
        )
        data = request_leases(
            lease_url,
            oidc_token,
            jobs,
            allow_loopback=allow_loopback,
        )
    except Exception as err:  # noqa: BLE001 — fail closed on every network/protocol/shape error
        status = getattr(err, "code", None)
        detail = f"HTTP {status}" if isinstance(status, int) else type(err).__name__
        _warn_fallback(
            f"orbit-linux lease: endpoint unavailable ({detail}); falling back to {HOSTED_FALLBACK}",
            log=log,
            summary_path=summary_path,
        )
        return outputs
    finally:
        if alarm_armed:
            signal.alarm(0)
            signal.signal(signal.SIGALRM, prev_handler)

    assignments = data["assignments"]
    id_to_output = {job_id: out_key for out_key, job_id, _ in LINUX_JOBS}
    leased_count = 0
    for item in jobs:
        job_id = str(item["id"])
        chosen = assignments.get(job_id, HOSTED_FALLBACK)
        if not isinstance(chosen, str) or chosen not in ALLOWED_RUNNERS:
            chosen = HOSTED_FALLBACK
        outputs[id_to_output[job_id]] = chosen
        if chosen == POOL:
            leased_count += 1

    overflow_count = len(jobs) - leased_count
    capacity = data.get("capacity", "?")
    active_after = data.get("active_after", "?")
    replayed = " (replayed)" if data.get("replayed") else ""
    print(
        f"orbit-linux lease{replayed}: {leased_count}/{len(jobs)} leased "
        f"(active={active_after}/{capacity}), {overflow_count} overflowed to {HOSTED_FALLBACK}",
        file=log,
    )
    return outputs


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--selected-json", default="[]")
    parser.add_argument("--conn-gpui-core", default="false")
    parser.add_argument("--conn-gateway-api", default="false")
    parser.add_argument("--conn-decode-check", default="false")
    parser.add_argument("--conn-contracts", default="false")
    parser.add_argument("--conn-ios", default="false")
    parser.add_argument("--proved", default="false")
    parser.add_argument("--enabled", default="false")
    parser.add_argument(
        "--url",
        "--lease-url",
        dest="lease_url",
        default="",
        help="Gateway runner-lease HTTPS URL (or set ORBIT_RUNNER_LEASE_URL).",
    )
    parser.add_argument("--audience", default=DEFAULT_AUDIENCE)
    args = parser.parse_args(argv)

    try:
        parsed_selected = json.loads(args.selected_json or "[]")
        selected = {str(x) for x in parsed_selected} if isinstance(parsed_selected, list) else set()
    except ValueError:
        selected = set()

    lease_url = (args.lease_url or "").strip()
    if not lease_url:
        for env_key in LEASE_URL_ENV_VARS:
            candidate = (os.environ.get(env_key) or "").strip()
            if candidate:
                lease_url = candidate
                break
    outputs = resolve_outputs(
        selected,
        conn_gpui_core=_truthy(args.conn_gpui_core),
        conn_gateway_api=_truthy(args.conn_gateway_api),
        conn_decode_check=_truthy(args.conn_decode_check),
        conn_contracts=_truthy(args.conn_contracts),
        conn_ios=_truthy(args.conn_ios),
        proved=_truthy(args.proved),
        enabled=_truthy(args.enabled),
        lease_url=lease_url,
        audience=args.audience,
        oidc_request_url=os.environ.get("ACTIONS_ID_TOKEN_REQUEST_URL"),
        oidc_request_token=os.environ.get("ACTIONS_ID_TOKEN_REQUEST_TOKEN"),
        summary_path=os.environ.get("GITHUB_STEP_SUMMARY"),
    )
    for key, value in outputs.items():
        print(f"{key}={value}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
