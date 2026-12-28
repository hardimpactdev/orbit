# Hub operation inventory

One joined list of every Hub operation: method, path and operationId, the crate and line that
registers it, core or extension, MCP tool or HTTP only, access scope, admission, audit,
idempotency, contract owner, fixture evidence, Conn callers, and the release 2214 history
with each gap's retirement owner. `../hub_inventory.py` builds it. No route is written down
here: each fact is read from the file that owns it.

Phase 7 retirements and historical data dispositions: [ADR 0281](../../docs/decisions/0281-phase-7-retirement-inventory.mdx).

| Fact | Owner the script reads |
| --- | --- |
| Documented method, path, operationId, `x-orbit-http-only` | `docs/openapi.json` |
| Registered method, path, name, MCP tool, extension switch, peer, audit, access scope, admission, idempotency | The real router's catalogue, written by `orbit-hub`'s test `api::tests::route_inventory_tests::registered_routes_export_with_admission_and_idempotency` to `$ORBIT_ROUTE_EXPORT` (`--catalogue`) |
| Registering crate and line | The `crates/*/src` route call that names the operation (inline test modules excluded) |
| Contract owner and consumers | `contracts/hub-shared-operations` and `contracts/hub-operations` (defined in Rust), `conn-hub-api/operations.txt`, the TypeScript bridge's `ELIGIBLE` |
| Rust route tests | `route_tests.py` here, a scan of the test code of the registering crates and `crates/hub/tests` |
| Callers (Conn and Orbit's own clients) | `callers.py` and `callers.json` here, owned by the callers' inventory (`validate(root, document)`, and `inventory(root, document)` for the classified non-calls) |
| Release 2214's 46 ids | `conn/apps/server/crates/conn-hub-api/tests/release-2214.txt`, a frozen fixture, never counted as coverage |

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
- `untested_routes`: the operations whose route no Rust test calls yet, each with the reason (see
  [Route tests](#route-tests)).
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

The callers' `conn_client` decisions take part in the join. A Conn request that Hub does not
serve and that has no valid decision fails `check` as a problem without an operation
(`callers.md`, Conn decisions).

Each served operation gets a `use` summary: `in_tree` (`shipped`, `declared` for an allowlist arm
or a Conn generated or contract consumer without a call site, `test-only`, or `none`), the
products, scopes and clients that ship a call, and `outside_tree`, how a client this tree does not
hold reaches it: HTTP by a peer the router admits (or without a peer, with the reason), MCP when
it is a tool, a panel through the bridge.
`runtime` says plainly that nothing here is measured from traffic. An operation with `in_tree`
`none` has no client in this repository; its use by operators' tools is unknown, not absent.

## Run

From the repository root:

```sh
python3 -I contracts/hub_inventory.py check                 # the document, source, fixtures, history, callers
python3 -I contracts/hub_inventory.py counts                # the summary only
python3 -I contracts/hub_inventory.py report --json out.json # the whole inventory as JSON (`-` for stdout)
python3 -I monorepo/check.py api-drift                          # Conn's list and pin, then the same summary
```

To include the real router, export its catalogue first (one Hub test, the same test binary
that `contracts/check-hub-api.sh` step 1 builds):

```sh
ORBIT_ROUTE_EXPORT=/tmp/routes.json dev/cargo.sh test --locked -j2 -p orbit-hub --bins -- \
  --exact api::tests::route_inventory_tests::registered_routes_export_with_admission_and_idempotency
python3 -I contracts/hub_inventory.py check --catalogue /tmp/routes.json --require-callers
python3 -I monorepo/check.py api-drift --catalogue /tmp/routes.json
```

`--root DIR` reads another checkout; `--document FILE` another document. `--require-callers`
fails when `callers.py` is missing (without it, the summary says `callers: not joined`).

Exit codes: `0` no problem; `1` problems, one `FAIL <problem>` line each; `2` an input that cannot
be read (`ERROR ...` on stderr): a malformed catalogue, a route without its 13 keys, or `callers.py`
that cannot load or raises.

<a id="route-tests"></a>**Route tests.** `check` fails unless a Rust test calls each operation's HTTP route, with the
operation's own method and path. A request counts only when a `#[test]` function (or `#[laravel::test]`,
`#[tokio::test]`) makes it, itself or through helpers. Calling it as an MCP tool does not count. When you add a route, add a test
that requests it, for example `call(&s, Method::GET, "/api/v1/nodes/beast", None)`. Nothing maps operations to
tests by hand: `route_tests.py` reads the test code (`*_tests.rs`, `tests.rs`, `tests/` folders and
`#[cfg(test)]` modules) and recognizes

- `call` and `call_raw`, `.request(method, path)`, `.get(path)` and the other verbs on an `Application`, whatever its
  variable is called, and `Request::builder()`;
- a helper function, method or closure in test code that makes one of those requests, itself or through one more
  helper. A request that uses the helper's parameters counts only with the arguments of a call;
- a method or path from a literal, `format!`, a `const` or `let`, a helper that returns the path, or a `for` loop
  over an array.

A helper is the one Rust would call: the scan follows modules, `use` and re-exports, and a method's receiver
type, also into the shared fixtures of `crates/hub-test-support` and `orbit_hub_core::testing`. A module that
several integration tests declare is read once for each, with that test's own constants and imports.
Production code, comments and `route_inventory_tests.rs`, which calls every route in a loop, do not count.

If a route cannot have a test yet, list its operationId with a reason under `untested_routes` in
`inventory.json`. That list only shrinks: an entry whose route a Rust test calls fails `check`, and so does one
without a reason or for an operation that is not documented. `report` names the test line it found in each
operation's `evidence.route_test`.

**Deleted-route proof.** Copy the exported catalogue, remove the route whose `id` is `conn-me`,
and run `check --catalogue <copy>`. It exits `1` with exactly one line:
`FAIL documented but not registered: GET /api/v1/conn/me (conn-me)`. With the callers joined it
is still that one line: `callers.py` reads the document, not the catalogue.

**Tests.** `python3 -m unittest contracts/test_hub_inventory.py` (synthetic trees, one per
refusal, the caller join's kept evidence and counts, the CLI's exit codes and exact deleted-route
line, and this checkout read statically and joined with its real callers) and `python3 -m unittest monorepo.test_check.ApiDrift`.
The export test itself asserts that no method and path shape is registered twice, that every
idempotency row names a registered route, and that the admission probe is real.

## Live counts

Run `python3 contracts/hub_inventory.py check --require-callers` (or `--catalogue <routes.json>` after exporting routes) to read the current operation, path, extension, MCP, and caller counts directly from the tree. This file intentionally avoids duplicating live totals that drift as operations are added or retired.

3L removed the test-only `GET /api/v1/conn/panels` helper (`list_panels`), which only its own
tests ran and the allowlist refused.

2D-3 removed managed mode (Conn Server's `managed` module, which posted the four `conn-managed-*` ids and
`managed/attention`) and the inactive native attention sender (`attention.rs`). 2D-7 removed the
thread title upload (`thread_push.rs`), which posted the environment `threads` route
(`conn-thread-record`).

## Limits

- Admission is measured with one request from an unknown address per route. It shows whether the
  peer check runs before the handler, not what a known peer may do: the access scope is the one
  `admit_caller` computes for stand-in parameters.
- The registering line comes from a source scan of route calls whose name is a literal or a
  constant in the same file. A route registered another way fails as `source registers no route`.
- A route test is a request in the source, not a result: the scan does not know which status the test
  expects, or whether it is ignored. A request built another way (three helpers deep, a path assembled at run
  time, or a receiver whose type is not declared) is not seen; write the method and path at the call.
- Callers are a static source scan (see `callers.md`, Limits). A call built entirely at
  runtime is not seen, and what a panel holding `api.send` or an operator's tool calls is
  unknown here.
- The `doctor` operation is registered under the bare name `doctor`, not `node:doctor`; the
  inventory reports it as it is.
