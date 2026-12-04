# Rust Gateway Swamp proofs

## CI coverage

The hosted Rust Gateway release rehearsal runs the [artifact proof](release/README.md)
in a clean Linux container. The hosted Swamp fixture lane tests required and optional
service readiness. The [fleet selection file](../../../swamp/proof/selection.txt)
routes changes in covered operation families to the repository's existing command
cases. The fleet cases exercise the operation on the enrolled fixture; the standalone
proofs below establish Rust ownership and PHP fallback on their staged setups.

| Standalone proofs | Required setup |
| --- | --- |
| `workflows/`, `scenarios-*.yaml`, `firewall/` | The staged firewall fixture described below, with private JetStream, executor binaries, and privileged network, mount and PID namespaces. |
| `activity-routing/`, `capability-routing/`, `combined-routing/`, `dashboard-routing/`, `legacy-routing/`, `routing/`, `supervisor-routing/`, `worker-routing/` | A staged PHP Gateway and Rust candidate, SQLite schema, authenticated bus and fixture-specific sockets and caller credentials. |
| `service-packaging/`, `executor/`, `executor-power-proof/`, `executor-proof/`, `fleet/`, `host-control-wave4/`, `node/`, `worker-known-hosts-first-pin/` | A disposable nested fleet with installed services, enrolled nodes and privileged host operations. Individual recipes specify the node roles and staged artifacts. |
| `ai_router/`, `analytics/`, `cluster/`, `conn/`, `database/`, `database_server/`, `database_user/`, `gateway/`, `instance/`, `instance-sleep/`, `metrics/`, `process/`, `process-restart/`, `process-start/`, `process-stop/`, `project/`, `proof/`, `route/`, `route-caddy-converge/`, `route-target-set/`, `route-update/`, `schedule/`, `schedule-enable/`, `tasks/`, `tool/`, `vault/`, `websocket/`, `websocket-*-r2/` | Run with the staging instructions beside each proof. These operation comparisons or provider workflows depend on seeded state, staged candidates or reference binaries, and in some cases credentials or nested services. |

The reusable CI lanes do not provision those standalone environments. Historical
design and evidence packets beside this directory retain their pinned source and
artifact coordinates.

## Firewall family overview

The [public routing proof](routing/README.md) exercises the family through the ordinary PHP front controller. It covers backend selection, caller identity, MCP dispatch, the CLI, failures and switching back to PHP with work in flight. Its native run and binary are pinned separately from the family behavior suite below.

On instance 4225, the integrated Rust Gateway passed 67 distinct accepted cases on the same release binary. The 29 original native runs covered 21 allow, 9 deny, 14 remove and 23 list cases. Eight of the nine deny cases earned credit in that batch. A 30th run supplied the independent c2 verdict after comparison with the public PHP route. The alternate deny fixture adds zero cases. Each operation packet links the catalog expectation to the native job, assert expression, observed stdout and result version. [Integrated manifest](evidence/integrated/manifest.json)

| Operation | Accepted | Evidence |
| --- | ---: | --- |
| Allow | 21/21 | [Admission, executor and recovery regressions](evidence/integrated/allow.json) |
| Deny | 9/9 | [Integrated cases, earlier c2 verdict and fresh c2 rerun](evidence/integrated/deny.json) |
| Remove | 14/14 | [Integrated cases including ingress retention](evidence/integrated/remove.json) |
| List | 23/23 | [22 standalone runs and the cross-surface family case](evidence/integrated/list.json) |

The family case starts with no operator rules on Node 2. HTTP allows 8443/tcp from the gateway, MCP denies 9000/tcp from any source, and the real CLI removes the 8443 allow. After **each** mutation, ordinary and live lists agree across HTTP, MCP and CLI. Each read preserves state as the mutation count advances from one to three. Each mutation has one order and one applied receipt. The fixture stores a fresh report from the agent’s real UFW reader in SQLite after each mutation. This exercises the live comparison. Production observer transport and refresh timing remain unmeasured.

### PHP parity and acceptance

