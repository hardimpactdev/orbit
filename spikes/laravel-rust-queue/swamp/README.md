# firewall.allow proofs as native Swamp workflows

This is the native Swamp form of `bin/firewall-e2e.sh`, the Bash and Python baseline. The baseline stays as it is until the
native coverage is reconciled. This folder is its own Swamp repository. Its runtime state lives under `.swamp/`, which git
ignores; point it at a run-local datastore when sharing is wanted. Nothing here reaches a fleet, production NATS or a
production account.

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
- its own folder, `/tmp/spike/swamp-fx/<name>`.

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
| `fx proc NAME ACTION [ARG...]` | Process and target mechanics for the fault cases. Prints `ok ACTION` or the observed state. Actions: `restart-serve [FAULT]`, `restart-engine [FAULT] [STALL_MS]`, `start-engine2 [FAULT] [STALL_MS]`, `stop-engine`, `stop-engine2`, `alive serve\|engine\|engine2\|executor`, `stop-executor`, `start-executor`, `ufw-disable`, `ufw-enable`. |
| `fx barrier NAME launch N` | Starts N one-shot `engine:reconcile` passes that read the runs and wait. Prints `ready <count>`. |
| `fx barrier NAME release` | Lets them publish and prints `done <exit codes>`. |
| `fx publish NAME SUBJECT MSG_ID BODY` | Stores one message on JetStream and prints `ok`. |

`jq` comes from the fixture's artifacts, `$(dirname fx)/../artifacts/bin`. Steps put that folder on `PATH` through
`env`.

Nodes: 1 is the caller (127.0.0.1), 2 the target, 3 a darwin Node, 4 a Node without access (127.0.0.2), and 5 holds a busy
firewall lock.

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
| `fw-proof-all` | parent | the groups as parallel jobs, each on its own fixture |

Each workflow takes `fixture` (a name) and `fx` (the absolute path of `fx` on the Swamp host) as inputs. Its first job runs `fx up`, its last job runs `fx down` whatever the
outcome, and the steps in between use the shared fixture.

The scenario map (`scenarios.yaml`) records each baseline scenario's expectation, its native workflow and step, and its
status. A status is `pending` until a real native run proves it.
