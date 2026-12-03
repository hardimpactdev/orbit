# project-setup-stops-at-first-failure

Phase 1 scaffold for `instance.run_steps`. Run with local Swamp in the disposable nested Gateway, using one unique `p1-<16 lowercase hex>` fixture, its own run directory and an isolated Gateway database. Hold the outer `/run/lock/mig-instance-fleet-proof.lock` across setup, the workflow, and final cleanup. Check disk on all participants before provisioning. Each must be below 80%.

Provisioning and wiring the fixture driver to stock PHP and the Nodes are pending. Place it at `/run/orbit-instance-proof/<fixture>/driver`. It receives the Operation suffix, phase, and fixture ID as positional arguments.

- **setup** reserves the unique fixture, provisions its disposable resources and records baseline observations. Track each created resource so cleanup can settle partial setup.
- **act** submits once through the stock caller and polls the exact Operation kind to its expected terminal result within the workflow deadline.
- **observe** verifies effects independently of the Operation response. Use instance:setup. Verify projected first failure, first marker under the checkout account, and absence of the later marker. Repeat with an empty list and require the no-op result.
- **cleanup** settles in-flight work, deletes only this fixture's resources and verifies zero leftovers, including staging, vault copies, credentials, workload and isolated database.

Run the idempotent cleanup again on interruption. Remove the driver directory after verifying cleanup. Use only disposable authentication inside the driver. Store no raw requests, environment values or logs. For an executed case, save only the scenario ID, run ID, Operation ID, stock owner/build, checks, timings and cleanup verdict.

## Empty Project setup

Run `./run-empty php` and `./run-empty rust /path/to/locked-gateway-build /path/to/nats-server` from the outer Instance. Use the same committed source for the PHP fixture and the Rust build. Both use [proof-empty.yaml](proof-empty.yaml) as `orbit` on `nested-gateway`. The launcher starts each leg with a unique private repository, database, network namespace and identity, holds the outer fleet lock, and verifies teardown.

Both legs use the ordinary Gateway setup endpoint and poll the public Operation. The Rust leg starts the managed Unix listener and an authenticated private engine worker. The public listener admits empty setup in Rust and records one Activity per request. The fixture also exercises MCP replay, forbidden peers, a missing Instance, a stopped listener and switchback to PHP.

Set `MIG_INSTANCE_NATIVE=1` with `run-empty` to seed a nonempty setup list. Rust records the list’s digest and the existing Swamp worker runs its admitted step. Set `MIG_INSTANCE_REVERB=1` on both legs to capture the admitted Operation and request Activity through an authorized subscriber. Pass the stock and candidate JSON summaries to `../env_import/compare-reverb.py`.

The workflow checks the exact successful no-op result, cleared setup failure and pending state, unchanged checkout, zero machine steps, zero setup members and the worker owner that settled the Operation. The nonempty case above requires an approved runner.

The prior [PHP evidence](evidence/php-empty.json) and [fixture-driven Rust evidence](evidence/rust-empty.json) used an earlier execution path. The earlier Rust run bound ownership in its fixture.

The production-entry pair passed on both owners. [PHP run](evidence/php-empty-public.json) · [Rust run](evidence/rust-empty-public.json)
