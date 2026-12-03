# Conn Server explicit Linux dry run

Run `fleet-conn-server-rollout-proof` once with stock PHP and Swamp at the approved stock pin `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4` and once with candidate PHP and its registered Rust worker. Give each run a fresh private Gateway database and disposable signed Linux x64 Node. The driver installs the pinned Conn Server binary, starts a systemd service bound to 127.0.0.1, and enrolls the Node in the Conn Server Tool Manager. It verifies the ordinary rollout POST, the checked result and observed Tool version, the same current link and invocation, and absence of staging and additional release directories. On the candidate it also requires the complete signed step sequence.

## Run the pair

Run from the outer development container after any other nested fleet proof has finished. The candidate Gateway and workflow source come from the launcher's checkout at `HEAD`. Build the executor and the queue worker from that same revision, or pass their paths as the third and fourth launcher arguments.

```bash
export PATH=/home/agent/.cargo/bin:$PATH
export CARGO_TARGET_DIR=/home/agent/cargo-target CARGO_BUILD_JOBS=2 RUST_TEST_THREADS=2
df -P . "$CARGO_TARGET_DIR" /srv/inner-pool
(cd apps/agent && cargo build --locked -p orbit-agent)
(cd spikes/laravel-rust-queue && cargo build --locked --bin orbit-gateway-laravel-rust-queue)
```

The pair uses Conn Server `0.6.3`, the approved stock Gateway's default and an explicit historical release in the candidate catalogue. Use the original release bytes for both legs.

| Input | URL | SHA-256 |
| --- | --- | --- |
| NATS 2.15.2 Linux amd64 | `https://github.com/nats-io/nats-server/releases/download/v2.15.2/nats-server-v2.15.2-linux-amd64.tar.gz` | `67cb8e10bc6f0c4b47f75a728529a20953dbae2a4f9a4a52ae8517d65ae303ff` |
| Conn Server 0.6.3 Linux x64 | `https://github.com/nckrtl/conn/releases/download/conn-server-v0.6.3/conn-server-0.6.3-linux-x64.tar.gz` | `314d53bcc620722a974fbe525252a29e2bd76eabb9bdd83482dfb507b4871fde` |

If the approved stock commit is missing locally, fetch the exact object before running the launcher.

```bash
git fetch --no-tags --no-write-fetch-head https://github.com/nckrtl/orbit.git 0517c52bf0120bfbaa7bc8259ae76aa00abf86a4
```

```bash
spikes/laravel-rust-queue/swamp/fleet/conn_server_rollout/nested/stage \
  /tmp/mig-nats-2.15.2.tar.gz /tmp/mig-conn-server-0.6.3-linux-x64.tar.gz
```

The launcher uses the [observer rollout nested harness](../rollout/README.md). It checks both archive digests and verifies the Conn Server pin against both Gateway catalogues before taking `/run/lock/mig-instance-fleet-proof.lock`. It holds the lock through both legs and teardown. Each leg uses a fresh `mf-<24 lowercase hex>` fixture, a Gateway on `192.0.2.1:18431` and one signed Linux target at `orbit@192.0.2.2`, Node ID `2`. The launcher checks disk usage against 75% on the outer volumes and nested Gateway.

## Fixture contract

The harness places `driver` and `enroll.php` in the corresponding private `/home/orbit/<fixture>` directory and prepares the following files.


| File | Required contents |
| --- | --- |
| `driver.env` | Private Gateway environment, including `DB_DATABASE` and `ORBIT_HOME` rooted at the fixture |
| `source` | Booted Gateway checkout with matching Composer dependencies and serving catalogue |
| `id`, `known_hosts` | Disposable SSH identity and exact target pin |
| `node-id`, `ssh-peer` | ID of the registered target and its private `orbit@192.0.2.[2-6]` SSH address |
| `owner` | `php` for stock, `rust` for candidate |
| `version`, `conn-server.tar.gz` | Selected catalogue version and its exact Linux x64 archive |

Each leg runs its pinned product Swamp workflow and Ansible tree. The PHP driver polls through stock Swamp reconciliation. The candidate starts the Rust worker with `ORBIT_RUST_RECEIPT_PLANS=fleet.conn_server_rollout`, `ORBIT_RUST_CONN_SERVER_ROLLOUT_NODES=2` and the private `ORBIT_RUST_ENGINE_SOCKET`. The harness waits for the required executor actions and the `file.download.ensure_expected_digest`, `http.probe.body` and `http.probe.expect` features.

The private target resolves `github.com` to the fixture Gateway with its own hosts entry and trusts the fixture's TLS certificate. The mirror serves the original archive at the exact catalogue HTTPS URL. The launcher checks the served digest from the target with the proxy disabled before starting the executor.

The harness installs `proof.yaml` as `workflows/workflow-fleet-conn-server-rollout-proof.yaml` and invokes these commands inside each private Gateway namespace.

```bash
swamp workflow validate fleet-conn-server-rollout-proof --json
swamp workflow run fleet-conn-server-rollout-proof --input "fixture=$fixture" --skip-reports --timeout 9m --json
```

The final job removes and verifies the run-owned Conn service and its files. The outer launcher traps exits and verifies removal of the temporary Gateway processes, database, target, private network and credentials, including after interrupted runs. Each successful leg prints its sanitized summary after teardown verification. Save only sanitized evidence after both runs and teardown succeed.
