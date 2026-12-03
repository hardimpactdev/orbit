# Spike: the overdue alert on laravel-rust 0.1.1's native queue

The original queue experiment ran `SendOperationOverdueAlert` as a registered [laravel-rust](https://crates.io/crates/laravel-rust) 0.1.1 job on its own Redis queue, `orbit-alerts`, worked by the framework's `queue:work`. The [first implementation](../gateway-rust-queue/README.md) spoke PHP Laravel's queue protocol. Both experiments ran in the development instance `gateway-rust-spike`.

The later [firewall family proof](swamp/README.md#overview) covers allow, deny, remove and list. The [public routing experiment](swamp/routing/README.md) exercises the ordinary PHP Gateway with those four endpoints switched to Rust. The queue and timing sections below describe their original workloads and builds.

## Shape

- `src/main.rs`: a `#[derive(Queueable)]` struct with `#[job(name = "orbit.operation_overdue_alert", queue = "orbit-alerts", tries = 1, timeout = 30.seconds())]`. Its `handle` writes the Activity row (`running` → `succeeded`/`failed`, with PHP-compatible JSON from `src/php_json.rs`) to the Gateway SQLite through `laravel::db`, and sends the HMAC-signed webhook through `laravel::http::client`. Failed jobs go to the framework's `DatabaseFailedJobs` store, in the table `rust_failed_jobs` of a spike-owned SQLite file.
- **Handoff**: PHP knows no Redis key or payload of the framework. Inside the Gateway transaction, `DB::afterCommit` runs `orbit-gateway alert:dispatch` with the alert JSON on stdin (`../gateway-rust-queue/php/harness.php native-dispatch`). That console command calls `laravel::queue::dispatch(...)`.
- **Not interoperable with PHP Laravel's Redis queue.** The framework keys jobs as `queues:{name}` plus `:payloads`, `:attempts`, `:reserved`, `:delayed` and `:notify` (hash-tagged), with uuid7 ids, millisecond scores and a 60 s lease renewed every 15 s. Its payload is its own JSON (`version: 1`, `job`, `data`, `dispatched_at`). PHP's `RedisQueue` and Horizon can neither read nor produce it, and its `queue:retry` and `queue:failed` are separate from PHP's.
- **Environment collision.** laravel-rust reads Laravel's variable names (`LOG_CHANNEL`, `DB_*`, `REDIS_*`, `QUEUE_CONNECTION`) with its own allowed values. Inheriting the Gateway environment (`LOG_CHANNEL=single`) stopped it booting: `the environment is invalid`. The binary therefore starts from `replace_env(Env::default())` and reads only the variables named in `src/main.rs`.

## Tested behaviour

Each harness starts its own Valkey (own loopback port, data directory and PID, verified through `INFO server`; `appendonly yes`, `appendfsync everysec`, `save ''`, `noeviction`). It uses its own Gateway-schema SQLite file and webhook port, and exits non-zero on a failed assertion.

`bin/handoff.sh` (14 assertions, 0 failed):
- Rollback: no producer call, no queued job or payload, no webhook.
- Commit: one producer call (exit 0, about 10 ms), one native job named `orbit.operation_overdue_alert` carrying the committed `request_id`, one signed delivery with that `request_id`, queue empty afterwards.

`bin/durability.sh` (24 assertions, 0 failed, about 2 minutes):

| Scenario | Observed |
| --- | --- |
| Worker SIGKILLed mid-webhook | job stays reserved (`attempts` 1), Activity `running`. After the 60 s lease lapses, a new worker re-reserves it, sees 2 attempts > `tries` 1 and fails it for good **without running it again** (`has been attempted more than its 1 tries allow`), stored in `rust_failed_jobs`. 1 delivery. |
| Framework `queue:retry all` | the failed job is re-queued and completed: **a second delivery** of the same alert, with a new Activity row. The crashed attempt's Activity row stays `running`. A retry after a mid-webhook crash is at-least-once. The baseline's PHP `queue:retry` behaves the same. |
| SIGTERM mid-job | the job in hand finishes and is acked, the next one stays waiting, exit 0 |
| Valkey SIGKILL with 5 waiting, restart from AOF | 5/5 jobs and payloads survive |
| Broker stopped under a running worker (`--concurrency 2`) | worker logs `couldn't reserve a job, trying again in 3.00s: broken pipe` and resumes. The PHP dispatch while down fails after commit (producer exit 1, `Connection refused`), so that alert is lost, as in the baseline. 8/8 others succeed and deliver, **no duplicate `request_id`** in this scenario, all signatures valid. |

Differences from implementation 1: crash recovery waits for a fixed 60 s lease, not the Gateway's `retry_after` of 1800 s, and a long job keeps its lease through the heartbeat. The User-Agent is `Laravel-Rust/0.1.1` (PHP sends `GuzzleHttp/8`, plain Rust none). The `rust_failed_jobs` schema and connection are the framework's, separate from the Gateway's `failed_jobs`.

## Measurements

Same machine and workload as implementation 1: 500 alerts, 3 concurrent jobs, the same Python receiver. One run, so treat as order of magnitude.

| | laravel-rust 0.1.1 |
| --- | --- |
| **Producer**: 500 PHP transactions, each spawning `alert:dispatch` after commit | 6.44 s in total; per call median 10.8 ms, p95 18.8 ms, max 29.8 ms |
| Worker: first to last successful webhook | 318 ms |
| Worker: start to exit (`--stop-when-empty`) | 360 ms |
| Worker CPU user+sys | 0.26 s |
| Worker PSS, steady median / peak | 31.6 MB / 31.7 MB |
| Idle worker (`--concurrency 3`) 8 s after start | 22.3 MB PSS |

For comparison, the PHP Laravel enqueue in implementation 1 (`dispatch()->afterCommit()` onto Redis inside the running PHP process) took 30 ms for 3 jobs. The per-alert process spawn dominates this handoff: about 11 ms per alert, added to the PHP request or worker that commits.

### Persistent producer (`alert:serve`, bin/socket.sh)

Next slice, prompted by the per-alert spawn cost. `alert:serve --socket PATH` keeps one application booted and listens on a private Unix socket: socket 0600, directory required 0700, owner checked. It dispatches one alert per JSON line with the same native `dispatch` call, and answers `ok` or `err <reason>`. With `SPIKE_PRODUCER_SOCKET` set, the PHP `DB::afterCommit` callback writes the same payload over a kept-open connection instead of spawning `alert:dispatch`. The queue, job and worker are the same.

Observed: rollback writes nothing to the socket and enqueues nothing. One commit gives one job with its `request_id`. 501 alerts give 501 signed deliveries, 501 succeeded Activity rows and no duplicate `request_id`. The serving process held 22.9–23.1 MB PSS after the batch.

| 500 alerts, after-commit enqueue from PHP | Total | Per call median / p95 / max |
| --- | --- | --- |
| Spawn `alert:dispatch` per alert (2 runs) | 6.44 s, 4.67 s | 10.8 / 18.8 / 29.8 ms; 7.6 / 14.0 / 22.9 ms |
| Kept-open socket to `alert:serve` (4 runs) | 0.30 s, 2.37 s, 0.47 s, 0.43 s | 0.10 / 0.12 / 0.58 ms … 2.1 / 7.6 / 19.4 ms |

The socket total includes the 500 PHP transactions themselves. The 2.37 s run is an outlier on the shared host, so read the gain as one to two orders of magnitude per alert. The spawn run's worker processed the same batch in 191 ms first to last webhook on its second run (318 ms on the first).

Edge cases, all asserted:
- `alert:serve` on an existing ordinary file, or on a socket another server is live on, exits non-zero. It deletes and replaces nothing: the file content and the live socket's inode are unchanged.
- A started request must complete within 5 s (`err request line not complete within 5 s`) and 64 KiB (`err request line longer than 64 KiB`).
- SIGTERM with an idle client connected stops the server in 6 ms, exit 0.
- On exit it removes only the socket it bound (checked by device and inode). A path replaced while it served is left alone.

Limits:
- **One client at a time.** Connections are served sequentially inside the command's application context, so a second PHP process waits until the first disconnects. Horizon's 11 workers or several PHP-FPM requests would queue behind each other; concurrency needs per-connection tasks that keep the framework context.
- A broken connection is not reconnected by the PHP side. The process is a new long-running unit with its own supervision, restart and socket path to own.
- A request accepted by the socket before a crash of `alert:serve` and not yet answered is lost to the caller as an error after commit, as with the spawn and with Laravel's own `after_commit` dispatch.

Builds (4 vCPU, rustc 1.100.1, features `redis` + `database-sqlite`, no defaults):

| | laravel-rust app | plain Rust worker (impl. 1) |
| --- | --- | --- |
| Crates downloaded / in lockfile | 348 / 423 | 144 |
| Cold release, empty `CARGO_HOME` + empty target | 331 s | 64 s |
| Cold release, cached registry, empty target | 409 s | 76 s |
| Cold dev build, cached registry, empty target | 105 s | 25 s |
| Target dir, release / dev | 1.1 GB / 2.4 GB | 307 MB / 624 MB |
| `CARGO_HOME` registry after the download | 309 MB | 143 MB |
| Release binary | 47.7 MB (not stripped) | 6.2 MB (stripped) |
| Warm after a one-line edit: `check` / `clippy` / dev `build` / release `build` / `test` | 0.37 / 0.39 / 2.2 / 9.0 / 1.6 s | 0.19 / 0.21 / 0.63 / 3.4 / 0.72 s |

The cold cached-registry release build was slower than the one that downloaded, in both implementations. That is run-to-run noise on a shared 4 vCPU host, so read the cold numbers as roughly 1 vs 5–7 minutes. An early build with only the `redis` feature failed on two type errors after 200 s; it is not counted.

## HTTP coexistence: `GET /api/v1/activities/{activity}` (response only)

One small, real, read-only Gateway operation, ported into the same laravel-rust application (`src/activity_http.rs`, `src/sanitizer.rs`). It is the API route `activity:show` (`ActivitiesController::show`). The generated MCP tool `activity-show` in `resources/mcp/tools.json` runs the same route as an internal API request.

**Contract** (from the PHP source; the order matters):
1. `EnsureRequestId`: keep a valid `X-Orbit-Request-Id` (UUID versions 1–8), else a new UUID v4; echo it in the header.
2. `RequireActiveWireGuardPeer`: `REMOTE_ADDR` must be an active Node's `wireguard_ip`, else 403 `peer.identity_unknown`.
3. Route-model binding: a missing or non-numeric id is 404 `http.404`. This runs **before** node access, so a known peer without access gets 404 for a missing row and 403 for an existing one.
4. `RequireNodeAccess` with `ServingNode::Gateway`: exactly one active Gateway node, and the consumer is that node, the remembered serving host (Gateway setting `gateway.serving_node_id`, canonical positive decimal), or holds a `node_access` edge to it. Otherwise 403 `node_access.required`, with `consumer_node` and `serving_node` details.
5. `ActivityData::toArray()`: the public `subject_type` map, `occurred_at` in ATOM format, and `properties` passed through `CommandActivityInputSanitizer`, nested, plus `meta.request_id`.

**Probe** (`bin/http-probe.sh`; `http/fixtures.sql`, `http/Caddyfile`, `http/probe.py`):
- The PHP side is the production worker shape: FrankenPHP running Octane's `frankenphp-worker.php` with the `gateway_worker` settings of `swamp/ansible/files/gateway-web/Caddyfile`, 4 workers.
- The Rust side is `orbit-gateway serve`.
- Both servers bind 127.0.0.1 only, and each has its own SQLite copy of the same synthetic fixtures. The fixtures register loopback aliases `127.0.10.x` as Node `wireguard_ip`s, and the client binds those as its source address, so both servers see the same genuine peer. A fresh 32-byte `APP_KEY` is generated per run.

**Tested parity: 14/14 cases, in 3 runs.** Status, request-id handling and parsed JSON body are identical for:
- success as an access-edge peer, as the Gateway node and as the serving host;
- a row of synthetic protected and ordinary values, nested: secret names, camelCase names, public-key and counter exceptions, URL userinfo, `Bearer`, `KEY=` / `KEY:` / JSON text, GitHub tokens, PEM blocks, `environment`, `child_phases.*.key`, an invalid property name, `content_text`, integer-keyed objects, empty objects;
- a row with no properties;
- an unknown peer, an inactive peer, and a peer without access;
- missing rows with and without access, a non-numeric id, and an unknown peer with a missing row;
- an invalid request id and an absent one.

**MCP:** observed on PHP only. A PHP `/mcp` `tools/call activity-show` returned the same `data` as PHP's HTTP response. The Rust app serves no MCP transport; parity covers only the HTTP operation behind the tool. With mixed runtimes, `/mcp` on PHP would keep answering this tool through the PHP route unless MCP dispatch learned to call out.

**Response-only measurements** (Rust does no read audit yet; see below), 200 warm keep-alive sequential requests per case after 20 warm-ups, 3 runs:

| | PHP (FrankenPHP + Octane, 4 workers) | laravel-rust |
| --- | --- | --- |
| 200, protected row: median / p95 | 2.6–4.9 / 3.1–18.3 ms | 0.31–0.33 / 0.38–0.54 ms |
| 403, no access | 2.7–3.1 / 5.7–8.7 ms | 0.19–0.21 / 0.25–0.31 ms |
| 404, missing | 1.6–1.8 / 3.7–4.2 ms | 0.14–0.16 / 0.16–0.20 ms |
| Start to first response | 346–433 ms | 11–32 ms |
| PSS after the probe (one process each) | 167–181 MB | 22–27 MB |

**Material difference:** PHP's `RecordCommandActivity` wrote 447–452 audit rows during each probe: every failed read, plus sampled successful reads. Rust wrote none. Those writes are part of PHP's per-request cost above, so these are response-only figures, not like for like.

Other differences recorded:
- laravel-rust's `TrustHosts` answers 400 to any `Host` other than `APP_URL`'s outside `local`/`testing`, so the app sets `APP_URL` to its loopback bind. The PHP Gateway has no such check here.
- Not ported: `GuardBrowserOrigins` (no `Origin` sent), `AnnounceDesiredCliVersion` (no client-version header sent), and decryption of an encrypted serving-host setting (Rust then grants nothing: fails closed).
- `pcre.backtrack_limit`: PHP raises it to 10 × input length; PCRE2 in Rust uses its default, so a pathological input could answer the failure text in Rust where PHP still redacts.
- Byte-level JSON escaping differs (PHP escapes `/` and non-ASCII); the comparison is on parsed JSON.

## HTTP coexistence with the read audit (`bin/http-audit-probe.sh`)

Next slice: PHP's `RecordCommandActivity` for this read, ported as `src/read_audit.rs` around the Rust route.

**Contract** (PHP source):
- The middleware wraps the whole request, peer and access rejections included.
- The row is built at start (`created_at`) and written only at the end, before the response: `log_name commands`, `event command`, `properties {method, path, input}` (sanitized and PHP-JSON-encoded), request id, caller IP, caller node id (if active), status and `duration_ms`.
- A failure is always written, with the middleware's `orbit.error_code` or `http.<status>`.
- A successful read is written once per command, caller IP and path in each 60 s window (`Cache::add`). A cache error writes the row.

**Sampling store.** The Gateway refuses a `database` cache store (`GatewayCacheStore`: locks must hold across processes) and runs on `file`. So PHP keeps `CACHE_STORE=file`, moved to a private per-run storage path (`LARAVEL_STORAGE_PATH`, passed to the worker by `http/Caddyfile`). laravel-rust uses its own `database` cache store (`cache::add` is delete-expired then `INSERT OR IGNORE`) on its private fixture copy. Both stores are durable, shared by all workers, and survive restarts. After a run both held the same 6 sample keys.

**Tested (1 run, 0 failed checks):**
- **Responses:** 15/15 identical, the 14 earlier cases plus a failing read with query input.
- **Audit rows for those requests:** 13 per side, 8 failures and 5 sampled successes. Same content and order in every column except id, `duration_ms` and timestamps: error codes `peer.identity_unknown`, `node_access.required` and `http.404`, caller node ids, and query `input` sanitized identically (`note: "Bearer [REDACTED]"`, `x.y` → `x_y` trimmed, `api_token` redacted, empty → `null`). Every row's request id is one that side answered with, and `created_at <= updated_at`.
- **20 concurrent successful reads of one key:** exactly one sample per side.
- **Both servers restarted inside the window:** the same key is not sampled again on either side.
- **5 concurrent 403s:** 5 failed rows per side.
- **After 60 s:** the same key is sampled once more on each side.
- **Table totals at the end:** 464 rows on each side: 3 fixture rows, 20 from the checks above, and 441 in the timing phase (440 failed reads always recorded, plus one new sample, since that phase starts after the window expired). The script now reports the timing phase's before/after count.

**Measurements with the read audit on** (200 warm keep-alive requests per case, 1 run; the response-only figures above came before this):

| | PHP (FrankenPHP + Octane, 4 workers) | laravel-rust |
| --- | --- | --- |
| 200 (sampled: one write per window) | 2.55 / 5.44 ms | 0.34 / 0.45 ms |
| 403 (one audit write each) | 2.60 / 3.27 ms | 0.29 / 0.77 ms |
| 404 (one audit write each) | 1.64 / 2.38 ms | 0.22 / 0.27 ms |
| Start to accepting connections | 285–290 ms | 9–28 ms |
| PSS after the probe | 172 MB | 30.8 MB |

Values are median / p95. With the audit on, Rust's failed reads cost about 0.07–0.09 ms more at the median than response-only (one SQLite insert); PHP's were already paying it.

Not reproduced: `ActivityBroadcastObserver`'s record notice for a created row, `ActivityShutdownFinalizer` (moot for reads, which write only at the end), nested `a[b]=` query input (left out of `input`), and other commands' input, target and result rules. The sample key here is a plain string, not PHP's `sha1`.

## MCP coexistence: the `activity-show` tool (`bin/mcp-probe.sh`)

Scope: one tool on `POST /mcp` (`src/mcp.rs`), reusing the audited operation (`activity_http::audited`).

**PHP reference, recorded** (`bin/mcp-reference.sh`, `http/mcp_probe.py`), not read from the library:
- **Transport:** stateless JSON over HTTP. No `Mcp-Session-Id`, no SSE, and calls work without one. A notification gets HTTP 202 with no body. The outer `X-Orbit-Request-Id` is echoed.
- **Peer check:** runs before JSON-RPC and answers a bare HTTP 403 envelope with `details: []`. `/mcp` is outside the API group, so `NormalizeErrorDetails` does not run there.
- **Version negotiation:** `initialize` echoes `2025-11-25`, `2025-06-18` or `2025-03-26`, and answers `2025-11-25` otherwise, including for `2026-07-28`.
- **`tools/call activity-show`:** runs an **inner** `GET /api/v1/activities/{rawurlencode(activity)}` with the caller's address and a **fresh** request id. It passes the full API stack, including peer, binding, access and the read audit. A status ≥ 400 becomes `isError: true` with text `{"status", ...envelope}`; otherwise the text is the API JSON. Both are compact, with unescaped slashes, and both arrive as HTTP 200.
- **Errors:** unknown tool `-32602` (HTTP 400), unknown method `-32601` (HTTP 404), malformed JSON `-32700` (HTTP 400).
- **Correlation:** the tool result's `meta.request_id` is the inner request's id and equals its audit row. The outer `/mcp` request is not audited and its id is not linked to the inner one.

**Compared (3 runs, 0 unexpected differences):**
- **Match:** every transport step listed above, including the four negotiation cases; the `activity-show` catalogue entry, byte-identical, rendered by Rust from the PHP manifest `resources/mcp/tools.json`; tool calls returning success, missing row, non-numeric id, string id, no access, missing row without access, as the Gateway node, and without a session; the outer 403 for unknown and inactive peers; unknown tool, unknown method and malformed JSON.
- **Audit:** the 247 `activity:show` audit rows written by the tool calls are the same sequence on both sides. On each side, the first successful call's inner request id equals its audit row. Later same-key successes inside the 60 s window legitimately have no row.
- **Intentional differences** (Rust serves one tool):
  - `initialize` advertises only the `tools` capability (PHP adds `resources` and `prompts`);
  - its instructions describe `activity-show` only;
  - `tools/list` holds 1 tool against PHP's 254.
- **Deliberate divergence (a PHP finding):** a missing or non-scalar `activity` argument makes PHP's `ApiDispatcher` empty the path segment, so PHP serves **`activity:list`**: HTTP 200, a list, audited as `activity:list`. Rust refuses before dispatch, with `isError` and `422 validation.failed` naming the field, and writes no `activity:list` row (asserted).

**Timing** (100 verified calls per case on one kept-open connection after 20 warm-ups; each reply is checked after its timer stops, and the run fails on a mismatch):

| `tools/call` median / p95 | PHP (FrankenPHP + Octane) | laravel-rust |
| --- | --- | --- |
| 200, the protected row | 18.1–21.1 / 33.7–49.5 ms | 0.38–0.41 / 0.49–1.3 ms |
| 403, no access | 15.9–20.1 / 29.9–52.5 ms | 0.30–0.33 / 0.41–0.62 ms |
| 404, missing | 14.4–19.8 / 34.7–40.6 ms | 0.26–0.28 / 0.36–0.47 ms |

PHP's MCP call costs about 6–8× its own direct API read (2.5 ms). Source inspection suggests the per-request server boot is the reason: `OrbitServer::boot()` builds the 254-tool catalogue from the manifest. That cause was not profiled.

**Transport features not exercised** (neither side was tested on them): SSE streaming, `GET /mcp`, session resumption, batching, cancellation, progress notifications, `_meta` protocol headers, `/mcp/search`, resources and prompts. The Rust endpoint implements none of them.

## End to end (`bin/e2e.sh`)

One fresh private setup: one Valkey (PID-checked; PHP's queue on db 1, the native queue on db 2), one fixture SQLite shared by both workers and both web servers, and one webhook receiver. Running:
- the persistent `alert:serve` producer and the laravel-rust `queue:work`;
- PHP's `horizon:work` on the `gateway` connection;
- FrankenPHP + Octane, and `orbit-gateway serve`.

**Idle behaviour matched:** both workers block on Redis for 5 s (PHP: the connection's `block_for 5`; Rust: `SPIKE_BLOCK_FOR=5`, opt-in, so the earlier queue benchmarks keep the framework's polling default). Latencies are raw, with nothing subtracted.

**Per alert, one at a time, 20 per path:**
- **Commit:** PHP commits the alert. The harness logs the commit time from an after-commit callback registered before the dispatch's own.
- **Native path:** `afterCommit` → socket → native job → worker.
- **Reference path:** `afterCommit` → Laravel job → `horizon:work`.
- **Readiness:** a watcher, started before the PHP command, polls (`GET` as the serving host `127.0.10.5`, every 2 ms) until the new row reads `succeeded`. This is earliest observed visibility.
- **Verification:** a real `POST /mcp tools/call activity-show` on **both** runtimes as `127.0.10.2`, a caller whose audit sample the polling does not touch.

**Checked (2 runs, 0 failed checks):**
- Rollback, on both paths, writes no commit mark, makes no producer call, sends no delivery and writes no Activity row.
- Every alert is delivered exactly once with a valid HMAC signature (20/20 distinct per path), and every watched row is the committed alert's.
- PHP and Rust MCP return the same row. It carries the originating request id (column and properties) and the webhook receipt `{"outcome":"done"}`.
- Each MCP call's inner request id is fresh, distinct from the origin and from the other runtime's, and names its own `activity:show` audit row (caller `127.0.10.2`, path `api/v1/activities/<id>`).
- No failed jobs on either side.

| 20 alerts per path, 2 runs | commit → signed delivery (median / max) | commit → first observed `succeeded` (median / max) |
| --- | --- | --- |
| native: socket producer → laravel-rust worker | 1.4–1.7 / 12–13 ms | 5.1–6.0 / 22–28 ms |
| PHP reference: Laravel job → `horizon:work` | 8.3–8.5 / 40–364 ms | 11.9 / 264–368 ms |

The receiver stamps delivery on its own clock, the same host clock as the commit stamp. The PHP reference's tail (hundreds of ms) appeared in both runs; it was not investigated.

### End to end through MCP discovery (`bin/e2e.sh`, extended)

The same setup now **discovers** each committed alert by its originating request id through MCP `activity-list`, then fetches the attempts it returned through MCP `activity-show` on both runtimes.

**Observers:** per alert, two independent observer threads, one per runtime, start before the PHP command and never wait on it or on each other. Each:
- tails the commit marker;
- polls its runtime's `activity-list {request_id: <origin>}` as the serving host 127.0.10.5, every 2 ms;
- records its first poll after the marker, its first observed attempt and its first observed `succeeded`.

These include each observer's own call latency, so they are **first-observed** times, not exact visibility.

**Show:** each runtime's `activity-show` (as 127.0.10.2) uses the attempt ids that runtime's list returned, and is timed on its own.

**Checked (0 failed checks):**
- **Rollback:** the two rolled-back origins are distinct UUIDs (the harness now prints them). Neither leaves a commit mark, producer call, delivery or Activity row, and both runtimes' `activity-list` discovers no attempt for them.
- **Every alert:**
  - delivered exactly once with a valid signature;
  - both observers recorded all three timestamps (a missing one fails the run);
  - both discovered the same attempt ids;
  - each show returned exactly the id it was given, the same row on both runtimes, with the origin request id and the webhook receipt `done`;
  - each show answered under its own fresh inner request id.
- **SQL, afterwards and only to corroborate:** the discovered ids are the alert's durable rows, and every show wrote its audit row.
- **Stability:** rediscovered through PHP's list after the run, the attempt ids are unchanged. One attempt per alert.

| 20 alerts per path, 1 run (medians; max in brackets) | native: socket → laravel-rust worker | PHP reference: job → `horizon:work` |
| --- | --- | --- |
| commit → signed delivery | 1.2 ms (5.8) | 9.0 ms (33.3) |
| first poll after the commit marker: PHP / Rust observer | 0.75 / 0.85 ms | 1.15 / 1.2 ms |
| commit → first observed attempt: PHP / Rust observer | 19.8 / 2.6 ms | 23.5 / 9.7 ms |
| commit → first observed `succeeded`: PHP / Rust observer | 19.8 / 4.2 ms | 23.8 / 11.6 ms |
| `activity-show` of a discovered attempt: PHP / Rust | 15.0 / 0.95 ms | 17.7 / 1.0 ms |

The PHP observer's first-observed times are dominated by its own `tools/call` cost (15–20 ms per call), so the Rust observer gives the finer view of when each pipeline's row becomes visible.

### Retry discovery (`bin/retry.sh`)

**PHP's actual semantics are the reference:**
- `SendOperationOverdueAlert` has `tries = 1` and no backoff;
- `OperationOverdueAlerts::send()` never throws;
- a rejected webhook becomes `ReleaseAlertStep::failed('rejected', status)`, recorded on the Activity row (`failed`, `operation.alert_webhook_failed`), while **the job completes**.

So a delivery failure is **not retried**, and the existing PHP test asserts the alert is not repeated. The probe proves that behaviour on both workers instead of inventing a retry.

**Setup:**
- **Controls:** the receiver (`webhook.py --fail-operation 7001`) answers 503 to the first delivery of each origin carrying operation 7001, and would accept a second one, so any retry would show. `SPIKE_OPERATION_ID` marks the alert.
- **Queue keys confirmed first:** before either worker starts, one known job per path is enqueued. Each is seen once, at its exact key and logical DB (native db 2 `queues:{orbit-alerts}`; PHP db 1 `orbit-gateway:queues:tasks`). The workers then start, and a bounded wait requires both known deliveries before the probe. Every `valkey-cli` reply must be an integer, or the run fails.

**Checked per worker (0 failed checks):**
- **Rejected alert:**
  - both runtimes' MCP `activity-list` discover one terminal attempt by origin;
  - after 8 s, past both 5 s blocking pops, the history is still that **one** attempt on both;
  - `activity-show` gives the same row on both: `failed`, `operation.alert_webhook_failed`, receipt `{"outcome":"failed","reason":"rejected","http_status":503}`;
  - the receiver saw exactly **one** signed delivery, served 503.
- **Next alert:** a new origin, not a retry. One `succeeded` attempt with receipt `done`, one signed delivery served 200.
- **Afterwards:**
  - no failed job on either worker;
  - nothing waiting, reserved or delayed on either queue;
  - the rejected attempt's row has the same shape from both workers.

**Legitimate differences kept visible:** none between the two workers here. The native job mirrors PHP's no-retry contract. A framework-level retry (laravel-rust `tries > 1` with backoff) would be a behaviour change from the Gateway, not parity.

### The unmodified PHP entry point into the native worker (`bin/raise.sh`)

The earlier handoff harness rebuilt the alert payload itself (`spikePayload()`). This slice drives the real `OperationOverdueAlerts::raise()` on a **persisted** Operation (fixture Operation 10), unchanged. It builds the payload and calls `SendOperationOverdueAlert::dispatch(...)->afterCommit()`. No Gateway file is edited.

**The integration seam** (`../gateway-rust-queue/php/SpikeRustAlertQueue.php`, opt-in via `SPIKE_RUST_ALERTS_SOCKET`, installed only in the harness process):
- **Connector swap:** `QueueManager::addConnector()` swaps the `gateway` connection's driver for `spike-rust-alerts`. That connector builds the **real** connection under `spike-gateway-inner` (Horizon's Redis queue) and wraps it.
- **Interception:** only `SendOperationOverdueAlert` is intercepted. It goes through `Illuminate\Queue\Queue::enqueueUsing()`, so Laravel decides after-commit: the job's own `afterCommit` first, which `raise()` sets, then the connection's `after_commit`, which the adapter carries over from the `gateway` config.
- **Handoff:** after commit, the job's own `payload` array goes as one JSON line to the persistent `alert:serve` socket, which dispatches the native job.
- **Everything else** is delegated unchanged.
- **Socket hardening:** writes are continued until complete, the reply is read with a 5 s timeout and a 1 KiB bound, and any failure closes and resets the connection. A missing or non-`ok` reply after a complete write is raised as **ambiguous** and never resent.

**Checked** (one fresh private setup; native path through the adapter, control through the ordinary `gateway` connection and `horizon:work`; 0 failed checks):
- **Delegation:** an unrelated harmless job (`RunScheduledCommand('list')`) through the opted-in connection resolves to `SpikeRustAlertQueue`. It is queued by the real connection as `spike-gateway-inner` and runs to DONE on `horizon:work`. The producer never sees it. After its unique lock is released, the same job through the ordinary connection is queued as `gateway` and also runs to DONE.
- **Rollback, per path:** no commit mark, producer send, delivery, Activity row or queued job. The adapter saw the push **before** the rollback (its origin is a UUID), and neither runtime's MCP list discovers it.
- **Held commit:** a `raise()` held 1 s inside its transaction is delivered only after the commit, and the adapter's send also follows the commit.
- **Each committed `raise()`** (20 per path): exactly one signed delivery. Its Activity, found by origin through MCP `activity-list` on PHP and Rust, names `operation_id` 10 with `raise()`'s own payload. `operation-show 10` returns the same Operation on both runtimes.
- **Reconciliation after the workers drained** (6 s past the blocking pop): all 42 committed origins have exactly one signed delivery each, and there are none for uncommitted origins.

| commit → signed delivery, 20 per path, 2 runs | median | p95 / max |
| --- | --- | --- |
| native: `raise()` → adapter → `alert:serve` → laravel-rust worker | 1.4–1.5 ms | 15–18 ms |
| control: `raise()` → `gateway` connection → `horizon:work` | 8.5–9.2 ms | 19–22 ms |

**Residual gaps** in this seam:
- The adapter replaces the connection **in the process that installs it**. A real rollout would install it in every process that dispatches (PHP-FPM/Octane workers, the scheduler, `horizon:work`), through a service provider, which this spike does not add.
- The intercepted job leaves no Horizon metadata.
- The Rust job's `tries` and `timeout` duplicate the PHP class's, by hand.
- The Activity row is written by Rust, without the Eloquent observers.
- A send that fails after commit surfaces as an exception in the committing process, as Laravel's own after-commit dispatch does when Redis is down. Nothing retries it. The failure slice below measures this.

### Failure at the after-commit handoff (`bin/failure.sh`)

Each scenario runs on its own fresh private setup; normal-path timings stay in `bin/raise.sh`.
- **native:** `alert:serve` is stopped when the adapter's after-commit send runs.
- **php:** the spike Valkey (the PHP queue broker) is stopped when Laravel's after-commit push runs.

The harness command `raise-observed` writes an **independent marker** row (a spike-only table, `spike_commit_markers`) in the same transaction as `raise()`, and reports the outcome as JSON. Before stopping or restarting anything, the probe proves the process belongs to this fixture: `alert:serve` by its command line naming this run's socket, Valkey by `INFO server` reporting that PID on this run's port.

**Observed, both scenarios (0 failed checks each):**
- **Healthy control:** a healthy `raise()` is delivered once, signed, **before** the dependency goes down.
- **Caller-visible error, after the commit:**
  - native: `ErrorException: stream_socket_client(): Unable to connect to unix://…/alerts.sock`;
  - php: `Predis\…\StreamInitException: Connection refused`.

  The command exits non-zero, the transaction is closed, and **the marker is committed**.
- **The alert is lost:** after the dependency restarts and both workers have had time to resume, it **never arrives**:
  - no delivery, no Activity row;
  - nothing queued, no failed job;
  - both runtimes' MCP `activity-list` for its origin answers HTTP 200, `isError: false`, `data: []`.
- **A fresh origin** after the restart is delivered once, signed. Totals: 3 committed transactions, 2 deliveries.

**Decision this supports:** the loss is a property of Laravel's after-commit dispatch itself. It exists on today's PHP path as much as on the native one. A dependency outage at commit time loses the alert with no durable trace beyond the caller's exception. If such loss matters for this alert, a recovery mechanism (a transactional outbox written in the same transaction, relayed afterwards) would be warranted for **both** paths. It is not a cost Rust adoption adds.

### An opt-in transactional outbox for the alert (`bin/outbox.sh`)

`SPIKE_ALERT_OUTBOX=1`, on top of the opt-in adapter and for this alert only:
- **Capture:** the adapter's `push()` inserts the alert's original payload and origin id into the spike-only table `spike_alert_outbox`, **through the same connection, inside the open transaction** that holds the business marker. Nothing is sent at commit.
- **Relay:** a bounded drain (harness `outbox-relay <rows> <seconds>`, `SpikeRustAlertQueue::relay()`) sends pending rows to the producer over the hardened socket. It holds an exclusive `flock` on a fixture-scoped lock file before selecting rows.
- **Limits:** validated at entry, as an integer row count ≥ 1 and finite seconds > 0. The deadline governs the lock wait and starting another row only. Within a row, only the connect (5 s) and the reply read (5 s) are bounded; the write and the row update are not, so no total bound is claimed.
- **Classification:**
  - `ok` → sent;
  - `unsent` (no connection, or an incomplete write) → stays pending; the only retryable outcome;
  - `rejected` (the producer's own framing/parsing refusals, before dispatch) → parked;
  - `ambiguous` (the line was fully written and the reply is missing, incomplete or anything else, including a dispatch error that can follow a write Redis accepted) → parked, never resent automatically.

**Checked on a fresh private setup (0 failed checks):**
- **Controls in the same setup:** the direct adapter send and the ordinary PHP connection each deliver once, signed, with no outbox row.
- **Producer down:**
  - a rollback leaves no outbox row, although the adapter saw the push inside the transaction;
  - a commit **succeeds for the caller**, with the marker and a `pending` row holding `raise()`'s own payload committed together;
  - the row survives a restart of both queue workers;
  - a bounded drain classifies the send `unsent`, and the row stays pending.
- **Recovery:** with the producer back, a drain sends it. The native job delivers **one signed delivery for that same origin**, both runtimes' MCP `activity-list` find one attempt, and it names Operation 10. A **second drain** finds nothing pending and sends nothing.
- **Overlapping drains:** two run concurrently and send the row once in total.
- **Lost acknowledgement:** a stand-in producer that reads the complete line and closes without replying gets the row parked `ambiguous`. The next drain against the real producer does not resend it, so it awaits an operator.
- **Duplicate window:** a relay forced to exit after an `ok` and before marking the row leaves it `pending`. The next drain sends it **again**: two signed deliveries and two MCP-visible attempts for one origin. The outbox gives **at-least-once** delivery, not exactly-once.
- **Entry validation:** `outbox-relay` refuses `0 5`, `10 0`, `10 -1`, `10 nan`, `10 inf` and `abc 5`.
- **Reconciliation:**
  - all 26 receiver requests are counted: 2 controls, 22 outbox origins once, the duplicate-window origin twice;
  - each is checked separately for a valid signature and a 200;
  - none is for an origin outside the controls and the outbox;
  - every row ends `sent` or parked `ambiguous`.

**Timing, with its cadence** (separate from the direct-adapter and PHP references in `bin/raise.sh`): a relay loop of one PHP drain process, then 0.2 s sleep, repeated, gives commit → signed delivery **median 193.8 ms, p95 282.5 ms, max 321.3 ms** over 20 alerts. The median is the mean of the two middle samples; p95 is nearest-rank, the 19th of 20. The cadence, a PHP process boot plus the sleep per drain, dominates this figure.

### An opt-in origin guard on the native job (`bin/idempotency.sh`)

**What laravel-rust 0.1.1 offers** (from its source):
- `PendingDispatch::deduplication_id()` works only on SQS FIFO queues; its doc says other queues ignore it.
- `debounce` is "latest dispatch wins" within a delay, so it delays every alert and doesn't stop a duplicate that arrives after the first has run.
- There is no unique-job or without-overlapping job middleware.
- There **is** per-job middleware around `handle`, which is the boundary used here.

**The guard** (`once_per_origin` in `src/main.rs`, opt-in `SPIKE_ALERT_IDEMPOTENCY=1` in the worker's environment): before `handle`, it claims the alert's **origin request id** in a durable, spike-only `spike_alert_claims` table, with `INSERT … ON CONFLICT(request_id) DO NOTHING`.
- **Winning claim:** the job runs, and then the claim is marked `completed`. That means only that `handle` returned; the delivery evidence stays in the Activity receipt and at the receiver.
- **Any later dispatch:** skipped as a successful attempt, and counted on the claim row as `skipped_after_completed`, or `skipped_unresolved` when the claim was never confirmed.
- **Fault points:** `SPIKE_GUARD_CRASH=after-claim:<origin>` and `after-send:<origin>` abort the worker process, for the probe.

Attempts are recorded durably, as a row written first, because log lines die with an aborted process.

**Per origin, counted separately: dispatches → worker attempts → webhook requests → Activity rows → claim.** 0 failed checks:

| Case | Dispatches | Attempts | Webhooks | Rows | Claim (state:after-completed:unresolved) |
| --- | --- | --- | --- | --- | --- |
| Guard **off**: relay dies after the ack (control) | 2 | 2 | **2** | **2** | — |
| Guard on: the same crash-after-ack window | 2 | 2 | 1 | 1 | completed:1:0 |
| Guard on: two more dispatches of one origin at once | 3 | 3 | 1 | 1 | completed:2:0 |
| Guard on: the 503 contract (receiver rejects; then a resend) | 2 | 2 | 1 (served 503) | 1 (`failed`, receipt 503) | completed:1:0 |
| Guard on: **in-flight**, a second worker sees the origin while the first is mid-send (held at the receiver) | 2 | 2 | 1 | 1 | completed:0:1 |
| Guard on: worker dies **after the claim**, before any effect; resend | 2 | 2 | **0** | **0** | **claimed**:0:1 |
| Guard on: worker dies **after the signed send**, before confirming; resend | 2 | 2 | 1 | 1 (`succeeded`) | **claimed**:0:1 |
| Guard on: an unrelated fresh origin | 1 | 1 | 1 | 1 | completed:0:0 |

**Reading it:**
- The guard suppresses duplicate dispatches, from the relay's crash window, a manual resend or simultaneous dispatches, including one that arrives **while the first is still in flight**.
- An in-flight skip and a dead worker's skip are both `skipped_unresolved` when they happen. Only the claim's final state tells them apart: the in-flight claim becomes `completed`, a dead worker's stays `claimed`.
- An unresolved claim **cannot tell** "died before sending" (a **missed delivery**: no webhook, no row) from "died after sending" (delivered; the guard prevented the duplicate). The receiver and the Activity row can.
- So the guard trades the duplicate window for a missed-delivery window. That is consistent with the job's existing `tries = 1` (both killed jobs end as failed jobs after the 60 s lease), but it is not exactly-once.
- **Receiver requests:** all 8 counted, all signed, seven served 200 and one 503.

### Recovering the unresolved windows with a cooperating receiver (`bin/recovery.sh`)

**The receiver** (`http/cooperating_receiver.py`, for this probe only; the default spike receiver and the PHP sender are unchanged):
- **Signature first:** it validates the HMAC signature **before recording anything** (401 otherwise), then requires the signed body to be a JSON object whose `request_id` is a UUID (a controlled 400 otherwise).
- **Atomic effect:** on its own SQLite connection per request, in one `IMMEDIATE` transaction, it records **one downstream effect per signed origin**.
- **Fingerprint:** the SHA-256 of the **exact body bytes**, not of canonical JSON, so the same alert re-encoded with other key order or whitespace counts as a different body. A repeat with the same fingerprint is acknowledged 200 without a new effect; a repeat with a different fingerprint is answered 409, and its receipt is never reused.

**The replay:** an operator sets the unresolved claims to `replay-requested` and dispatches those origins again from their outbox payloads. The guard lets exactly one dispatch through per request (`replaying` → `completed`); every other dispatch stays skipped.

**Counted separately per origin: receiver HTTP requests, Activity rows, receiver effects** (0 failed checks):

| Origin | Before replay | After the explicit replay |
| --- | --- | --- |
| PHP control (unchanged sender, no guard) | 1 request, 1 row, 1 effect | — |
| Worker died **after the claim** | 0 / 0 / 0, claim `claimed` (missed) | **1 / 1 / 1**, `completed`: the missed delivery is recovered |
| Worker died **after the signed send** | 1 / 1 / 1, claim `claimed` | **2 requests / 2 rows / 1 effect**, `completed`: the second request is `repeat-same-body`, with an identical SHA-256 |

**Also checked:**
- **Durability:** effects survive a receiver restart.
- **Guard:** a further dispatch without a replay request is skipped.
- **Receiver's own checks:**
  - a validly signed repeat with a changed body gets 409 (conflict recorded, effect unchanged);
  - a badly signed request gets 401 and nothing is recorded;
  - two identical signed requests at once for a fresh origin both get 200, with **one** effect and one repeat;
  - five malformed signed bodies (a list, a string, not JSON, a non-UUID origin, no origin) each get a controlled 400, with no effect.
- **Reconciliation:** all 13 receiver requests and 4 effects are accounted for.
- **User-Agents:** the PHP control sends `GuzzleHttp/8`, the native path `Laravel-Rust/0.1.1`.

**What this depends on:** the recovery result rests on the **receiver's cooperation**: atomic recording by signed origin plus the body-identity check. Without it, the replayed after-send alert would be a second effect. The Activity log shows the replay as a second row in either case. Nothing here makes the sender exactly-once.

## HTTP: `GET /api/v1/activities` (`bin/list-probe.sh`)

Next capability: a list, so a client can discover a worker-created Activity before calling `activity-show` (`src/activity_list.rs`).

**PHP contract** (`ListActivitiesRequest`, `ListActivitiesAction`, `ActivitiesController::index`):
- **Parameters:** `limit` (integer 1–200, default 25), `request_id` (UUID), `before_id` (integer ≥ 1), and equality filters `status`, `command`, `caller_node_id`, `target_node_id`.
- **Results:** `id` descending, rows with the current request's own id excluded, each row through `ActivityData`, `meta {limit, count, request_id}`.
- **Order of checks:** peer (403), then node access with `ServingNode::Gateway` (403), then validation (422 `validation.failed`, `"The request data is invalid."`, with the validator's per-field messages).
- **Audit:** path `api/v1/activities` for every filter, so one sample per caller and window.

**Ported:** every parameter (the filters in a second slice, below), with Laravel's rule semantics:
- `FILTER_VALIDATE_INT` (`+5` valid; `05`, `abc` and empty invalid);
- size rules that compare the number, else the string length (null 0, an array its count), always with the numeric message form;
- a UUID check in any case form.

The query is parsed with PHP's `parse_str` rules at any depth (last assignment wins; `[]` appends at one past the largest canonical integer key, with checked arithmetic). It is bounded **while parsing** at the reference runtime's `max_input_vars` 1000 and `max_input_nesting_level` 64. Validation and the audit's `input` read the same tree, so the show route's audit input changed too; its regression probes still pass.

**Tested** (fixed private fixtures: `http/fixtures.sql` plus `http/list-fixtures.sql`, rows 101–140):
- **26 matching HTTP cases**, counted from the harness output. Same status, request-id header and body:
  - The unfiltered first page, first, before any audit row exists. Every later page is bounded by `before_id=141` (the fixture ceiling), so the probe's own audit rows cannot shift a compared or timed page.
  - Paging boundaries `before_id=136/101/1`, `limit` 5/200/`+5`, and the Gateway-node caller.
  - **Discovery:** `request_id=<origin>`, sent with a distinct HTTP request id, returns Activity ids 111 (`succeeded`) and 110 (`running`); `meta.request_id` is the read's own.
  - An upper-case UUID (no match). Own-request-id exclusion, from the filter and from a page.
  - 422s for `limit` 0/201/`abc`/empty/`05`/array, a bad UUID, `before_id` 0, several fields at once (with the exact messages), and a nested `request_id[a][b]` (present, so refused, not treated as absent).
  - The 403s, and 403 before 422.
- **Audit rows of those requests**, compared right after them: 16 per side, identical (14 failures, 2 sampled successes). That includes `input` for sparse appends (`tag[5]=x&tag[]=y` → `{"5":"x","6":"y"}`; `k[05]=a&k[]=b` → `{"05":"a","0":"b"}`).
- **Deliberate divergences**, checked on their own:
  - first slice: an unported filter (`status`) — PHP 200 filtered, Rust 422 naming it. Since removed by the filter slice below.
  - 65-level nesting: PHP silently drops the parameter and answers 200; Rust answers a 422 with `details.query`.

  Their audit outcome differs accordingly: PHP's success was already sampled, so no row; Rust records the failure.

**Warm timings** (200 verified requests per case, fixture-bounded):

| median / p95 | PHP (FrankenPHP + Octane) | laravel-rust |
| --- | --- | --- |
| page of 25 (`before_id=141`) | 4.1–4.8 / 8.2–9.5 ms | 0.63 / 0.77–0.96 ms |
| `request_id` filter (discovery) | 2.9–3.4 / 5.3–7.3 ms | 0.34 / 0.41–0.48 ms |
| 422 invalid limit | 3.3–3.7 / 7.9–8.6 ms | 0.28–0.29 / 0.35 ms |
| 403 no access | 2.7–2.8 / 5.4–6.8 ms | 0.27–0.30 / 0.35–0.40 ms |

**Filter slice:** `status` (`string`, `in:running,succeeded,failed`), `command` (`string`, `min:1`, `max:255`, with string-form messages in characters), and `caller_node_id` / `target_node_id` (`integer`, `min:1`). Each is an AND-ed equality in the action's order. The fixtures cycle `caller_node_id` 1/2/3 and set `target_node_id` 1 on every fourth row; expected ids were computed independently with SQLite on the fixture file.

The probe now has **46 matching cases** (counted from the harness). The 20 new ones:
- each filter alone;
- three filters AND-ed (`[112, 2]`);
- a filtered page and its `before_id` boundary;
- origin `request_id` plus `status=running` (`[110]`);
- a filter with no match;
- 422s for `status` bogus/empty/array, `command` empty/256 characters/array, `caller_node_id` 0/`abc`, `target_node_id` −1, and every field invalid at once, where the message order across fields matches.

The audit rows of the parity requests are identical (26 per side). Only the nesting-bound divergence remains.

| median / p95, filter slice run | PHP | laravel-rust |
| --- | --- | --- |
| page of 25 | 4.7 / 10.1 ms | 0.66 / 1.19 ms |
| `request_id` filter | 3.3 / 7.3 ms | 0.34 / 0.44 ms |
| three filters AND-ed | 3.6 / 10.0 ms | 0.46 / 0.61 ms |
| 422 invalid limit | 3.3 / 7.3 ms | 0.28 / 0.43 ms |
| 403 no access | 2.7 / 5.9 ms | 0.29 / 0.46 ms |

The `activity-show` behaviour for a missing id is unchanged. The list is not exposed through MCP yet.

## MCP: the `activity-list` tool (`bin/mcp-list-probe.sh`)

`/mcp` now serves two tools, `activity-show` and `activity-list`, from their PHP manifest entries.
- **`activity-list`:** GET `/api/v1/activities`, query inputs `limit`, `request_id`, `before_id`, `status`, `command`, `caller_node_id`, `target_node_id`, confirmed in the real manifest. Rust builds the inner query with PHP `http_build_query` semantics: a present `null` is skipped, booleans become `1`/`0`, floats use PHP's string form, arrays and objects nest, RFC 1738 encoding. It runs the shared audited list operation (`activity_list::audited_query`).
- **Bounds:** the query builder is bounded at `max_input_vars` / `max_input_nesting_level` as it recurses, and a bound error goes through the list's own checks and audit (a 422 `details.query` plus a failed audit row).
- **`activity-show`:** still validates `activity` before dispatch, so an invalid show call never reaches the list.

**Tested** (each side on its own copy of the list fixtures, 0 unexpected differences):
- **Catalogue:** both entries byte-identical. Rust's catalogue is 2 tools; the show probe was updated and rerun.
- **Discover, then show:** `activity-list {request_id: <origin>}` returns `[111, 110]` on both sides. Feeding 111 into `activity-show` returns the same row on both, with the origin's request id and `succeeded`.
- **Correlation:** for the first list call of each caller (127.0.10.2, then 127.0.10.1), both sides returned an inner request id, and each equals that side's only new `activity:list` audit row.
- **Matching results:** pages and their `before_id` boundary, three filters AND-ed, `limit` as `"2"` / `true` / `2.0` / `null`, an undeclared argument, an empty-object argument, no match, 422s for `limit` 0 / array / `false`+bad status, a non-UUID or object `request_id`, an array `status`, the 403 (`node_access.required` with details), and the outer HTTP 403 for an unknown peer.
- **Invalid `activity-show {}`:** from 127.0.10.5, a caller with no list sample yet, so a mistaken list success would be its first sampled row. Rust refuses with `validation.failed` and writes **no** `activity:list` row. PHP returns 25 listed rows and writes an `activity:list` row (recorded divergence).
- **Input bounds (recorded divergences):**
  - 1001 elements: Rust answers 422 `details.query` through the list path with a failed audit row; PHP answers 422 because `status` must be a string.
  - 65 nesting levels: Rust answers 422; PHP silently drops `status` and serves an **unfiltered** page.

| verified `tools/call`, median / p95 (100 calls) | PHP (FrankenPHP + Octane) | laravel-rust |
| --- | --- | --- |
| list by origin `request_id` | 16.2 / 30.9 ms | 0.38 / 0.46 ms |
| list page of 25 | 17.0 / 30.0 ms | 0.67 / 0.76 ms |
| show the found attempt | 14.9 / 31.3 ms | 0.27 / 0.34 ms |
| list 422 | 16.7 / 27.4 ms | 0.28 / 0.35 ms |

## HTTP: `GET /api/v1/operations/{operation}` (`bin/operation-probe.sh`)

A read that complements alert investigation: the overdue alert's payload carries `operation_id`, and the manifest's `operation-show` (GET `/api/v1/operations/{operation}`, path input `operation`, query input `after_sequence`) reads that Operation. Rust port: `src/operation_show.rs`.

**PHP contract, in order:**
1. `whereNumber('operation')`: a non-numeric id matches no route. It is a 404 with `details: []` before any route middleware: no peer check, no audit row.
2. **Peer check:** 403 for an unknown or inactive peer.
3. **Binding:** `resolveRouteBinding()` with `publiclyVisible()`, so private Conn kinds answer 404, plus `caller_node_name` via a subselect on `input->caller_node_id`.
4. **Access:** `ServingNode::OperationOwning`, i.e. the Operation's Node whatever its status, else the single active Gateway. Then `NodeAccessAuthorizer::allows()`:
   - control plane: the active Gateway node, or the remembered serving host;
   - Gateway authority: an edge to `activeGatewayId()`, the first active Node with an active gateway role, by id;
   - otherwise an edge to the serving node itself.

   Rust's activity routes now share this general rule (`allows_serving`), and their regression probes pass.
5. **Validation:** `ShowOperationRequest` validates `after_sequence` (`integer`, `min:0`), which is then unused.
6. **Response:** `OperationData::summary()`:
   - `input` keeps only scalars and strings of ≤ 512 **bytes**;
   - `result` with PHP's array encoding;
   - `steps` from `state.native_progress.steps`, skipping malformed rows;
   - the current step's times from the **last** `active` entry, in insertion order;
   - `error` with `stderr_recorded` (absent for `operation.timed_out`), `overdue_since`, `hold_wait_reason`, `ready_at`;
   - `poll_after_seconds`.
7. **Audit:** the read audit with the bound Operation as subject (`App\Models\Operation`, id, `node_id` as target).

**Tested** on synthetic fixtures (`http/operation-fixtures.sql`: node 6 a non-Gateway owner, node 7 with an edge to node 6 only, Operations with no node, an inactive owner and a private kind). **26 of 26 cases match:**
- **Node-6 Operation:** allowed for a Gateway-edge caller, the node-6-edge caller and the Gateway node; denied for a caller without edges and for **node 6 itself** (no edge to itself), with serving node 6.
- **Gateway-fallback Operation:** allowed for a Gateway-edge caller and the serving host; denied for the node-6-edge caller and a caller without edges, with serving node 1.
- **Inactive-owner (node 4) Operation:** denied for the node-6-edge caller with serving node 4; allowed for a Gateway-edge caller.
- **Summary details:**
  - the input boundary: `ascii_512` and `multibyte_512` (`é` × 256) kept; their 513-byte versions, a nested object and a list dropped; null, bool and float kept;
  - `result` `{}` → `[]` and `{"0","1"}` → a list;
  - one malformed step skipped;
  - the last-inserted `active` entry wins;
  - poll 15 (long running), 2 (queued / waiting), `null` (terminal);
  - a hold reason; `caller_node_id` as a string (null) and of no Node (id kept, name null);
  - the failure shapes, and leading zeros (`010`).
- **Errors:** 404 for a private kind, a missing id, and a missing id before access; 403 for an unknown peer; the non-numeric 404 (no peer check); `after_sequence` 0 accepted, −1 / `x` / empty refused, and 403 before 422.
- **Audit rows:** identical, 24 per side. 20 carry the Operation as subject (those where binding ran), and the non-numeric request wrote none on either side.

| median / p95, 200 verified requests | PHP (FrankenPHP + Octane) | laravel-rust |
| --- | --- | --- |
| 200 node-6 Operation (boundary input) | 4.0 / 8.9 ms | 0.36 / 0.60 ms |
| 200 Gateway-fallback Operation | 5.0 / 11.0 ms | 0.35 / 0.63 ms |
| 403 caller without edges | 4.4 / 7.9 ms | 0.38 / 0.69 ms |
| 404 missing | 3.1 / 6.4 ms | 0.26 / 0.32 ms |

## MCP: the `operation-show` tool (`bin/mcp-operation-probe.sh`)

`/mcp` now serves three tools. `operation-show` reuses the audited HTTP read (`operation_show::audited`).
- **Path argument:** validated before dispatch, as for `activity-show`. PHP's dispatcher would empty the path segment and serve `operation:list`; a non-numeric id still reaches the route constraint's 404 (`details: []`).
- **`after_sequence`:** built with the same bounded `http_build_query` semantics.

**Tested** on linked synthetic fixtures (`http/mcp-operation-fixtures.sql`: overdue-alert Activity 20 names `operation_id` 10, node 6's Operation). **0 unexpected differences:**
- **Catalogue:** the `operation-show` entry is identical; Rust serves exactly the three ported tools, and the show probe now expects 3.
- **Alert → Operation chain:**
  - `activity-show 20`, as a Gateway-edge caller, gives `properties.operation_id = 10` on both sides;
  - `operation-show 10` as the **owner-edge caller** (node 7) returns the same Operation on both, matching the alert's kind and target;
  - a **caller without edges** is denied on both, with serving node 6;
  - on the Gateway-fallback Operation, the owner-edge caller is denied and the serving host allowed.
- **Per-call correlation:** for each first call (alert read, owner read, serving-host read), both sides returned a fresh inner request id, equal to that side's only new audit row. Operation reads carry subject `App\Models\Operation`, its id, and target node 6, or null for the fallback.
- **Arguments and errors:** `operation` as a string; `after_sequence` 0 and `null` (skipped); 422 for −1; 404 for missing, a private kind, and non-numeric with `details: []`; the outer 403 for an unknown peer.
- **Deliberate divergence:** without an `operation`, Rust refuses before dispatch with no `operation:list` or `operation:show` audit row; PHP returns the Operation **list**.

| verified `tools/call`, median / p95 (100 calls) | PHP (FrankenPHP + Octane) | laravel-rust |
| --- | --- | --- |
| `operation-show` 200, owner-edge caller | 22.1 / 47.3 ms | 0.45 / 1.38 ms |
| `operation-show` 403 | 30.2 / 59.8 ms | 0.37 / 0.53 ms |
| `operation-show` 404 | 21.3 / 47.2 ms | 0.46 / 3.51 ms |
| `activity-show` of the alert | 29.7 / 59.2 ms | 0.43 / 1.27 ms |

## firewall.allow end to end: Rust Gateway → JetStream → the real executor → ufw (native Swamp proofs, `swamp/`)

`POST /api/v1/nodes/{node}/firewall-rules/allow` and the MCP tool `firewall-allow` are ported into this app
(`src/firewall.rs`). They share one handler, `firewall::admitted`. The engine is `src/engine.rs`; `engine:consume` handles
the `ENGINE` events and the `RECEIPTS`, and runs the reconciler. PHP stays the reference and is not changed.

Firewall allow, deny and remove share CIDR source validation. A prefix is `0` or an unsigned decimal number without leading zeros.
The maximum is 32 for IPv4 and 128 for IPv6. An invalid prefix returns `422 validation.failed` on `source`.

**Durable start (approved chart revision 2, `docs/cli/firewall/allow.mmd`, branch "proposed: durable start").**
- **One transaction:** admission commits the Operation, its bound run (`swamp_run_id = engine-<id>`, `state.engine`) and the
  step `ensure-0` together (`engine::record_start`).
- **Start event before the 202:** after the commit, the `orbit.engine.start` event (`Nats-Msg-Id: start-<id>`) is published
  and acknowledged before the 202. A lost or unacknowledged publish still answers 202, because the committed run is the
  intent. The run's first transition sets it `running`.
- **Recovery:** every `SPIKE_RECONCILE_MS` (2 s), `engine:consume` reads the open engine runs. Any that has stalled for more
  than `SPIKE_STALL_MS` (3 s) gets the event that moves it on (`engine::reconcile_runs`):
  - a queued run gets `start-<id>` again;
  - a sent step past its resend time gets `nudge-<id>-sent-<sends>`;
  - a pending step, a recorded result or an ended run gets a deadline nudge.
- **Replays and concurrency:** message ids make concurrent reconcilers store one event within JetStream's 120 s duplicate
  window. Every transaction first writes the Operation's row (`claim`, SQLite's single writer), and a step moves to `sent`
  only by compare-and-set on the status and send count it read. So a later replay or a second consumer changes nothing.
- **Fault points:** `SPIKE_FAULT` aborts the process at `crash-after-admission-commit`, `crash-after-start-publish`,
  `crash-after-send-commit` or `crash-after-receipt-commit`, or simulates `start-publish-lost` or `start-ack-lost`.

**Shared types.** `orbit-executor-core` is the one crate for the boundary types, and both sides import it:
- `order::Payload<I>` plus `Payload::sign` make the existing `base64.base64` Ed25519 wire, under the 4 KB bound.
- `ufw::RuleInput` has moved out of the firewall crate, which re-exports it.
- `receipt::{Receipt, Line}` is built on the executor's `Reply`/`Outcome`.

The executor's `run_line`/`verify`, its socket, its signed-read reply and its bus all produce `Line`. The bus publishes
`Receipt`, and the Gateway decodes the same `Receipt`. `receipt::tests` pins every line shape to its pre-typing wire
fields: sleep's `done` with its `receipt`, `first` absent or `null` or a stored result, and an unverified refusal's own
`operation`/`action`/`target`. `server::tests` signs Gateway-shaped orders and runs them through the executor's real
`verify` → `run_line` → `Receipt` round trip.

**Isolation.** Each proof run sits in its own fixture, with private network, mount and PID namespaces (`swamp/fixture/fx`):
- **Harness side:** nats-server v2.15.2 is the Gateway's pinned release, checked against `GatewayBus::Sha256`, on
  10.231.0.1. The Gateway runs as `agent`.
- **Target:** its own network and mount namespaces behind one veth. Its root is an overlay of `/` on a tmpfs, with ufw and
  iptables-nft from the Ubuntu debs, and `orbit-agent execute serve` chrooted (`swamp/fixture/target.sh`).
- **Test data:** a test key from `openssl`, a run-local SQLite migrated by the Gateway, and private fixtures.
- **Host:** the run proves the host's `/etc/ufw`, `/usr/sbin/ufw` and `/usr/sbin/iptables` are unchanged and that no
  process is left over.

**Proof.** The Bash runner (`bin/firewall-e2e.sh` with `bin/firewall-netns.sh`) is retired; git history keeps it. Its last green
run had 91 checks, at 8d12a786d3, with evidence in `/tmp/spike/firewall.EUFstw`. The 21 named cases are now native Swamp
workflows (`swamp/README.md`). The checks that stay outside them are listed in `swamp/evidence/coverage.md`. The table below
records what the Bash runner observed.

| Case | Observed |
| --- | --- |
| success (HTTP) | 202 queued → one order `2:ensure-0`, receipt `applied` with 1 change and the same message id as the nonce → `operation:show` `succeeded {backend: active}`, step `ensure-0` succeeded, rule `active`; `8443/tcp ALLOW IN 10.231.0.1 # orbit web` in ufw; the port goes from dropped (`000`) to `200` |
| same-key retry (HTTP and MCP, `k-success`) | the same Operation (now `succeeded`), no new Operation, rule, step or order; the same key with another input: 409 `operation.idempotency_conflict`. The fingerprint equals PHP's `OperationRequestFingerprint` (unit test against tinker values) |
| fresh-key repeat (MCP, `k-repeat`) | a new Operation, the same rule row, one order, receipt `applied` with 0 changes → `skipped: firewall.rule_exists`; ufw byte-identical |
| protected skip (22 over HTTP, 2222 over MCP) | 202 `succeeded`, `skipped: firewall.rule_exists`, sequence 2, lock released; no rule, step or order; a same-key retry replays it |
| rejected admission | 422 validation (PHP's messages), 422 malformed key, 422 `firewall.platform_unsupported`, 403 `node_access.required`, 409 `firewall.rule_conflict`, 409 `firewall.rule_overlap`, 409 `operation.target_busy`, MCP error result; nothing recorded or sent |
| executor offline, then restored | order 1 is not taken; the JetStream-scheduled deadline (seen by a read-only ordered consumer, which a Core NATS tap does not see) resends at about 10 s with a new nonce; once restored, order 1 is refused `expired`, the deadline's order is `applied`, the Operation succeeds, and ufw holds the rule |
| failure receipt (ufw inactive) | receipt `failed firewall.backend_inactive` → Operation `failed`, `failed_step: ensure-0`, rule `failed` with the same code; firewall unchanged |

| D1 lost start event | 202 `queued` with run and step committed; nothing stored. Two one-shot reconcilers read it at a rendezvous and both republish `start-<id>`; JetStream stores 1; both engines take it; one compare-and-set wins: one order at sends 1, succeeded, rule in ufw |
| D2 lost acknowledgment | 202; the stored event runs it (1 stored start, 1 order); a replay with the same id is not stored; one with a new id is stored and changes nothing (sequence stays 4) |
| D3 crash after the admission commit | no answer, Gateway dead, run committed `queued`; after a restart the reconciler starts it: succeeded, 1 order; the caller's same-key retry replays the same Operation |
| D4 crash after the start event, before the 202 | no answer; the run goes on (1 stored start, 1 order); the retry replays it |
| D5 engine crash after the step was marked sent | step `sent`, nothing published; after a restart the reconciler's nudge resends after the resend time: succeeded, 1 order at sends 2 |
| D6 engine crash after recording the receipt, before its ack | step done, run open; after a restart the reconciler ends it; the unacknowledged receipt returns after `ack_wait` (30 s) and counts as `late` only |
| D7 duplicate receipt with a new message id | `late` + 1; Operation, sequence, result and rule unchanged |

**Common path, like for like** (measured at the time with the retired runner's timing mode; `bin/firewall-bench.sh` now does this on the native fixture). It ran 30 fresh-key repeats with zero changes, on one Node.
"Before" is `ed8721b537`, which started the run in a task after the commit; "after" is this durable start. The figures
are client wall time; terminal time is polled every 10 ms plus curl and jq.

| | before | after |
| --- | --- | --- |
| Operation sequence changes (measured) | 7 | 4 |
| Gateway write transactions per run (from the code) | 7 (admission, running, bind+step, send, receipt, end, projection) | 5 (admission with run and step, send with running, receipt, end, projection) |
| bus messages per run (measured on the tap) | start, schedule, order, receipt, plus the deadline appended by JetStream | the same |
| 202 latency, median / p95 | 0.97 / 3.86 ms | 1.05 / 1.64 ms |
| request to terminal, median / p95 | 85 / 110 ms | 52 / 80 ms |

No like-for-like PHP run exists. The PHP engine needs its nkey and auth-callout bus, which this harness does not run.

**Timings.** From order to first receipt, measured on the tap:
- 62 ms (repeat) and 39 ms (failure).
- 3.0 s for the run's first order, while the executor waits for its consumer: `CONSUMER_WAIT` is 5 s and the Gateway
  creates the consumer with the first order.
- 10.7 s for the offline case.

**Limits.**
- **Bus security:** no nkey user or auth callout; there is a plain `SPIKE_NATS_URL`.
- **Writes:** each transaction claims the Operation's row first. That holds across processes on SQLite only; Postgres would
  need `SELECT … FOR UPDATE`.
- **No idempotency on start:** a start event is never deduplicated past 120 s. The compare-and-set makes the late copy
  harmless.
- **Standalone fixture:** an unrouted kind fails `spike.swamp_fallback_unavailable`. The later [shared Gateway rehearsal](swamp/legacy-routing/README.md) runs the existing Swamp workflow for an executor-ineligible firewall target.
- **Protected entries:** only 22, the public SSH port and the VPN port; managed and role rules are not included.
- **Idempotency gaps:** no key aliases, and no top-level JSON inspector.
- **Engine scope:** only this kind's single step. There are no failure, optional, wait, receipt-bound or cancel paths.
- **Reconciler:** it runs in every `engine:consume` and has no leader election. Concurrent passes rely on message ids and
  the compare-and-set.
- **Receipt fan-out:** two `engine:consume` processes on one push consumer each get every message. The step then records a
  second `late`; PHP runs one consumer.
- **Fingerprint keys:** they are sorted bytewise, whereas PHP's `ksort` compares numeric keys as numbers.
- **IPv6:** the target uses only the IPv4 veth.

## Run

```bash
. ~/.cargo/env && cargo build --release --locked   # from this folder
bin/handoff.sh                                      # broker 16393
bin/durability.sh                                   # broker 16394, about 2 minutes
bin/bench.sh 500 3                                  # broker 16395
bin/socket.sh 500 3                                 # persistent producer + edge cases, broker 16396
bin/http-probe.sh 200 4                             # activity:show parity, PHP vs Rust on 127.0.0.1:18410/18411
bin/http-audit-probe.sh 200 4                       # the same with the read audit, burst, restart and expiry (~90 s)
bin/mcp-reference.sh                                # record PHP's /mcp reference for activity-show
bin/mcp-probe.sh 100                                # MCP activity-show, PHP vs Rust
bin/e2e.sh 20                                       # end to end: PHP commit → both pipelines → MCP reads (~1 min)
bin/list-probe.sh 200                               # activity:list parity, divergences, audit and timings
bin/mcp-list-probe.sh 100                           # MCP activity-list and the discover-then-show chain
bin/retry.sh                                        # rejected delivery per worker, followed through MCP (~1 min)
bin/operation-probe.sh 200                          # operation:show parity, audit and timings
bin/mcp-operation-probe.sh 100                      # MCP operation-show and the alert → Operation chain
bin/raise.sh 20                                     # unmodified raise() → adapter → native worker, vs control
bin/failure.sh                                      # producer / broker down at the after-commit handoff (both)
bin/outbox.sh                                       # opt-in transactional outbox: capture, relay, ack loss, duplicate window
bin/idempotency.sh                                  # opt-in origin guard: duplicates, in-flight, crash windows (~2 min)
bin/recovery.sh                                     # explicit replay of unresolved claims to a cooperating receiver (~2 min)
bin/warm.sh                                         # warm edit loop (restores src/main.rs)
swamp/fixture/stage-artifacts.sh                    # stage the firewall fixture's artifacts (see swamp/README.md, "A fresh fixture")
bin/firewall-bench.sh 20 [GATEWAY_BIN]              # firewall.allow timing on one fixture; GATEWAY_BIN compares another build (sudo)
# The firewall.allow proofs are native Swamp workflows; see swamp/README.md.
```
