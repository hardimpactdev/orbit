# Gateway callers

`callers.json` lists every HTTP call that Conn and Orbit's own clients make to the Orbit Gateway. `callers.py` scans the source and compares the two. It fails when:

- the source has a call that no row covers, or a call through a helper it does not know;
- a row's call is no longer in its file, or the file has more such sites than the row names;
- a row's calls differ from what the source derives (the toolbar's process action words);
- a boundary that guards dynamic calls changed shape;
- a `supported` call is not served by `docs/openapi.json`;
- the document now serves a gap;
- an unsupported call (any gap) is not in the reviewed `unsupported` baseline, or has more call sites than its entry names;
- a baseline entry's call is gone (a stale exception);
- a call row whose path the scanner could not read (`{dynamic}`, or method `?`) names no calls.

The inventory (`../gateway_inventory.py`) joins the result to each operation. You can also run it alone:

```sh
python3 -I contracts/gateway-inventory/callers.py check            # exit 0 ok, 1 FAIL lines, 2 unreadable input
python3 -I contracts/gateway-inventory/callers.py report --json -  # every call record, classified non-call and dev scope
python3 -I contracts/gateway-inventory/callers.py files            # the files a sparse --root copy needs
python3 -I contracts/gateway-inventory/test_callers.py             # the real tree, then mutations of a sparse copy
python3 -I contracts/gateway-inventory/test_production_hub.py      # new unsupported Commander and Station calls
```

## What counts as a call

The scanner reads the `roots` in `callers.json` and skips comments, test code and `dev_scope`. Test code is a test path, a Rust item under `#[cfg(test)]` or `#[cfg(all(test, …))]` until the `}` at its indentation, or a file that such a `mod x;` declares (`managed/tests.rs`, `held_session/tests.rs`). `#[cfg(any(test, feature = …))]` ships, so it is scanned. Each of these is a site:

