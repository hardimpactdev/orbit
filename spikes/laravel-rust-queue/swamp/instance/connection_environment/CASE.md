# container-sync-sets-one-stored-key

Run `./run-pair` on the migration Instance with `MIG_CONNECTION_WORKER`, `MIG_CONNECTION_AGENT` and `MIG_CONNECTION_NATS` pointing to the rebuilt worker, rebuilt orbit-agent and verified NATS server. Set `MIG_INSTANCE_SERVICE_BINARY_REVISION` to the commit used for the Rust binaries.

The fixture uses the ordinary environment sync API on a running development container with one key stored through the normal update action. It mounts the pinned PHP runtime read only and starts the managed web unit. The initial file also contains an unrelated handwritten value. The fixture checks the exact edited bytes and owner, group, permissions and modification time. It checks that Laravel clears the cached configuration and that the web unit’s active invocation changes.

Swamp verifies HTTP 202 and the terminal key lists, confirms that pending ownership is cleared, and compares the PHP and Rust results. The fixture checks that the public result and Rust receipts omit the stored value. Teardown verifies the fixture guest, ACL, isolated database and credential staging are gone. This case keeps the network paths stable.
