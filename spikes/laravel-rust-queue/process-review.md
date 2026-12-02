# Process migration chart inventory

Chart reference and PHP source `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`. Beast 4225. Review and implementation approval are separate. No Process migration case ran as part of this chart work.

The [Process API](../../apps/gateway/routes/api/process.php) also exposes list, logs, log-stream creation/renewal/destruction, and artifact assignment/removal. Those routes sit outside the eight durable kinds below. The [operation registration](../../apps/gateway/app/Domain/Processes/direct-operations.php) identifies the worker for each. Start, stop and restart also have a [signed engine path](../../apps/gateway/app/Domain/Processes/ProcessControlEngineFlow.php). The other stock paths run native workflow phases. The installer is internal member work under a PHP-owned Instance operation.

| Kind | Entry | Stock workflow | Proposed ordinary path and open capability |
|---|---|---|---|
| `process.start` | `POST /processes/{process}/start` | `operation-process-start` | One strict `systemd.unit.ensure` makes the Node unit enabled and running. |
| `process.stop` | `POST /processes/{process}/stop` | `operation-process-stop` | One strict `systemd.unit.ensure` makes the Node unit disabled and stopped. |
| `process.restart` | `POST /processes/{process}/restart` | `operation-process-control` | Read the unit's InvocationID and pin the restart to it. Two dependent signed orders. |
| `process.create` | `POST /processes` | `operation-process-create` | Signed file and unit steps. Host manager reload remains blocked. |
| `process.update` | `PATCH /processes/{process}` | `operation-process-create` | Signed changes and activation. Mount root observation, manager reload and start-versus-policy receipt evidence remain blocked. |
| `process.destroy` | `DELETE /processes/{process}` | `operation-process-destroy` | Signed removal and independent checks. Manager reload, full not-found unit reads and scoped failed-cache reset remain blocked. |
| `process.upgrade` | `POST /processes/{process}/upgrade` | `operation-process-upgrade` | Resolve the tag once before locking and recheck admitted state under the lock. Release inventory/link reads, verified archive install, version check, no-clobber publication and restart-count observations remain blocked. |
| `process.install_instance_definitions` | PHP Instance operation membership | Registered installer wrapper. The selected `instance.register` repair runs Process children in its parent workflow. | PHP owns registration. The candidate isolates member capture, rendering and completion. Host mount root observation and manager reload remain blocked. |

## Import pins

The control owner worktree is `/home/agent/.t3/userdata/worktrees/workspace/t3-e93b85ce-0d4429f8265281e2`. Paths below are relative to its `spikes/laravel-rust-queue/`. Each chart has its corresponding review beside it.

| Raw source | Commit | Blob |
|---|---|---|
| `process-control/start.mmd` | `a6006f02d605aa894d0f46bebf1cca05e9a19612` | `1bedbaab12442277ca664e27ab420a83e8d5973c` |
| `process-control/stop.mmd` | `d644118599e7b8cf8caee96a3c4e60af07ae3d92` | `fed46097a114af122104ae94377b56fc1fdb6ad0` |
| `process-control/restart.mmd` | `3cbd77d4b902dd2384411aef113e05b298f8099e` | `a6a2909a9c991d63873a562374977bc03a18181b` |


## Nick's implementation decisions

Nick explicitly approved the two R1 pins below individually for isolated Rust implementation and one separate native Swamp PHP comparison each on Beast 4225. The selected scope is the ordinary Node-owned, on-host app-dev systemd worker described in each chart.

| Operation | R1 commit | R1 chart blob | Approved native case |
|---|---|---|---|
| `process.start` | `a6006f02d605aa894d0f46bebf1cca05e9a19612` | `1bedbaab12442277ca664e27ab420a83e8d5973c` | `control-start-unit` |
| `process.stop` | `d644118599e7b8cf8caee96a3c4e60af07ae3d92` | `fed46097a114af122104ae94377b56fc1fdb6ad0` | `control-stop-unit` |

The approved Start and Stop comparisons each passed on both owners.


### Beast 4225 execution owners

The two isolated Conn owners launched from approval commit `93d2fd3d9c`. Both Codex turn records report `gpt-6.2-sol` with `high` effort.

