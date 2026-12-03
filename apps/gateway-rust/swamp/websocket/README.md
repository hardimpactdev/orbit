# Paired WebSocket proofs

The PHP and Rust legs use the same Gateway revision and separate databases, NATS stores, WireGuard peers, and Reverb processes. Both enter through the PHP API. The Rust leg checks the private listener trace before comparing Operation replay, Reverb's applied revision, signed event delivery over trusted WebSockets, and the close codes for deleted or rotated apps. The final job removes both fixture trees and verifies both scopes stopped.

Stage a fresh bundle from a successful Route stage and provide the current Rust Gateway executable.

```sh
bash spikes/laravel-rust-queue/swamp/websocket/stage-parity core-ws-example core-rt-example /home/agent/cargo-target/debug/orbit-gateway-laravel-rust-queue
incus exec nested-gateway -- runuser -u orbit -- env HOME=/home/orbit SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key \
  bash -c 'cd "$1/repo"; exec swamp workflow run core-websocket-sync-paired --timeout 100 --input bundle="$1" --input fixture=ws-sync-example --json' _ /home/orbit/core-ws-example
```

The other workflows are `core-websocket-app-create-paired`, `core-websocket-app-destroy-paired`, and `core-websocket-app-rotate-paired`. Use a fresh fixture name per run. Remove the staged bundle after saving sanitized evidence.
