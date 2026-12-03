# Paired live Task publication

Run from the outer development Instance with a built Rust Gateway, executor, pinned NATS server, and GitHub CLI on PATH.

```sh
spikes/laravel-rust-queue/swamp/tasks/publish/run-live-pair \
  /absolute/path/to/worker /absolute/path/to/executor /absolute/path/to/nats-server
```

The runner starts an authenticated local Swamp server and a disposable Gateway database for each leg. Each leg starts with the same base and clean checked commit in a fresh Incus copy. A private HTTPS forge serves an existing draft and runs Git's smart HTTP backend against a bare repository. The forge records the actual receive-pack ref change and scoped grant revocations.

The Rust leg deploys the read provider generated from the stock workflow. It requires the native guard and cleanup assertions before the worker exports, verifies, imports, and pushes the bundle through signed steps. Both legs admit through the ordinary Gateway and independently verify the updated branch, unchanged base and draft, and retired grants. The stock workflow sends one identical title/body PATCH. The Rust path reuses that draft after reading it back. The runner compares the public results, checks the guest checkout, and removes both fixtures.

Set `ORBIT_TASK_PUBLISH_PROOF_SCENARIO=workflow-refusal` to commit a workflow path in each copy. Both legs must return the same refusal and path without updating the remote branch.

Set `ORBIT_TASK_PUBLISH_PROOF_SCENARIO=docs-waiver` to append a docs waiver in each copy’s proposed body. The Rust read provider hands the same Operation to the stock workflow. Both legs must publish the waiver once with one branch push and a stable keyed replay.
