# Public Schedule disable

Set `ORBIT_RUST_FAMILIES=schedule` and `ORBIT_RUST_SOCKET` on PHP to select the Rust HTTP handler for `schedule:disable`. Rust validates the peer, serving Node access, body and idempotency key before asking the private engine worker to qualify the target. The worker removes Swamp overrides with the pinned CLI. Both runtimes hold the same `$ORBIT_HOME/locks/schedule-changes/<schedule-uuid>.lock` file across synchronous changes, and Rust opens the SQLite write transaction after Swamp acknowledges the change.

## Run the paired proof

Create a fresh, mode-0700 directory with `mktemp -d /home/orbit/schedule-disable-XXXXXXXX` inside the nested Gateway. Stage `run-pair`, `gateway.php`, `delayed-swamp.py` and `proof.yaml` there and place an executable copy of the candidate binary at `gateway-rust` and a NATS server binary at `nats-server`. Stage two disposable Laravel source trees with installed dependencies at `php/apps/gateway` and `rust/apps/gateway`. Use the parent PHP tree for the stock leg and the updated middleware for the Rust leg. Exclude live configuration, environment files, caches and logs. Each leg runs its own migrations and starts a fresh Swamp serve with a fixture token and TLS certificate.

Run the commands below from the fixture directory as `orbit`, with `HOME=/home/orbit` and `SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key`. The proof launcher needs ambient `CAP_NET_BIND_SERVICE` for the isolated loopback TLS listeners on port 443, which the stock PHP control client uses. Set it on the proof process only.

```bash
swamp repo init proof --tool none --no-vault --no-telemetry
mkdir -p proof/workflows
cp proof.yaml proof/workflows/workflow-schedule-disable-paired.yaml
fixture=${PWD##*/}
cd proof
swamp workflow run schedule-disable-paired --input "fixture=$fixture" --no-telemetry --json
```

The workflow compares HTTP admission, HTTP and MCP retries, refusal Activity, Operation polling and the final Schedule state. A 29-second Swamp acknowledgement delay exercises the synchronous response deadline. The Rust leg then stops the listener, checks the 503 and its Activity, and submits a fresh disable through PHP. The final job removes the leg directories and processes.

## Protected native command records

Stage the paired Reverb fixture with `apps/gateway-rust/swamp/websocket/stage-parity`, then run `schedule-disable-record-paired` with its `bundle` and a fresh `fixture` name. Both legs send Disable to the public Gateway URL. Both seed a Rust-owned Schedule with an empty command column and PHP-sealed material, disable its trigger, and compare the complete `schedule.updated` payload to PHP's Schedule DTO through an authorized Reverb subscription. The persisted Rust snapshot keeps the protected command encrypted. [Sanitized evidence](evidence/sealed-reverb.json)
