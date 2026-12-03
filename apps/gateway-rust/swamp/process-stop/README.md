# Process Stop on Beast 4225

The single approved case is `control-stop-unit`. The base is `93d2fd3d9c4c73e0dfea48a8f6c538faf63f726f`. Nick approved `spikes/laravel-rust-queue/process-control/stop.mmd` in commit `d644118599e7b8cf8caee96a3c4e60af07ae3d92`, blob `fed46097a114af122104ae94377b56fc1fdb6ad0`.

Native workflow `process-stop` (`b714df3c-a59f-4323-bffd-acb95ab9a027`) owns setup, public Stop, independent assertions, and cleanup. It runs in a private Swamp repository on `nested-gateway` at `/home/orbit/ps-stop-0454/repo`. Each leg uses its own SQLite, PHP/FPM HTTPS address, authenticated machine bus, gateway and target namespaces, SSH keys, systemd manager, and installed unit. The Node role is `app-dev`. The case makes one Stop POST and polls at 2 s intervals with a 180 s limit, measured on the same monotonic clock.

## Stock PHP

Stock source `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`, Gateway tree `aaf574d9e0e32e9f820fed0fcf29ac2ea6e135a7`, SDK tree `91eb4cf5199ceab2c16861020f374b44fdc13827`. The fixture verified the complete staged regular-file manifest, SHA-256 `efb480c37b0b58df606c608bbe1c35bfee17f64a535ddb4f10fe2fb4a45534b8`. The pinned executor is from `78bce7ff12126d5fce1b2d4ff2fdbcbf836558c9`. Its installed and running SHA-256 is `6f2d7870e20b8d1292c512b3b4ea4bf762ecf50b051c51884f744594027150ca`. [Setup result](evidence/ps-stock07/setup-launch-result.json)

Native run `3985c512-82c2-42e9-b0fa-9d90da0eae8a` (`ps-stock07`) passed all six assertions. MainPID was 39 and InvocationID was `9314efd78f6545dc905d7a9e4a928ae1` before the POST. Operation 2 returned HTTP 202. The first terminal poll reported `succeeded`, `ready=true`, and `state=inactive` after 6,032 ms. The public Process list returned `active` and `stopped`. SSH reported the loaded unit inactive and disabled with MainPID 0. [Native history](evidence/ps-stock07/history.json) · [Polls](evidence/ps-stock07/observations/polls.json)

PHP admitted the Operation through its ordinary front controller and bound the stock engine. The authenticated bus recorded one signed `2:converge` order, one applied receipt with two changes, one start, one scheduled deadline, and zero duplicate deliveries. The executor journal recorded one Seen/Open/Done sequence with the same nonce. Cleanup reported `left=0 unit=not-found`. [Correlation](evidence/ps-stock07/observations/comparison.json) · [Cleanup result](evidence/ps-stock07/cleanup-down-result.json)

## Rust candidate

The shared release is commit `093accd6eedc07bcfdb96ca63c2159851449d9c9`, Gateway tree `d7a01f8b84f882be7a9ab7b8cf90134675a51bf9`, and SDK tree `91eb4cf5199ceab2c16861020f374b44fdc13827`. Both running executables matched release SHA-256 `f94c72edcba22d3e8d754d1b87312572c1c3bc457e273459b913e04f7d801985`. The staged regular-file manifest SHA-256 is `95fe1fa7339ba138fbc6db97e7149e9251ec9f1c0918f7496a756b4781f99f98`. Installed and running executor SHAs matched the stock proofs. [Atomic build handoff](evidence/builds/rust-093accd6eedc-f94c72edcba2-e7df3cfc0c37/ready.json) · [Setup result](evidence/ps-rust01/setup-launch-result.json)

Native run `1cff3963-a650-43f0-b2f7-44ba857dee44` (`ps-rust01`) passed all six assertions. MainPID was 39 and InvocationID was `b62f0a8e65c4471bba8d3462cee69a0f` before the POST. The stock and Rust fixtures both returned HTTP 202 and reported `succeeded`, `ready=true`, and `state=inactive`. The Process list was active/stopped. Independent SSH found the unit loaded, inactive and disabled with MainPID 0. [Native history](evidence/ps-rust01/history.json) · [Polls](evidence/ps-rust01/observations/polls.json)

The pinned Rust server traced one forwarded POST from the original peer. The PHP durable subscriber delivered the start and receipt to the exact Rust worker. Once the Operation had settled, the same worker acknowledged the scheduled deadline. All three returned private HTTP 204. The worker sent one signed strict `systemd.unit.ensure` with `final_stop=true`; the executor recorded one applied receipt with two changes, its matching Seen/Open/Done sequence, and zero duplicates. Cleanup reported `left=0 unit=not-found`. [Rust correlation and worker trace](evidence/ps-rust01/observations/comparison.json) · [Cleanup result](evidence/ps-rust01/cleanup-down-result.json)

| Leg | HTTP 202 to first terminal read | Polls at 2 s cadence |
|---|---:|---:|
| Stock PHP | 6,032 ms | 3 |
| Rust | 4,044 ms | 2 |

These are single observations from the same workflow and poll cadence. [Paired evidence and native result IDs](evidence/comparison.json) · [Approved chart bytes](evidence/approved-stop.mmd)

## Retained attempts

| Fixture | Classification | Cause and correction |
|---|---|---|
| [ps-stock01](evidence/ps-stock01/history.json) | Fixture infrastructure | The launcher omitted the reusable artifact bin directory. Added the pinned directory to PATH. No fixture or POST. |
| [ps-stock02](evidence/ps-stock02/history.json) | Fixture infrastructure | The inherited environment replaced the proof base path. Restored the fixture-local path after loading the environment. No POST. |
| [ps-stock03](evidence/ps-stock03/history.json) | Collector | The endpoint query used the wrong relation. Switched to the actual endpoint and proxy tables. No POST. |
| [ps-stock04](evidence/ps-stock04/history.json) | Native assertion expression | Swamp rejected the InvocationID regex. Used a supported pattern. No POST. |
| [ps-stock05](evidence/ps-stock05/history.json) | Collector | The executor emitted an initial Seen journal record. Matched the actual Seen/Open/Done sequence by nonce. The public and SSH assertions passed. |
| [ps-stock06](evidence/ps-stock06/history.json) | Collector | FPM reported the rewritten `/index.php` path. Correlated FPM's executed front controller with Caddy's original URI. The public and SSH assertions passed. |
| [ps-stock07](evidence/ps-stock07/history.json) | Passed | Stock comparison baseline. |

Every attempt ran the cleanup job. Export verification checks the exact result artifact ID and version from each native step. The native history identifies assert steps by their enclosing job and step name.

`bin/task-check` stopped at CI planning because the existing configuration has no `spikes/` source root. [Task check](evidence/task-check.log) · [Native workflow validation](evidence/validation.json)
