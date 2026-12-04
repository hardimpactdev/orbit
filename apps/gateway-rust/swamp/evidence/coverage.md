# Coverage of the firewall.allow native proofs (batch b1)

## The batch and its pins
- **Batch:** run `efb4b6db-511d-459b-abfd-6a99154db78a` of `fw-proof-all`, CLI exit 0, 2026-12-01 11:43:56–11:45:19 UTC.
- **Source commits:**
  - proof YAML and fixture: `6442d68d60763470bb2fb8aa108b88ed6f277afc`;
  - binaries: `8d12a786d317ed5ed0b9ad7d523fbb85e16ef377`. The fixture's `artifacts/manifest.json` records the Gateway `32721c25…`, `orbit-agent` `6f2d7870…` and nats-server v2.15.2 `33f3fe3f…`.
- **Chart:** `docs/cli/firewall/allow.mmd`, revision 2, blob `bea4977e813645b848bdd7b9261a7bfefee3e974`.
- **Records:** `batch-b1.json`, written by `record.py` from Swamp's own run records.

## Where it runs
The batch runs in the `nested-gateway` container of instance 4225, as user `orbit`, with that service's own Swamp identity.
- **Swamp:** the pinned `20261114.210101.0-sha.537e03d1`.
- **State:** a separate repository, `/home/orbit/fw-proof/repo`, with its own `.swamp` datastore.
- **Untouched:** the service's `/home/orbit/orbit/swamp` repository, its serve and its workers.

## What each workflow run gets to itself
- **Namespaces:** the fixture's own network, mount and PID namespaces. Its PID 1 is `fixture/holder.sh`, and killing it ends every process of the fixture.
- **Broker and bus:** its own nats-server and JetStream store (`<fixture>/nats`), with the streams ORDERS, RECEIPTS, ENGINE, KV_CONTENT and KV_NODES and the consumers `node-2`, `gateway-engine` and `gateway-receipts`. Subjects and ports are the same in every fixture; they never meet, because each fixture has its own network.
- **Database:** its own SQLite file. The schema was migrated once from this checkout and is copied in at `fx up`.
- **Signing key:** its own test key, generated at `fx up`.
- **Target:** its own network and mount namespaces, an overlay root on a tmpfs, and its own ufw/iptables-nft and executor.
- **Process ownership:** only `fx` starts and stops the fixture's processes. `fx down` kills PID 1 and counts the processes left; every run asserts `left=0`.
- **Overlap seen in native history:**
  - In batch b1, the four child runs started within 20 ms of each other (11:43:56.338–.357) and ran together until 11:44:15. The standalone negative run `831cf268` (11:43:59–11:44:16) overlapped all of them.
  - Earlier, `fw-proof-admission` `6a2e7fd4` (11:31:28–11:31:52) overlapped `fw-proof-reference` `1987a582` (11:31:31–11:31:48).
  - In that earlier pair, each fixture's database holds only its own Idempotency-Keys: `adm-1` has k-success, k-repeat and k-ssh; `ref-3` has allow-http-ref-3. Their network namespaces differ (`net:[4026535281]` against `net:[4026545478]`).

## Cases
All 21 are `passed` in batch b1, each by the native asserts of its own job. The verdicts and observed values are in `batch-b1.json`.

| Case | Workflow / job | Decisive verdict step |
| --- | --- | --- |
| allow-http | fw-proof-reference / allow-http | only the allowed source connects (plus 8 more) |
| retry-key … busy-node (11) | fw-proof-admission / one job per case | the step named after the case |
| executor-offline, inactive-firewall | fw-proof-node / one job per case | `executor-offline`; `inactive-firewall` and nothing changed and ufw stays inactive |
| D1 … D7 | fw-proof-recovery / one job per case | D*a … D*g |

## Failure visibility and reruns
- **Deliberate failure:** `831cf268-bc88-44fd-a87d-899c72e1cfd0` (`fw-proof-reference`, fixture `neg-1`, `expect_gateway_code=000:28`, CLI exit 1). It failed at "only the allowed source connects"; its fixture-down still ran and asserted `left=0`.
- **Real failures that stay in history:**
  - `1c71022e` (reference): every probe went through the host's HTTP proxy. Fixed with `--noproxy` and proxy-free `fx in`.
  - `a13dda6d` (node): a newline broke an output, and the inactive-firewall job ran without a restored executor. Fixed with an exact output and a gate on the restoration.
