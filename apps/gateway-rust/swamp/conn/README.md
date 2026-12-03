# Conn stock PHP feature baselines

Each `proof.yaml` calls the stock PHP feature tests for its operation and asserts successful fixture removal. Set `repo` to the absolute path of this checkout on the Swamp worker and `vendor` to an installed Gateway development vendor directory. The worker needs PHP 8.5, Python 3, Git, Bash, GNU coreutils. The helper archives the pinned stock source, regenerates its MCP manifest and runs Pest with a private temporary directory and in-memory SQLite. Copy the workflow into the disposable Swamp repository’s `workflows/` directory as `workflow-conn-<operation-with-hyphens>-php-baseline.yaml`. Validate and run it using the matching workflow name. The helper also accepts the operation suffix, checkout path and vendor path directly.

The tests cover PHP admission and projection using fake provider or Swamp boundaries. Their evidence does not establish a native Swamp dispatch, Conn 0.7.0 server effects, target notices, or PHP–Rust parity. The live acceptance cases are in the individual operation briefs.

The helper removes its unique fixture on exit, including a test error or timeout, and verifies its removal before printing results. Raw test output and generated files stay inside the fixture. Evidence records the nested Swamp run ID, the assertion verdict and sanitized test counts.

## Revocation component comparison

[pairing_revoke/component-proof.yaml](pairing_revoke/component-proof.yaml) runs the stock Swamp behavior and the Rust tests for five synthetic selection and receipt cases. Use a disposable Swamp repository on the nested Gateway. Compile the candidate test harness with Rust 2024 by declaring the candidate `src/families/conn_tasks/conn/selection.rs` file as `mod conn` in a temporary crate root and running `rustc --edition 2024 --test`. Name the executable `conn-unit`.

Stage `conn-unit` and [compare.ts](pairing_revoke/compare.ts) in an orbit-owned `mktemp -d /home/orbit/conn-component.XXXXXXXX` directory. Install the workflow in the disposable repository’s `workflows/` directory, pass the staged directory as `fixture`, and pass a checkout of the pinned stock behavior as `stock`. Run Swamp in the nested Gateway as `orbit` with `HOME=/home/orbit` and `SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key`. Remove the staged directory and the disposable repository when the workflow returns. The comparison removes its synthetic provider replies and checks their removal before emitting counts.

This comparison covers the component boundaries with synthetic inputs. Full parity requires an authenticated Conn 0.7.0 snapshot, live provider revocation, and exact Gateway settlement for both owners.

## Paired PHP and Rust contracts

Use [paired/proof.yaml](paired/proof.yaml) in a disposable Swamp repository on `nested-gateway`. Stage [paired/run.sh](paired/run.sh) and the crate's compiled main test binary as `run.sh` and `conn-tests` in an orbit-owned `mktemp -d /home/orbit/conn-paired.XXXXXXXX` directory. Compile with `CARGO_TARGET_DIR=/home/agent/cargo-target cargo test --locked --no-run` from the spike crate. Name the workflow file `workflows/workflow-conn-php-rust-paired.yaml`. Run with `HOME=/home/orbit`, `SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key`, and `--input bundle=<staged-directory>`. Remove the staged directory and disposable repository after the run. The workflow removes its own stock source, vendor, and log fixture on exit.

The stock side exercises PHP admission and projection fixtures. The launch filter covers existing-target authorization, encrypted intent, the child version pins, and late cancel refusal. The Rust side uses a disposable loopback HTTP and WebSocket provider and checks launch settlement against an exact child identity. The proof leaves end-to-end Gateway ownership and live Conn effects pending.

The paired runner also checks the SQLite attempt fence. It exercises wrong-run rejection, receipt replay, recovery of an elapsed attempt, terminal receipt reads and retirement after the Operation reaches a terminal state. The [provider attempt design](../../conn-project-tasks-design/conn/provider-attempts.md) records the parent-owned runtime wiring needed for a public mutation comparison.

## Candidate Gateway settlement

Run [paired/run-nested](paired/run-nested) with the locked main test binary to stage and clean up the paired contracts. Run [gateway-parity/run](gateway-parity/run) with the candidate serving binary and PHP commit to exercise the candidate Gateway's private settlement. The second fixture drives all four PHP admissions through the Unix listener and a loopback provider. It verifies the durable domain results, encrypted receipt retirement, and absence of duplicate provider calls on replay. The workflow ends the fixture processes and removes its database, socket and staging directory.

## Core Operation cancellation

Run `operation-cancel/run-proof REVISION DEBUG_BINARY` from this directory. The launcher restarts Swamp serve on `nested-gateway` and stages the committed PHP Gateway and Rust binary in a disposable directory. The workflow sends three requests to `POST /api/v1/operations/{operation}/cancel` on each of two freshly migrated databases. One leg runs PHP. The other forwards the same requests through the configured Rust socket and checks the listener trace.

The requester has access only to another Node. The pair compares the disabled refusal, a queued pairing cancellation and a repeated terminal cancel, including the response, persisted Operation, one Activity per request and record events on the Operation and fleet channels. It compares PHP broadcast events with the committed Rust broadcast outbox before Reverb delivery. [Paired run](operation-cancel/evidence.json)

## Public Gateway provider pair

Run `gateway-parity/run-public-pair STOCK_COMMIT CANDIDATE_COMMIT CANDIDATE_BINARY` from this directory. The runner stages both committed Gateway trees with matching dependencies on `nested-gateway`. Swamp runs as `orbit` and starts a temporary, token-authenticated Swamp serve and a labeled worker for stock PHP. The candidate runs with a separate Gateway database and the dedicated `ORBIT_RUST_CONN_OPERATIONS_SOCKET` listener. The runner reserves loopback TCP port 443 for the stock Gateway's Swamp client and uses a private mount namespace for temporary files.

Both legs send HTTP requests to the Gateway front controller and use the ordinary start queue, with independent providers implementing the Conn wire contract on loopback. The workflow compares the four terminal polls and provider request counts, checks keyed replays and protected credential custody, and removes all staged files. [Paired run evidence](gateway-parity/evidence/public-provider-pair.json)


## Conn Server 0.7.0 over WireGuard

Pass an installed Conn Server 0.7.0 executable as the fourth argument to `gateway-parity/run-public-pair`. The runner checks its version and starts a fresh store for each owner. The outer workflow runs as `orbit` on `nested-gateway`. The disposable network namespace contains the stock and candidate Gateways, the providers, and a WireGuard tunnel with a separate caller namespace. The live proof requires the nested Gateway’s existing WireGuard, Incus, and passwordless sudo support.

The driver verifies the public operation results, the one-time pairing reveal and held-session reads, and the post-revocation authentication state directly against Conn Server. The provider reply-loss fixture forwards a pairing issue or redemption to Conn Server and closes the connection before returning its response. The driver checks each durable unknown outcome and that Conn accepted each request once. It also checks that the uncertain redemption withdraws the hold and admits one owed revoke. The committed evidence contains normalized results and no bearer, pairing credential, or WireGuard private key.
