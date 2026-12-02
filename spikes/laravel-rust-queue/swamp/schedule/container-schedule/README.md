# Development container Schedule controls

From the outer development Instance, run the proof with the locked Rust worker, the full `orbit-agent` binary, and the pinned NATS 2.15.2 server unpacked from its verified release archive.

```bash
MIG_POWER_GATEWAY_REVISION=<candidate-commit> \
MIG_POWER_RUST=<worker-binary> \
MIG_POWER_EXECUTOR=<orbit-agent-binary> \
MIG_POWER_NATS=<nats-server-binary> \
  spikes/laravel-rust-queue/swamp/instance/sleep/run-stock container-schedule rust
```

The runner starts Swamp in the nested Gateway and stages a private Gateway, executor and Incus guest on the nested app-dev Node. The workflow submits create, enable, disable, manual Run and destroy through the ordinary Gateway routes. It inspects the installed files and observes the command's journal marker only after the workspace environment and account checks succeed. The cleanup job removes the guest, services and fixture data. The outer runner checks that the authenticated fixture listener and staging paths are gone.

The workflow also sleeps and wakes the guest through the Gateway while a calendar slot elapses. It checks the signed timer and power step order, the frozen Run refusal, the enabled timer after thaw, the disabled timer and the journal count.