For c2 and c3, the isolated PHP public route queued a real Operation in fixture SQLite. The Laravel worker ran the admitted job, the PHP engine published to private JetStream, and the real executor applied the order to namespaced UFW. SQLite was the PHP fixture’s queue driver. These results cover the engine-routed firewall path. PHP’s Swamp fallback, production authentication and deployment are outside the experiment.

- **Deny c2, peer trust.** The original catalog asks for all four denies above the IPv4 trust row. PHP and Rust put the IPv4 TCP and UDP denies before trust and the IPv6 denies in UFW’s separate IPv6 block. Both sources timed out on 8443, reached the control and regained 8443 after deleting just the IPv4 TCP deny. The original integrated run remains a raw pass with c2 uncredited. The approved condition earned credit in fresh run `67adfe6b-4d39-4e06-8f81-33c1ba0d213d`. IPv6 was checked by rows only. [PHP and native c2 evidence](evidence/integrated/php-c2.json)
- **Deny c3, narrow allow.** Original run `fa2439d1-9b90-429d-834d-d5a04f68c64c` failed its three-row assertion. The public PHP comparison showed that the broad deny replaces the old broad TCP allow below the narrow allow. The approved two-row case passed on the integrated binary, including both source probes and deletion of the narrow allow. [PHP reference and original verdict](evidence/integrated/php-c3.json)
- **Remove retention.** Historical run `1a6c0150-cf90-4d0b-8744-04abb876c643` had 14 green verdicts and 13 accepted cases because its retention fixture used baseline SSH. The integrated case uses the ingress role’s `orbit:ingress-http`. The executor received `retain=true` and reported zero changes. The operator record disappeared while the live rules and traffic remained. [Remove cases](evidence/integrated/remove.json)

### Managed list rules

The list chart and the PHP action’s docblock mention task-VM image-peer rules. At pinned PHP `d6351f88a2`, the action delegates to `NodeFirewallDesiredRules::forNode`. Its direct paths add Instance bridge, baseline, active roles, the CI seed listener and Metrics. The sole tagged contributor is the AI Router task guard. Neither path produces image-peer rows. Rust follows the PHP catalog. The managed-role case passed, and task-VM image-peer behavior remains unproved. [PHP action](../../../apps/gateway/app/Actions/Firewall/ListManagedFirewallRulesAction.php) · [Direct catalog and contributors](../../../apps/gateway/app/Infrastructure/Firewall/NodeFirewallDesiredRules.php) · [AI Router registration](../../../apps/gateway/extensions/ai-router/src/AiRouterServiceProvider.php)

The integrated release passed 56 Rust tests and release Clippy with warnings denied. The repository task check stopped at CI planning because `spikes/` is an unregistered source root. The [earlier allow coverage](evidence/coverage.md) describes the transition from the retired Bash runner. The [spike measurements](../README.md) describe their original binaries and workloads.

## Work that can proceed in parallel

- **Firewall.** The [public route proof](routing/README.md) covered the four actions through the ordinary Gateway. In the [worker rehearsal](worker-routing/README.md), PHP owned both durable subscribers on an authenticated bus. Rust recovered a queued firewall Operation and its redelivered receipt, PHP started a service during the outage, and PHP removed the firewall rule after rollback with Rust offline. Release preparation still includes the actual service packaging, supervisor and service identities. Inventory Nodes that rely on the PHP Swamp branch. For dashboards using push updates, PHP broadcasts Operation changes and firewall record changes when a websocket role is active. The Rust spike writes the database directly and has no corresponding broadcast. The proofs read terminal state through HTTP. [PHP firewall projection](../../../apps/gateway/app/Domain/Firewall/FirewallIntentProjection.php) · [Operation store](../../../apps/gateway/app/Domain/Operations/OperationStore.php) · [Rust worker](../src/engine.rs)
- **Activity.** On the separate local branch `spike/activity-family-routing`, source `6776d0f503` passed native run `a530f5bd-f3d6-4c4e-9f1b-82c99330626d` against stock PHP. It checked the list and detail routes through public HTTP, both MCP paths and the unchanged CLI, including redaction, audit sampling, refusal and rollback. The 67 observations added zero Operations. The report and case manifest are under `apps/gateway-rust/swamp/activity-routing/` at evidence commit `22a10c1589`. The [combined release rehearsal](combined-routing/README.md) runs these checks alongside Firewall and exercises all four combinations of family settings in a mixed MCP batch.
- **Process and Schedule preparation.** Inventory the other routes in each family before choosing either for a switch. For Process, the start/stop/restart paths include strict systemd and Docker actions, receipt-bound locks and placements that select Swamp. For Schedule, enabling a native cron trigger, a development host timer and a timer inside a production release take different paths. Prepare fixtures for those branches and for executors missing a required capability. The PHP control in the firewall experiment exercises one Process path. Both families remain PHP-owned. [Process engine flow](../../../docs/cli/process/engine/start.mmd) · [Schedule engine flow](../../../docs/cli/schedule/engine/enable.mmd)

