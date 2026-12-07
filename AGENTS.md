# Orbit Omega

- Speed first. Work directly on machines and sync with `dev/`; do not wait on Git pushes, auto-deploys or CI. Proofs follow once things settle.
- Name everything on a node `orbit-omega` (user, units, paths, Incus project, Caddy folder) and use NATS subjects under `omega.>`. Never touch the old Orbit's files, units or Instances.
- The Gateway uses SQLite in WAL mode. Omega Instances use `<name>.omega`.
- There is no CLI. Callers use the HTTP API or MCP.
