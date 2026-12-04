# Serving the firewall family through the ordinary Gateway

On Beast instance 4225, Caddy and PHP-FPM served the ordinary Gateway at one disposable HTTPS address inside the fixture's network namespace. The Gateway handed all four firewall actions to Rust. Direct API callers, the existing CLI, direct MCP tools and MCP search execution all worked. Native Swamp run `25467aad-646e-4547-ab35-8ade21721d37` passed 16 surface/action cases, seven controls and nine rollback and input checks. PHP-FPM's access log recorded only the ordinary `apps/gateway/public/index.php`. [Native observations and staged hashes](evidence-ordinary.json)

## Request path

Set `ORBIT_RUST_FAMILIES=firewall` and point `ORBIT_RUST_SOCKET` at the private Rust listener in the PHP Gateway configuration. Rebuild cached config and reload the PHP workers. The setting selects allow, deny, list and remove together. An unset or empty setting serves all four in PHP. PHP checks the caller and records the Activity. Both MCP dispatchers send their inner calls to the same API routes. PHP continues to serve tool discovery, mixed batches and public Operation reads. The socket directory in the experiment was mode 0700, the socket 0600, and PHP-FPM and Rust ran under one account. [Gateway setting](../../../../docs/reference/gateway-environment.md#rust-development-sockets)

In the matrix, the 12 writes created one Operation and one command Activity each. Each Operation succeeded through the public polling endpoint. The fixture bus observed one real `ufw.ensure_rule` order and one applied executor receipt per write. The four lists returned the expected node and rules with zero new Operations and orders. A private Rust log recorded the completed method, path, caller and status independently of PHP.

The outage probe returned `503 firewall.gateway_unavailable` for one firewall write. PHP recorded the failed Activity, and the Operation and firewall rule counts held steady. An unrelated Operation remained readable through PHP. The access probes rejected the unknown caller despite forged forwarding headers, and rejected an active caller missing an access grant. PHP recorded a single failure Activity for each. One MCP search batch read the firewall in Rust and an Operation in PHP.

## Reversing the switch

The workflow paused the disposable Rust engine and admitted an HTTP form through Rust for port 31090. The port came from the query string and the TCP protocol in the form took precedence over UDP in the query. With the Operation still queued, the workflow cleared the socket setting, rebuilt the Laravel config cache, reloaded FPM and verified that its old workers exited. PHP read the queued rule and replayed the same keyed request as Operation 14. Changing only the raw form field order produced an idempotency conflict. Resuming the same Rust engine finished Operation 14 with one applied executor receipt.

PHP then accepted a fresh protected-port allow as Operation 15. It succeeded synchronously and sent zero orders. After restoring the socket setting and reloading FPM, Rust returned the same firewall list and replayed Operation 15 with zero additional orders. Both owners rejected JSON sent as plain text with the same validation error and zero admissions.

This covers a queued Rust write during rollback and a PHP admission that completes synchronously. PHP and Rust currently use the same named JetStream consumers. A release rehearsal must show who receives each family's events and receipts, how the other PHP Operations continue, and which reconciler may recover a firewall Operation after restart. A production rollout also needs a tested handover for PHP's asynchronous firewall writes, deployed service identities and socket permissions, packaging and supervision. This instance used PHP-FPM, disposable Caddy TLS, SQLite and a private unauthenticated NATS server. The executor verified orders with a fixture signing key. The instance had no external Gateway URL. It measured neither production load nor a multi-host rollout.

The fixture starts the private listener on a fresh socket path each time. The release service must also recover the socket after an unclean exit and prove that only the trusted PHP process can submit a peer address there. For targets where the executor cannot run a firewall mutation, PHP has a Swamp execution path and this Rust build returns `503 spike.swamp_fallback_unavailable`. Account for those targets before enabling the whole family.

## Regression checks on the tested source

The scoped Gateway suite passed 134 PHP tests with 704 assertions. Pint and scoped PHPStan passed. The release Rust suite passed 58 tests, and release Clippy passed for all targets with warnings denied. The same Rust binary passed the standalone admission workflow (11 firewall scenarios plus receipt decoding) in run `43067571-8c27-42c1-8584-851908a856f0`. Run `7175f2fc-e6e1-42ef-bfe9-53d8de55cacb` checked standalone list validation over HTTP and MCP: each refusal recorded one failed Activity, and the read preserved the target state. Both regression fixtures reported zero processes left and their files were removed. The [67-case family suite](../README.md#overview) has its own earlier binary and results.

All six migration skills validated. The docs build, docs lint and Mint broken-link check passed. Mint validation reported the same two unknown `<Flow>` components and 142 warnings on the clean base and candidate. The repository task check stopped at CI planning because `spikes/` is unregistered. A release needs a maintained build and CI target for the Rust Gateway.

## Reproduce the local run

The staged bundle `/home/orbit/fw-proof/routing-normal` and native repository `repo/` are on the instance's `nested-gateway`. The PHP archive and CLI/executor fixtures derive from `78bce7ff12126d5fce1b2d4ff2fdbcbf836558c9`. The archive contains its locked vendor dependencies, the MCP manifest and the five updated Gateway source files named in the evidence. The proof uses the same release Rust binary for its private listener and engine. Staged script, executable, PHP source and fixture hashes are in the evidence packet. Source commit `c0743db2e8c1e055a2dd732d1f9b1a10cbf01c50` pins the inputs.

To restage the proof on 4225 from the pinned checkout, build with `CARGO_TARGET_DIR=/tmp/fw-routing-build cargo build --release --locked --offline` in `apps/gateway-rust`. Copy the resulting `release/orbit-gateway` into the bundle as `rust-gateway`. Stage the checkout's `start` and `probe.py` at the bundle root and the workflow under `repo/workflows/`. Copy the archived `php/` directory, including `vendor/` and the generated `resources/mcp/tools.json`, from the immutable `routing-test` bundle. Overlay these five files from the pinned checkout's `apps/gateway/`.

```text
app/Http/Middleware/HandleOperationIdempotency.php
app/Http/Middleware/RouteRustFamily.php
bootstrap/app.php
config/orbit.php
routes/api/firewall.php
```

Check the hashes against the evidence. Run Swamp as the nested repository owner `orbit` using its configured identity. Use a fresh fixture name in that repository. The native workflow starts and removes just its own namespaces, processes, private keys, database and firewall rules. Swamp and its evidence remain available there.

```sh
swamp workflow validate fw-family-ingress --json
swamp workflow run fw-family-ingress --input fixture=fw-routing-repeat --json
swamp workflow history get 25467aad-646e-4547-ab35-8ade21721d37 --json
```

The previous proof booted the Gateway with an injected fixture entry point in run `43f3bbb9-4cd2-4138-94a2-28a5b4efd1dd`. Its source and scripts are pinned by commit `699ade2e3aa2feab22235788b6d980ba845399ea`. The ordinary-Gateway proof adds routing coverage to the existing family behavior and real-UFW suites. [Original evidence](evidence.json) · [Current workflow](workflow-fw-family-ingress.yaml)

## Public firewall pass-through

The pass-through rehearsal uses the managed Unix listener and the ordinary PHP front controller. It runs allow, deny and remove through HTTP, `/mcp`, and `/mcp/search`. Each mutation retains the original peer, produces one Activity and settles after one executor order and receipt. Firewall listing uses PHP on every surface.

Stage the candidate with `bash apps/gateway-rust/swamp/routing/stage-pass-through <revision> <binary>` using the existing worker fixture artifacts. In `/home/orbit/fw-proof/pass-through/repo` on the nested Gateway, run `swamp workflow run firewall-pass-through --input fixture=wr-pt-repeat --json`. Use a fresh fixture name. The same staged repository has `fw-worker-routing` for ownership and switchback. The dashboard and legacy rehearsals reuse their own Reverb and SSH fixtures.

| Swamp run | Proof |
| --- | --- |
| `75bab24b-ade3-4146-9350-38244001e9e5` | HTTP and both MCP dispatchers, refused unknown/inactive/no-access peers, forged headers over PHP and TCP, malformed input, encoded request target, keyed replay, socket-down 503 with one redacted PHP Activity, delayed admitted reply with one Rust Activity and one executor order and receipt |
| `667ae6fe-b8c3-4ef3-9742-9f7b603a99f5` | Sole authenticated PHP bus subscriber, retained Rust Operation ownership through switchback and restart, unrelated PHP Process work, lost-start recovery |
| `3536f912-3470-4438-b996-c9973ff38737` | Existing PHP notice relay delivers the authorized dashboard's Operation and rule events through Rust admission, with public polling and one Activity per write or replay |
| `47ead7de-9b76-46b4-9130-046acb34f465` | Legacy target uses the stored SSH identity and Swamp start outbox, preserves one Activity per request and performs one native run per Operation |

[Pass-through evidence](pass-through-evidence.json)

After the broadcaster merge, the managed [broadcast parity proof](../broadcast-parity/README.md) passed on Swamp run `53bc696e-d372-4d97-ad2a-a4851672a1bc`. The real Reverb subscriber matched each passed-through firewall admission to one Rust-published Activity create/update pair. The frames arrived after the HTTP response, in PHP's order around `operation.created`. The paired run also matched replay and checked unauthorized channel access.
