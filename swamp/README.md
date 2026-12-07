# Swamp

`swamp/` is the Swamp repository for Orbit's proofs. Swamp does not operate the fleet: the Gateway's node:add bootstraps a node over SSH, and the agent does the rest (see "Add a node" in the root README.md).

It holds no workflow yet. The `@swamp/cfgmgmt` extension stays pinned in `extensions/models/upstream_extensions.json` for proofs that check node state over SSH.

Swamp needs a signed-in account (`swamp auth login`). Use the version in `.swamp.yaml`.
