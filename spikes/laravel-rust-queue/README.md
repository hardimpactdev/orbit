# Spike: the overdue alert on laravel-rust 0.1.1's native queue

Implementation 2 of the Gateway Rust spike. Implementation 1 (plain Rust that speaks PHP Laravel's queue protocol) is in [../gateway-rust-queue](../gateway-rust-queue/README.md). This folder runs the same job, `SendOperationOverdueAlert`, as a registered [laravel-rust](https://crates.io/crates/laravel-rust) 0.1.1 job on its own Redis queue `orbit-alerts`, worked by the framework's `queue:work`. It ran in the development instance `gateway-rust-spike` only and changes no Gateway file.

## Shape

- `src/main.rs`: a `#[derive(Queueable)]` struct with `#[job(name = "orbit.operation_overdue_alert", queue = "orbit-alerts", tries = 1, timeout = 30.seconds())]`. Its `handle` writes the Activity row (`running` → `succeeded`/`failed`, with PHP-compatible JSON from `src/php_json.rs`) to the Gateway SQLite through `laravel::db`, and sends the HMAC-signed webhook through `laravel::http::client`. Failed jobs go to the framework's `DatabaseFailedJobs` store, in the table `rust_failed_jobs` of a spike-owned SQLite file.
- **Handoff**: PHP knows no Redis key or payload of the framework. Inside the Gateway transaction, `DB::afterCommit` runs `orbit-gateway-laravel-rust-queue alert:dispatch` with the alert JSON on stdin (`../gateway-rust-queue/php/harness.php native-dispatch`). That console command calls `laravel::queue::dispatch(...)`.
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

## Run

```bash
. ~/.cargo/env && cargo build --release --locked   # from this folder
bin/handoff.sh                                      # broker 16393
bin/durability.sh                                   # broker 16394, about 2 minutes
bin/bench.sh 500 3                                  # broker 16395
bin/warm.sh                                         # warm edit loop (restores src/main.rs)
```
