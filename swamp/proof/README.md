# Orbit Omega Swamp proofs

Cases live in `swamp/proof/<family>/<command>.cases.yaml` and run through `swamp/proof/runner/runner.py` inside an
Omega fan-out clone (`dev/fanout/omega-clone.sh`, `dev/fanout/fanout-proof.sh`), never against the standing Omega
Gateway or the running Orbit.

Ported from `hardimpactdev/orbit` (`feat/gateway-rust-migration`: `swamp/proof/runner/*`, `swamp/proof/batches.yaml`,
`swamp/proof/<family>/*.cases.yaml`) and `hardimpactdev/orbit-omega-panel-old` (`review/first-pass/*`,
`scripts/check/*`), adapted to Orbit Omega's Gateway -> NATS -> agent architecture (HTTP API + MCP, no PHP CLI,
no Reverb, no WireGuard-era or Swamp-Club plumbing).

## Running proofs on a fan-out clone

Run the fleet with the base's serving node configuration. The runner sends API and MCP requests from the inner `gateway` guest, including Operation polls. The Gateway registers that guest at `10.232.2.11` on startup, and the serving node has access across the fleet. Use `as: app-dev` or `as: app-prod` to exercise another guest's address and grants. The base records those addresses when it enrolls the app nodes.

Validate plans (no fleet needed):

```sh
python3 swamp/proof/runner/runner.py plan --file swamp/proof/mcp/tools.cases.yaml
python3 -m unittest discover -s swamp/proof/runner/tests
```

Run one command or one family on a fan-out clone (from Beast, Shark or Sabre):

```sh
dev/fanout/fanout-proof.sh --host beast <clone> proof-mcp -- \
  python3 swamp/proof/runner/runner.py job mcp:tools

dev/fanout/fanout-proof.sh --host beast <clone> proof-node -- \
  python3 swamp/proof/runner/runner.py family node
```

Run read-only cases against the standing fixture clone (`omega-fixture`) on Beast without resetting or mutating it:

```sh
python3 swamp/proof/runner/runner.py family gateway --clone omega-fixture --read-only
python3 swamp/proof/runner/runner.py slice --families gateway,operation,node,database,websocket,route,process,instance --clone omega-fixture --read-only
```

Cases whose feature is not built yet carry `pending: <reason>` and are reported in plans and verdict JSON without failing a run.

Run all slice 4 families on a clone:

```sh
dev/fanout/fanout-proof.sh --host <clone-host> <clone> proof-slice4 -- \
  python3 swamp/proof/runner/runner.py slice --families mcp,conn,env,github,node,instance,project
```

Run the slice with the current Gateway and agent release binaries. Use a clean fan-out clone with `base` snapshots for the
inner guests and their attached storage volumes. Each batch restores both sets of snapshots.

For the realtime cases, enable a NATS WebSocket listener inside the clone and point `ORBIT_REALTIME_URL` at it. Both `gateway` and
`app-prod` must be able to reach it so the suite can check that a grant only works from the address that obtained it.

Use the clone without GitHub App credentials. The unconfigured-App refusal runs in this suite. The installed-App token and
private repository credential helper checks are reserved for the live proof and report their prerequisites in the verdict.

Swamp workflows in `swamp/workflows/workflow-proof-verify.yaml` and `swamp/workflows/workflow-proof-slice4.yaml`
wrap these commands for Swamp execution across Beast, Shark and Sabre fan-out clones.

## Slice 5

Run Slice 5 with Python and PyYAML. `slice5.txt` lists the 37 ported suites and the additional Charter contract suites.
The runner assigns each suite to one of Beast, Sabre, and Shark. Use `--plan` to see the assignment.

Create a fresh `omega-s5-proof-*` fan-out clone on each host. Install the same Gateway and agent revision across the three
clones. Take `base` snapshots of the inner guests and both attached Instance pools after installing the runtime. The runner
requires a clone marker, the local Incus remote, and the isolated guest addresses. It checks Ubuntu 26.04 on the outer clone
and on the two managed app guests. The copied base supplies the inner test Gateway.

If `dpkg --audit` reports a damaged package in the copied app-dev guest, repair the guest before taking its `base` snapshot.
The Tool cases expect APT to leave packages outside the requested Tool alone.

For the native updater case, build `orbit-gateway` from the exact clone runtime commit with `ORBIT_GATEWAY_BUILD_COMMIT`
set to that full SHA. Use the host build wrapper on Beast or Shark. Copy the executable into `/home/agent/s5-gateway-build`
in the clone assigned `gateway:release:deploy`. The case stages and runs that binary from the clone Gateway's release layout.
Build the same source with the fixture stamp `cccccccccccccccccccccccccccccccccccccccc` and copy it to
`/home/agent/s5-gateway-candidate` to exercise the successful release and manual rollback.

From the host checkout, run each shard with the corresponding host and clone name:

```sh
dev/fanout/fanout-proof.sh --host beast omega-s5-proof-example slice5 -- \
  python3 swamp/proof/runner/runner.py slice5 --host beast \
  --evidence /home/agent/slice5-evidence --verdict /home/agent/slice5-evidence/summary.json
```

Save the summary, per-suite verdicts, and case receipts before disposing of the clones. An `unrun`, `waiting`, or `pending`
case cannot count as a pass. Use `--suite family:command` on the assigned host for a focused rerun.
