# Stock PHP Instance proof scaffolds

Run `./run-stock complete-no-work --validate` to validate the R5 workflow in a temporary Swamp repo on `nested-gateway`. The same launcher accepts `create`, `complete-composed`, `destroy`, `finalize`, `fleet`, `register` and `unregister`.

To execute a case, pass the path to the executable driver for the coordinated disposable fixture instead of `--validate`. The launcher takes the outer fleet lock, checks disk usage, and stages a private run directory under `/home/orbit/mig-complete-*`. It runs Swamp as `orbit` using the account's existing API key file. The driver owns a fresh database and any guest, database rows, authority and repository material it creates. It must refuse any target outside the coordinated disposable fleet. The shared nested Gateway database must stay outside the fixture.

The workflow runs a final cleanup job even when preparation fails. The launcher also calls the driver's idempotent cleanup on exit. A cleanup failure preserves the run directory and reports the fixture ID for recovery. The launcher reports a pass only after native history confirms that both assertions succeeded and the disposable directory is gone.

The driver takes `CASE ACTION FIXTURE [ARGS...]`, runs on `nested-gateway` as `orbit`, and returns one JSON value on stdout.

| Action | Contract |
| --- | --- |
| `prepare` | Provision the operation's fixture described in its chart brief. Return exactly `{"isolated_fixture":true}` after matching the stock PHP revision and checking ownership. |
| `route` | Return the ordinary API path as a JSON string. |
| `post PATH` | Issue exactly one authorized public POST using the fixture caller and body. Complete R5 and unregister use an empty body. Finalize uses the authorized Conn device/profile and a fresh caller-bound key. Return a JSON object with `http_status` and `body`. |
| `delete PATH` | Issue exactly one authorized public DELETE with `force=true` for Destroy. Return the same HTTP envelope. |
| `get PATH` | Issue the authorized public GET and return the same envelope. |
| `fleet-operation-id CREATE_ID INSTANCE_ID` | Return the positive integer ID of the single Fleet child bound to that create, Instance and serving Node. Refuse duplicates or ambiguity. |
| `observe ADMITTED_ID OBSERVED_ID INSTANCE_ID` | Independently inspect the API, executing Node or guest, and operation-specific engine/workflow observations in the brief. Return exactly the boolean keys listed in the workflow assertion, apart from `succeeded` which the public poll checks. |
| `cleanup` | Retire only run-owned resources and check absence, even after partial preparation. Return exactly `{"leftovers":0}` after checking the inventory. |

The R5 driver must use a real ended create that achieved `services=seed`, preserve the original live T3 environment, and prepare a running `source_resolved` clone through an ordinary unsuccessful or cancelled completion. Establish the absence of fleet debt, Routes, databases, Valkey and captured Process work before the POST. Correlate actual engine delivery with the Operation ID and use scoped bus/native observations for the zero-count assertions. An empty public steps list alone cannot show zero orders or zero product Swamp calls.

Use the PHP engine for the prerequisite `instance.create`. It records `services=seed` when the clone checkout keeps the seed commit, the prepared seed reports the matching services digest, and the clone has no Process units or web configuration. The isolated Project can use an HTTPS origin on the executing Node. Run `git-origin prepare RUN_DIRECTORY/origin` on that Node to make a one-commit checkout, a bare repository and a run-owned TLS certificate. Run `git-origin serve RUN_DIRECTORY/origin` as a fixture-owned process, read the repository URL from `origin/url`, and set `GIT_SSL_CAINFO` to `origin/tls-cert` for the disposable executor process. Use `origin/commit` to verify the default's seed and clone checkout. Stop the origin process before removing the run directory.

Record only sanitized run and operation IDs, assertions, timings and teardown results. Credentials stay within the disposable fixture's existing boundaries. Swamp sees only booleans and numeric observations. The coordinated fixture driver and its scoped observers still need to be supplied before an end-to-end run.
