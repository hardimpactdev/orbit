# WebSocket App Destroy R2 on Beast 4225

`app-destroy-revokes-key` compares ordinary authenticated keyed DELETE through stock PHP and the shared private WebSocket listener. Each run uses its own WireGuard namespaces, SQLite file, Reverb process, Valkey Operations queue and PHP notice relay. Each app has its own signing material inside the fixture. The approved chart and brief remain pinned at `c4a168f9f6a60a227ffea6f899ceff15e054edc1`.

## Run the case

Build the candidate with the locked manifest, one job, incremental builds disabled, and Cargo target, scratch and XDG directories on disk under `/home/agent`. Stage stock first and use the exact candidate executable for Rust.

```bash
spikes/laravel-rust-queue/swamp/websocket-destroy-r2/stage stock
spikes/laravel-rust-queue/swamp/websocket-destroy-r2/stage rust "$candidate_commit" "$candidate_executable"
```

The staging adapter uses the existing `orbit` Swamp identity on `nested-gateway`. It stages immutable application sources and dependencies in `/home/orbit/wdr2`. From that directory's `repo`, validate and run the existing Swamp workflow with a unique fixture name for each leg.

```bash
swamp workflow validate app-destroy-revokes-key --json
swamp workflow run app-destroy-revokes-key --input root=/home/orbit/wdr2 --input owner=stock --input fixture=ws-destroy-s1 --timeout 9m --json
swamp workflow run app-destroy-revokes-key --input root=/home/orbit/wdr2 --input owner=rust --input fixture=ws-destroy-r1 --timeout 9m --json
```

PHP selects Destroy with `ORBIT_RUST_WEBSOCKET_DESTROY_SOCKET`. That socket uses the existing `SPIKE_WEBSOCKET_SYNC_SOCKET` listener setting in Rust. PHP retains the relay with `ORBIT_RUST_ENGINE_SOCKET` configured on both processes. For the proof only, the fixture records the attachment reads from PHP's query event and Rust's database listener. Caddy records public paths, FPM verifies PHP entry, and the Reverb wire probe observes the target close code and keeps the original control connection open.

## Beast result

| Admission owner | Native run | Fresh attachment SELECTs | Fresh private exchanges | PHP relay claims |
| --- | --- | ---: | ---: | ---: |
| Stock PHP | `8b88a13a-168e-40bf-bb08-c4ebe7b18bd0` | 2 | 0 | 0 |
| Candidate Rust | `85895235-5f6b-471b-a15b-63ba1695711a` | 1 | 1 | 1 |

Both legs returned 202 with queued sequence 1 and settled to `succeeded` with `backend=applied` at revision 5 from the established Reverb boot. The original target closed with 4001. A fresh request using the old key received HTTP 101 followed by Pusher error and close code 4001 before a session was established. The original control socket received the second signed event. Keyed replay returned the same numeric and UUID receipts without a private exchange. A fresh key for the absent app returned 404 and caused no mutation. Both cleanup assertions passed. [Native history and exact pins](evidence.json)

The first stock attempt hit a client-library header type error before the DELETE. Its native run and passing cleanup are retained in the evidence. The focused executable check separately covers refusal precedence, an attachment committed by a preceding SQLite writer, late alias and receipt replay, and database version-fence rollback.