| Operation | Branch and checkout | Assigned work |
|---|---|---|
| Start | [`t3/e96c0c0a`](/home/agent/.t3/userdata/worktrees/workspace/t3-e96c0c0a-9c81cba01f4b1a3d) | Shared public selector, admission, worker and terminal projection for both verbs, one matched server/worker release build, and the Start native comparison |
| Stop | [`t3/0454a0f0`](/home/agent/.t3/userdata/worktrees/workspace/t3-0454a0f0-5160a656ca12b4e9) | Isolated Stop fixture and native comparison on the same release artifact and matched source |

The shared owner published the full source commit, executable SHA-256, staged source pins and launch contract in `/tmp/process-control-4225.4eid9wb2/ready.json`. Each proof keeps separate fixtures, run identities and evidence. The earlier [PHP Start worker-routing control](swamp/worker-routing/probe.py) used 200 ms polling and did not capture the approved case's independent MainPID and InvocationID assertions. It remains evidence for the shared worker contract.


### Shared Start and Stop candidate

The shared implementation commit is `093accd6eedc07bcfdb96ca63c2159851449d9c9`. Its Gateway tree is `d7a01f8b84f882be7a9ab7b8cf90134675a51bf9` and PHP SDK tree is `91eb4cf5199ceab2c16861020f374b44fdc13827`. The recorded verification passed 81 Rust and 219 PHP tests. The locked release build from the commit archive completed. The server and worker executable has SHA-256 `f94c72edcba22d3e8d754d1b87312572c1c3bc457e273459b913e04f7d801985` and the source archive has SHA-256 `84e0713d8082456843cab7f2743ab24e385c9d93d99fdaef3a9d2f12b01147ca`. Both file hashes and the Gateway and SDK trees were checked against the manifest. PHP selects the private Process handler with `ORBIT_RUST_PROCESS_SOCKET`. The server binds that socket using `SPIKE_PROCESS_SOCKET`, and `engine:worker` uses `ORBIT_RUST_ENGINE_SOCKET`. The shared build is ready for the isolated Rust legs. [Release manifest](/tmp/process-control-4225.4eid9wb2/ready.json) · [Build log](/tmp/process-control-4225.4eid9wb2/release-build.log) [Rust tests](/tmp/process-control-4225.4eid9wb2/rust-focused.log) · [PHP tests](/tmp/process-control-4225.4eid9wb2/php-focused-final.log)

The first stock Start attempt, Swamp run `2faa09e4-a7c1-4d72-b642-7850949f02e7`, stopped at the independent SSH precondition before the Start POST. The wire assertion also remained unfulfilled and the cleanup job passed. The later passing comparisons are recorded below. [Native history](/tmp/process-control-4225.4eid9wb2/start-php-run1.json)

### Start native comparison

Both `control-start-unit` legs passed all six independent native assertions and cleanup. The PHP reference run `1c129704-951a-47b0-a78e-e134388420cb` reached the first terminal read in 8,158.89 ms after HTTP 202. Rust run `3c2b114d-0548-42a0-a32b-b03b138ba272` reached it in 2,070.39 ms at the same 2 s poll cadence. The candidate run records source `093accd6eedc07bcfdb96ca63c2159851449d9c9` and the shared executable SHA-256 `f94c72edcba22d3e8d754d1b87312572c1c3bc457e273459b913e04f7d801985`. Public result, independent SSH, correlated converge order and receipt, and fixture cleanup all passed. [PHP native verdict](/home/agent/.t3/userdata/worktrees/workspace/t3-e96c0c0a-9c81cba01f4b1a3d/spikes/laravel-rust-queue/swamp/process-start/evidence/php-history.json) · [Rust native verdict](/home/agent/.t3/userdata/worktrees/workspace/t3-e96c0c0a-9c81cba01f4b1a3d/spikes/laravel-rust-queue/swamp/process-start/evidence/rust-history.json)

The scoped PHPStan check on the native-tested candidate reported `offsetAccess.nonOffsetAccessible` at `Engine.php:154` for `finished_ms` in the mixed engine state. The proof uses the pinned candidate and verifies its native projection. `bin/task-check` stopped at CI planning because `spikes/` has no registered source root. [PHPStan result](/home/agent/.t3/userdata/worktrees/workspace/t3-e96c0c0a-9c81cba01f4b1a3d/spikes/laravel-rust-queue/swamp/process-start/evidence/phpstan.log) · [Task check](/home/agent/.t3/userdata/worktrees/workspace/t3-e96c0c0a-9c81cba01f4b1a3d/spikes/laravel-rust-queue/swamp/process-start/evidence/task-check.log)

