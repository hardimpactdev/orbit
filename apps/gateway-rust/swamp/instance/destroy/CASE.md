# Force-destroy a development clone

[Run the persistent Swamp case](proof.yaml) through the paired launcher. Supply the rebuilt Orbit executor, the pinned NATS server, and the Rust Gateway binary with the Destroy handler registered.

```bash
MIG_DESTROY_EXECUTOR=/path/to/orbit-agent \
MIG_DESTROY_NATS=/path/to/nats-server \
MIG_DESTROY_RUST=/path/to/rust-gateway \
./run-pair
```

Pass `php` or `rust` to run a single leg. The launcher stages a private SQLite Gateway, machine bus, Caddy listener and executor under the shared fleet lock. Swamp runs on `nested-gateway` and uses a disposable, command-restricted connection to the fixture on `nested-app-dev`. The two legs use separate cloned Incus resources, firewall rules, files, Route certificates and removal state.

The stock API submits a forced DELETE and polls the admitted Operation. The proof checks that the independently owned source and serving sibling survive, the clone and its owned resources disappear, the private Route leaves Caddy's live configuration, and the completed removal has released its holds. Both legs must pass native cleanup and agree on every observed assertion. The launcher reports sanitized Swamp history and observation results.

The fixture uses isolated network and mount namespaces. Its Caddy service reload invokes the real Caddy binary inside those namespaces. The stock legacy power discard runs in its own transient unit with the fixture’s hibernation and request directories. The cleanup job stops the disposable services and removes the marked Incus resources. The launcher verifies removal of the staging directories and scoped connection.

The Gateway projection deletes execution-copy keys through a disposable Swamp vault on `nested-gateway`. The app-dev fixture reaches it over a TLS-transparent relay across its private network namespace. The vault, relay, certificates and short-lived fixture credential are retired during cleanup.

[Tracked paired evidence](evidence/wave3-paired.json) records the pinned Gateway revision, binary digests and native Swamp run IDs. Set `MIG_GATEWAY_REVISION=f001610c24` to replay the same revision. The earlier [overlay evidence](evidence/paired.json) records the first paired run.
