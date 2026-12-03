# Node-owned native Schedule disable

The candidate uses Laravel's private Unix listener for the admission handoff. Set `ORBIT_RUST_SCHEDULE_SOCKET` on PHP to the Rust listener's `SPIKE_ROUTE_SOCKET` to select this slice. PHP performs the ordinary access, idempotency, and request checks. The listener uses the pinned `swamp` CLI and requires `SWAMP_SERVE_URL` and `SWAMP_SERVER_TOKEN_FILE`. For a private CA, set `SWAMP_CA_CERT`. The control call leaves the workflow and its command copy in place. The SQLite write transaction holds the replay check, trigger acknowledgement, Operation and Schedule update together. Its remote call has a ten-second deadline.

## Run the paired proof

Create a fresh, mode-0700 directory with `mktemp -d /home/orbit/schedule-disable-XXXXXXXX` inside the nested Gateway. Stage the proof files there and place an executable copy of the candidate binary at `gateway-rust`. Stage two disposable Laravel source trees with installed dependencies at `php/apps/gateway` and `rust/apps/gateway`. Use the parent PHP tree for the stock leg and the updated middleware for the Rust leg. Exclude live configuration, environment files, caches and logs. Each leg runs its own migrations and starts a fresh Swamp serve with a fixture token and TLS certificate.

Run the commands below from the fixture directory as `orbit`, with `HOME=/home/orbit` and `SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key`. The proof launcher needs ambient `CAP_NET_BIND_SERVICE` for the isolated loopback TLS listeners on port 443, which the stock PHP control client uses. Set it on the proof process only.

```bash
swamp repo init proof --tool none --no-vault --no-telemetry
mkdir -p proof/workflows
cp proof.yaml proof/workflows/workflow-schedule-disable-paired.yaml
fixture=${PWD##*/}
cd proof
swamp workflow run schedule-disable-paired --input "fixture=$fixture" --no-telemetry --json
```

The workflow compares both HTTP admissions, the keyed replay and compact Operation read, the stored Operation and Schedule state, and the override's absence in each independent serve. It checks the Rust Unix ingress was hit exactly once and the workflow remains present. The final job checks the leg directories and processes are gone. After capturing sanitized results, remove the outer fixture and confirm its directory is absent.

## Protected native command records

Stage the paired Reverb fixture with `apps/gateway-rust/swamp/websocket/stage-parity`, then run `schedule-disable-record-paired` with its `bundle` and a fresh `fixture` name. The stock leg uses the normal PHP API and the Rust leg uses the existing trusted adapter. Both seed a Rust-owned Schedule with an empty command column and PHP-sealed material, disable its trigger, and compare the complete `schedule.updated` payload to PHP's Schedule DTO through an authorized Reverb subscription. The persisted Rust snapshot keeps the protected command encrypted. [Sanitized evidence](evidence/sealed-reverb.json)