- any string literal with `/api/v1` or `api/v1/`. Its method is the one the code states: a callee listed in `methods` (orbit_link's `self.list` is GET), the `curl` command it is in (`-X`/`--request`, else POST with data, else GET), the `URLRequest` it builds in Swift (its `httpMethod` literal, else GET), else a method word on its line or within three lines. When none is stated, the method is `?`;
- `GatewayRequest::<method>(…)` anywhere. The path is below `/api/v1/conn`, or below `/api/v1` when the statement calls `.at_root()`;
- `contract_request(&<op>::OPERATION…)` and `HeldSessionFlow::new(…)`, the calls that the Rust definitions in `contracts/gateway-operations` make;
- each arm of conn-orbit's allowlist (`is_allowed_conn_method`, `is_root_call`), expanded into one method and path shape per arm (18 today);
- relative joins of the clients listed in `extractors`: the managed target's `self.post`, `orbit_link`'s `self.call`, the agent's `api_get`, the iPhone's `gatewayBase` with its whole chain of `.appending(path:)`/`.appending(component:)`, and every tasks panel path that starts with `/` or `${ORBIT_BASE}`;
- every `api.send` panel capability (`CAPABILITY_API_SEND` or the manifest string), counted per file.

In a path shape, every templated segment is `{}`. A literal segment matches only a literal segment, so `GET /api/v1/instances/resolve` is not `instance-show`. The method must be equal. Parameter names never matter.

### Helpers and boundaries

A tasks panel path takes its method from the function it is passed to, through the extractor's `helpers` map (`orbitGatewayGet`, `gatewayAnswer`, `gatewayJson`, `get`, `getJson`: all GET). A path passed to any other function is `?` and is reported with that function (`via orbitGatewayPost`). No row has `?` there, so an unknown helper always fails.

Some calls are built at runtime behind one guard. `boundaries` pins each guard with a pattern and the number of times it occurs in the file's non-test code. When a guard changes, the check fails and asks for review. The guards are:

- conn-orbit's HTTP send checks each request with `checked_url_with_base`, which starts with the allowlist. `contract_request` checks it too. A variable path such as `GatewayRequest::post(path)` can reach only the 18 arms. Retargeting it (`"/instances/batch"`) is refused at runtime, and the scanner does not need to see it;
- the allowlist functions may call only the helpers in `allowlist_helpers`, which narrow id segments. They may name a method only inside a `(Method, Some([…]))` arm. A new helper such as `is_push_call(request)`, or a condition such as `request.method == Post && …`, fails;
- the tasks panel's `bridge.ts` has one send (`/api/send`), and it sends `GET`;
- orbit_link's `list()` pages with `GET`, and thread_push sends one `Method::POST`.

## Rows

A row names a `file` and a `site`: `kind`, `method`, `shape`, and optionally `count` and `fn`. It also names the `calls` the site makes, its `consumer`, the contract `owner`, its `status`, its `scope` (`hub`, or `local` for the nested fleet's inner Gateway), and optionally a `fixture` and a `note`. A row gives no line numbers, because the scanner finds them.

- A row covers exactly one site unless it gives `count`. Another identical site in the same file fails.
- `fn` limits the row to sites inside that function. The test-only panels row is tied to `list_panels`.
- `words` (`{"impl", "fn"}`) fills the shape's last `{}` from the literals that the function's match arms return. The row's `calls` must equal one call per word. An arm that does not return a literal fails.

| Status | Meaning |
| --- | --- |
| `supported` | A shipped call that the document serves |
| `retirement-candidate` | A shipped call that is not served, kept until its owner retires it (Orbit decisions 221/245) |
| `deferred` | A shipped call kept on purpose for a later phase, not served |
| `repair` | A shipped call that reaches the wrong route |
| `test-only` | Code that would reach the Gateway, but only tests run it |
| `fixture`, `transport`, `proxy-capability`, `not-a-call` | No call of its own: an offline fixture, the base or join of a client whose calls have their own rows, a forwarding capability, or text |

A gap (`retirement-candidate`, `deferred`, `repair` or `test-only`) needs an owner and a concrete reason. For a release 2214 id, `inventory.json` holds them (`retirement`) and `operations.txt` holds the `GAP:` mark. For a call that has no operationId at all, the row's `retirement` holds them.

### The unsupported baseline

A gap row describes a call; it does not admit one. `unsupported` in `callers.json` is the reviewed, exact list of the unsupported Hub calls the clients make today. Each entry names the `caller` (the row's consumer), `file`, `method`, `path`, `status` and the number of call `sites`. Paths match by shape, so parameter names never matter, but literal segments and methods must be equal. The check fails when:

- a gap call has no entry, even when its row has a valid retirement owner and reason. A new caller of an existing gap (another client, another file) needs its own entry;
- an entry's call is no longer made. Removing a caller and its row also removes its entry, so the baseline only shrinks;
- a file has more sites of a gap than its entry names, even when the row's `count` was raised.

Adding an entry is a reviewed change. It never covers a prefix. The `check` summary lists each client's call records (`use_records_by_client`) and each unsupported call with its call site (`unsupported_calls`).

`non_callers` lists code that only looks like a call, with a source check that fails once it becomes one. The native attention sender must keep returning `None`. `OrbitProfileClient::list_panels` must still send `GET /panels` itself, and only tests may call it.

`dev_scope` lists dev and test tools that the scan leaves out, each with a reason: `dev/fanout`, `dev/fixture`, `tools/design-labs`, `conn/tools/design-labs`, and the iPhone QA fake Gateway scripts. `report` counts how many of their files name `/api/v1`.

## State at this tree

Of the 104 rows, 74 give 78 call records and 30 make no call. Ten of those 30 track the `api.send` capability in bridge code and panel manifests.

- **Allowlist arms (18)** are permissions, not calls. Each one is a call that conn-orbit may send.
- **Uses (60)** are the calls that code makes: 59 in shipped code, and 1 that only tests run (`GET /api/v1/conn/panels`, which the allowlist also refuses).
- **Supported uses (49)** reach 31 distinct served operationIds. Conn reaches 27 of them, the Desktop toolbar's `GET /api/v1/instances/resolve?domain=` (`instance-resolve`) among them. Orbit's own clients reach 4: the macOS app's `node-whoami` and `node-self-enroll`, and the agent's `gateway-status` and `node-show`. The agent's two go to a nested fleet's inner Gateway (`local`).
- **Retirement candidates (8)**, all under `/api/v1/conn`: POST `managed/{realtime,authority,introspect,ack,attention}`, POST `environments/{env}/pairings`, GET `environments/{env}/pairings/{id}` and POST `environments/{env}/threads`. Seven are release 2214 GAP ids. `managed/attention` has no id.
- **Deferred (2):** the iPhone's PUT `me/push-device` and DELETE `me/push-device/{device_id}`. The DELETE runs only from PushRegistration's sign-out path. No root disconnect UI calls it.
- **Test-only (1):** `GET /api/v1/conn/panels`.
- **Classified non-calls:** the native attention sender is inactive (it returns `None`), and `list_panels` is test-only.

The `unsupported` baseline holds these 11 gap calls, one site each. It was checked against `docs/openapi.json` at this tree: none of them is served by method and path, and `GET /api/v1/instances/resolve` is served. The `/conn/projects` and `/conn/tasks` paths, branch and instance-name checks named in older docs are not sent by any shipped client (only doc comments and a fixture name them). The fixtures in `fixtures.rs` are not calls.

The release 2214 list of 46 ids is history, not coverage. This file uses it only to name the seven GAP calls.

## Limits

The scanner checks source text, not runtime behavior:

- A call whose path is built entirely at runtime, with no literal, no listed join, no allowlist arm and no pinned boundary, is not seen. Every Conn path into the Gateway today passes through one of these.
- A boundary is pinned by its own pattern. A change that keeps the pattern but changes what the guard admits elsewhere in the function is not seen.
- A method is read from code near the call. A method passed in from far away (a variable set in another function) shows as `?`, and the row says which calls it makes.
- External and custom panels that hold `api.send` can relay requests (including below `/api/v1`) through the panel bridge. Their calls are unknown here. Only the grants are inventoried.
- `dev_scope` is not checked for calls.
- Nothing here measures live traffic.
