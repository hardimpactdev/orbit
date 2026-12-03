# Registration environment protection proof

Both workflows use the same reserved host checkout fixture inside nested-gateway. The stock leg submits the public registration and waits for the real Swamp job. The Rust leg submits the same public request. Admission binds the scoped Rust worker, and the PHP JetStream subscriber projects the checked outcome before acknowledging delivery. The disposable executor advertises `file.ensure_metadata` and applies one signed order. The checkout uses a disposable mount and network namespace inside the nested Gateway.

Build the current spike Gateway and the agent workspace's `orbit-executor` binary in `/home/agent/cargo-target`. Supply the pinned Gateway NATS release binary through `REGISTER_NATS_SERVER`.

```bash
MIG_UNREGISTER_GATEWAY_REVISION=$(git rev-parse HEAD) ../unregister/run-stock register
REGISTER_NATS_SERVER=/path/to/nats-server ../unregister/run-stock register-rust
```


Run `./run-reverb-pair` from the task copy to compare the live `instance.updated` payloads for both workers. Set `REGISTER_NATS_SERVER` to the pinned NATS executable and use `REGISTER_RUST_GATEWAY` and `REGISTER_RUST_EXECUTOR` to override the default binary paths. The subscriber authorizes with the normal Gateway and joins `private-orbit` before registration. The Rust leg checks the shared publisher trace for exactly one Instance update. Pass `unregister` to compare the matching Instance deletion across the two workers and supply `MIG_UNREGISTER_RUST`, `MIG_UNREGISTER_EXECUTOR`, and `MIG_UNREGISTER_NATS` for that pair. Both legs check the Instance frame against the persisted state and its order relative to the terminal Operation frame. The runner compares the encoded Instance snapshots across the pair. The production projector resolves the disposable Reverb tenant once before the Rust leg starts.
The runner takes the outer fleet lock and creates a private authenticated Swamp repo and database for each leg. Both workflows check the reserved ID, recorded commit, activation, cleared setup flag, absence of Routes and Processes, and the original file's inode, owner, hard link and bytes. The cleanup job tears down the scope and verifies its namespaces and fixture state are absent. The outer runner then removes the private repo and verifies the fixture directory is absent.

The [registration pair](evidence/reverb-pair.json) and [unregister pair](../unregister/evidence/reverb-pair.json) record the matching snapshots and both Swamp run IDs.
