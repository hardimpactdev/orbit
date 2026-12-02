# WebSocket App Create R2 on Beast 4225

`app-create-serves-key` compares ordinary authenticated keyed POST through stock PHP and the shared private WebSocket listener. Each run uses its own WireGuard namespaces, SQLite file, Reverb process, Valkey Operations queue and PHP notice relay. The approved chart and brief remain pinned at `4a752d325abf7bee02ed56f96c3d98d59f960abf`.

PHP selects Create with `ORBIT_RUST_WEBSOCKET_CREATE_SOCKET` after public access, keyed replay and form validation. The shared private listener uses `SPIKE_WEBSOCKET_SYNC_SOCKET` and registers Create with `SPIKE_WEBSOCKET_CREATE=1`. Its launcher provides a fixed environment without either Gateway encryption-key variable. The PHP Gateway prepares the encrypted stock value and retains Reverb snapshots, reports, settlement and the existing notice relay.

## Run the case

Build the candidate with the locked manifest, one job, incremental builds disabled, and Cargo target, scratch and XDG directories on disk under `/home/agent`. Stage stock first and use the exact candidate executable for Rust.

```bash
spikes/laravel-rust-queue/swamp/websocket-create-r2/stage stock
spikes/laravel-rust-queue/swamp/websocket-create-r2/stage rust "$candidate_commit" "$candidate_executable"
```

Staging uses the existing `orbit` Swamp identity on `nested-gateway` and creates a separate repository in `/home/orbit/wcr2`. From that directory's `repo`, validate and then run the native workflow with one unique fixture name per leg.

```bash
swamp workflow validate app-create-serves-key --json
swamp workflow run app-create-serves-key --input root=/home/orbit/wcr2 --input owner=stock --input fixture=ws-create-s1 --timeout 9m --json
swamp workflow run app-create-serves-key --input root=/home/orbit/wcr2 --input owner=rust --input fixture=ws-create-r1 --timeout 9m --json
```

The observation proves that the new key receives a real signed event after Reverb reports the admitted revision on the established boot. The probe reads the new credential in memory with the stock PHP model and scans the observed public responses, Activity, notices and logs for the two sensitive values. The control socket stays open across admission and receives both signed events. The fixture counts attachment SELECTs through database listeners and records runtime reports, signed notices and engine traffic separately. Cleanup removes both disposable apps and waits for Reverb to report the cleanup revision. [Native workflow](workflow-app-create-serves-key.yaml)

## Beast result

| Admission owner | Native run | Fresh attachment SELECTs | Fresh private exchanges | PHP relay claims |
| --- | --- | ---: | ---: | ---: |
| Stock PHP | `c37f0fd2-117f-47e8-a03a-b4727b8b918a` | 1 | 0 | 0 |
| Candidate Rust | `afc744a7-b458-4ddd-8d84-fc9dbc9a5e8f` | 0 | 1 | 1 |

Both legs returned 202 and reported `succeeded` with `backend=applied` after the established Reverb boot reported revision 4. The new key and original control socket received signed events. An unknown key failed with Pusher error and close code 4001 before establishing a session. The exact replay kept both receipt IDs, and a fresh key for the same name returned stock 422 without a second mutation. Both cleanup assertions passed. [Native history and exact pins](evidence.json)