The clean Start evidence commit is `1d55ab54efb31e62f29c7216b859b75408a025d0` on `t3/e96c0c0a`. Its paired index blob is `ae6c0d743709fe296945c8513cff59b273370163`. Both owners recorded one signed converge order and one matched applied receipt with two changes. Independent SSH observed a loaded, inactive, disabled unit with MainPID 0 become active and enabled with a live PID and new InvocationID. The evidence includes the prior fixture and collector failures. Swamp validation passed with zero warnings. [Paired evidence and assertion IDs](/home/agent/.t3/userdata/worktrees/workspace/t3-e96c0c0a-9c81cba01f4b1a3d/spikes/laravel-rust-queue/swamp/process-start/evidence/comparison.json) · [Proof and attempt notes](/home/agent/.t3/userdata/worktrees/workspace/t3-e96c0c0a-9c81cba01f4b1a3d/spikes/laravel-rust-queue/swamp/process-start/README.md)

#### Process projection type follow-up

Stock PHP `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4` and the Process parent base `93d2fd3d9c4c73e0dfea48a8f6c538faf63f726f` share `Engine.php` blob `fed982d1170bfa4b39663bcb2f366cb5b97f7022`. The bridge in `093accd6eedc07bcfdb96ca63c2159851449d9c9` introduced the mixed offset in the new Process projection guard. Isolated follow-up `277d766d19c37c4e5ff51cd1bb1f6bdce34c636f` on `t3/e96c0c0a` uses the existing typed engine-state accessor. File-scoped PHPStan passed with zero errors, the Process projection test passed with eight assertions, and PHP syntax and Pint checks passed.

The Start and Stop native proof credit remains at the original tested source and binary above. The follow-up has focused PHP verification. [Projection guard](/home/agent/.t3/userdata/worktrees/workspace/t3-e96c0c0a-9c81cba01f4b1a3d/apps/gateway/app/Domain/Engine/Engine.php:154)

### Stop native comparison

The pinned PHP reference `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4` passed `control-stop-unit` in Swamp run `3985c512-82c2-42e9-b0fa-9d90da0eae8a` (`ps-stock07`). All six native assertions passed, including cleanup. Operation 2 returned HTTP 202 and first polled terminal success in 6,032 ms at a 2 s cadence. Independent SSH observed the loaded unit change from active/enabled, MainPID 39 and InvocationID `9314efd78f6545dc905d7a9e4a928ae1`, to inactive/disabled and MainPID 0.

The observer matched one authenticated strict `systemd.unit.ensure` order with `final_stop=true` to the applied receipt with two changes, one start, one scheduled deadline, and a single `Seen → Open → Done` journal set for `2:converge`, with zero duplicates. Cleanup reported `left=0 unit=not-found`. [Native verdict](/home/agent/.t3/userdata/worktrees/workspace/t3-0454a0f0-5160a656ca12b4e9/spikes/laravel-rust-queue/swamp/process-stop/evidence/ps-stock07/run.json) · [Matched identities](/home/agent/.t3/userdata/worktrees/workspace/t3-0454a0f0-5160a656ca12b4e9/spikes/laravel-rust-queue/swamp/process-stop/evidence/ps-stock07/observations/comparison.json)

Rust Swamp run `1cff3963-a650-43f0-b2f7-44ba857dee44` (`ps-rust01`) passed all six native assertions and cleanup. The 202-to-first-terminal measurement was 4,044 ms at the same 2 s poll cadence. Both running Gateway executables matched release SHA-256 `f94c72edcba22d3e8d754d1b87312572c1c3bc457e273459b913e04f7d801985` from source `093accd6eedc07bcfdb96ca63c2159851449d9c9`. Both fixtures used executor SHA-256 `6f2d7870e20b8d1292c512b3b4ea4bf762ecf50b051c51884f744594027150ca`.

