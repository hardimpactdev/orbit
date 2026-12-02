# Stock PHP database proofs

From the outer Orbit Instance, run one case at a time with the disposable nested Gateway and app-dev Node already running. Reserve an unused app-dev port for this invocation. The runner generates a fresh fixture slug independently of the port.

```bash
./spikes/laravel-rust-queue/swamp/database/create/run-stock create 47636
./spikes/laravel-rust-queue/swamp/database/create/run-stock destroy 24362
./spikes/laravel-rust-queue/swamp/database/create/run-stock import 47635
```

The runner stages the selected workflow in a private Swamp repository on nested-gateway and uses that Gateway's installed Swamp account and trusted SSH identity in place. The helper submits ordinary stock PHP API requests over the nested WireGuard network and polls known Operation IDs every two seconds for at most 180 seconds per Operation, or 360 seconds for server provisioning. Independent PostgreSQL reads run over the pinned SSH connection to app-dev. The import fixture is a plain dump made by pg_dump from a sibling database in the same disposable server.

Each final job waits for both preceding jobs and verifies removal of the fixture Connection records, server, container and volume, plus the import file when applicable. The launcher attempts the same cleanup if the workflow is interrupted. When cleanup fails it prints the retained private stage and fixture name. Retry that fixture's cleanup with the staged helper, using its original case, fixture and port, then remove the private stage after the helper reports zero leftovers. Gateway Operation history and the node's cached stock image are shared infrastructure.

Standard output is the sanitized evidence JSON. Run metadata and observations contain only fixture names, numeric counts, admitted Operation IDs, statuses, and elapsed times. The workflow runner stores the temporary repository under the fixture directory and removes it with the staging files.
