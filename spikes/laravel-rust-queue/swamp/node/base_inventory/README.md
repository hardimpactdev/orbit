# Services inventory SSH fixture

Run `./ssh-preflight` from the migration worktree. It starts OpenSSH inside disposable network, PID and mount namespaces on `nested-gateway`. The launcher keeps the guest user namespace so OpenSSH can set supplementary groups. A private mount supplies a public-key-only account view and a synthetic agent secret. The fixture accepts traffic only on its own loopback.

For the paired transport proof, run `cargo test --locked --bin orbit-gateway-laravel-rust-queue families::node_tool` in the spike and use the test executable path printed by Cargo:

```sh
LIVE_SWAMP=1 RUST_TEST_BINARY=/absolute/path/to/test-executable ./ssh-preflight
```

The launcher runs `transport-proof.yaml` in a private Swamp repository as `orbit`. The fixture rejects a wrong pin, runs the SHA-256-pinned stock collector once per leg, supplies the verifier on stdin, and compares the resulting bounded reports after removing time-varying observations. It verifies the Boolean match, unchanged fixture secret and absence of private material in output. The same fixture checks the enrollment adapter's pinned bootstrap and managed reads against synthetic Darwin responses. The cleanup job removes the fixture, and the launcher independently removes the private repository before emitting evidence.

The Operation workflow in `proof.yaml` needs a complete fixture adapter providing stock Gateway admission, the Swamp vault lifecycle and Doctor observations. A live Operation pair also needs Gateway wiring for the Rust transport. Enrollment parity requires an already-authorized macOS WireGuard peer.
