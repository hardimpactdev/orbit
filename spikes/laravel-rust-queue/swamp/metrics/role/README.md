# Metrics role lifecycle proof

`paired.yaml` enables Metrics and removes it with data retention through the ordinary Gateway API. Each leg starts with its own Gateway store, private Swamp or Rust worker, systemd manager, Docker daemon, firewall, SSH host identity and CA. The stock leg uses the official workflows from the supplied Gateway commit.

The comparison checks authenticated Grafana login, Prometheus readiness and both exporter scrapes, HTTPS with the fixture CA, role and publication fence release, and idempotent API replay. It checks retained sentinel files in both named Docker volumes after removal and verifies that the Metrics containers, configuration, certificate, firewall rules and exporter files are gone. The adapter removes the retained fixture volumes and verifies its namespace, cgroup and files have been cleaned up.

Run from the workspace with the rebuilt agent and worker and the offline assets staged for the Metrics credential proof. The asset directory also needs the pinned Prometheus manifest and layers under `images/prom`. The stage script checks both disk mounts, verifies archive and package pins, and creates a disposable runner in `nested-gateway`.

```sh
spikes/laravel-rust-queue/swamp/metrics/role/nested/stage \
  <stock-commit> <candidate-commit> <orbit-agent> <rust-worker> <asset-directory> paired
```

Use `stock` as the final argument to qualify the PHP leg alone. A paired run requires the candidate worker to advertise `metrics.enable.r1` and `metrics.disable.r1`. The proof fails if the candidate Gateway chooses the stock owner for either operation.
