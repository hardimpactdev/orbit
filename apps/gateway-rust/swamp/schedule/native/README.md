# Native Schedule create and destroy

Run `stage PHP_REVISION RUST_REVISION WORKER_BINARY ORBIT_AGENT_BINARY NATS_ARCHIVE` from the Orbit task host. The runner verifies the pinned NATS archive, stages each Gateway revision in `nested-gateway` and starts isolated Gateway and Node namespaces. The PHP leg uses a private Swamp server and worker. The Rust leg starts the cron owner alongside the receipt worker and creates disposable recipient and material keys. The final job removes both namespaces.

The paired workflow exercises enabled and disabled Node-owned Schedules using ordinary Gateway routes. It checks immediate settlement, keyed replay, exact repeat, changed-specification conflict, effective trigger and command custody. The runner disables and re-enables the active definition, waits for its first UTC fire and then admits a separate manual Run. Both legs must retain the successful fire in Operation history, run the command as the Node account and write one attributed journal marker per invocation. Both definitions are removed through the public delete route. An independent observation checks that the effective trigger and protected material were retired.

Run and teardown metadata are emitted on standard output without command bytes, key material, credentials or ciphertext.
