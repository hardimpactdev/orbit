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

## Baseline assertions not ported (from `bin/firewall-netns.sh`)
- **Isolation:** the target's own network namespace, its links, the overlay root, and the host left unchanged after the run. Only `left=0` cleanup is native.
- **The deadline after a finished run:** a deadline that arrives after the run ended sends nothing. The native executor-offline case proves the deadline resend instead.
- **Correlation dump:** the receipt's message id equals the order's nonce in allow-http; the dump of all runs is not ported.
- **Engine logs:** "every receipt decoded as the shared Receipt" is ported per D-case (`one-order` = `1:0`), not for the admission and Node runs.

## Not reproduced at all
- The PHP Gateway, the CLI, the nested fleet's real Nodes (`app-dev`, `app-prod`), IPv6 probes, and the cases file's uncovered items.
- Workflow ids came from `swamp workflow create`. Neither `swamp/bin/check-swamp-shape.ts` nor the placement gate was run: they apply to `swamp/workflows`, and these workflows live in the spike's own repository.