- **Reruns:** `fw-proof-reference` passed on fixtures ref-2, ref-3 and ref-b1. `fw-proof-node` passed on node-2 and node-b1. `fw-proof-recovery` passed on rec-1 and rec-b1.

## allow-http against the cases file's `new-restricted-allow`

| Original expectation | Native reference | Status |
| --- | --- | --- |
| blocked-port fixture: control reachable, port blocked from all sources | `probes-before` from 10.231.0.1 and 10.231.1.1 (fixture IPs standing in for `gateway` and `app-prod`) | observed |
| `cli firewall:allow … expect exit 0, status succeeded` | the HTTP request itself (202), then `operation:show` succeeded; no CLI is involved | observed over HTTP; CLI not exercised |
| probe gateway connects; app-prod blocked; control from all | `probes-after` | observed |
| `record` through `firewall:list` | SQLite `firewall_rules` read (the Rust Gateway has no `firewall:list`) | observed through the database, not `firewall:list` |
| `ufw` rows: the allow above the deny | the target's own `ufw status numbered` | observed |
| `unchanged since act except port` (ufw, firewall_records, operations, listeners) | the target's ufw rows other than the port, equal before and after | partial: ufw rows only |
| `doctor drift: 0` | none | not observed |
| negative: delete the row, gateway-connects must fail | `negative` | observed |

## The retired Bash runner's checks
The Bash runner, `bin/firewall-e2e.sh` with `bin/firewall-netns.sh`, was retired after batch b1; git history keeps it.
Its asserted checks are covered as follows.

**The 21 named cases** are native in batch b1. After the cleanup, each workflow ran again on its own (proof commit:
the cleanup commit):
- reference `9eefa33d-757f-4676-8e05-169debe2fa44`
- admission `c222408b-3a90-44ee-b591-1834d8c8ce5d`
- node `57a39d8c-6bda-48c7-8f82-4c3254daa5cf`
- recovery `fa68b9fb-e0f1-4c6a-8d76-d50d92d0afb1`

**Moved into the native workflows:**

| Legacy check | Native step | Observed |
| --- | --- | --- |
| isolation | `fw-proof-reference` / `the fixture is isolated` | `harness_private=true target_private=true target_links=lo,vt target_root=overlay` |
| host unchanged | `fw-proof-reference` / `the host firewall is unchanged`, comparing `host firewall before` (read before `fx up`) with `host firewall after` (read after `fx down`) | `tables=1bbfdec03c11eb3c etc_ufw=cb5c05f82b2e534d usr_sbin_ufw=fd2b83d912ebaff2` both times |
| a deadline after the run sends nothing | `fw-proof-reference` / `the deadline after the run sends nothing` | `deadlines=1 orders=1 terminated=0` |
| every receipt decoded as the shared Receipt | `every receipt decoded as the shared Receipt`, in its own job before the fixture goes; D1–D7 also check `one-order` = `1:0` | admission `2 2 0` and node `4 4 0` (on the bus, consumed, terminated) |

The host-unchanged check is broader than the legacy one, which only checked that `/etc/ufw` and `/usr/sbin/ufw` were
absent on a host without ufw. The native check digests the host's IPv4 and IPv6 tables, without comments or counters,
and the content of both paths, absent or not. The nested Gateway has ufw itself.

**Kept as historical, printed only:**
- the correlation dump of every run;
- "the executor's view" log lines.
Neither was asserted. The ported correlation is allow-http's `receipt_id_is_nonce=true` and each case's order and
receipt counts.

## The approved chart's text
The approved allow chart, revision 2, is unchanged (blob `bea4977e…`). A comment in it still names `bin/firewall-e2e.sh`
as the spike's proof. That reference is now stale, and changing it needs a chart review.

