# Process Restart R2 on Beast 4225

The isolated Conn branch `t3/1b44a4b0` starts at `552e0deed9ab11a2e8cfc378f72ad5bc0e6dab01` on Beast `gateway-rust-spike` instance 4225. The parent approved [Restart R2](../../process-control/restart-r2.mmd) at `8fe333d415345ce061f24a4b76dbd7d0d1609a81`, chart blob `1115cb420c0e14d10c3f6dfc72cc2c384286f992` and [audit brief](../../process-control/restart-r2-review.md) blob `39e0c38431d04677c67e86d29976878b016b560c`. The branch imported the Start and Stop bridge and PHP type fix as `704e3904de` and `1f6fb1bf53`, from `093accd6eedc07bcfdb96ca63c2159851449d9c9` and `277d766d19c37c4e5ff51cd1bb1f6bdce34c636f`. Start and Stop native credit remains at its original source and binary pins. [Process handoff](../../process-review.md)

The Rust candidate is `fc0acb75c6b833261df2324a3bb8eb6e240a01a9`. The PHP front door keeps active peer authentication, serving Node access and idempotency before selection. It selects the private handler for a Node-owned ordinary app-dev systemd unit with `on_demand=false` and qualified read and restart inputs. Swamp services and worker hosts, Horizon and release layout, Vite, Docker, container or guest units, and attached service targets and proxy routes take the stock path. Rust rechecks the captured placement and attachments in the admission transaction before binding the Process and graph. A private connection failure returns 503. The same public key replays the committed Operation if the response was lost.

Once bound, the PHP durable subscriber follows the recorded Rust owner on starts, receipts and deadlines. The queued native starter skips it. The reconciler sees its engine run identity before native history lookup, and global expiry skips receipt-bound Operations. Cancel records `cancel_requested_at` and nudges the engine. A published unresolved step remains fenced, resends retain the same step identity, and cancel stops a dependent step that has yet to publish. The worker persists the read output, supplies its InvocationID to every restart resend, and accepts only a matching, nonempty replacement InvocationID distinct from that pin. The shared PHP projection retains the existing failed-phase and error mapping and releases the fence after settlement.

The independent common Route branch at `339b3e0af2` overlaps `apps/gateway/config/orbit.php`, `src/engine.rs` and `src/main.rs`. Integrating the two branches must carry both opt-in settings, their owner predicates, worker dispatch and the matching private listeners. The Restart proof stages its own Gateway release and uses the existing executor artifact. [Route handoff](../../route-create-review.md)

## Native stock baseline

Native workflow `process-restart` (`62ef7c91-d79e-49ce-bbf3-75a23ea58d91`) runs the one approved `control-restart-unit` comparison in a dedicated Swamp repository on `nested-gateway` at `/home/orbit/pr-r2-1b44/repo`. Each leg has its own SQLite, ordinary HTTPS PHP ingress, authenticated NATS bus, SSH identities, disposable systemd manager and installed unit. The stock reference is `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`. The executor source is `78bce7ff12126d5fce1b2d4ff2fdbcbf836558c9` and the executable SHA-256 is `6f2d7870e20b8d1292c512b3b4ea4bf762ecf50b051c51884f744594027150ca`. The setup records its advertised capabilities and both installed and running hashes. [Workflow validation](evidence/validation.json)

Stock run `6f1a4735-5a27-4d12-b3d2-1b149ba04d1f` passed all six native assertions including cleanup. Operation 2 returned HTTP 202 and reported `succeeded`, `ready=true`, and `state=active` on the first public poll, 2,339 ms after admission at the approved 2 s cadence. Independent SSH and the persisted read pinned the old InvocationID. The second signed order carried that ID and its separately verified receipt matched the new InvocationID from SSH. The consumer recorded one start, two terminal deadlines, two output receipts and zero redeliveries. Public list showed active/running. [Native history](evidence/pr-stock02/native-run.yaml) · [Stock correlation](evidence/pr-stock02/observations/comparison.json)

First partial run `e293ab60-8fde-48fc-9230-64552d6318a6` passed the 202, public terminal/list and independent SSH assertions. It recorded terminal success after 4,198 ms but the collector timed out waiting for the local broker's monitoring response. The native correlation step failed and cleanup passed. The Incus event stream also disconnected during both exports, so the exact native YAML and captured fixture observations came from Incus file pull. [First native verdict](evidence/pr-stock01/native-run.yaml) · [First collector observations](evidence/pr-stock01/observations/comparison.json)

## Native Rust leg

Rust run `d935b63b-73e3-4cef-9c4a-6eb908da8c8e` passed the same six assertions. Both the private server and worker ran the locked release built from `fc0acb75c6b833261df2324a3bb8eb6e240a01a9`, SHA-256 `ac3cb949ee5157222a42dff55af991dde7b1e93676a3f3ee3e1d16c99ccd39e6`. The two legs ran the same pinned executor binary with the reported read replay and restart parity capabilities. [Release manifest](evidence/builds/rust-fc0acb75c6b8-ac3cb949ee51-8033fb0bcb3b/ready.json) · [Native setup result](evidence/pr-rust01/setup-launch-result.json)

The ordinary POST returned 202. The first terminal public poll reported `succeeded`, `ready=true`, and `state=active`. The Process list reported active/running. SSH observed a loaded, active and enabled unit both times, with MainPID 39 and InvocationID `9742faef434a45019d49d45f99d329e0` before the POST and MainPID 60 and InvocationID `de889bc808a04993b4e7262cf4258e7a` after. The persisted read matched the old InvocationID. The signed restart expected that exact ID, journaled the attempt, and its matched output receipt reported the new ID and `restarted=now`. [Rust native history](evidence/pr-rust01/native-run.yaml) · [Rust wire and SSH correlation](evidence/pr-rust01/observations/comparison.json)

In each leg, the broker recorded one start, two ordered and signed executor orders, two individually matched output receipts, two terminal deadlines, and zero redeliveries. The Rust worker returned 204 for all five private deliveries. In both legs the final job removed the installed unit and fixture namespace and confirmed `left=0 unit=not-found`. [Paired index, timings and native result IDs](evidence/comparison.json)

| Leg | HTTP 202 to first terminal read | Polls at 2 s cadence |
|---|---:|---:|
| Stock PHP | 2,339 ms | 1 |
| Rust | 6,096 ms | 3 |

Each row is one observation from the approved case. The native case covers the ordinary replacement. Scoped tests cover the public selection gate, failure projection, ownership and receipt validation. The source audit traces cancellation, expiry and recovery through the bound worker.

## Scoped checks

Pest passed 178 tests and 827 assertions after adding the command argv required by the Docker exclusion test fixture. The test-only fixture correction is at `902082b479`. PHPStan, Pint, and syntax checks passed. The pinned release build and all 82 Rust tests passed. The disk-backed single-job build completed after earlier interruptions under tmpfs memory pressure. [PHP checks](evidence/process-restart-r2-php-final.log) · [PHPStan](evidence/process-restart-r2-phpstan.log) · [Pint](evidence/pint.log) · [Rust checks](evidence/builds/rust-fc0acb75c6b8-ac3cb949ee51-8033fb0bcb3b/test.log)

`bin/task-check --base 552e0deed9` stopped during CI planning because `spikes/` has no registered source root. [Task check](evidence/task-check.log)