## A fresh fixture
`fixture/stage-artifacts.sh` copies everything a fixture needs into `artifacts/` (git-ignored) and records its digests in
`artifacts/manifest.json`. Nothing comes from the retired scripts.
- **Binaries:** run `cargo build --release --locked` in each of `apps/gateway-rust`, `apps/agent` and `apps/gateway-rust/fixture-tools` before staging. The last build supplies the UFW fact reader. The manifest records the last commit of their sources as `binary_source_commit`.
- **nats-server:** the Gateway's pinned release (`GatewayBus::Version`, v2.15.2), downloaded from
  `github.com/nats-io/nats-server/releases` and checked against `GatewayBus::Sha256`. It is passed in as
  `SPIKE_NATS_BIN`; the script refuses any other version.
- **ufw userspace:** a package root (`SPIKE_PKG_ROOT`) unpacked with `apt-get download` and `dpkg -x`, without installing
  anything. The packages are ufw 0.36.2-9build1, iptables, libxtables12, libip4tc2 and libip6tc2 1.8.11-2ubuntu3,
  libnftnl11 1.3.1-1, libmnl0, libnetfilter-conntrack3 and libnfnetlink0.
- **Schema:** a SQLite file migrated by this checkout's own `php artisan migrate` (`apps/gateway`). `fx up` copies it and
  loads `fixture/fixtures.sql`.
- **jq:** the host's `jq` and its two libraries, for hosts without it.
- **Orbit CLI:** `apps/cli` and the PHP SDK's sources from `git archive HEAD` (tracked files only), with the CLI's runtime
  packages installed from its own `composer.lock` without dev packages or scripts. The manifest records the archived commit.

To move the bundle to the Swamp host, copy `fixture/`, `workflows/` and `artifacts/` there, and copy the workflows into
its run repository.

Swamp drives each scenario: its inputs, steps, assertions (`type: assert` on step outputs), cleanup (a final job that
runs on success or failure) and the run record (`swamp workflow history`).

`fixture/fx` only does mechanics. It starts, enters and stops one disposable namespaced fixture. It decides no verdicts:
it prints what it observed, and the workflow asserts on it.

## The fixture: `fixture/fx`

Each fixture name gets its own set of resources, so two runs with different names can overlap without touching each
other:
- private network, mount and PID namespaces holding nats-server v2.15.2, the Rust Gateway (`serve`, `engine:consume`,
  `bus:tap`) and a run-local SQLite;
- a target with its own network and mount namespaces, an overlay root, ufw/iptables-nft and the real
  `orbit-agent execute serve`;
- its own test signing key;
- its own folder, `$FX_ROOT/<name>` (default root `/tmp/fw-proof`).

Ports are the same inside every fixture: the Gateway on 127.0.0.1:18431 and NATS on 10.231.0.1:14222. They never clash,
because each fixture has its own network namespace.

Swamp owns everything except entering the namespaces:
- **Requests:** each HTTP and MCP request is the step's own `curl`.
- **Waits:** a bounded `timeout N` poll inside a step, as the shape guide allows for waiting on a state.
- **Reads:** `sqlite3`, `jq` and `grep` over the fixture's files, in the step.
- **Verdicts:** `type: assert` on `steps.<step>.outputs.stdout`.
- **Order and cleanup:** `dependsOn` and the job conditions.

`fx` exists only because the Gateway, the bus and the target live in private network namespaces that a Swamp worker cannot
reach directly.

