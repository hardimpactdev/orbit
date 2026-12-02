# Registration environment protection proof

Both workflows use the same reserved host checkout fixture inside nested-gateway. The stock leg submits the public registration and waits for the real Swamp job. The Rust leg submits the same public request, binds the captured Operation to the scoped Rust worker, and delivers its start through the PHP JetStream subscriber. The disposable executor advertises `file.ensure_metadata` and applies a signed order. The proof applies the existing PHP projection to the Rust outcome and checks the public Operation read.

The worker binding and projection call are supplied by the Rust proof driver pending the family integration. The checkout uses a disposable mount and network namespace inside the nested Gateway. The public route admits the Operation on both legs.

Build the current spike Gateway and the agent workspace's `orbit-executor` binary in `/home/agent/cargo-target`. Supply the pinned Gateway NATS release binary through `REGISTER_NATS_SERVER`.

```bash
../unregister/run-stock register
REGISTER_NATS_SERVER=/path/to/nats-server ../unregister/run-stock register-rust
```

The runner takes the outer fleet lock and creates a private authenticated Swamp repo and database for each leg. Both workflows check the reserved ID, recorded commit, activation, cleared setup flag, absence of Routes and Processes, and the original file's inode, owner, hard link and bytes. The cleanup job tears down the scope and verifies its namespaces and fixture state are absent. The outer runner then removes the private repo and verifies the fixture directory is absent.
