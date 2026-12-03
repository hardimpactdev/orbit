# Paired WebSocket proofs

The PHP and Rust legs use the same Gateway revision and separate databases, NATS stores, WireGuard peers, and Reverb processes. Both enter through the PHP API. The Rust leg checks the public handler trace before comparing HTTP and MCP Operation replay, Reverb's applied revision, signed event delivery over trusted WebSockets, and the close codes for deleted or rotated apps. The authorized Orbit subscriber captures Operation and Activity frames before admission. The comparator normalizes allocated IDs, timestamps, and durations. The final job removes both fixture trees and verifies both scopes stopped.

Stage a fresh bundle from a successful Route stage and provide the current Rust Gateway executable.

```sh
bash apps/gateway-rust/swamp/websocket/stage-parity core-ws-example core-rt-example /home/agent/cargo-target/debug/orbit-gateway
incus exec nested-gateway -- runuser -u orbit -- env HOME=/home/orbit \
  bash -c 'cd "$1/repo"; exec /usr/local/lib/orbit-swamp/swamp-env swamp workflow run core-websocket-sync-paired --timeout 100 --input bundle="$1" --input fixture=ws-sync-example --json' _ /home/orbit/core-ws-example
```

Use `core-websocket-app-create-paired` and `core-websocket-app-destroy-paired` for the other public Rust handlers. `core-websocket-app-rotate-paired` attaches two Instances per leg, verifies rollback on an unreadable environment value, and reads the committed credentials through PHP after switching back. Use a fresh fixture name per run. Remove the staged bundle after saving sanitized evidence. [Pass-through evidence](pass-through-evidence.json)
