# Analytics detachment parity

The candidate handles an Instance with a stored site binding and zero tracking Routes. PHP authorizes the caller and checks the start key. The listener sends the admission to the private worker. The worker takes the SQLite writer, asks the shared PHP planner for the captured intent, and commits the terminal Operation and deletion together. The Gateway engine subscriber relays the notices.

On `nested-gateway`, as `orbit` with `HOME=/home/orbit` and `SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key`, create a fresh directory with `mktemp -d /home/orbit/analytics-disable-XXXXXXXX`. Copy `proof.yaml`, `run-pair`, `gateway.php` and `seed.sql` into that directory. Stage two disposable Laravel source trees with installed dependencies at `php/apps/gateway` and `rust/apps/gateway`. Use the migration parent for PHP and the candidate for Rust. Exclude live configuration, environment, caches and logs. Stage the compiled candidate as `gateway-rust`, the pinned NATS server as `nats-server`, and the broker configuration helper from `../../project/routine/start-broker.php` as `start-broker.php`. Make both binaries executable.

Run Swamp from the disposable directory.

```bash
fixture=${PWD##*/}
swamp repo init proof --tool none --no-vault --no-telemetry
cp proof.yaml proof/workflows/workflow-analytics-disable-paired.yaml
cd proof
swamp workflow run analytics-disable-paired --input "fixture=$fixture" --no-telemetry --json
```

The pair checks the public Disable response, keyed replay, compact Operation, Analytics view, notices, absent site binding, and retained settings and Routes. It verifies private ingress and the stored worker on the Rust leg. Copy the sanitized observations and run summary, run `run-pair cleanup` if interrupted, and remove and verify the outer fixture.
