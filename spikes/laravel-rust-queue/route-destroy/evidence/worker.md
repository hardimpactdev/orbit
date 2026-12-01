# Secondary-site withdrawal

The approved chart blob is `172c267871738ef82aad026335b71c05d7506879`. The PHP Gateway source is `1b722c5208cca736f087c5debd99b9423fa1c1be` on Beast Instance 4225. The public DELETE and subsequent Operation reads go through the ordinary Laravel front controller in a private network namespace. The stock fixture uses a Laravel database queue, the PHP durable subscriber and a real target executor with its own NATS, SQLite, network and systemd process tree. The fixture reserves an active static web-root Route with a dedicated leaf and a distinct authoritative sibling on the same Instance and address.

## Stock evidence

Native run `49499526-8627-4900-8039-13f4acc4446a` used fixture revision `889cba56043d13d4b60ffa78968752b486a57b5f`. Public DELETE returned 202 for Operation 2, which reached `succeeded` in 34,084 ms. The observer verified nine signed durable orders and saw nine executor receipts. One separate signed core read requested 32,768 bytes of the Caddyfile at offset zero. The first site withdrawal dispatch arrived 31,481 ms after the persisted DNS apply completion. [Native observations, assert expressions, artifact IDs and binary digests](php-04.json)

After withdrawal, Route show returned 404, private DNS returned NXDOMAIN, the live Caddy config omitted the selected name and both dedicated leaf directories were absent. A fresh request with the original CA, address and SNI reached the TLS listener and got alert 592 with curl exit 35 and HTTP 000. The sibling returned 200 with its original bytes at that address. The cleanup assertion passed and the run root was empty afterwards.

The first run stopped before DELETE when the outer shell could not find jq. The next two passed. Their run IDs, assertions and observations remain in the native repository and the local packets. [Initial failure](php-01.json) · [First stock pass](php-02.json) · [Run-scoped repeat](php-03.json)

## Worker integration

The Rust module commit is `2b94784a092297271cdad68871d7a272005ed9df`. Eight focused tests compiled it against the agreed Step and Outputs types in a temporary crate using the spike lockfile. The tests cover the captured stock graph, receipt-driven order inputs, grace deadline, guarded file composition, ranged reads, leaf paths, and conditional deletion inside a SQLite transaction. [Module](../../src/route_destroy.rs) · [Tests](../tests/withdrawal.rs) · [Stock input fields from exploratory admission](../tests/stock-input.json)

- Call `build(&plan)` with the enclosing operation input. Rust admission owns the Route and target checks, capture, participant roles and capabilities, signed payload size checks, write holds and owner binding. The fixture capture supplies test data for the module. For dispatch, add the allocated `operation_id` alongside the stock fields so recovery paths refer to the correct Operation.
- Persist the resulting dependency graph and durable owner. For host steps, call `input(&plan, &step, &outputs)`. A returned `None` completes a conditional unlink without sending an order. Match and record signed executor results by Operation, step and Node. Keep each receipt's first successful completion time on redelivery.
- For `identity-N`, persist the output of `identity`. For `grace`, use `wait_until` to schedule an absolute deadline and recheck it after delivery. For `guard-N`, a symlink can be unlinked without a content read. For a plain file, obtain a fresh executor feature report. If the executor supports `file.read_content`, pass a signed core request/reply callback to `read_caddy`, then the verified bytes to `guard`. An explicit report lacking that feature selects the digest-only guard. An unreadable report must fail the step. Persist the returned guard output before dispatching withdrawal.
- For `sibling-N`, select a surviving, published, available private sibling from the current site catalog and supply its Node's WireGuard address, SNI name and the Orbit root CA file to `probe_sibling`. If the catalog contains no eligible surviving sibling, record that observation. The proof fixture requires a surviving sibling.
- Run `project_success` in the same write transaction as terminal status and hold release. A final detachability refusal fails the Operation with its own code. For a failed step, `failure` supplies the chart label and public error code and the worker retains the Route. Publish the Route deletion notification after commit.
- This module accepts one serving development Node, the captured private DNS rows, and its dedicated secondary-site leaf. It rejects offline and replacement plans, URL/environment writes, production or ingress work, and changed PHP-FPM pools. Pool convergence needs the approved failure-only Caddy restoration edge and a worker contract for it.

The Rust public comparison awaits the parent-owned Route DELETE selector, worker registration, matching PHP source and pinned release binary. The parent will supply the launch flags for the private Route and engine sockets. The native stock run creates no Rust admission or worker evidence.

## Reproduce the stock case

From this checkout on 4225, stage the destroy-specific fixture and run the same case through its private Swamp repository on nested-gateway. The native run UUID names its disposable namespace. Each result includes the public HTTP response, signed order observations, per-step journal, exact DNS and HTTPS observations, and cleanup. The PHP client-facing acceptance timestamp is sampled after the DELETE response returns. The terminal timestamp is the PHP engine's persisted millisecond finish time.

```bash
d=spikes/laravel-rust-queue/route-destroy/native
"$d/stage"
"$d/swamp" workflow validate withdraw-existing-secondary --json
"$d/swamp" workflow run withdraw-existing-secondary --json \
  --input fixture=rd-php-repeat --input owner=php --input route=2 --input instance=1 \
  --input selected=secondary.withdraw.test --input sibling=sibling.withdraw.test \
  --input address=10.231.0.2 --input marker=/marker.txt \
  --input selectedBytes=secondary-content --input siblingBytes=sibling-content
```
