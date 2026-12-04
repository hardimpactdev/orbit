# Retained AppProd Rollback

Run the same retained-release Rollback through the public Gateway API with PHP and Rust ownership. Each leg starts with two sealed guests on a disposable AppProd target. Release B serves through real Caddy and owns a running Process. Release A has a reserved address and is stopped. Both releases use a real pinned PHP and FrankenPHP runtime.

Run `./run-pair` on Shark. Set `MIG_ROLLBACK_AGENT` to the rebuilt agent, `MIG_ROLLBACK_WORKER` to the rebuilt Rust Gateway worker, and `MIG_ROLLBACK_NATS` to the verified NATS server. The launcher holds the shared fleet proof lock during preparation, execution and cleanup. The PHP and Rust legs use the same Gateway revision and deterministic Git commits.

The proof checks deployment history, the public result and the released Instance hold. On the Node it independently checks the live selector, exact inventory, previous and current boot ownership, running retained worker, confirmed retirement, selected upstream and real HTTPS content. The Rust leg also requires the signed observation and durable order milestones. Cleanup removes both guest releases, the dedicated Caddy site and trust material, and the isolated Gateway state.
