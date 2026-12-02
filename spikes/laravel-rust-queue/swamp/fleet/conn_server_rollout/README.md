# Conn Server explicit Linux dry run

Run `fleet-conn-server-rollout-proof` once with stock PHP and Swamp at the approved stock pin `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4` and once with candidate PHP and its registered Rust worker. Give each run a fresh private Gateway database and disposable signed Linux x64 Node. The driver installs the pinned Conn Server binary, starts a systemd service bound to 127.0.0.1, and enrolls the Node in the Conn Server Tool Manager. It verifies the ordinary rollout POST, the checked result and observed Tool version, the same current link and invocation, and absence of staging and additional release directories. On the candidate it also requires the complete signed step sequence.

## Main workspace checks

```bash
cd /srv/workspace
export PATH=/home/agent/.cargo/bin:$PATH
export CARGO_TARGET_DIR=/home/agent/cargo-target CARGO_BUILD_JOBS=2 RUST_TEST_THREADS=2
df -P . "$CARGO_TARGET_DIR" /srv/inner-pool
(cd apps/gateway && vendor/bin/pest --compact tests/Feature/Domain/ConnServer/ConnServerRolloutTest.php)
(cd apps/agent && cargo build --locked -p orbit-agent)
(cd spikes/laravel-rust-queue && cargo build --locked)
bin/task-check
```

Keep both disks and the nested Gateway below 75%. Hold `/run/lock/mig-instance-fleet-proof.lock` on the outer container across provisioning, both runs and teardown. Use fresh `mf-<24 lowercase hex>` names. In the nested Gateway place `driver` and `enroll.php` in the corresponding private `/home/orbit/<fixture>` directory.

Provision the private Gateway, active Gateway caller, Swamp worker and registered target using the nested fleet pattern in [the observer rollout proof](../rollout/README.md). Provide these run-owned files in each fixture directory.

| File | Required contents |
| --- | --- |
| `driver.env` | Private Gateway environment, including `DB_DATABASE` and `ORBIT_HOME` rooted at the fixture |
| `source` | Booted Gateway checkout with matching Composer dependencies and serving catalogue |
| `id`, `known_hosts` | Disposable SSH identity and exact target pin |
| `node-id`, `ssh-peer` | ID of the registered target and its private `orbit@192.0.2.[2-6]` SSH address |
| `owner` | `php` for stock, `rust` for candidate |
| `version`, `conn-server.tar.gz` | Selected catalogue version and its exact Linux x64 archive |

The private Gateway listens on `192.0.2.1:18431` inside the fixture network. Copy `swamp/workflows/workflow-operation-fleet-conn-server-rollout.yaml` and the matching Ansible tree into the private product Swamp repo. Run stock Swamp reconciliation for the PHP side. For the Rust side set `ORBIT_RUST_RECEIPT_PLANS=fleet.conn_server_rollout`, `ORBIT_RUST_CONN_SERVER_ROLLOUT_NODES=<node-id>` and the private `ORBIT_RUST_ENGINE_SOCKET`. Run the candidate executor and advertise both new read actions and the `file.download.ensure_expected_digest`, `http.probe.body` and `http.probe.expect` features.

The target must reach the exact catalogue HTTPS URL using its own CA trust and DNS, and the download must work without proxy environment variables. An isolated network can serve the original bytes at that URL through a fixture-only TLS mirror using fixture CA trust. Verify the archive pin before starting either workflow.

From the private Swamp driver repository inside each Gateway namespace, install `proof.yaml` as `workflows/workflow-fleet-conn-server-rollout-proof.yaml`, then run the workflow.

```bash
swamp workflow validate fleet-conn-server-rollout-proof --json
swamp workflow run fleet-conn-server-rollout-proof --input "fixture=$fixture" --skip-reports --timeout 9m --json
```

The final job removes and verifies the run-owned Conn service and its files. The outer fixture launcher must trap exits and verify removal of the temporary Gateway, database, target, private network and credentials, including after interrupted runs. Save only sanitized evidence after both runs and teardown succeed.
