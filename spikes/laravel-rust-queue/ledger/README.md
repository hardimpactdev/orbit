# Per-family Migration Ledger

Each parallel Beast instance owns ONLY its assigned family JSON files under `spikes/laravel-rust-queue/ledger/families/<family>.json`.
Running `python3 spikes/laravel-rust-queue/ledger/build_manifest.py` deterministically builds `migration-manifest.json` from these files, which the Gateway Migration panel on Nick's Mac syncs directly from GitHub (`origin/feat/gateway-rust-migration`).
