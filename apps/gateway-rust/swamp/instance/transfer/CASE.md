# Transfer a host checkout within a Cluster

Run `./run-proof php` for the stock PHP leg. Run `./run-proof rust` with `MIG_TRANSFER_GATEWAY`, `MIG_TRANSFER_AGENT`, and `MIG_TRANSFER_NATS` pointing to the rebuilt worker, rebuilt agent, and pinned NATS server.

The launcher copies the nested Gateway and app-dev Node onto a disposable bridge. The source also serves as Cluster Router. The destination runs its own SSH, systemd and Caddy. The launcher checks disk usage against 75% and holds `/run/lock/mig-instance-fleet-proof.lock` through teardown.

The fixture uses an active host checkout with a private Route and no Processes. It installs the initial Caddy configuration from the Gateway's renderers. The workflow submits Transfer once, observes its terminal owner and result, and checks that the original Instance ID and Route survive. It also checks the destination's checkout, untracked bytes, private environment and TLS site. The launcher deletes its copies and bridge before emitting evidence.

The source environment contains a synthetic sentinel. Stock Transfer resets its shell positional arguments before invoking tar, which loses the requested environment exclusion. The Rust archive omits the protected path. Both workflows must render the destination environment from its stored values.

The stock Process control workflow disables boot for an active systemd unit and checks for an inactive unit. A stock fixture with a running host Process failed that check. The paired success case uses a checkout with no Processes.

Run `./run-archive-transport <worker-test-executable>` to prove the Rust archive relay by itself. That check uses the two existing app Nodes with fixture-only SSH credentials and verifies digest, file permissions and cleanup.
