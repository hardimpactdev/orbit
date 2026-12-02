# database.update

Source pin `e41b21770bcdcebab1299b8476b61246484a48c5`. The loaded kind binds `operation-database-connection-update` and `DatabaseConnectionUpdateProjection` to native `Check the index fits`. PATCH `api/v1/database-connections/{slug}` maps `database:update` through the controller and generated MCP to `UpdateDatabaseConnectionAction`. Its tagged hooks validate managed SQL and Valkey identity. Ordinary record changes write and broadcast in PHP and return a terminal Operation in the 202 envelope. The live path is a changed non-null numeric index on a managed Valkey server. No independent PHP engine or child binding. [Action](../../../apps/gateway/app/Actions/DatabaseConnections/UpdateDatabaseConnectionAction.php) · [Stock chart](../../../docs/cli/database/update.mmd) · [Projection](../../../apps/gateway/app/Domain/DatabaseServers/DatabaseConnectionUpdateProjection.php)

## Candidate

Select one active Docker-managed Valkey connection with only its index changing. Pin Connection, expected revision, patch, Server and Process revisions, Node and concrete name. Cross-fence Connection updates, attachments and lifecycle, and Server or Process effects that can invalidate the read. Capability and worker selection precede any patch or external dispatch. A stale run or missing receipt settles against the bound plan.

Sign `docker.container.read` with first-answer replay (built), then `valkey.config.read` (proposed) for the returned full ID and start instant, local endpoint, explicit admin user, one `databases` key, and fixed client deadline. Verify identities in the read and return only the count and run. Use the protected [credential envelope](read.md). These calls replace the stock SSH client, vault copy and terminal extraction. The catalogue has no Valkey action. [Workflow](../../../swamp/workflows/workflow-operation-database-connection-update.yaml) · [Catalogue](../../../docs/reference/executor.md)

Gateway checks the positive count and proposed index, and matches Node, order, run and revisions under the fence. An invalid index produces `database.index_invalid`. A malformed count maps to `database.server_command_failed`. A passing read patches the row, commits `backend=active` and broadcasts after commit. Cancellation, timeout or lost receipt retains the old row and releases the hold after settlement.

## Proposed PHP comparison

Use ordinary `orbit database:update SLUG --database=1 --json` on equivalent disposable managed Valkey Connections initially at index 0 with two or more databases. Compare 202, terminal state and Connection readback. Verify the only row change is the index, server config and namespace data remain identical, and the candidate issues two correlated reads. Swamp may run the future pair.
