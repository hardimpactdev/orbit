# Working on Orbit and Conn

Start at the [documentation index](README.md#documentation). Use a Linux feature Instance for docs and integration work. The managed default Instance stays available for its users.

- For Orbit files at the root, including `crates/`, `dev/`, `docs/` and `swamp/`, follow [Orbit instructions](AGENTS.orbit.md). Orbit owns the charter, operation charts, Swamp proofs and `dev/cargo.sh`.
- For `conn/`, follow [Conn instructions](conn/AGENTS.md) and the affected app's guide. Conn paths in those guides are relative to `conn/` unless they name another starting directory.
- For shared files such as this index, `monorepo/` and cross-product CI, see the [cross-product guide](monorepo/README.md). Apply product rules within each product's files.
- When `docs/openapi.json` changes, run `dev/regenerate-gateway-api-pins.sh` from the repository root and commit the [generated pins](AGENTS.orbit.md#gateway-api-pins). Repeat after every rebase or merge of `main`.

Keep both products independently buildable. Run commands in the owning workspace with its toolchain and lockfile. Keep secrets out of the tree, logs and command arguments.
