# Migration Ledger Schema (`spikes/laravel-rust-queue/ledger/families/<family>.json`)

Each durable operation prefix (23 prefixes across 129 durable operations) has its own JSON file under `spikes/laravel-rust-queue/ledger/families/<family>.json`.

Because each of the 5 parallel Beast instances owns a disjoint set of prefixes, updating a family ledger NEVER causes cross-instance merge conflicts. The Gateway Migration panel on Nick's Mac (`orbit-gateway-migration-panel`) syncs directly from these JSON files on `origin/feat/gateway-rust-migration` (and optionally `origin/migration/*`).

## File Path

`spikes/laravel-rust-queue/ledger/families/<family>.json`

Valid `<family>` filenames (23 total):
- **Instance 1 (`mig-core-ops`, `migration/core-ops`):** `firewall`, `route`, `websocket`, `process`, `schedule`, `analytics`, `metrics`, `vault`, `ai_router`
- **Instance 2 (`mig-database`, `migration/database`):** `database`, `database_server`, `database_user`
- **Instance 3 (`mig-node-tool`, `migration/node-tool`):** `cluster`, `tool`, `node`
- **Instance 4 (`mig-conn-tasks`, `migration/conn-tasks`):** `conn`, `project`, `tasks`, `proof`, `executor`
- **Instance 5 (`mig-instance-fleet`, `migration/instance-fleet`):** `instance`, `fleet`, `gateway`

(Optional non-durable public reads tracked in the panel live in `public_reads.json` owned by `mig-core-ops`.)

## JSON Structure

```json
{
  "schema_version": 1,
  "family": "database",
  "owner_instance": "mig-database",
  "branch": "migration/database",
  "updated_at": "2026-12-02T13:15:00Z",
  "operations": {
    "database.create": {
      "kind": "database.create",
      "family": "database",
      "stage": "proven",
      "chart": {
        "status": "approved",
        "revision": "R2",
        "path": "spikes/laravel-rust-queue/database-design-105c6b09/create.mmd",
        "brief_path": "spikes/laravel-rust-queue/database-design-105c6b09/create-brief.md",
        "blob_sha": "git-blob-sha-or-null",
        "approved_by": "delegated-parent",
        "approved_at": "2026-12-02T14:00:00Z",
        "scope_notes": "Exact approved scope and named exclusions"
      },
      "implementation": {
        "status": "implemented",
        "rust_modules": [
          "spikes/laravel-rust-queue/src/families/database/create.rs"
        ],
        "uses_orbit_nats": true,
        "uses_laravel_rust_012": true,
        "commit": "full-or-short-git-sha",
        "missing_primitives": []
      },
      "swamp_proofs": [
        {
          "case_id": "database-create-paired",
          "workflow_path": "spikes/laravel-rust-queue/swamp/database/create/proof.yaml",
          "verdict": "passed",
          "run_id": "swamp-run-id",
          "php_vs_rust_parity": true,
          "evidence_path": "spikes/laravel-rust-queue/swamp/database/create/evidence/validation.json",
          "verified_at": "2026-12-02T15:00:00Z",
          "notes": "Paired PHP vs Rust proof passed with clean teardown"
        }
      ],
      "blockers": []
    }
  }
}
```

## Allowed Values

- `stage`: `"draft"` | `"approved"` | `"in_progress"` | `"blocked"` | `"implemented"` | `"proven"` | `"live"`
- `chart.status`: `"draft"` | `"needs_revision"` | `"approved"`
- `implementation.status`: `"not_started"` | `"in_progress"` | `"blocked"` | `"implemented"`
- `swamp_proofs[].verdict`: `"planned"` | `"running"` | `"passed"` | `"failed"`

## Rules

1. Every migrated operation MUST have at least one entry in `swamp_proofs` pointing to a real, committed Swamp workflow file under `spikes/laravel-rust-queue/swamp/...` before `stage` may become `"proven"`.
2. Never put secrets, bearer tokens, or private keys in ledger JSONs or evidence JSONs.
3. Update `updated_at` (ISO-8601 UTC) on every edit and keep JSON keys sorted / formatted with 2-space indentation.