## Not reproduced at all
- The PHP Gateway, the CLI, the nested fleet's real Nodes (`app-dev`, `app-prod`), IPv6 probes, and the cases file's uncovered items.
- Workflow ids came from `swamp workflow create`. Neither `swamp/bin/check-swamp-shape.ts` nor the placement gate was run: they apply to `swamp/workflows`, and these workflows live in the spike's own repository.

## The firewall family: Rust or PHP, at the cleanup commit

| Surface | PHP Gateway (deployed reference) | Rust spike |
| --- | --- | --- |
| `firewall:allow`: `POST /api/v1/nodes/{node}/firewall-rules/allow`, MCP `firewall-allow`, CLI `orbit firewall:allow` | yes | HTTP and MCP, 21 native cases. The CLI is not exercised: it calls the API, and in production that is PHP |
| `firewall:deny`: `POST …/firewall-rules/deny`, MCP `firewall-deny`, CLI | yes | not built. Chart proposed, draft (`8c9aeda534`) |
| `firewall:remove`: `POST …/firewall-rules/remove`, MCP `firewall-remove`, CLI | yes | not built. Chart proposed, draft (`9d7f79b3f7`) |
| `firewall:list`: `GET /api/v1/firewall-rules` with `node`, `managed` and `live` (the last ufw report and the agent's state), grant-scoped, ordered as UFW checks the rules, with drift; MCP `firewall-list`, CLI | yes. Reviewed chart blob `f6abb00e…` | not built. Draft chart and 23 planned cases (`scenarios-list.yaml`, 0/23) await Nick's review. The proofs so far read `firewall_rules` in SQLite |
| `operation:show` | yes | yes (earlier slice), with parity probes |

The native workflows call only `fixture/fx` and the Rust Gateway inside the fixture. The production Swamp workflow
`swamp/workflows/workflow-operation-firewall-direct.yaml`, the PHP path, is unchanged.

Read and list needs across the family:
- one recorded-rule reader per Node (port, source, protocol, action, status, label), grant-scoped and ordered, which
  serves list, remove's match and deny's checks;
- the Node's desired managed rules, for `--managed`, remove's `retain` and the protected-port guard;
- the last ufw observation and drift, for `--live`, and the agent's state from the Gateway's AgentStateView cache;
- the role port catalog, the `vpn.port` setting and `public_ssh_port`;
- `operation:show`, which exists.

## Production readiness gaps
These come from the slice and the PHP paths. They are distinct from the experiment's own limits and from chart
approvals.

**Bus authentication.** The spike connects with a plain URL. Production needs:
- the Gateway's nkey user (`GatewayBus`, `NatsCredentials`);
- the auth callout that hands each Node a short-lived user (`NodeBusAccess`). The executor already expects it.

**Database.**
- Each transaction claims SQLite's single writer. Shared or Postgres storage needs real row locks.
- Gateway tables are written directly. There are no model events or broadcasts (`FirewallCreated`), no
  `OperationBroadcaster`, and no activity rows for writes.
- The schema comes from PHP's migrations.

**Restart and recovery.**
- The reconciler runs in every `engine:consume` and has no leader.
- Two consumers on one push consumer each get every receipt, so a step records an extra `late`. Production needs one
  consumer or a deliver group.
- No service units, readiness checks or shutdown draining exist.

**Rollback and cutover.**
- No switch exists between PHP and Rust for a kind.
- An in-flight Operation must be finished by the engine that started it.
- The PHP and Rust `ENGINE` and `RECEIPTS` consumers share names, so running both at once would double-consume.

**Admission parity.**
- The protected entries are 22, the public SSH port and the VPN port only.
- There are no Idempotency-Key aliases and no top-level JSON inspector.
- There is no Swamp fallback (the request is refused).
- The SSH-capture 503 checks are missing.

**Family.** Deny, remove and list are not built in Rust. Their charts are drafts awaiting review, apart from `list.mmd`,
which is reviewed.

**Surfaces.** The CLI against the Rust Gateway and IPv6 targets are unproven.

**Release.** The release binaries were built by hand with `cargo build --release` from `8d12a786d3`. That gives
reproducible digests in `artifacts/manifest.json`, but there is no release automation: no artifact delivery,
`bin/task-check` entry, or CI for the spike crate.
