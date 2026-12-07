# Orbit Omega Swamp proofs

Cases live in `swamp/proof/<family>/<command>.cases.yaml` and run through `swamp/proof/runner/runner.py` inside an
Omega fan-out clone (`dev/fanout/omega-clone.sh`, `dev/fanout/fanout-proof.sh`), never against the standing Omega
Gateway or the running Orbit.

Ported from `hardimpactdev/orbit` (`feat/gateway-rust-migration`: `swamp/proof/runner/*`, `swamp/proof/batches.yaml`,
`swamp/proof/<family>/*.cases.yaml`) and `hardimpactdev/orbit-omega-panel-old` (`review/first-pass/*`,
`scripts/check/*`), adapted to Orbit Omega's Gateway -> NATS -> agent architecture (HTTP API + MCP, no PHP CLI,
no Reverb, no WireGuard-era or Swamp-Club plumbing).

## Running proofs on a fan-out clone

Validate plans (no fleet needed):

```sh
python3 swamp/proof/runner/runner.py plan --file swamp/proof/mcp/tools.cases.yaml
python3 -m unittest discover -s swamp/proof/runner/tests
```

Run one command on a fan-out clone (from Beast, Shark or Sabre):

```sh
dev/fanout/fanout-proof.sh --host beast <clone> proof-mcp -- \
  python3 swamp/proof/runner/runner.py job mcp:tools
```

Run all slice 4 families on a clone:

```sh
dev/fanout/fanout-proof.sh --host beast <clone> proof-slice4 -- \
  python3 swamp/proof/runner/runner.py slice --families mcp,conn,env,github,node,instance,project
```

Swamp workflows in `swamp/workflows/workflow-proof-verify.yaml` and `swamp/workflows/workflow-proof-slice4.yaml`
wrap these commands for Swamp execution across Beast, Shark and Sabre fan-out clones.
