# Wave 4 host control proof

The PHP and Rust legs each use a fresh SQLite Gateway, an isolated NATS bus, and a real executor in a private systemd manager. Swamp runs on `nested-gateway` as `orbit`. The public PHP API admits and replays all requests. Only the Rust leg enables the development worker.

Run `stage PHP_COMMIT RUST_COMMIT RUST_BINARY NESTED_ARTIFACTS` from the Orbit Instance. The nested artifact directory contains the pinned executor and NATS binaries and a PHP installation with the same Composer lock. Both releases use the documented shared Cargo target and two-job build limit. The launcher checks disk usage, validates the workflow, runs the paired comparison and removes the fixture tree.

The proof covers an ordinary Node-owned app-dev systemd Process through start, restart and stop, followed by the first activation of a retained Instance timer with a future one-shot UTC calendar. It matches signed orders, authenticated receipts and the executor journal, checks the public result and same-key replay, and reads systemd state independently. The timer's sibling stays disabled and inactive. The final job checks that both systemd scopes and their fixture data are gone.
