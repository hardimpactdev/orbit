# Analytics enable Gateway proof

Run this fixture on the outer instance with a free nested proof slot. It starts the pinned Plausible v3.2.1, PostgreSQL, and ClickHouse stack inside a private nested namespace. Use the same offline assets as [the Analytics update fixture](../../update/fixture/README.md).

    ./stage <stock-commit> <candidate-commit> <orbit-agent> <rust-worker> <assets>

Pass `stock` as the final argument to check stock independently. Each leg starts with the same private Route and a Plausible site already configured for `Europe/Amsterdam`. It generates its own provider credentials, manages fresh local certificates, and exercises the ordinary enable endpoint through Caddy. The stock leg uses private Swamp and its SSH worker. The Rust leg starts the signed host executor, receipt consumer, and local worker.

The proof compares the operation result and served tracking JavaScript. It checks Stats access, private dashboard paths, the original application Route, keyed replay, released fences, and response redaction. Its cleanup job checks the host namespace and fixture storage after each leg, including failed attempts.
