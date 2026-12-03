# Gateway broadcast parity proof

Stage the current Gateway binary and pinned NATS executable according to the [managed service proof](../service-packaging/README.md). Run the workflows in a Swamp repository on the disposable nested Gateway, where the normal websocket role is serving Reverb with the Orbit CA. The harness enables direct publishing only for its temporary release configuration.

`gateway-broadcast-parity` watches the same firewall allow and remove through PHP and Rust. It subscribes to `private-orbit` before admission and pauses Horizon until it has authorized and joined the Operation channel. It replays each request with the original idempotency key and compares per-channel order, event names, and channel and payload values. The comparator substitutes allocated IDs, request IDs, and timestamps. The probe verifies that a local request from an unauthorized address cannot authorize the Orbit channel.

`gateway-broadcast-recovery` pauses the Reverb unit while admitting a firewall write, checks the Rust publishing failure and the Operation's terminal result, and restarts the Rust worker with a committed remove notice pending. The subscriber checks that the removal admission reaches Reverb once. The Rust transaction test separately verifies that rolled-back and private snapshots never enter the committed outbox.

`subscriber.php` accepts a capture directory, Gateway URL, WireGuard source address, Reverb address, and CA file. Create `watch-<id>` files in the capture directory to add Operation subscriptions. It stores raw event data in `frames.jsonl` and creates a marker when each subscription succeeds.