| Command | What it does |
| --- | --- |
| `fx up NAME` | Prints `ready NAME` once the executor has joined the bus; refuses a name that is still up. |
| `fx down NAME` | Prints `down NAME left=<processes of this fixture still alive>`; always safe to run. |
| `fx path NAME` | Prints the fixture folder: `gateway.sqlite`, `tap.jsonl`, `serve.log`, `engine.log`, `engine2.log`, `target/executor.log`, `reconcile-N.log`. |
| `fx in NAME -- ARGV` | Runs ARGV as the calling user inside the harness network, where the Gateway is `http://127.0.0.1:18431` and the target is `10.231.0.2`. A request from a Node without access uses `curl --interface 127.0.0.2`. The harness side has two sources for the target: `10.231.0.1` (the cases' `gateway`) and `10.231.1.1` (their `app-prod`). |
| `fx target NAME -- ARGV` | Runs ARGV as root inside the target's own namespaces and root, for example `ufw status numbered`. |
| `fx proc NAME ACTION [ARG...]` | Process and target mechanics for the fault cases. Prints `ok ACTION` or the observed state. Actions: `restart-serve [FAULT]`, `restart-engine [FAULT] [STALL_MS]`, `start-engine2 [FAULT] [STALL_MS]`, `stop-engine`, `stop-engine2`, `alive serve\|engine\|engine2\|executor`, `stop-executor`, `start-executor`, `ufw-disable`, `ufw-enable`, `ufw-sticky-delete` (the target's ufw reports a delete and changes nothing), `ufw-sticky-delete-off`, `tls-front` (a fixture-only CA and TLS front on 127.0.0.1:18443 for the Orbit CLI, which accepts only an https Gateway; prints `ok tls-front ca=<CA path>`). |
| `fx barrier NAME launch N` | Starts N one-shot `engine:reconcile` passes that read the runs and wait. Prints `ready <count>`. |
| `fx barrier NAME release` | Lets them publish and prints `done <exit codes>`. |
| `fx publish NAME SUBJECT MSG_ID BODY` | Stores one message on JetStream and prints `ok`. |

`jq` comes from the fixture's artifacts, `$(dirname fx)/../artifacts/bin`. Steps put that folder on `PATH` through
`env`.

Nodes: 1 is the caller (127.0.0.1), 2 the target, 3 a darwin Node, 4 a Node without access (127.0.0.2), 5 holds a busy
firewall lock, and 6 is a darwin Node with one recorded rule.

FAULT is one of the Gateway's `SPIKE_FAULT` points. These faults exist only in the spike binary and act only in that
fixture: `start-publish-lost`, `start-ack-lost`, `crash-after-admission-commit`, `crash-after-start-publish`,
`crash-after-send-commit` and `crash-after-receipt-commit`.

## Workflows

| Workflow | Owner | Scenarios |
| --- | --- | --- |
| `fw-proof-reference` | parent | S01 isolation, S02 firewall before, S03 success, S21 cleanup |
| `fw-proof-admission` | author `fw-proof-admission` | S04 same-key retry and conflict, S05 fresh-key repeat, S06 protected skip, S07 rejected admission |
| `fw-proof-node` | parent | S08 executor offline and back, S09 failure receipt, S10 deadline schedule |
| `fw-proof-recovery` | author `fw-proof-recovery` | D1–D7, S19 one order per recovered run |
| `fw-proof-deny` | deny | Nine catalog cases and a separately recorded variant |
| `fw-proof-remove` | remove | Fourteen catalog cases |
| `fw-proof-list` | list | One of 22 standalone cases per run |
| `fw-proof-family` | lead | HTTP allow 8443, MCP deny 9000, CLI remove 8443, with ordinary and live reads on all three surfaces after each mutation |

Each workflow takes `fixture` (a name) and `fx` (the absolute path of `fx` on the Swamp host) as inputs. The deny jobs each get their own fixture. Other workflows share a fixture within the run. The final job cleans up after success or failure.

The scenario map (`scenarios.yaml`) records each baseline scenario's expectation, its native workflow and step, and its
status. A status is `pending` until a real native run proves it.
