# Slice A PHP baselines

Stage [baseline.py](baseline.py) at `/home/orbit/slice-a-proofs/baseline.py` in the Swamp runner and register the operation's `proof.yaml` in its private Swamp repository. Run the workflow with `--input fixture=slice-a-<unique-name>`. The runner must reach the stock PHP Gateway through the fixture's authorized WireGuard peer and trust its CA. Give the run at least nine minutes for the bounded requests, poll and teardown.

Provision a fresh disposable fleet per run. In `/home/orbit/slice-a-fixtures/<fixture>`, place an owner-only `config.json` and an executable `fixture` adapter. Config holds `owner: php`, the exact dotted Operation `case`, `url` and `node_id`. Router Set also needs `cluster_id` and the expected Caddy `artifact_digest`. Repository runs need `name`, add needs the admitted signed archive `definition`, and remove needs the seeded `repository_id`.

The adapter's `observe` action reads the Gateway store and target independently of the mutation response. Set `qualified` for preflight only after verifying the case constraints in its review brief. Emit these JSON fields:

- All cases use `neighbors_digest` over the relevant unrelated resources.
- Router Set uses sorted active Router member IDs in `router_ids`. Check caddy and openssl under `packages_at_floor` and hash the staged DEB under `artifact_digest`. Include applicable neighboring firewall, Caddy and DNS resources in the unchanged digest.
- APT cases use `repository_id` (null if absent), `repository_status`, and `fixtures_present` in key, preferences, source order. Supply `dpkg_digest` over package state and `index_digest` over APT lists. For add, `publication_matches` covers the source, pins and keyring bytes and metadata, including the primary fingerprint. `index_visible` confirms the fixture package can be resolved without installing it. APT neighbors exclude the named repository's files and its own index entries.

The adapter's `cleanup` action retires the fixture even after a failed qualification or request. It must independently prove zero owned resources remain, remove its fixture directory and emit `{"leftovers":0}`. Never include response bodies, credentials or private keys in output or committed evidence.

The workflow and request harness are scaffolded. The current smoke evidence covers the Swamp lifecycle with an HTTP test double in the nested Gateway. A fixture provisioner and real stock PHP runs are pending.

The authenticated nested Gateway runner also validated all three Slice A workflows in a private Swamp repository and removed the repository afterward.
