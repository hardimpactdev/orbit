# Spike: one Gateway queued job in Rust

A feasibility experiment, not a plan of record. It moves one small queued job, `App\Jobs\Operations\SendOperationOverdueAlert`, out of PHP and keeps the rest of the Gateway in Laravel. It ran in the standalone development instance `gateway-rust-spike` (4225, Beast) against local Valkey and a throwaway SQLite store. It touches no production system and changes no Gateway file.

There are two implementations, reported separately:

1. **Plain Rust interop** (this folder, `src/`): a Rust worker that speaks Laravel's own Redis queue protocol and payload format.
2. **laravel-rust 0.1.1 native queue** (see [laravel-rust](#2-laravel-rust-011-native-queue)): the same job through that framework's registered job and worker, on a dedicated queue.

## Why this job

`SendOperationOverdueAlert` (tasks queue, `tries=1`, `timeout=30`) carries a plain array, is dispatched `afterCommit`, and does two things: it writes one Activity row (`running`, then `succeeded` or `failed`) and sends one HMAC-signed webhook POST (`HttpReleaseAlertWebhook`). It exercises the queue, the shared SQLite store and outbound HTTP without touching Swamp, Nodes or secrets in argv.

## 1. Plain Rust interop

### Shape

- PHP dispatches unchanged through `OperationOverdueAlerts::raise()` semantics. The only change is the queue name (`rust-tasks`), so Horizon and Rust never compete for one list. `php/harness.php` copies `raise()`'s payload and adds `->onQueue('rust-tasks')`.
- `src/queue.rs` re-implements `RedisQueue::pop()`, `migrateExpiredJobs`, `deleteReserved` and the Lua scripts byte-for-byte: the same keys (`orbit-gateway:queues:<q>`, `:reserved`, `:delayed`, `:notify`), the same `retry_after` scoring and BLPOP on `:notify`.
- `src/php.rs` reads `data.command`, PHP's `serialize()` of the job object, and writes `json_encode()` with PHP's default flags. The Activity `properties` bytes then match what Eloquent writes.
- `src/job.rs` ports `OperationOverdueAlerts::send()` and `HttpReleaseAlertWebhook::send()`. `src/main.rs` ports the Worker rules the Gateway relies on: max attempts before running, the payload timeout, delete-then-log to `failed_jobs`, and drain on SIGTERM. A Redis error never ends a worker; it reconnects.

### Tested behaviour (bin/durability.sh, bin/bench.sh)

Both scripts start their own Valkey on a separate loopback port, data directory and PID (16390 and 16391; `appendonly yes`, `appendfsync everysec`, `save ''`, `noeviction`, as in production). They verify that the port answers as their own child PID, and that PHP (`GatewayQueueRedis::configure()`) and Rust both resolve to that port. Each run uses its own SQLite file and assertions, and exits non-zero on any failure. The system Valkey on 6379 was never stopped or reconfigured.

`bin/durability.sh`: 25 assertions, 0 failed.

| Scenario | Result |
| --- | --- |
| PHP transaction rolls back | nothing enqueued (`after_commit`) |
| Rust worker SIGKILLed mid-webhook | job stays reserved, Activity left `running`. After `retry_after`, a fresh worker migrates it back, sees `attempts 2 > maxTries 1` and writes `MaxAttemptsExceededException` to `failed_jobs` without a second webhook (1 delivery). |
| PHP `php artisan queue:retry all` on that Rust-written failed job | PHP re-queues it with `attempts 0`, and Rust completes it (1 delivery) |
| SIGTERM mid-job | the job in hand finishes and is acked; the next one stays waiting; exit 0 |
| Valkey SIGKILL with 5 waiting jobs, restart from AOF | all 5 survive |
| Valkey stopped under a worker blocked in BLPOP, PHP dispatch meanwhile, restart | worker logs, reconnects and resumes; 8/8 jobs done, 8 deliveries, no duplicate `request_id`, all signatures valid. PHP's dispatch while the broker is down throws `Connection refused` **after its transaction committed**, so that alert is lost. This is existing Laravel `after_commit` behaviour, not a Rust effect. |

`bin/bench.sh` differential: one PHP-dispatched payload is worked once by PHP (`horizon:work`) and once by Rust. Two successful deliveries, identical Activity `properties` bytes, identical status, `error_code`, `log_name`, `description`, `command` and `request_id`, identical webhook body SHA-256, valid signatures. Genuine differences kept: User-Agent `GuzzleHttp/8` vs none, and timestamps (seconds apart, as run sequentially).

### Measurements

4 vCPU, 12 GB, PHP 8.5.13 ZTS, rustc 1.100.1. Single runs unless stated; treat as order-of-magnitude.

**Same workload**: 500 jobs dispatched by PHP before the workers start, 3 workers each side, the same local webhook receiver.

| | PHP: 3 × `horizon:work` | Rust: 1 process, 3 loops |
| --- | --- | --- |
| First to last successful webhook | 5,940 ms (run 1), 987 ms (run 2) | 616 ms (run 1), 175 ms (run 2) |
| Start to exit | 14.8 s, 9.4 s | 0.66 s, 0.21 s |
| CPU user+sys | 3.3 s, 2.2 s | 0.24 s, 0.18 s |
| Tree PSS, steady median (run 2) | 171 MB (5 procs, ~57 MB per worker) | 9.3 MB |
| Tree PSS, peak incl. startup | 172 MB | 9.7 MB |

Start to exit includes PHP worker boot and its drain: `--stop-when-empty` with the connection's `block_for=5`, so each PHP worker waits 5 s on the empty queue before exiting. Rust ran with `SPIKE_BLOCK_FOR=0`. First-to-last webhook is the processing comparison. It varies between runs by about 6× for PHP and about 3.5× for Rust (cold page cache, worker boot overlap, the Python receiver), so only the order of magnitude is meaningful.

**Optional idle topology** (separate question): the full Horizon tree (master, 5 supervisors, 11 workers across 6 queues) holds **859 MB PSS** (1.23 GB RSS) 8 s after start, with no work. One Rust process with 3 loops holds **7.8 MB PSS**. This compares a whole runtime topology with one job's worker; it is not a like-for-like cost of moving one job.

**Builds** (Rust, this crate: 144 crates, 6.2 MB stripped binary)

| | Time |
| --- | --- |
| Toolchain: rustup minimal + clippy/rustfmt | 13 s, 336 MB in `~/.rustup` + `~/.cargo` |
| gcc as linker (not in the image) | 37 s apt |
| Cold release, empty `CARGO_HOME` (downloads 144 crates) + empty target | 64 s |
| Cold release, cached registry, `--offline`, empty target | 76 s (noise: slower than with downloads) |
| Cold dev build, cached registry, empty target | 25 s |
| Target dir size | 307 MB release, 624 MB dev |
| Warm, after a one-line edit: `check` / `clippy` / dev `build` / release `build` / `test` | 0.19 / 0.21 / 0.63 / 3.4 / 0.72 s (3 tests pass) |

PHP has no build. The equivalent reference is the existing test, `vendor/bin/pest tests/Feature/Domain/Operations/OperationOverdueReportingTest.php`: 9 passed, 89 assertions, 1.7 s.

### What it cannot do yet (found by building it)

- **Eloquent observers are bypassed.** `Activity` has `ActivityPropertiesObserver` (redaction through `CommandActivityInputSanitizer`) and `ActivityBroadcastObserver` (record notices). A raw INSERT skips both. This payload carries no secrets, so the bytes match, but any real move needs one owner for redaction and broadcast. Porting them would split one security rule across two languages.
- **Duplicated config.** The webhook URL and secret come from env here; in production they live in `gateway.env` → Laravel's config cache. Rust would need the same source.
- **Horizon metadata.** Horizon's `pending_jobs`, `recent_jobs` and per-job hashes are written at PHP dispatch and never completed by Rust. The dashboard shows these jobs as pending until trimmed. No queue behaviour depends on them.
- **Timeout semantics differ.** Laravel's alarm kills the PHP worker process, and with `tries=1` the reservation fails on the next attempt. Rust cancels the future and fails the job at once.
- **Format coupling.** Rust depends on PHP `serialize()` of the job class (property names, `afterCommit`, enum and object encodings) and on `json_encode` flags. A class rename or constructor change breaks the Rust reader. The queue doc already requires one-release compatibility for queued payloads.
- **Two tool chains.** Adds Rust, a C linker, about 0.3–0.6 GB per target dir, and minute-scale cold builds to every CI and release container. The repo already carries a Rust workspace (`apps/agent`); this spike stays out of its lockfile.

### Run

```bash
. ~/.cargo/env && cargo build --release        # from this folder
bin/durability.sh                               # needs valkey-server on PATH; own broker on 16390
bin/bench.sh 500 3                              # own broker on 16391
bin/warm-rust.sh                                # warm edit loop timings (restores src/job.rs)
```

`bin/env.sh` holds the spike environment (`ORBIT_HOME=/tmp/spike/home`, queue connection `gateway-queue`). PHP's `queue:work` refused to start here because the Documents extension's `CommandStarting` hook needs `/run/orbit/project-documents`. Horizon runs `horizon:work`, which that hook does not match, so the spike uses `horizon:work` as the PHP baseline, as production does.
