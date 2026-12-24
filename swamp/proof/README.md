# Orbit Swamp proofs

Declarative proof cases live in `swamp/proof/<family>/<command>.cases.yaml` and run through `swamp/proof/runner/runner.py`
inside a disposable fan-out clone (`dev/fanout/fanout-proof.sh`), never against a live production Orbit Gateway.

Every current Orbit operation — core and extensions (`ai-router`, `analytics`, `conn`, `documents`, `factory`, `metrics`,
`tasks`, `vault`) — must be declared and exercised in `swamp/proof/`. Never remove proofs for active operations; only
remove a proof spec when the underlying operation itself is retired from Orbit.

## Validating the suite (no fleet needed)

Run all runner unit tests and validate every `.cases.yaml` file against `swamp/proof/batches.yaml` and `docs/openapi.json`:

```sh
python3 -m unittest discover -s swamp/proof/runner/tests -v
python3 swamp/proof/runner/runner.py validate
```

Inspect a single command's execution plan without a fleet:

```sh
python3 swamp/proof/runner/runner.py plan --command mcp:tools
python3 swamp/proof/runner/runner.py plan --file swamp/proof/gateway/status.cases.yaml
```

## Running proofs on a fan-out clone

Run the fleet with the base's serving node configuration. The runner sends API and MCP requests from the inner `gateway`
guest, including Operation polls. The Gateway registers that guest at `10.232.2.11` on startup, and the serving node has
access across the fleet. Use `as: app-dev` or `as: app-prod` to exercise another guest's address and grants. The base
records those addresses when it enrolls the app nodes.

Run one command or one family on a fan-out clone (from Beast, Shark, or Sabre):

```sh
dev/fanout/fanout-proof.sh --host beast <clone> proof-mcp -- \
  python3 swamp/proof/runner/runner.py job mcp:tools

dev/fanout/fanout-proof.sh --host beast <clone> proof-node -- \
  python3 swamp/proof/runner/runner.py family node

dev/fanout/fanout-proof.sh --host beast <clone> proof-node-agent-remove -- \
  python3 swamp/proof/runner/runner.py job node:agent:remove
```

`swamp/proof/node/add.cases.yaml` (`adopt-serving-host-in-place`) and `swamp/proof/node/agent-remove.cases.yaml` (`node:agent:remove`) exercise adopting Technician onto the inner `gateway` guest in place (with `harden_ssh` defaulting to `false` and WireGuard unmanaged) and returning it to agentless (removing the agent unit, env/nkey/state, and the `inet orbit_firewall` table).

The guests share one LAN and register their LAN addresses as `wireguard_ip`, so none has a private interface. A case
that needs one, such as a `mail-dev` holder that serves another node, starts its setup with
`private_network: {nodes: [app-dev, app-prod]}`. It gives both an `orbit` interface with the address each registered, on
a network of their own, and removes it at cleanup. Their firewalls and the agent's bind rules stay as they are.

A case that creates an Instance needs a verified Station release on its node: promote one in the inner Gateway first.

Run read-only cases against a standing fixture clone without resetting or mutating it:

```sh
python3 swamp/proof/runner/runner.py family gateway --clone <fixture-clone> --read-only
python3 swamp/proof/runner/runner.py slice --families gateway,operation,node,database,websocket,route,process,instance --clone <fixture-clone> --read-only
```

A read-only API step uses GET, HEAD, or OPTIONS and expects `request: none`. Run write methods and MCP proofs on a disposable clone. A failed assertion in `act` stops the case before it sends another request.

After each batch's reset and setup, immediately before its cases, the runner attests the fleet. It hashes
`/proc/<MainPID>/exe` of `orbit-gateway.service` and of `orbit-agent.service` on each participating app node, compares
them with the staged builds, and records every node's active roles. Each case receipt's `proof` holds that evidence, the
case's deterministic fixture digest (its expanded definition, batch setup and runner inputs) and the run's identity. The
verdict JSON lists the selected cases' digests. A stale binary or unobservable evidence, such as `MainPID` 0, leaves the
batch's cases `unrun` with cause `infrastructure`.

`case ID --negative` first runs the positive case as a control, or reads a control receipt passed with `--control`. It
runs the negative candidate only when a new attestation matches the control: the same fixture digest, participating
nodes, role placement and running binaries. Without that match the candidate is refused as `unrun` with cause
`infrastructure`. That outcome is never a product regression and never a passing negative proof.

Cases whose live topology prerequisites cannot be met inside the 3-guest inner clone carry `pending: <reason>` and are
reported in plans and verdict JSON without failing a run.

Run all Slice 4 families on a clone:

```sh
dev/fanout/fanout-proof.sh --host <clone-host> <clone> proof-slice4 -- \
  python3 swamp/proof/runner/runner.py slice --families mcp,conn,env,github,node,instance,project
```

Run the slice with the current Gateway and agent release binaries. Use a clean fan-out clone with `base` snapshots for
the inner guests and their attached storage volumes. Each batch restores both sets of snapshots.

For the realtime cases, enable a NATS WebSocket listener inside the clone and point `ORBIT_REALTIME_URL` at it. Both
`gateway` and `app-prod` must be able to reach it so the suite can check that a grant only works from the address that
obtained it.

Use the clone without GitHub App credentials. The unconfigured-App refusal runs in this suite. The installed-App token
and private repository credential helper checks are reserved for the live proof and report their prerequisites in the
verdict.

Swamp workflows in `swamp/workflows/workflow-proof-verify.yaml`, `swamp/workflows/workflow-proof-slice4.yaml`, and
`swamp/workflows/workflow-proof-slice6-prod.yaml` wrap these commands for Swamp execution across Beast, Shark, and Sabre
fan-out clones.

## Sharded multi-host runs (`slice5`)

`slice5.txt` lists the sharded proof suites assigned across Beast, Sabre, and Shark. Use `--plan` to see the assignment.

Create a fresh disposable proof clone (`orbit-s5-proof-*`) on each host. Install the same
Gateway and agent revision across the three clones and take `base` snapshots of the inner guests and both attached
Instance pools. The runner requires a clone marker, the local Incus remote, and the isolated guest addresses, and checks
Ubuntu 26.04 on the outer clone and managed app guests.

If `dpkg --audit` reports a damaged package in the copied `app-dev` guest, repair the guest before taking its `base`
snapshot. The Tool cases expect APT to leave packages outside the requested Tool alone.

For the native updater case (`gateway:release:deploy`), build `orbit-gateway` from the exact clone runtime commit with
`ORBIT_GATEWAY_BUILD_COMMIT` set to that full SHA, and copy the executable into `/home/agent/s5-gateway-build` in the
assigned clone. Build the same source with the fixture stamp `cccccccccccccccccccccccccccccccccccccccc` and copy it to
`/home/agent/s5-gateway-candidate` to exercise the successful release and manual rollback.

From the host checkout, run each shard with the corresponding host and clone name:

```sh
dev/fanout/fanout-proof.sh --host beast <clone> slice5 -- \
  python3 swamp/proof/runner/runner.py slice5 --host beast \
  --evidence /home/agent/slice5-evidence --verdict /home/agent/slice5-evidence/summary.json
```

Save the summary, per-suite verdicts, and case receipts before disposing of the clones. An `unrun`, `waiting`, or
`pending` case cannot count as a pass. Use `--suite family:command` on the assigned host for a focused rerun.
