# restore-interrupted-postgresql-removal

Run `run-pair` on the outer Instance. It runs the same persistent Swamp workflow on nested-gateway for both owners, then compares the observed effects and requires zero leftovers from both legs. Use `run-proof php` or `run-proof rust` to diagnose one leg. Each leg starts with a new `p1-<16 lowercase hex>` fixture. The launcher holds `/run/lock/mig-instance-fleet-proof.lock` through setup, execution, and cleanup, and checks each participating disk against 75% before staging.

Set `MIG_RESTORE_POSTGRES_IMAGE` to an export of the pinned PostgreSQL 18.6 Bookworm image tagged `localhost/restore-proof:18.6-bookworm`. The source digest is `sha256:f1ea2a1a4fb7b68d4836be1fdcb8a6466a89b072158bf9d97663600538c294c5`. For the Rust leg, supply the rebuilt Gateway and executor through `MIG_RESTORE_GATEWAY` and `MIG_RESTORE_EXECUTOR` and the pinned NATS server through `MIG_RESTORE_NATS`.

The stock Gateway, Swamp worker, SSH endpoint and Caddy run in the fixture's private mount and network namespace on nested-app-dev. The Rust leg runs the same PHP API against the isolated SQLite store and adds the Rust worker, private NATS bus and signed Node executor. Each leg uses a new Git checkout, PostgreSQL Docker run, TLS authority and Caddy configuration. The outer workflow reaches the fixture through a bounded SSH driver.

- **Setup** seeds an interrupted removal of a host development Instance and its one retiring private Route. The PostgreSQL catalog holds an admitted database and an unrelated sibling. The journal includes matching rows and stale entries.
- **Act** submits `instance.restore` through the PHP API and polls that exact Operation to its terminal state.
- **Observe** reads the live site over trusted TLS, verifies the same Instance and Route became active, and checks that only the matching fence was removed. It verifies the recorded worker owner and released Instance lock.
- **Cleanup** stops the private services and removes the fixture's resources. Save only sanitized identifiers, observed facts, and the cleanup verdict as evidence.

The Rust candidate qualifies one private Route on one serving Node. PostgreSQL orders attach to the exact admitted Docker runs through sealed credentials. A live signed executor smoke on nested-app-dev verified missing, open, and closed catalogue rows. It verified that a closed database prevents journal deletion and that a successful clear preserves mismatched OIDs and sibling fences. The smoke's PostgreSQL container, image, and staging directory were removed.

Both paired legs passed their checks and cleanup with zero leftovers. [Paired Restore evidence](evidence/restore-pair.json)
