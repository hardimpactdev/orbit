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

## Native boot continuations

Use `container-native rust` in the same command to prove cold wake and development deployment. The runner validates the candidate commit's `operation-instance-wake` and `operation-instance-deploy-direct` workflows in the nested Gateway and stages them with their checked-in Ansible assets in a private Swamp server with one worker. The isolated Gateway submits and reconciles each run through its normal queues. The deploy fetches a real second Git commit over fixture-local HTTPS and runs a Project deploy step from its execution copy.

Each leg first uses the managed sleep route. Locked resident pages in the disposable guest exercise the executor's stop branch after timer quiesce. The wake waits for a calendar slot while the guest is stopped. Both legs check the native run history, ordered Rust receipts, timer states, operation status and fence release. The deployment also checks the guest checkout, the step's marker, and the recorded deployment and step events.

The Swamp cleanup job and the outer runner verify removal of the guest, its volume, its NIC ACL, the private services and both staging trees. The runner emits only the evidence fields after cleanup succeeds. Redirect its standard output to a JSON file to retain the proof.
