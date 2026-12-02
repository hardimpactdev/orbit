# Private route.create on Beast 4225

The approved chart blob is `050aa7a140d8d106f47dc02a3839c4bda197edfb`. One ordinary HTTP POST creates a Route for an active static checkout under the Node's private TLD. Initially DNS resolves and the site is unserved. Both operations reached `succeeded`, with Route 1 active on Instance 1. Independent clients used private DNS, normal SNI and the fixture CA to get HTTP 200 without redirects and the same exact body SHA-256 `164995745acd2d4009f8ca40b1dbe39f0c79e5c23f8533d08f997c06abe28c48`.

| Owner | Native Swamp run | Signed orders and correlated receipts | HTTP 202 to first terminal read |
|---|---|---:|---:|
| PHP | `25e53e8d-dbe3-44f2-8e05-db77d5341cbe` | 19 and 19 | 3,357 ms |
| Rust | `56efe35f-1bf3-4162-94cb-c283334c1bb8` | 19 and 19 | 4,403 ms |

[PHP observations](php.json) · [Rust observations](rust.json) · [Source, artifacts, and failed native attempts](manifest.json)

All 63 Rust Gateway unit tests passed from an exact archive of `fb9f79f8b30b1340cc763bcc546808ae269dcfdf`, which includes the final CSR fix. Run `cargo test --offline --locked --release --bin orbit-gateway-laravel-rust-queue` from the spike crate. [Exact-source test log](rust-fb9f79-tests.log)

Stock source `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`. Candidate source `fb9f79f8b30b1340cc763bcc546808ae269dcfdf`, release SHA-256 `77b55b1b819f8a546d96790fa114bc7dcbc4db5c641de924febfcec1ab6bb7cc`. Both ran the legacy Laravel front controller and private SQLite, NATS, CA and executor in disposable namespaces. The PHP durable subscriber delivered the candidate run's events and receipts to the Rust worker by recorded owner. Rust reserved the Route, target, Operation and hold and bound steps in one transaction. PHP's existing read-only publication renderer supplied the private snapshot before Rust admission. The candidate rejects an observed Caddyfile digest that has drifted since that capture. The Node kept its leaf key. The Gateway signed the CSR and made its one TLS readiness check. The client content check ran in Swamp.

Each fixture cleaned up with `left=0`. The unmodified stock and candidate native histories remain in the private repository on `nested-gateway`. The single paired observation includes a 500 ms polling interval and Swamp job overhead. It establishes this fixture's serving and execution parity. It gives no general latency estimate. Optional pools and alternate Route shapes, MCP and dashboard behavior, multi-node hold contention and deployed rollout are outside this run.
