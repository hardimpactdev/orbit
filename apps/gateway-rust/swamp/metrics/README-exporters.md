# Metrics exporter preference parity

Each workflow uses a fresh PHP Gateway database for each owner. The stock leg submits the legacy native workflow to a fixture-only Swamp serve. The Rust leg starts its own NATS JetStream server, PHP engine subscriber and Rust worker. The fixture starts with an explicit opposite preference, an eligible Linux Node and no Metrics assignment. The real stock workflow skips the host steps.

## Run either workflow

On `nested-gateway`, as `orbit` with `HOME=/home/orbit` and `SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key`, set `verb` to `enable` or `disable`. Create a fresh directory with `mktemp -d "/home/orbit/metrics-exporter-$verb-XXXXXXXX"`. Stage the following inside that directory.

| Path | Contents |
| --- | --- |
| `run-pair` | Executable copy of `run-exporter-pair` |
| `gateway.php` | Copy of `exporter-gateway.php` |
| `proof.yaml` | Copy of the corresponding `exporter_enable` or `exporter_disable` proof |
| `php/apps/gateway`, `rust/apps/gateway` | Parent and candidate PHP source trees with installed dependencies. Exclude live configuration, environment, caches and logs. |
| `gateway-rust`, `nats-server` | Executable candidate and the Gateway's pinned NATS server |
| `product-workflows/` | Unchanged `operation-metrics-exporter-enable`, `operation-metrics-exporter-disable`, `metrics-prometheus-publish`, `metrics-exporter-node` and `metrics-exporter-allows` YAML files from `swamp/workflows` |

Run the commands below from the fixture directory. Give the proof process ambient `CAP_NET_BIND_SERVICE` to bind the disposable stock TLS listener on loopback. The script serializes use of that listener and uses a separate loopback port for NATS.

```bash
fixture=${PWD##*/}
swamp repo init proof --tool none --no-vault --no-telemetry
cp proof.yaml "proof/workflows/workflow-metrics-exporter-$verb.yaml"
cd proof
swamp workflow run "metrics-exporter-$verb-paired" --input "fixture=$fixture" --no-telemetry --json
```

The pair compares the authorized admission, terminal receipt, keyed replay, persisted preference and zero engine steps. It checks which runtime settled each leg. The cleanup job stops the fixture processes and removes their state. Copy the sanitized observations and run summary, run `run-pair cleanup` if interrupted, and remove and verify the outer fixture.
