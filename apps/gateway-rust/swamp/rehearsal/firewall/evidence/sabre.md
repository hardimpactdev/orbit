# Sabre firewall rehearsal

Orbit project 78, node 12, instance 4307 (`omega-fw-rehearsal`). The target was its nested app-dev Node 3. Instance creation and completion Operations were 50839 and 50842.

## Migration branch

The packaged Rust Gateway came from commit `3e89c61e40520ca6a952eece9a935625568e02f1`, Actions artifact `15784410392`. Its manifest and SHA256SUMS were checked on Sabre. Public HTTP and MCP requests entered through FrankenPHP. The existing nested Reverb service, authenticated NATS bus, PHP engine consumer, Rust worker and app-dev executor were live.

**FAIL intermittently.** Three admissions returned HTTP 500 `gateway.unhandled` before an Operation was admitted. The Rust service journal correlated these failures with their Activity rows.

| Activity | Command | Request ID | SQLite result | Rust source |
| --- | --- | --- | --- | --- |
| 50120 | firewall:remove | bbcba95d-76d2-4c8b-9a77-8cd6e5927886 | 5, database is locked | firewall.rs:946 |
| 50178 | firewall:remove | f905d0d5-abd1-4fac-8fe9-1bdf13200d9f | 517, database is locked | firewall.rs:946 |
| 50188 | firewall:allow | 7114e745-206d-4051-8400-bf3d49009961 | 5, database is locked | firewall.rs:862 |

A complete repeat passed all checks. The `engine-<id>` handles identify executor runs. Every mutation checked the Rust owner, absence of Swamp start state and a completed `ufw.ensure_rule` step on Node 3.

```text
PASS protected port  HTTP 422 firewall.protected_port
PASS invalid CIDR  HTTP 422 validation.failed
PASS allow operation  http id=399 succeeded owner=rust run=engine-399 action=ufw.ensure_rule sends=1
PASS allow  49285/tcp ALLOW on app-dev and active in firewall-list
PASS idempotency  replayed operation=399
PASS deny operation  mcp id=400 succeeded owner=rust run=engine-400 action=ufw.ensure_rule sends=1
PASS deny  49286/udp DENY on app-dev and active in firewall-list
PASS remove operation  mcp id=401 succeeded owner=rust run=engine-401 action=ufw.ensure_rule sends=1
PASS remove allow  port=49285 absent from UFW and firewall-list
PASS remove operation  http id=402 succeeded owner=rust run=engine-402 action=ufw.ensure_rule sends=1
PASS remove deny  port=49286 absent from UFW and firewall-list
PASS allow operation  http id=403 succeeded owner=rust run=engine-403 action=ufw.ensure_rule sends=1
PASS remove operation  mcp id=404 succeeded owner=rust run=engine-404 action=ufw.ensure_rule sends=1
PASS per-protocol retain  80/tcp remained, 80/udp closed, operator record removed
PASS activity  operation=399 row=50196 firewall:allow
PASS activity  operation=400 row=50200 firewall:deny
PASS activity  operation=401 row=50202 firewall:remove
PASS activity  operation=402 row=50204 firewall:remove
PASS activity  operation=403 row=50206 firewall:allow
PASS activity  operation=404 row=50208 firewall:remove
PASS Reverb  private-operation.399 operation.updated; private-orbit firewall.created/deleted rule_ids=[9, 10, 11]
PASS cleanup  fixture rules and temporary ingress assignment removed
```

## Failure classification

- **Rust defect.** The allow and remove failures above occurred while promoting a deferred SQLite read transaction to a writer. The allow, deny and remove admission paths share the reservation fix on `fix/firewall-admission-writer`.
- **Rehearsal defects.** Development runs used the public terminal status for an internal executor step, sent an explicit `any` on a store request, and created an ingress assignment before placing the Node in the same cluster. The final script checks internal step status `done`, omits the store protocol to request both protocols, and restores the Node's membership on teardown.
- **Environment.** Some attempts timed out on the SSH read of baseline UFW during high Sabre I/O pressure. Those attempts did not reach a firewall mutation.

## Fix candidate

