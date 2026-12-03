# host-env-import-adopts-owned-file

From the outer Orbit Instance, run `./run-stock`. The launcher holds `/run/lock/mig-instance-fleet-proof.lock` through teardown, checks disk usage on both hosts, and runs an authenticated Swamp workflow as `orbit` on `nested-gateway`. It archives the pinned PHP build and copies the installed dependencies after checking the Composer lock files.

The fixture gives the stock PHP Gateway a fresh SQLite database, a new Laravel encryption key, and a private stock Swamp serve and worker. The SSH target, staging paths, ports, vault, and credentials are fixture-owned. The target is an SSH service in the fixture's private mount and network namespaces on the nested Gateway. It represents the host-checkout placement and uses a regular file owned by the SSH account. No existing app Node is needed for this case.

The workflow submits one ordinary `POST /api/v1/instances/1/environment/import` in merge mode and requires HTTP 202. It runs the Gateway's standard Operation reconciler and polls the public Operation until it succeeds. It then verifies unchanged file bytes, encrypted storage, preservation of a previously stored key, the public result and the absence of the staging and vault copies.

The final job stops the fixture's transient unit and checks that its cgroup is gone. The launcher's exit trap repeats the stop check and deletes the private repository, database and credentials, including on interruption and failed setup. The launcher emits the sanitized evidence only after both cleanup checks pass.

For the candidate, set `MIG_FIXTURE_OWNER=rust` and provide `MIG_RUST_BINARY`, `MIG_EXECUTOR_BINARY`, and `MIG_NATS_BINARY` from the committed candidate and the pinned broker release. The fixture starts the broker, signed-read executor, and Rust worker in private namespaces and uses the ordinary admission and durable engine consumer. It checks the Rust owner, two confirmed point reads, removal of the sealed ranges, and replay with the same idempotency key. The host checkout is local to the fixture and needs no Incus application copy.

The paired run at `46b4f75c95` recorded the same public result on both legs with zero leftovers. To repeat that revision, set `MIG_GATEWAY_REVISION=46b4f75c95` on both invocations and use binaries built from the corresponding Rust sources. [PHP evidence](evidence/wave3-paired-php.json) · [Rust evidence](evidence/wave3-paired-rust.json)
