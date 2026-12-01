# Activity reads through the ordinary Gateway

On Beast instance 4225, the ordinary PHP Gateway served Activity list and show through a dedicated Rust Unix socket. The unchanged CLI, direct MCP tools, MCP search execution and direct HTTP all returned the stock PHP results. Native Swamp run `a530f5bd-f3d6-4c4e-9f1b-82c99330626d` passed 67 observations. The [case packet](cases.json) records each response digest, Rust handoff, audit row and Operation count. The [manifest](manifest.json) pins both releases, the binary, workflow and fixture inputs.

| Phase | Observations | Completed Rust reads | Operations |
| --- | ---: | ---: | --- |
| Stock PHP reference | 29 | 0 | 1 seeded, completed |
| Activity selected, including outage | 36 | 22 | Same record |
| PHP rollback with socket still offline | 2 | 0 | Same record |

## What crossed the switch

PHP retained peer identity, model binding, directed access, Laravel list validation and read sampling. The private Rust listener registered just the two Activity reads. PHP validated the list's JSON or query fields and passed only the filters. Rust applied them to SQLite, excluded rows belonging to the current request ID, and formatted and redacted the stored activities. For `activity:show`, a stored `App\Models\Process` returned the public subject type `process`.

The comparison covered compound filters, descending pages, a request with two attempts, own-request exclusion and JSON body precedence on GET. It compared the entire decoded public response on each surface. MCP and CLI generate inner request UUIDs, so the probe verified their format before normalizing those response fields. The nested properties digest matched on stock PHP and Rust. The packet includes the stock output for the synthetic protected row, including nested lists, environment names, public keys, token counts, child phase keys and embedded credential text.

The Gateway rejected unknown and inactive peers, a forged peer header and a caller without the directed grant. A missing Activity returned 404 before the access check for a known peer. PHP served discovery and the Operation half of a streamed mixed search batch. Each failed read produced one failed audit. Two reads of each Activity route by the remembered serving host produced one successful audit per route within the sample window.

With the socket unavailable, both Activity routes returned `503 activity.gateway_unavailable`; the PHP Operation read still succeeded. Clearing the setting, rebuilding cached config and replacing both FPM workers restored both reads while the socket remained unavailable. All requests completed before each switch. Zero writes and zero in-flight Operations crossed either switch. [Gateway configuration](../../../../docs/reference/gateway-environment.md#activity-routing-in-the-development-spike)

The shared checkout advanced separately to worker rehearsal commit `55730198ad` during this run. Its PHP changes concern the engine worker, Swamp admission and an additional engine socket setting. Comparing its tree with the reference found no change to the Activity routes, controllers, authorization, read audit, redactor, MCP dispatch, CLI or SDK. The evidence here uses the isolated Activity candidate.

## Reproduce the local proof

The PHP reference was `cc4e222e485002990a6bb49fafc85e25985f69f6`. The candidate source was `6776d0f5030752aa1254083b1664d410ee704d79`. In a clean checkout of that candidate on instance 4225, run the staging script with a dedicated absolute Cargo target. It builds the release offline, archives each PHP source revision, copies matching locked dependencies from the existing spike archive, and initializes a fresh Activity-only native repository on `nested-gateway`.

```sh
spikes/laravel-rust-queue/swamp/activity-routing/stage HEAD /tmp/activity-routing-build
```

As the nested repository owner `orbit`, use the configured local Swamp identity in `/home/orbit/activity-proof-4225/repo`.

```sh
swamp workflow validate activity-family-ingress --json
swamp workflow run activity-family-ingress --json
```

Caddy served disposable loopback TLS and PHP-FPM 8.5.13 served both releases' stock front controllers. The 68 FPM requests include the startup health check. Calls used loopback source aliases registered as Nodes. The web workers and listener ran as UID 1000, with a mode 0600 socket inside a mode 0700 directory. Each run created its own migrated SQLite database, PHP file cache, CLI home and TLS material. The read proof used no engine, executor or message bus. Release identities, WireGuard transport, concurrent production traffic and worker handover remain outside this run.

Cleanup removed the live processes, temporary database, sockets, keys, cache and staged releases. The original native history remains at the nested repository path in the manifest. Gateway Pest passed 32 tests with 118 assertions, CLI Pest passed 31 with 99, and the release Rust suite passed 58. Scoped middleware and route PHPStan, Pint, release Clippy, docs build and docs lint passed. Extending PHPStan to the Gateway config reproduced two existing `rtrim` argument-type findings on the stock and candidate files. The repository task check stopped at CI planning because `spikes/` has no registered source root.
