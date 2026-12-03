# Rehearse shared worker ownership

## Firewall and Process handover

On the nested Gateway, run `c2dad4c5-ab6c-439b-8b70-e7828fb0b94c` passed 23 steps and 11 assertions. Firewall and signed systemd Process writes drained in both directions. The workflow restarted the PHP subscriber, PHP start queue and Rust worker at different points. A PHP Process start completed while the Rust worker was offline. The Rust worker also recovered a committed firewall write whose ingress deliberately omitted the start publish. All seven admitted Operations succeeded, released their locks and retained their IDs on keyed replays. The tap counted one executor order and one applied receipt per Operation. Cleanup removed the disposable fixture. [Run observations and staged hashes](handover-evidence.json)

The Process legs use the existing `ORBIT_RUST_HOST_CONTROL` setting. The Rust Stop case checks the locked engine graph while the PHP start queue is paused. The PHP Start case admits with the setting cleared, then restarts the PHP queue with the setting enabled.

## Earlier firewall rehearsal

On Beast instance 4225, the ordinary PHP Gateway admitted three public HTTPS Operations against one SQLite database. Its Laravel database queue started PHP Operations. One PHP machine-bus subscriber handled both JetStream durable delivery subjects and the executor auth callout. PHP delivered work for an Operation marked `state.engine.owner=rust` to the separate Rust worker over a Unix socket.

| Public Operation | Native observation |
| --- | --- |
| Rust `firewall.allow` #2 | The start redelivered while the worker was offline. The Operation stayed queued across the switch back to PHP. On restart Rust sent one order. A second worker outage left its applied receipt pending. The next restart finished #2, the public retry returned #2 and the target served HTTP 200 on port 8443. |
| PHP `process.start` #3 | While #2 was queued and the Rust worker offline, one PHP order enabled and started the disposable service. The real systemd unit recorded one start. The public retry returned #3. |
| PHP `firewall.remove` #4 | After rollback, with the Rust worker offline, one PHP order removed the IPv4 and IPv6 rules. Port 8443 timed out again and the service still recorded one start. |

The rehearsal passed 15 workflow steps, including seven native assertions. It recorded one unacknowledged, redelivered message at each outage, then zero pending acknowledgements on both durables. An unregistered source received a NATS authorization refusal. Cleanup removed the test processes, delegated systemd scope, data and disposable keys. The nested host's IPv4, IPv6 and UFW file fingerprints matched before and after the run. [Step evidence, observations, hashes and native run ID](worker-evidence.json)

## Checks on the tested source

The PHP engine and public family routing suites passed 407 tests with 1,368 assertions. The release Rust suite passed 60 tests. Scoped PHPStan, Pint, release Clippy, both migration skill validators and documentation lint passed. The repository task check stopped during CI planning because `spikes/` is unregistered. All eight PHP runtime files that differ between the fixture's starting archive and source `55730198ad` matched the staged hashes.

A separate private-socket check used seeded SQLite rows on the same Rust binary. Cancellation before dispatch ended the Operation with zero sends. A previously completed step kept its success when cancellation arrived. A late receipt on a timed-out Operation kept its timeout and left the open step unchanged. The worker refused an unmarked row, identified a malformed executor line with HTTP 422 and returned HTTP 404 for a public firewall route on its private socket. These checks exercised the worker directly. The native run above exercised admission and actual Node execution.

The public Operation polling result and target effect were verified. PHP's Operation and firewall projections also broadcast changes when a websocket role is active. The Rust spike currently writes the records without those broadcasts. A release must account for dashboard push updates and Nodes that rely on the PHP Swamp execution path. [PHP firewall projection](../../../../apps/gateway/app/Domain/Firewall/FirewallIntentProjection.php) · [Operation broadcasts](../../../../apps/gateway/app/Domain/Operations/OperationStore.php)

## Repeat on 4225

The runner uses the existing read-only `int-78bce7ff1212` artifact bundle and the staged ordinary Gateway PHP archive under `/home/orbit/fw-proof/routing-normal/php` on `nested-gateway`. The stage script overlays the source files from the current checkout into a private copy. Supply the release binary built from the same source. Choose a fresh fixture name matching the workflow input pattern.

```bash
w=spikes/laravel-rust-queue/swamp/worker-routing
"$w/stage" /tmp/fw-worker-cargo/release/orbit-gateway-laravel-rust-queue
"$w/swamp" workflow validate fw-worker-routing --json
"$w/swamp" workflow run fw-worker-routing --input fixture=wr-rehearsal --json
"$w/swamp" workflow history get 8563d202-31e7-4178-a134-6ae6a5a0d232 --json
```

The target has a private root, PID, network, mount and cgroup namespace and its own systemd manager. UFW, systemd, the Orbit executor, NATS server, PHP worker and PHP/FPM HTTPS front door all execute their normal programs. The tap observes orders and receipts on core subjects and opens an ephemeral ENGINE reader. The single PHP connection owns both durable delivery subjects. NATS authenticates the receipt publisher and restricts its subjects. The Gateway signs the executor orders. The experiment covers one executor, local SQLite, the database queue and controlled process interruption. Production supervision, multi-node failover and Redis/Horizon deployment remain untested.
