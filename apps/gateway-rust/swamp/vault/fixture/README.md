# Disposable Vaultwarden fixture

The smoke check starts Vaultwarden inside a fresh network and PID namespace in `nested-gateway`. It registers a disposable account, seeds an organization and collection, and verifies that the stock Bitwarden CLI can log in with the generated API key, unlock the vault, and decrypt the collection name over TLS. The runner removes the processes and fixture directory on exit.

Stage the `vaultwarden` executable and `libmariadb.so.3` from the Linux AMD64 `vaultwarden/server:1.37.5` image. The image digest is `sha256:4fe17f415f90087377d37c755e0ea3cf189dcc6794e49cdd2a9adbb4937d9e1f`. Install `@bitwarden/cli@2026.6.0` into a temporary directory on the outer instance and pass that directory as the third argument.

```bash
./smoke /path/to/vaultwarden /path/to/libmariadb.so.3 /path/to/cli-install
```

`seed.mjs` uses the private loopback Vaultwarden endpoint at port 8222. It creates the credential file with mode 0600 and fails if that file already exists. The HTTPS endpoint in the smoke check is separate and uses a fixture-only certificate trusted by the CLI.

## Gateway proof

`paired.yaml` runs setup, sync and teardown through the public routes in separate stock and Rust fixtures. It uses the pinned Bitwarden CLI to check the private collection independently. The setup probe must be absent before sync starts. Sync verifies the Database item against its Gateway ledger and fixture credentials after create, edit, trashed-item replacement, marker adoption and delete. The fixture also drives multi-item reconciliation and both teardown forms over MCP.

`stage` uses an asset directory with `vaultwarden-bin`, `libmariadb.so.3`, `bitwarden/node_modules`, and the checksum-verified `nats-server-v2.15.2-linux-amd64.tar.gz`. It archives both Gateway revisions and starts each fixture inside its own namespace. The candidate serves PHP, a keyless Rust listener and a private Rust worker backed by the same SQLite store.

```bash
./stage <stock-commit> <candidate-commit> <rust-worker-binary> <asset-directory>
./stage <stock-commit> <candidate-commit> - <asset-directory> stock-only
```

The stock-only run records baseline evidence. Both modes remove the namespaces and all staged files after a successful or failed run.