The private ingress traced the original peer's ordinary `POST /api/v1/processes/1/stop` and 202. Rust owned Operation 2 and its `2:converge` step. Each leg had one authenticated strict `final_stop` order, one applied receipt with two changes, one start, one deadline, zero duplicates and one nonce-matched `Seen → Open → Done` journal set. The Rust worker returned 204 for its start, receipt and terminal deadline. The Rust SSH check observed active/enabled, MainPID 39 and InvocationID `b62f0a8e65c4471bba8d3462cee69a0f` before the POST and inactive/disabled with MainPID 0 afterward. Cleanup reported `left=0 unit=not-found`. [Rust native verdict](/home/agent/.t3/userdata/worktrees/workspace/t3-0454a0f0-5160a656ca12b4e9/spikes/laravel-rust-queue/swamp/process-stop/evidence/ps-rust01/run.json) · [Rust matched identities](/home/agent/.t3/userdata/worktrees/workspace/t3-0454a0f0-5160a656ca12b4e9/spikes/laravel-rust-queue/swamp/process-stop/evidence/ps-rust01/observations/comparison.json)

The clean Stop evidence commit is `0577a199e83e589f3b54426a334d166e69710801` on `t3/0454a0f0`. It retains the approved R1 chart bytes, both native histories, the build and launch manifest and all earlier scoped attempts. The paired index blob is `d39dd32e7cc4ca85c30da4c2ab720acf52a2a8a1`. Native workflow validation passed. `bin/task-check` stopped at CI planning because `spikes/` has no registered source root. [Paired evidence and assertion IDs](/home/agent/.t3/userdata/worktrees/workspace/t3-0454a0f0-5160a656ca12b4e9/spikes/laravel-rust-queue/swamp/process-stop/evidence/comparison.json) · [Attempt record](/home/agent/.t3/userdata/worktrees/workspace/t3-0454a0f0-5160a656ca12b4e9/spikes/laravel-rust-queue/swamp/process-stop/README.md) · [Task check](/home/agent/.t3/userdata/worktrees/workspace/t3-0454a0f0-5160a656ca12b4e9/spikes/laravel-rust-queue/swamp/process-stop/evidence/task-check.log)

#### Earlier Stop stock partial

Native run `33ccff0c-bc16-4143-9095-887cef222de0` (`ps-stock05`) failed in `stop / correlate`. The collector expected `Open → Done`; the pinned executor journal recorded `Seen → Open → Done` under one nonce for `2:converge`, with strict `final_stop=true` and an applied result with two changes. The public Stop POST returned HTTP 202. The first terminal public poll reported `succeeded`, `ready=true`, and `state=inactive` after 4,042 ms at the approved 2 s cadence. Independent SSH observed the loaded unit change from active/enabled with a running PID to inactive/disabled with MainPID 0. Cleanup reported `left=0 unit=not-found`. This attempt retains its failed native verdict. [Native verdict](/home/agent/.t3/userdata/worktrees/workspace/t3-0454a0f0-5160a656ca12b4e9/spikes/laravel-rust-queue/swamp/process-stop/evidence/ps-stock05/run.json) · [Collector result](/home/agent/.t3/userdata/worktrees/workspace/t3-0454a0f0-5160a656ca12b4e9/spikes/laravel-rust-queue/swamp/process-stop/evidence/ps-stock05/stop-correlate-result.json)

The lifecycle owner worktree is `/home/agent/.t3/userdata/worktrees/workspace/t3-d1ccbcd9-68afb8e8acd0503f`. Paths below are relative to its `spikes/laravel-rust-queue/process-lifecycle/`. First and intermediate drafts are in the same branch history.

| Raw source and review prefix | Commit | Raw blob | Review blob |
|---|---|---|---|
| `create` | `4c2353143018f4282a7cc146582f7cd31b37433a` | `56b8d02680791476ed72528b0bf0fba8e4ab99da` | `7d125a8d17f25b8e0a033664afd5c482df9ccaff` |
| `update` | `225540ccf9748720b3b6e0c711c4c7c5dc1b87ca` | `77a9c88e9550c4591f4ea3591d03ffc388452b54` | `0f13f36cc34ec1191b3da30ce63a5d7aea121330` |
| `destroy` | `cf96e9d793c3d10915e444ea6b03bae6583e51a5` | `89bb3428d05c922410dd4ab9b52892bf469bb40c` | `cd3d2c93e205f9c9e1205cabbaa0793ce6e809e2` |
| `upgrade` | `b6f08b88dd09ac0bb03d088fff03718ba57b5b3d` | `57c0d4c81a397a43fe75cff48db8f11cc5a9eb56` | `155de4f1407b2a6ed898ff1c6bc05c36e7f046d4` |
| `install-instance-definitions` | `6b122bc8e5644978fee4a2e0e23e55343ca42749` | `8b8e40cf3c4a1b732d39a57677b4deee188b368f` | `d152f784079b2f77defc548cec72cbd19f60e6e0` |

