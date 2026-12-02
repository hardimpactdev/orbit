# Process lifecycle paired proof

Run `stage PHP_REVISION RUST_REVISION RUST_WORKER ORBIT_AGENT NATS_ARCHIVE` from the Orbit instance. Supply the NATS 2.15.2 Linux x86-64 release archive and binaries built from the revisions being compared. The guest uses its installed Composer dependencies and a private copy of the stock Process workflows.

Each leg admits ordinary Gateway requests against its own SQLite database and private systemd manager. The PHP leg uses its stock Swamp worker. The Rust leg records signed orders and matched receipts while PHP serves the same API. The proof compares stopped creation, a running command update, and removal. The cleanup job checks both fixture scopes and removes their state.
