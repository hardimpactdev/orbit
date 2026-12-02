# WebSocket App Rotate R2 on Beast 4225

`app-rotate-revokes-old-secret` compares ordinary authenticated keyed Rotate through stock PHP and the shared private WebSocket listener. Each run uses disposable WireGuard namespaces, SQLite state, Reverb, a Valkey Operations queue, and the PHP relay. The approved chart and brief remain pinned at `81b0a24ae529eb868bfe6ea2dfcdd1437280b612`.

PHP selects Rotate through `ORBIT_RUST_WEBSOCKET_ROTATE_SOCKET` after public access and keyed replay. A single by-name query samples attachment presence. An attached app uses the stock path. Rust rechecks absence under the SQLite writer. The shared private listener uses `SPIKE_WEBSOCKET_SYNC_SOCKET` and registers Rotate with `SPIKE_WEBSOCKET_ROTATE=1`. Its launcher provides a fixed environment without either Gateway encryption-key variable. PHP prepares the replacement as opaque ciphertext through the stock encrypted model cast.

## Run the case

Build the candidate with the locked manifest, one job, incremental builds disabled, and Cargo target, scratch and XDG directories on disk under `/home/agent`. Stage the unchanged stock source first and use the exact candidate executable for Rust.

```bash
spikes/laravel-rust-queue/swamp/websocket-rotate-r2/stage stock
spikes/laravel-rust-queue/swamp/websocket-rotate-r2/stage rust "$candidate_commit" "$candidate_executable"
```

Staging uses the existing `orbit` Swamp identity on `nested-gateway` and creates a separate repository in `/home/orbit/wrr2`. From that directory's `repo`, validate and run the native workflow with one unique fixture name per leg.

```bash
swamp workflow validate app-rotate-revokes-old-secret --json
swamp workflow run app-rotate-revokes-old-secret --input root=/home/orbit/wrr2 --input owner=stock --input fixture=ws-rotate-s1 --timeout 9m --json
swamp workflow run app-rotate-revokes-old-secret --input root=/home/orbit/wrr2 --input owner=rust --input fixture=ws-rotate-r1 --timeout 9m --json
```

The probe keeps the original target and control sockets open through admission. It waits for the accepted report and target close, reconnects on the same public key, and sends two event requests that differ only in signature. It observes rejection and a bounded period without delivery before sending the replacement-signed request. The fixture records app and attachment observations and counts the embedded PHP selector `EXISTS` as one SQL statement. It also checks the relay and both successful cleanup steps. [Native workflow](workflow-app-rotate-revokes-old-secret.yaml)
