# Vault keep-items teardown parity

PHP validates access, extension availability, the request body and the start key. Setting `ORBIT_RUST_VAULT_SOCKET` sends explicit keep-items requests to the private listener selected by `SPIKE_VAULT_SOCKET`. Both runtimes use the same Gateway SQLite database in a deployment. The Gateway engine subscriber relays the Rust admission and completion notices. Vault setup, sync and deletion use their existing PHP routes and workflows.

## Run the paired proof

On `nested-gateway`, as `orbit` with `HOME=/home/orbit` and `SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key`, create a fresh directory with `mktemp -d /home/orbit/vault-teardown-XXXXXXXX`. Copy `proof.yaml`, `run-pair` and `gateway.php` into that directory. Stage two disposable Laravel source trees with installed dependencies at `php/apps/gateway` and `rust/apps/gateway`. Use the migration parent for PHP and the candidate for Rust. Exclude live configuration, environment files, caches and logs. Place the compiled Rust candidate at `gateway-rust` and make it executable.

From the fixture directory, initialize and run Swamp.

```bash
fixture=${PWD##*/}
swamp repo init proof --tool none --no-vault --no-telemetry
cp proof.yaml proof/workflows/workflow-vault-teardown-paired.yaml
cd proof
swamp workflow run vault-teardown-paired --input "fixture=$fixture" --no-telemetry --json
```

The proof uses separate migrated databases, a fixture-only Unix socket and a synthetic Vault configuration. It checks authorized admission, replay after configuration removal, a conflicting key, a compact Operation read, the cleared local ledger and relayed notices. The cleanup job removes both databases and stops the listener. Copy the sanitized observations and run summary, run `run-pair cleanup` if the workflow was interrupted, then remove the outer fixture and confirm that it is absent.
