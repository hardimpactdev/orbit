# Executor proof round trip

Run `fixture-noop-one-round-trip` once per leg, in an isolated native Swamp repository on Beast 4225. The PHP leg uses stock `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`. The candidate uses the matched PHP release based on `12e31ef8ce39ace868fe9f44cd52f7fceba54c3a` plus the executor proof changes and its matching Rust ELF. Use the same configured wait bound and identical observer and executor releases on both legs.

The approved source is R1 commit `765903388a81f7881e2ce1b8f03a6dd7bc8adc1d`, chart blob `7364aab43d18052af1440d4edafe1d07509da171`, and brief blob `3c69bde452d386c521a87b78b1701e42a28cd6ea`.

The run requires two equivalent disposable fixture leases with live, pre-enrolled target executors. Each lease needs a dedicated Gateway database and Valkey, an authorized observer and Agent View listener, and one stable serving Reverb. Keep all fixture credentials local to the owning guest. The fixture Gateway's proof key must already match the target's pinned key.

Place `fixture.py` in the owner-only job directory at `harness/fixture.py`. Each leg has a private `php/` or `rust/` directory in that job. In its mode-0600 `lease.json`, set both `fixture` and `project` to `executor-proof-4225-10ca914a-php` or `executor-proof-4225-10ca914a-rust`. Set `gateway` and `target` to the project name followed by `-gateway` and `-target` respectively, and include the numeric `node` ID. The `source` and `probe` fields name the release checkout and `probe.php` inside the Gateway guest. The Rust lease supplies the release commit in `candidate`, the active systemd unit in `worker_unit`, and the released digest in `binary_sha256`. Its Gateway configuration points at the private worker socket. Place the fixture owner's executable `retire` in each leg's directory. It takes the lease's fixture name and removes its dedicated guests, network, and project. [Private fixture provisioning](provisioning.md)

Stage the harness files in the job directory. The host launcher uses `incus exec` to validate and run the workflow under the managed Swamp identity in the shared Gateway. Each run has an owner-only directory with two mode-0600 FIFOs. The Swamp step sends one leg marker and receives redacted results. The host verifies the marker, runs its fixed local fixture action once and checks teardown. The workflow asserts the observations and cleanup. The launcher's `handshake` mode checks the transport without an executor order.

```bash
python3 "$proof_job/harness/run-leg.py" "$proof_job" php handshake
python3 "$proof_job/harness/run-leg.py" "$proof_job" php run
python3 "$proof_job/harness/run-leg.py" "$proof_job" rust run
```

Keep the two run IDs, assertions, source and binary pins, and redacted step observations. The Gateway observation counts successful signed order broadcasts, Valkey pushes and waiter pop attempts. The source binds one signer call to each broadcast and one waiter invocation to each round trip. The authenticated listener and matched journal establish relay participation. Compare host state from the target's service invocation IDs, network and firewall state, and the executor configuration file metadata.


## Public HTTP and MCP pair

The public pair creates disposable network and mount namespaces on the nested Gateway. It pins the published executor from the original proof and runs the binary with only the proof family enabled. A fixture client authenticates as the target agent, passes each Reverb order to the binary through its stock relay, and returns the signed-order receipt lines to Reverb. The ordinary Gateway Agent View listener records the result and wakes the waiting request in Valkey. The fixture runs the ordinary Gateway through HTTP and MCP and compares its private Orbit subscriber frames across PHP and Rust.

From the checkout root, provide the published executor binary from the provisioning guide and the pinned NATS server. The launcher checks the executor digest and NATS version and removes both fixtures after the pair.

```bash
SPIKE_NATS_BIN=/path/to/nats-server SPIKE_EXECUTOR_BINARY=/path/to/orbit-executor \
  apps/gateway-rust/swamp/node/role_add/run-live.sh executor_proof live
```
