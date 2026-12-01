# Serving the firewall family at one Gateway address

On instance 4225, all four firewall actions reached Rust through the same HTTPS address used by the PHP Gateway. The public API, MCP tools, MCP search batches and the existing CLI each exercised allow, deny, list and remove. Native Swamp run `43f3bbb9-4cd2-4138-94a2-28a5b4efd1dd` passed all 16 surface/action cases and seven control groups. Each of the 12 writes created one Operation, which the public PHP Operation route followed to success. Each list created zero Operations. The target was disposable. The result is local feasibility evidence for switching a single family.

## Request path

Caddy terminates TLS and supplies the connection address to PHP-FPM. The fixture boots the archived PHP Gateway and adds one middleware at the start of its API route group. It selects the four matched firewall route names. Global browser and request-size middleware still run. The ordinary PHP MCP catalogue, direct tool calls, MCP search batching and response formatting stay on the public side. Both MCP dispatchers invoke the same API routes as HTTP.

For a selected route, PHP sends the method, query, body, request ID, idempotency key and original peer address over a Unix socket in a private directory. The private Rust listener reconstructs the caller identity for the existing handlers, which run admission and audit. The regular TCP listener keeps using its socket peer. Only the private listener sets the marker the fixture records. This leaves the PHP and Rust processes in the same local trust boundary. The proof uses a single Unix account and PHP-FPM; long-lived Octane workers, a two-account service configuration, and throughput under load require separate validation.

## What the proof distinguished

- The HTTP and both MCP paths work independently of the CLI. The regular MCP endpoint returned a polling hint for each accepted mutation. The search endpoint streamed a result containing it.
- A mixed MCP search batch sent `firewall-list` to Rust and read the Operation in PHP. Rust saw the actual caller for both directed-access and unknown-peer refusals.
- Resending the HTTP allow through MCP with its original key returned Operation 2, even after the rule had been removed. The replay created no Operation and did not reinstate the rule.
- Taking away the Rust socket returned 503 for a firewall write. The PHP Operation read still succeeded. A separate, deliberate switch to PHP, followed by a switch back to Rust, returned identical firewall list data. This tests explicit rollback of reads. Draining in-flight mutations during a deployed cutover was outside the experiment.

## CLI and NATS

Agents can manage this family through MCP. Dashboards can read or change it through HTTP. The CLI uses the same Gateway admission as either client. A repository-wide CLI retirement has consumers beyond firewall, including the executable lookup in `bin/ci-proof-run` and Linux Node convergence's CLI installation and checksum checks.

The current machine bus already carries non-log traffic: signed executor orders and reads, receipts and engine events. The producer for firewall writes sits behind Gateway admission. A future caller-facing NATS request transport could invoke that same admission boundary and return the Operation ID. It would need a defined caller identity and authorization contract. This experiment used the existing public transports.

## Reproduction and evidence

Use an isolated Swamp repository on the nested Gateway of the existing firewall spike instance. The workflow names the integrated fixture and executor bundle `int-78bce7ff1212`. Stage the release spike binary as `rust-gateway`, the entry point, startup script and probe beside it, and the proof's archived PHP Gateway at `php/apps/gateway` with its vendor dependencies. Install the bundle's exact `tools.json` in the archive's `resources/mcp`. Use the filenames and SHA-256 values in the evidence packet. A fresh fixture starts its own Caddy, PHP-FPM, Unix listener, engine, NATS and executor in private namespaces. The workflow removes its own disposable fixture after shutdown.

The tested routing source was `699ade2e3aa2feab22235788b6d980ba845399ea`. The staged Rust executable had SHA-256 `d1462bf65a66fa92b60d81b01ab1fd0360ba32f6a45f8e29c6c1bc77510da878`. Swamp validated all 21 checks with zero warnings. All 56 Rust tests passed, release Clippy passed with warnings denied, and all six updated skills passed the skill validator. The repository task check stopped during planning because the existing CI table does not register the `spikes/` source root. The new proof supplements the earlier operation and real-UFW suites; it does not rerun their entire case catalogue. [Native results and hashes](evidence.json) · [Workflow](workflow-fw-family-ingress.yaml)
