# php-index-retakes-same-commit-seed

Run `./run-stock` to exercise stock `php artisan instances:php-index` in an isolated Gateway and Swamp repo on `nested-gateway`. The launcher holds `/run/lock/mig-instance-fleet-proof.lock` through setup, the workflow, and cleanup, and requires disk usage under 75%. Each run uses a unique `p1-<16 lowercase hex>` fixture, private Gateway database, and disposable SSH identity.

The fixture gives `nested-app-dev` a fresh marked Incus guest in the ordinary `orbit-instances` project. The guest has a tiny synthetic PHP checkout, a running fixture unit, read-only runtime mounts, and a seed at the current commit. The stock Ansible workflow connects through the fixture SSH endpoint, restricted to the nested Gateway address.

The proof polls the Operation printed by Artisan and checks the stock terminal status and seed record. It independently checks unchanged Git HEAD, refs, tracked and untracked bytes, a fresh invocation of the restarted unit, a replaced same-name seed, and an agent-owned fingerprint with no pending stamp. It boots a copy of the promoted seed and resolves the fixture symbol from Phpactor's cached index.

The launcher stops the fixture processes, removes the marked guest and snapshot copy, and verifies that their storage volumes, SSH endpoint, relay, and private Gateway data are gone. Evidence records only identities, checks, timings, and cleanup status.

Run `./run-pair` with `MIG_RUST_BINARY`, `MIG_EXECUTOR_BINARY`, and `MIG_NATS_BINARY` set to the rebuilt worker, Node executor, and test broker. Each leg runs the stock refresh once to prepare the guest and its seed, then removes only the live fingerprint so the measured refresh has the same seed commit and a changed index fingerprint. The candidate runs through the same Artisan command with a separate signed executor and broker. The harness fails if the candidate admits the measured Operation to PHP, if the public result differs after matching each leg's own commit and agent digest, or if any fixture inventory remains.