Branch `fix/firewall-admission-writer` at `ae18dcad27038b5142f130faf73faaf19ba52ea8` was based on migration head `71e8c4deaaa45e135ba53334b3516741cc2701d5`. CI run `47231762593` passed both test shards, including `admission_reserves_the_writer_before_reading_firewall_state`, formatting, Clippy and the release build. The release artifact was `15787328687`. Both running Rust processes on the nested Gateway matched the candidate binary SHA-256 `ac8d55cf92d21aef86134ed01bc4e6a0dbefa9a74f16d3b2c375e363dea3a0dd`.

**PASS on Sabre.** The unchanged rehearsal ran through the fixed Rust HTTP process and worker. PHP and executor versions were held constant.

```text
PASS protected port  HTTP 422 firewall.protected_port
PASS invalid CIDR  HTTP 422 validation.failed
PASS allow operation  http id=405 succeeded owner=rust run=engine-405 action=ufw.ensure_rule sends=1
PASS allow  49285/tcp ALLOW on app-dev and active in firewall-list
PASS idempotency  replayed operation=405
PASS deny operation  mcp id=406 succeeded owner=rust run=engine-406 action=ufw.ensure_rule sends=1
PASS deny  49286/udp DENY on app-dev and active in firewall-list
PASS remove operation  mcp id=407 succeeded owner=rust run=engine-407 action=ufw.ensure_rule sends=1
PASS remove allow  port=49285 absent from UFW and firewall-list
PASS remove operation  http id=408 succeeded owner=rust run=engine-408 action=ufw.ensure_rule sends=1
PASS remove deny  port=49286 absent from UFW and firewall-list
PASS allow operation  http id=409 succeeded owner=rust run=engine-409 action=ufw.ensure_rule sends=1
PASS remove operation  mcp id=410 succeeded owner=rust run=engine-410 action=ufw.ensure_rule sends=1
PASS per-protocol retain  80/tcp remained, 80/udp closed, operator record removed
PASS activity  operation=405 row=50225 firewall:allow
PASS activity  operation=406 row=50229 firewall:deny
PASS activity  operation=407 row=50233 firewall:remove
PASS activity  operation=408 row=50235 firewall:remove
PASS activity  operation=409 row=50237 firewall:allow
PASS activity  operation=410 row=50239 firewall:remove
PASS Reverb  private-operation.405 operation.updated; private-orbit firewall.created/deleted rule_ids=[12, 13, 14]
PASS cleanup  fixture rules and temporary ingress assignment removed
```

A second consecutive run against the same candidate also passed.

```text
PASS protected port  HTTP 422 firewall.protected_port
PASS invalid CIDR  HTTP 422 validation.failed
PASS allow operation  http id=411 succeeded owner=rust run=engine-411 action=ufw.ensure_rule sends=1
PASS allow  49285/tcp ALLOW on app-dev and active in firewall-list
PASS idempotency  replayed operation=411
PASS deny operation  mcp id=412 succeeded owner=rust run=engine-412 action=ufw.ensure_rule sends=1
PASS deny  49286/udp DENY on app-dev and active in firewall-list
PASS remove operation  mcp id=413 succeeded owner=rust run=engine-413 action=ufw.ensure_rule sends=1
PASS remove allow  port=49285 absent from UFW and firewall-list
PASS remove operation  http id=414 succeeded owner=rust run=engine-414 action=ufw.ensure_rule sends=1
PASS remove deny  port=49286 absent from UFW and firewall-list
PASS allow operation  http id=415 succeeded owner=rust run=engine-415 action=ufw.ensure_rule sends=1
PASS remove operation  mcp id=416 succeeded owner=rust run=engine-416 action=ufw.ensure_rule sends=1
PASS per-protocol retain  80/tcp remained, 80/udp closed, operator record removed
PASS activity  operation=411 row=50244 firewall:allow
PASS activity  operation=412 row=50249 firewall:deny
PASS activity  operation=413 row=50251 firewall:remove
PASS activity  operation=414 row=50253 firewall:remove
PASS activity  operation=415 row=50255 firewall:allow
PASS activity  operation=416 row=50257 firewall:remove
PASS Reverb  private-operation.411 operation.updated; private-orbit firewall.created/deleted rule_ids=[15, 16, 17]
PASS cleanup  fixture rules and temporary ingress assignment removed
```
