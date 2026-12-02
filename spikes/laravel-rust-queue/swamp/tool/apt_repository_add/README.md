# Tool and first-Router paired proofs

Build the executor and the Rust Gateway worker serially from the candidate revision, then run one persistent workflow per Operation from the Orbit Instance.

```bash
export CARGO_TARGET_DIR=/home/agent/cargo-target CARGO_BUILD_JOBS=2 RUST_TEST_THREADS=2
export PATH=/home/agent/.cargo/bin:$PATH
cargo build --locked --manifest-path apps/agent/Cargo.toml -p orbit-agent
cargo build --locked --manifest-path spikes/laravel-rust-queue/Cargo.toml

stage=spikes/laravel-rust-queue/swamp/tool/apt_repository_add/nested/stage
for operation in cluster.router_set tool.apt_repository_add tool.apt_repository_remove tool.release; do
    "$stage" "$operation"
done
```

The launcher archives the PHP Gateway from `STOCK_REF` (default `origin/main`) and the PHP front door for the candidate from `CANDIDATE_REF` (default `HEAD`). Both must match the installed Composer lock on `nested-gateway`. The stage uses the existing Swamp managed key file to initialize private repositories and mints fixture-local access and worker tokens. Each leg starts a separate Swamp server and worker, Gateway store, NATS server, and executor. The candidate enables Rust receipts for the selected Operation. The two legs run in sequence in separate PID, mount, and network namespaces without default routes.

The signed APT repository exposes one amd64 package over private HTTPS. The launcher destroys the OpenPGP signing key after signing the index. Router Set uses the same repository as its system source and the pinned Caddy DEB with its recipe digest intact. Release installs a small single-binary archive pinned in both staged recipes. The fixture changes the artifact URLs in the archived recipes to use its private HTTPS server. APT sources, indexes, package state, CAs, and release paths sit on private mounts. The Router fixture assigns its private Swamp worker the control Node ID required by the stock firewall workflow. The release executor sees a private filesystem root so it can resolve the full ancestor chain during archive validation.

Each workflow sends keyed requests to the ordinary HTTPS API, polls the Operation, replays the request, and checks the archived Gateway's SQLite state and target files independently. The final job removes both fixture trees after confirming their PID namespaces have exited. The stage also checks the outer runner and staging directories. Successful evidence goes to standard output. Sanitized failures and outer cleanup go to standard error. Use [validate-stage](validate-stage) for the staging-only check. [Runtime preflight evidence](../evidence/runtime-preflight.json)
