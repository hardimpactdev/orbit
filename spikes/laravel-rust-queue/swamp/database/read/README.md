# Stock PHP database proofs

Run these workflows as `orbit` on the disposable nested Gateway, using its existing Swamp Club authorization and Gateway CA. They use the ordinary PHP HTTP routes and the Gateway's existing worker setup. The helper uses the Gateway's pinned SSH host keys to check Docker run identity and remove each fixture's retained volume. HTTP responses stay in memory and the helper emits only fixed observations and public Operation IDs and error codes.

Initialize a private Swamp repository on that Gateway. Install each `proof.yaml` in its `workflows/` directory as `workflow-phase1-database-<case>-stock.yaml`, where case is `read`, `write` or `update`. Place `stock.py` in the same private repository. Use a fresh fixture name per run and reserve a different free port on the chosen guest for each concurrent proof. The workflow inputs for app-dev are:

```json
{
  "base": "https://10.45.0.1",
  "ca": "/home/orbit/.orbit/ca/root.pem",
  "fixture": "p1db-r-0123456789ab",
  "guest": "nested-app-dev",
  "helper": "/absolute/proof-repository/stock.py",
  "lease": "/absolute/proof-repository",
  "node": 3,
  "port": 42731
}
```

Generate the 12 hexadecimal digits with `openssl rand -hex 6`. Use the fixture prefix `p1db-w-` for write and `p1db-u-` for update. For app-prod use `nested-app-prod` with Node 4.

```sh
export SWAMP_API_KEY_FILE="$HOME/.config/swamp/api-key"
swamp workflow validate --repo-dir "$repo" --no-telemetry
swamp workflow run "phase1-database-$case-stock" --repo-dir "$repo" \
  --input-file "$inputs" --timeout 15m --no-telemetry --json
```

The final job removes the resources named by its lease after setup or the contract check finishes. If the runner itself is terminated, wait for the fixture's outstanding Gateway Operations to settle and rerun `python3 "$helper" cleanup "$case"` with the original workflow input values in `BASE`, `CA`, `FIXTURE`, `GUEST`, `LEASE`, `NODE` and `PORT`. A successful cleanup reports `left=0`.
