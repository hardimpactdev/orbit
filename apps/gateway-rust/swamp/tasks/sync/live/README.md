# Signed task sync comparison

From the Orbit development Instance, run the proof with the Gateway revision, its Rust Gateway and executor binaries, and NATS 2.15.2.

~~~sh
spikes/laravel-rust-queue/swamp/tasks/sync/run-live-pair \
  GATEWAY_COMMIT /path/to/orbit-gateway-laravel-rust-queue /path/to/nats-server /path/to/orbit-executor
~~~

The runner uses the cached `orbit-instance-70ed2119683a` image on `nested-app-dev` and the matching PHP dependencies on `nested-gateway`. Each leg admits sync for an existing external task group and its own running copy. The old branch stays at the old commit, the new default object is present in the copy, and a private mirror must still fetch that object. The stock leg uses the PHP engine. The Rust leg enables `ORBIT_RUST_TASKS_SYNC` and verifies Rust ownership. Both subscribe to the same executor protocol using a fresh Gateway NKey and the Gateway's normal Node auth callout.

The loopback Swamp server uses a fixture token and CA. The isolated origin only accepts CONNECT for the GitHub App API and Git smart HTTP. It counts only successful, credentialed requests and the initial Git authentication challenges. No GitHub provider or reusable grant is used. Each leg runs the same persistent Swamp workflow in its private repository, checks the public result and signed step count, and verifies the unchanged worktree and moved tracking ref independently. The outer runner compares the two results, then removes both copies, private mirrors, transient services, and staged Gateway and Swamp repositories.
