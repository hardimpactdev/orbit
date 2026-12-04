# Analytics enable Gateway proof

Run this fixture on the outer instance with a free nested proof slot. It starts the pinned Plausible v3.2.1, PostgreSQL, and ClickHouse stack inside a private nested namespace. Use the same offline assets as [the Analytics update fixture](../../update/fixture/README.md).

    ./stage <stock-commit> <candidate-commit> <orbit-agent> <rust-worker> <assets>

Pass `stock` or `rust` as the final argument to check one leg. The default runs both legs. Each leg starts with the same private Route and a Plausible site already configured for `Europe/Amsterdam`. It generates its own provider credentials, manages fresh local certificates, and exercises the ordinary enable endpoint through Caddy. Both legs run the native SSH workflow. The candidate uses the keyless Rust listener and the private worker, which copies the Plausible credentials to the disposable Swamp vault.

The proof compares the before and after private DNS file digests, the served tracking JavaScript, the original application Route, the extension site, and the terminal Operation result. It checks HTTP and MCP refusals, validation, replay, one Activity per dispatched request, and Reverb notices. The Rust leg also tests listener outage and reloads the Gateway with Analytics routing disabled before replaying the same key. Its cleanup job checks the host namespace and fixture storage after each leg, including failed attempts.
