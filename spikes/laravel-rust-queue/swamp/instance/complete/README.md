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

Use the PHP engine for the prerequisite `instance.create`. It records `services=seed` when the clone checkout keeps the seed commit, the prepared seed reports the matching services digest, and the clone has no Process units or web configuration.

On the fixture's executing Node, run `git-origin prepare RUN_DIRECTORY/origin` to make a one-commit checkout, a bare repository and a run-owned TLS certificate. Run `git-origin serve RUN_DIRECTORY/origin` as a fixture-owned process. It exposes read-only smart Git over loopback HTTPS so the standard Project readers can perform shallow, filtered fetches. Trust `origin/tls-cert` in the isolated Gateway and all Git clients that read that origin, including the stock create and deploy worker. Use `origin/commit` to verify the default's seed and clone checkout. Stop the origin process before removing the run directory.

With the isolated Gateway listening on loopback and an active app-dev placement with no service targets, run `admit-default RUN_DIRECTORY GATEWAY_PORT APP_DEV_NODE_ID`. It sends the ordinary Project and Instance POSTs and returns the IDs to follow. This stage was verified through an isolated stock HTTP Gateway and SQLite database. An identical request replays the same IDs. The stock worker still needs to finish the admitted default Create on the disposable app-dev placement.

Retake the default's seed through `POST /api/v1/instances/{id}/deploy` at the origin commit. The deploy supplies `services_digest` to the stock seed phase, which writes it into the physical seed manifest. A first default create supplies `seed_files` alone, so the first-create seed cannot satisfy R5. Verify the default runtime's recorded seed commit and agent instructions digest against the deployed snapshot before submitting the clone.

Enable `instance.create` in `ORBIT_ENGINE_KINDS`, start `orbit:engine-consume` against the isolated bus, and use an executor connected to that bus on the fixture's app-dev Node. Submit the clone through `POST /api/v1/instances` with its branch pinned to the origin branch, then run `queue:work gateway --queue=operation-starts --once` to dispatch the clone. The engine consumer can settle create and enqueue its first completion while the start worker is stopped. After confirming the successful create and registered guest, cancel that queued completion through `POST /api/v1/operations/{id}/cancel`. The retry uses the ordinary Complete endpoint and fresh evidence correlated to the retry Operation ID.

The only existing shared default in the proof fleet is a web-serving Laravel Project. Its live deployed manifest contains services and agent digests, but stock Create requires a clone with no web configuration to return `services=seed`. The default itself has no T3 registration. For R5, the clone must start and register the original live T3 environment. The isolated Gateway also needs the normal model-route guard required by clone admission and a stock Swamp worker that can reach the disposable app-dev placement for the real default Create and Deploy.

The proof fleet has the stock Ansible executable on `nested-gateway` and an ordinary Instance image on `nested-app-dev`. Its working operation fixtures independently cover a local Swamp worker and limited or guest-specific app-dev access. Complete still needs a fixture-owned worker identity and SSH target for the stock Create and Deploy playbooks. Stage the official SSH identity and origin CA in the isolated worker environment, reserve unused Instance IDs, bridge addresses and clone T3 ports on a disposable app-dev placement, and arrange cleanup for the guest, snapshot, and Node-side files created by the ordinary playbooks. The shared web default, its worker identity and the shared app-dev forwarders stay outside the run.

Run [probe-app-dev](probe-app-dev) with `image` to test an independent app-dev daemon on Shark. It creates private Btrfs storage and a bridge, imports the ordinary Instance image and attempts to boot a disposable guest. The current app-dev container initializes the guest, but LXC refuses its child AppArmor label without policy stacking and the cgroup device BPF load is denied. Use an app-dev placement that supports the ordinary child profile and cgroup setup before staging the stock worker. [Isolated placement evidence](evidence/isolated-placement-probe.json)

Record only sanitized run and operation IDs, assertions, timings and teardown results. Credentials stay within the disposable fixture's existing boundaries. Swamp sees only booleans and numeric observations. The coordinated fixture driver and its scoped observers still need to be supplied before an end-to-end run.
