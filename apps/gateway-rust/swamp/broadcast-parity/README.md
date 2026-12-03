# Gateway broadcast parity proof

Stage the current Gateway binary and pinned NATS executable according to the [managed service proof](../service-packaging/README.md). Run the workflows in a Swamp repository on the disposable nested Gateway, where the normal websocket role is serving Reverb with the Orbit CA. The harness enables direct publishing only for its temporary release configuration.

Before the paired run, run `executor-fixture start` from the task copy. It starts the real Node 3 executor with the firewall action enabled and a disposable signing key. Run `executor-fixture stop` after the proof to remove that configuration.

`gateway-broadcast-parity` repeats the same signed firewall allow and remove through PHP and Rust three times. It checks the bound engine run and recorded Rust owner in SQLite. It subscribes to `private-orbit` before admission and pauses engine delivery until it has authorized and joined the Operation channel. Each captured frame is matched to a successful PHP or Rust Reverb send. The HTTP client timestamps completion after reading the response body, and the subscriber timestamps frame receipt.

The comparator checks Orbit frame order, the distinct visible Operation transitions, the content of all Rust progress frames, and the final public Operation state and sequence. It substitutes allocated IDs, request IDs, timestamps and Activity duration. It replays each request with the original idempotency key and verifies that a local request from an unauthorized address cannot authorize the Orbit channel. The last Rust leg forces a database rollback after staging admission and checks that Reverb receives neither an Operation nor a firewall frame for it.

`gateway-broadcast-recovery` pauses the Reverb unit while admitting a firewall write, checks the Rust publishing failure and the Operation's terminal result, and restarts the Rust worker with a committed remove notice pending. The subscriber checks that the removal admission reaches Reverb once. The Rust transaction test separately verifies that rolled-back and private snapshots never enter the committed outbox.

`subscriber.php` accepts a capture directory, Gateway URL, WireGuard source address, Reverb address, and CA file. Create `watch-<id>` files in the capture directory to add Operation subscriptions. It stores raw event data in `frames.jsonl` and creates a marker when each subscription succeeds.
