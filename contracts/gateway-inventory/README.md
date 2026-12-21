# Gateway operation inventory

One joined list of every Gateway operation: method, path and operationId, the crate and line that
registers it, core or extension, MCP tool or HTTP only, access scope, admission, audit,
idempotency, contract owner, Swamp and fixture evidence, Conn callers, and the release 2214 history
with each gap's retirement owner. `../gateway_inventory.py` builds it. No route is written down
here: each fact is read from the file that owns it.

Phase 7 retirements and historical data dispositions: [ADR 0281](../../docs/decisions/0281-phase-7-retirement-inventory.mdx).

| Fact | Owner the script reads |
| --- | --- |
| Documented method, path, operationId, `x-orbit-http-only` | `docs/openapi.json` |
| Registered method, path, name, MCP tool, extension switch, peer, audit, access scope, admission, idempotency | The real router's catalogue, written by `orbit-gateway`'s test `api::tests::route_inventory_tests::registered_routes_export_with_admission_and_idempotency` to `$ORBIT_ROUTE_EXPORT` (`--catalogue`) |
| Registering crate and line | The `crates/*/src` route call that names the operation (inline test modules excluded) |
| Contract owner and consumers | `contracts/gateway-operations` and `contracts/hub-operations` (defined in Rust), `conn-gateway-api/operations.txt`, the TypeScript bridge's `ELIGIBLE` |
| Swamp evidence | `swamp/proof/*/*.cases.yaml`, through the proof runner's own loader; its `validate` counts must agree |
| Callers (Conn and Orbit's own clients) | `callers.py` and `callers.json` here, owned by the callers' inventory (`validate(root, document)`, and `inventory(root, document)` for the classified non-calls) |
| Release 2214's 46 ids | `conn/apps/server/crates/conn-gateway-api/tests/release-2214.txt`, a frozen fixture, never counted as coverage |

`inventory.json` holds only facts with no other owner, and the script checks each against the
sources above:

- `open_admission`: routes the router admits without a WireGuard peer, with the reason. A route
  that admits a stranger and is not listed fails, and so does a listed one that refuses.
- `non_api`: routes outside `/api/v1` (`/health`, `/mcp`).
- `test_probes`: extension switches that only test builds register. Their routes must not be
  documented, and each listed switch must register a route.
- `parameter_aliases`: the documented and registered names of one path parameter, and the exact
  operations where they differ. The wire is unchanged: a route matches by shape. A difference not
  listed for that operation fails, and so does a listed one that no longer differs.
- `fixtures`: which shared contract fixture answers which operation.
- `retirement`: who retires each historical GAP (an `unsupported` id Conn code still calls), and
  the calling file. Every GAP needs one, and only GAPs have one.

## Callers in the joined report

Each call record from `callers.py` stays whole on its operation's `callers` (or on a historical
id's, or in `unserved_calls` when no operationId exists): client, source line, kind, `status`,
`scope` (`hub` or `local`), contract owner, fixture, note and `retirement`, plus `product`
(`conn` for a file under `conn/`, `orbit` for Orbit's own clients) and `use`:

- `shipped`: a call site in shipped code (statuses `supported`, `retirement-candidate`,
  `deferred`, `repair`);
- `declared`: one of `conn-orbit`'s allowlist arms, a permission rather than a call;
- `test-only`: code only tests run. It is never counted as a shipped or unserved live call.

A historical GAP call's `retirement` carries the owner and calling file from `inventory.json` and
the reason from `operations.txt`. `classified_non_calls` keeps the callers' non-calls (panel
bridge grants, fixtures, transports); `panel_bridge` names the grants that let an `api.send` panel forward
any `/api/v1` request.

The callers' `commander` decisions take part in the join. A Commander request that Hub does not
serve and that has no valid decision fails `check` as a problem without an operation
(`callers.md`, Commander decisions).

Each served operation gets a `use` summary: `in_tree` (`shipped`, `declared` for an allowlist arm
or a Conn generated or contract consumer without a call site, `test-only`, or `none`), the
products, scopes and clients that ship a call, and `outside_tree`, how a client this tree does not
hold reaches it: HTTP by a peer the router admits (or without a peer, with the reason), MCP when
it is a tool, a panel through the bridge. `exercised_by` is Swamp proof evidence, not use.
`runtime` says plainly that nothing here is measured from traffic. An operation with `in_tree`
`none` has no client in this repository; its use by operators' tools is unknown, not absent.

## Run

From the repository root:

```sh
python3 -I contracts/gateway_inventory.py check                 # the document, source, Swamp, fixtures, history, callers
python3 -I contracts/gateway_inventory.py counts                # the summary only
python3 -I contracts/gateway_inventory.py report --json out.json # the whole inventory as JSON (`-` for stdout)
python3 -I monorepo/check.py api-drift                          # Conn's list and pin, then the same summary
```

To include the real router, export its catalogue first (one Gateway test, the same test binary
that `contracts/check-gateway-api.sh` step 1 builds):

```sh
ORBIT_ROUTE_EXPORT=/tmp/routes.json dev/cargo.sh test --locked -j2 -p orbit-gateway --bins -- \
  --exact api::tests::route_inventory_tests::registered_routes_export_with_admission_and_idempotency
python3 -I contracts/gateway_inventory.py check --catalogue /tmp/routes.json --require-callers
python3 -I monorepo/check.py api-drift --catalogue /tmp/routes.json
```

`--root DIR` reads another checkout; `--document FILE` another document. `--require-callers`
fails when `callers.py` is missing (without it, the summary says `callers: not joined`). The
script needs PyYAML for the Swamp loader; the API job in `conn-checks.yml` makes sure it is
installed.

Exit codes: `0` no problem; `1` problems, one `FAIL <problem>` line each; `2` an input that cannot
be read (`ERROR ...` on stderr): a malformed catalogue, a route without its 13 keys, `callers.py`
that cannot load or raises, or no Swamp runner.

**Deleted-route proof.** Copy the exported catalogue, remove the route whose `id` is `conn-me`,
and run `check --catalogue <copy>`. It exits `1` with exactly one line:
`FAIL documented but not registered: GET /api/v1/conn/me (conn-me)`. With the callers joined it
is still that one line: `callers.py` reads the document, not the catalogue.

**Tests.** `python3 -m unittest contracts/test_gateway_inventory.py` (synthetic trees, one per
refusal, the caller join's kept evidence and counts, the CLI's exit codes and exact deleted-route
line, and this checkout read statically and joined with its real callers) and `python3 -m unittest monorepo.test_check.ApiDrift`.
The export test itself asserts that no method and path shape is registered twice, that every
idempotency row names a registered route, and that the admission probe is real.

## What the counts were at this tree

285 documented operations over 205 paths: 283 under `/api/v1` and 2 non-API (`/health`, `/mcp`).
The router registers the same 285 plus 2 test probes (`probe-ping`, `probe-caller`). 71 come from
extensions (ai-router 10, analytics 10, conn 6, documents 15, factory 5, metrics 10, tasks 11,
vault 4). 254 are MCP tools and 31 HTTP only. 99 take an `Idempotency-Key`. 5 admit a caller that
is not a peer; 3 are peer-scoped extension reads; 1 records no Activity
(`metrics-grafana-authorize`). 24 operations use a different parameter name in the router than in
the document (5 renames). Swamp exercises all 285. 4 are defined in Rust. Release 2214's 46 ids:
12 generated, 4 contract, 30 unsupported, of them 0 GAP (release 2214 ids Conn code still calls;
5 before `conn-thread-record` and `conn-pairing-show` were found, then 7 until 2B-7 retired
`conn-pairing-create` and `conn-pairing-show`, then 5 until 2D-3 removed managed mode and its four
`conn-managed-*` calls, then 1 until 2D-7 removed the thread title upload's `conn-thread-record`).

Callers, from source only (no live telemetry): 31 served ids have a call in shipped code. 27 are
Conn's (the Desktop toolbar's `instance-resolve` among them); 4 are Orbit's own clients (the macOS app's `node-whoami` and `node-self-enroll`, the
agent's `gateway-status` and `node-show`, those two on a nested fleet's local Gateway). Every id
that `conn-orbit`'s 18 allowlist arms permit also has a shipped call, so none counts on an arm
alone. 2 more are declared only (`conn-environment-unregister`, `operation-cancel`: generated in
`conn-gateway-api`, no call site). The other 275 have no in-tree client. Swamp exercises all of
them, and operators' HTTP and MCP clients and panels reach them, so their use is unknown, not
absent. No call reaches an unserved operation: 2D-4 removed the iPhone's push registration and
its two deferred calls under `me`.

3L removed the test-only `GET /api/v1/conn/panels` helper (`list_panels`), which only its own
tests ran and the allowlist refused.

2D-3 removed managed mode (`managed/gateway.rs`, which posted the four `conn-managed-*` ids and
`managed/attention`) and the inactive native attention sender (`attention.rs`). 2D-7 removed the
thread title upload (`thread_push.rs`), which posted the environment `threads` route
(`conn-thread-record`).

## Limits

- Admission is measured with one request from an unknown address per route. It shows whether the
  peer check runs before the handler, not what a known peer may do: the access scope is the one
  `admit_caller` computes for stand-in parameters.
- The registering line comes from a source scan of route calls whose name is a literal or a
  constant in the same file. A route registered another way fails as `source registers no route`.
- Callers are a static source scan (see `callers.md`, Limits). A call built entirely at
  runtime is not seen, and what a panel holding `api.send` or an operator's tool calls is
  unknown here.
- The `doctor` operation is registered under the bare name `doctor`, not `node:doctor`; the
  inventory reports it as it is.
