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

## Rust withdrawal evidence

Native run `dc520e7e-c470-49b9-b64c-ad3c669400ea` passed all five jobs and nine steps. The ordinary PHP DELETE returned 202 for Route 2 and Operation 2. The private Route socket received that DELETE. The staged executable ran both `serve` and `engine:worker`, and the PHP durable subscriber consumed receipts. The terminal public result reported `succeeded`, `ready=true`, `route_id=2` and `retained_on_nodes=[]`. Swamp and the outer launcher both exited 0. [Native assertions, artifact IDs and versions, staged hashes, journal and wire observations](rust-50e40d37.json)

| Observation | Stock `49499526` | Rust `dc520e7e` |
| --- | ---: | ---: |
| 202 to persisted engine finish | 34,084 ms | 35,855 ms |
| 202 to first terminal public poll | Unmeasured | 37,894 ms |
| Persisted DNS apply completion to first withdrawal order | 31,481 ms | 32,010 ms |
| Signed durable orders / correlated executor receipts | 9 / 9 | 9 / 9 |
| Separate signed core Caddy range reads | 1 | 1 |

The Rust public poll slept two seconds between requests. Observed response intervals were 2,088–2,177 ms. The grace journal step took 31,938 ms. The observed DNS apply receipt preceded the withdrawal order by 32,012 ms. Each of `dnsunlink-0-records`, `dnsunlink-0-catalog` and `caddyunlink-2` finished with output `not needed`, zero sends, a null first-send time and zero wire orders or receipts. The signed core request `2:guard-read` addressed Node 2 and requested 32,768 bytes of `/etc/caddy/Caddyfile` at offset zero.

Both sites initially served their expected bytes over trusted HTTPS at `10.231.0.2`. After DELETE, Route show returned 404, private DNS returned NXDOMAIN, the selected hostname was absent from live Caddy configuration and both dedicated leaf directories were absent. Pinned HTTPS to the withdrawn name received TLS alert 592, curl exit 35 and HTTP 000. The sibling still returned HTTP 200 and the exact bytes `sibling-content`. Cleanup reported `left=0`; the run directory and systemd scope were absent.

The preceding run on the same release, `4b21d625-4b98-4c0e-94a9-a901797b455e`, also passed all nine native steps. Its outer launch returned 1 with empty stderr. The confirmation recorded the guest and outer exits separately using identical inputs. Both runs used source `50e40d378b93f172dcbde2e973e5898fa862db93`, the staged executable with SHA-256 `cb24577e8301149634c81afe08013d3af863254d9efffc7fb0856f8e7ef0facc` and the stock workflow with SHA-256 `164ff8c2b667f605bf6b23a68bf8521d63e419772a37b2211e13351209af297a`. The two earlier failures on `e5c76859` retain their original evidence and native history. [Earlier failed journal comparisons](rust-e5c76859.json)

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