Every draft includes one proposed native PHP-comparable happy path. The owners validated the sources with the pinned Orbit renderer and `bin/check-flows`. The control chart proof proposals select one Node-owned systemd Process. Lifecycle cases await the concrete executor contracts documented beside each chart.

### Restart R2 native comparison

The delegated approval covers the qualified Node-owned ordinary app-dev host systemd worker only. Both `control-restart-unit` legs passed. Stock PHP run `6f1a4735-5a27-4d12-b3d2-1b149ba04d1f` reached first terminal read in 2,339 ms from 202. Rust run `d935b63b-73e3-4cef-9c4a-6eb908da8c8e` took 6,096 ms at the same two-second cadence. Each leg stored one start, two signed orders, two correlated output receipts, two terminal deadlines and zero redeliveries. The guard used the independently read original InvocationID and the new InvocationID matched the signed restart receipt and independent SSH observation. Both cleanups passed. [Comparison and assertion IDs](/home/agent/.t3/userdata/worktrees/workspace/t3-1b44a4b0-05563c99af596d73/spikes/laravel-rust-queue/swamp/process-restart/evidence/comparison.json)

The tested Rust candidate is `fc0acb75c6b833261df2324a3bb8eb6e240a01a9`, release SHA-256 `ac3cb949ee5157222a42dff55af991dde7b1e93676a3f3ee3e1d16c99ccd39e6`. Evidence commit `fc44d3af2f40d35a0b305005bcf310eec54e61ac` preserves the partial stock collector timeout and successful cleanup first pinned at `7a594324ec`. The exact disk-backed build, 82 Rust and 178 PHP tests, PHPStan and Pint passed. `bin/task-check` stopped in CI planning at the existing unregistered `spikes/` source root. [Complete handoff](/home/agent/.t3/userdata/worktrees/workspace/t3-1b44a4b0-05563c99af596d73/spikes/laravel-rust-queue/swamp/process-restart/README.md)

### Lifecycle R3 capability revisions

The existing author revised only Destroy, Update and Upgrade. Earlier charts and approvals retain their own pins. These revisions are draft and the comparisons remain planned.

| Kind | Revision commit | Chart blob | Brief blob |
|---|---|---|---|
| `process.destroy` | `bffc73286b501aef1b09f606c034d959679a18d9` | `c1e81836a16d2d42b2d937071b9b46efdc7b785f` | `38200d53665218e9259e935979b3bf49d255796a` |
| `process.update` | `1a6cba7fee61929e383f85365ad4cb4175925893` | `fecb4c16a898e6273687b1e881750cc0eee3259f` | `55f9203019bd73672ee72beaeb48f18893b5c0aa` |
| `process.upgrade` | `a47aa0ead5fb27ce6f39d8ba5b7037b2622db1e8` | `79e340315b04ac054949db2b87b1ee0bdbb9e34c` | `04b9c175edb4d9125e0b6446689843cf10b77e6c` |

#4451 `a5ae47041137f8d3e7a2d90f8aae5e0e6fe1a5e0` and #4463 `6b96305b02febc1a2d80ccb7034b77935360588b` supply manager convergence, guarded file/reload handling and invocation-bound restart. Destroy still needs two ordered positive unloaded-unit observations with MainPID, ControlPID, cgroup and Job. Update retains its root-path read and unconditional-reload evidence limits. Upgrade uses #4461 `45d58a64d0d3b1b9e0cbf0aaad8bd8896d0981d6` for opened-symlink target and bounded directory reads, and #4438 for matched local archive unpack. Remote fetch, contextual version and restart readbacks, publication and pruning retain separate guards. [R3 chart and brief directory](/home/agent/.t3/userdata/worktrees/workspace/t3-d1ccbcd9-68afb8e8acd0503f/spikes/laravel-rust-queue/process-lifecycle)
