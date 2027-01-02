# Hub callers

`callers.json` lists every HTTP call that Conn and Orbit's own clients make to the Orbit Hub. `callers.py` scans the source and compares the two. It fails when:

- the source has a call that no row covers, or a call through a helper it does not know;
- a row's call is no longer in its file, or the file has more such sites than the row names;
- a row's calls differ from what the source derives (the toolbar's process action words);
- a boundary that guards dynamic calls changed shape;
- a `supported` call is not served by `docs/openapi.json`;
- the document now serves a gap;
- an unsupported call (any gap) is not in the reviewed `unsupported` baseline, or has more call sites than its entry names;
- a baseline entry's call is gone (a stale exception);
- a call row whose path the scanner could not read (`{dynamic}`, or method `?`) names no calls;
- a Conn request that Hub does not serve has no decision in `conn_client` (see [Conn decisions](#conn-client-decisions)), or a decision is invalid.

The inventory (`../hub_inventory.py`) joins the result to each operation. You can also run it alone:

```sh
python3 -I contracts/hub-inventory/callers.py check            # exit 0 ok, 1 FAIL lines, 2 unreadable input
python3 -I contracts/hub-inventory/callers.py report --json -  # every call record, classified non-call and dev scope
python3 -I contracts/hub-inventory/callers.py files            # the files a sparse --root copy needs
python3 -I contracts/hub-inventory/callers.py conn_client        # each Conn request and its decision; exit 1 if one is unresolved
python3 -I contracts/hub-inventory/test_callers.py             # the real tree, then mutations of a sparse copy
python3 -I contracts/hub-inventory/test_production_hub.py      # new unsupported Conn and Conn Server calls
```

## What counts as a call

The scanner reads the `roots` in `callers.json` and skips comments, test code and `dev_scope`. Test code is a test path, a Rust item under `#[cfg(test)]` or `#[cfg(all(test, …))]` until the `}` at its indentation, or a file that such a `mod x;` declares (`held_session/tests.rs`). `#[cfg(any(test, feature = …))]` ships, so it is scanned. Each of these is a site:

- any string literal with `/api/v1` or `api/v1/`. Its method is the one the code states: a callee listed in `methods` (orbit_link's `self.list` is GET), the `curl` command it is in (`-X`/`--request`, else POST with data, else GET), the `URLRequest` it builds in Swift (its `httpMethod` literal, else GET), else a method word on its line or within three lines. When none is stated, the method is `?`;
- `HubRequest::<method>(…)` anywhere. The path is below `/api/v1/conn`, or below `/api/v1` when the statement calls `.at_root()`;
- `contract_request(&<op>::OPERATION…)` and `HeldSessionFlow::new(…)`, the calls that the Rust definitions in `contracts/hub-shared-operations` make;
- each arm of conn-orbit's allowlist (`is_allowed_conn_method`, `is_root_call`), expanded into one method and path shape per arm (18 today);
- relative joins of the clients listed in `extractors`: `orbit_link`'s `self.call` and the agent's `api_get`. The `swift-url` join reads a Swift base URL's whole chain of `.appending(path:)`/`.appending(component:)`; no shipped file uses it since 2D-4, and `test_callers.py` plants a Swift caller to keep it proven;
- every `api.send` panel capability (`CAPABILITY_API_SEND` or the manifest string), counted per file.

In a path shape, every templated segment is `{}`. A literal segment matches only a literal segment, so `GET /api/v1/instances/resolve` is not `instance-show`. The method must be equal. Parameter names never matter.

### Helpers and boundaries

An extractor may name a `helpers` map: a path then takes its method from the function it is passed to (a method word, or `argument` for the literal written before the path). A variable method is `?`, and a path passed to any other function is `?` and is reported with that function. No extractor uses one since the Desktop tasks panel left the tree.

Some calls are built at runtime behind one guard. `boundaries` pins each guard with a pattern and the number of times it occurs in the file's non-test code. When a guard changes, the check fails and asks for review. The guards are:

- conn-orbit's HTTP send checks each request with `checked_url_with_base`, which starts with the allowlist. `contract_request` checks it too. A variable path such as `HubRequest::post(path)` can reach only the 18 arms. Retargeting it (`"/instances/batch"`) is refused at runtime, and the scanner does not need to see it;
- the allowlist functions may call only the helpers in `allowlist_helpers`, which narrow id segments. They may name a method only inside a `(Method, Some([…]))` arm. A new helper such as `is_push_call(request)`, or a condition such as `request.method == Post && …`, fails;
- orbit_link's `list()` pages with `GET`.
- thread_filings builds its one path in `filings_url()` and sends `GET`, `PUT` and `DELETE` from it through one `call()`.

## Rows

A row names a `file` and a `site`: `kind`, `method`, `shape`, and optionally `count` and `fn`. It also names the `calls` the site makes, its `consumer`, the contract `owner`, its `status`, its `scope` (`hub`, or `local` for the nested fleet's inner Hub), and optionally a `fixture` and a `note`. A row gives no line numbers, because the scanner finds them.

- A row covers exactly one site unless it gives `count`. Another identical site in the same file fails.
- `fn` limits the row to sites inside that function.
- `words` (`{"impl", "fn"}`) fills the shape's last `{}` from the literals that the function's match arms return. The row's `calls` must equal one call per word. An arm that does not return a literal fails.

| Status | Meaning |
| --- | --- |
| `supported` | A shipped call that the document serves |
| `retirement-candidate` | A shipped call that is not served, kept until its owner retires it (Orbit decisions 221/245) |
| `deferred` | A shipped call kept on purpose for a later phase, not served |
| `repair` | A shipped call that reaches the wrong route |
| `test-only` | Code that would reach the Hub, but only tests run it |
| `fixture`, `transport`, `proxy-capability`, `not-a-call` | No call of its own: an offline fixture, the base or join of a client whose calls have their own rows, a forwarding capability, or text |

A gap (`retirement-candidate`, `deferred`, `repair` or `test-only`) needs an owner and a concrete reason. For a release 2214 id, `inventory.json` holds them (`retirement`) and `operations.txt` holds the `GAP:` mark. For a call that has no operationId at all, the row's `retirement` holds them.

### The unsupported baseline

A gap row describes a call; it does not admit one. `unsupported` in `callers.json` is the reviewed, exact list of the unsupported Hub calls the clients make today. Each entry names the `caller` (the row's consumer), `file`, `method`, `path`, `status` and the number of call `sites`. Paths match by shape, so parameter names never matter, but literal segments and methods must be equal. The check fails when:

- a gap call has no entry, even when its row has a valid retirement owner and reason. A new caller of an existing gap (another client, another file) needs its own entry;
- an entry's call is no longer made. Removing a caller and its row also removes its entry, so the baseline only shrinks;
- a file has more sites of a gap than its entry names, even when the row's `count` was raised.

Adding an entry is a reviewed change. It never covers a prefix. The `check` summary lists each client's call records (`use_records_by_client`) and each unsupported call with its call site (`unsupported_calls`).

`non_callers` lists code that only looks like a call, with a source check that fails once it becomes one. It is empty at this tree: its only entry, the test-only `OrbitProfileClient::list_panels`, left when 3L removed that helper. `test_callers.py` plants a copy of the helper to keep proving the rule.

`dev_scope` lists dev and test tools that the scan leaves out, each with a reason: `dev/fanout`, `dev/fixture`, `tools/design-labs`, `conn/tools/design-labs`, and the iPhone QA fake Hub scripts. `report` counts how many of their files name `/api/v1`.

## State at this tree

Of the 185 rows, 159 give 177 call records and 26 make no call. Ten of those 26 track the `api.send` capability in bridge code and panel manifests.

- **Allowlist arms (56)** describe calls that conn-orbit may send.
- **Shipped uses (121)** reach 81 distinct served operation IDs. Conn reaches 69 and Orbit's own clients reach 15. Three of those 15 (`hub-status`, `node-show` and `realtime-show`) go to a nested fleet's local Hub. There are 302 served IDs without an in-tree client.

### Caller history

- **Conn Server thread filings (3H-5a):** `conn-server thread_filings` sends `GET`, `PUT` and `DELETE` under `/api/v1/conn/environments/{env}/thread-filings` (`conn-thread-filing-list`, `-put`, `-delete`), all served. With them Conn Server's shipped calls reach 54 served ids, 50 of them Conn's.
- **Conn Server task owners:** `conn-server thread_filings` sends `PATCH /api/v1/tasks/{task}` (`task-update`) to set the Conn thread that owns a task, for `bind_orbit_task`.
- **Tasks panel actions (2E-26):** the Desktop tasks panel sends Hub's six task actions: `PATCH /api/v1/tasks/{task}` (`task-update`) and `POST` `/start`, `/complete`, `/cancel`, `/wake` and `/request-changes` under `/api/v1/tasks/{task}` (`task-start`, `task-complete`, `task-cancel`, `task-wake`, `task-request-changes`), all served.
- **Tasks panel history availability (4D-5):** the Desktop tasks panel reads `GET /api/v1/tasks/{task}/history` (`task-history`) for each open task that has no `archived_at`, and keeps only each attempt's availability (`status`, `reason`, `omitted`), never its messages or tool activity. Shipped calls now reach 62 served ids, 58 of them Conn's, and 274 served ids have no in-tree client.
- **Hub Project icon edit (6A-4):** conn-orbit's `write_project_icon` sends `PATCH /api/v1/projects/{project}` (`project-update`) with only `icon` and `expected_icon_revision`, through its own allowlist arm that admits `PATCH` of one Project and nothing deeper. Shipped calls now reach 63 served ids, 59 of them Conn's, across 47 allowlist arms, and 274 served ids have no in-tree client.
- **Tasks panel archive (4E-2):** the Desktop tasks panel sends `POST /api/v1/tasks/{task}/archive` (`task-archive`) with no body, only after the person confirms that the task's conversations and tool activity are permanently deleted. It offers the action for an ended, unarchived top-level task from the task's detail, since Hub's `available_actions` never names `archive`. Shipped calls now reach 64 served ids, 60 of them Conn's, and 273 served ids have no in-tree client.
- **Hub-first agent link resolver (4D-2):** conn-orbit's `agent_links.rs` reads `GET /api/v1/tasks/{task}` (`task-show`), `GET /api/v1/tasks/{task}/agents` (`task-agent-list`) and `GET /api/v1/tasks/{task}/history` (`task-history`) before any wake or Conn Server call, through two new allowlist arms. The history arm admits only `attempt`, `limit` 1 to 20 and Hub's hex `cursor`. All three ids were already reached, so shipped calls still reach 64 served ids, now across 49 allowlist arms.
- **Backlog draft Save and Save and start (5A-5b):** conn-orbit's `save_task_draft` and `save_and_start_task` send `POST /api/v1/tasks` (`task-create`), task:create's first in-tree client, through a new allowlist arm that admits only a JSON object body and no query. Save and start is the same single request with `start: true` and a `submission_id`, never a create followed by a start. Shipped calls now reach 65 served ids, 60 of them Conn's, across 50 allowlist arms and 96 shipped use records, and 280 served ids have no in-tree client.
- **Brief-review verdicts (5B):** `POST /api/v1/tasks/{task}/brief-reviews` (`task-brief-review`) is served with no in-tree client and operators reach it over HTTP and MCP. 279 served ids have no in-tree client.
- **Host Conn Server self-registration (7D-9a, 7D-9b):** the Linux and Mac Orbit Agents (`orbit-agent host Conn Server registration`) send `POST /api/v1/conn/environments` (`conn-environment-register`). 7D-9b removed the shell, its systemd units and its launchd job, so Orbit's Orbit Agents are the only callers. Shipped calls still reach 64 served ids, 59 of them Conn's, and Orbit's own clients reach 5: `conn-environment-register` joins `hub-status`, `node-self-enroll`, `node-show` and `node-whoami`.
- **Desktop tasks panel removed (Mission Control):** `conn/apps/gpui/panels/tasks` and its `tasks-addon` registry place are gone; the profile's Mission Control panel (`orbit`), outside this tree, holds the Tasks board. Its extractor, boundaries and rows left with it, and its seven task actions (`task-update`, `task-start`, `task-complete`, `task-cancel`, `task-wake`, `task-request-changes`, `task-archive`) have no in-tree client. Shipped calls now reach 58 served ids, 53 of them Conn's, across 50 allowlist arms and 82 shipped use records, and 287 served ids have no in-tree client.
- **Conn Server Hub annotations (8D-1a Pt2c-i):** `conn-server orbit_link`'s `HubAnnotationClient` sends Hub's eight annotation routes for the Orbit-managed checkout: `POST /api/v1/annotations` (`annotation-create`, with its sha256 `capture_id` as `Idempotency-Key`), `GET /api/v1/annotations` (`annotation-list`), `POST` `/claim`, `/complete`, `/release` and `/reassign` under `/api/v1/annotations/{annotation}`, `PATCH /api/v1/annotations/{annotation}` (`annotation-update`) and `DELETE /api/v1/annotations/{annotation}` (`annotation-delete`). Each goes through `self.call("METHOD", ...)`, so the extractor and the literal scan each find it; two boundaries pin `call()` as the only transport use and the eight sites. `annotation-resolve-target` has no in-tree client. Shipped calls now reach 66 served ids, 61 of them Conn's, across 50 allowlist arms and 98 shipped use records, and 282 served ids have no in-tree client.
- **Conn Server Hub annotation screenshots (8D-1a Pt2c-ii):** when a managed draft's thread launches, `conn-server orbit_link` uploads each staged capture's screenshot with `PUT /api/v1/annotations/{annotation}/screenshot` (`annotation-screenshot-upload`), the file's bytes with `Content-Type` `image/png`, `image/jpeg` or `image/webp`. The client downloads the owner thread's screenshot with `GET /api/v1/annotations/{annotation}/screenshot` (`annotation-screenshot-download`) and accepts the same image types up to 8 MiB. Both calls keep the method and path on one line so the extractor and literal scan find all ten annotation routes.
- **Mac Move to… (8D-1b Pt2):** conn-orbit's `reassign_annotation` sends `POST /api/v1/annotations/{annotation}/reassign` (`annotation-reassign`) with only `environment_id`, `thread_id`, `expected_revision`, `to` and an optional `task_id`/`attempt_id`, through its own allowlist arm that admits a positive numeric id, a JSON object body (`is_annotation_reassign`) and no query. Conn Server already calls the same id, so shipped calls still reach 67 served ids, 62 of them Conn's, now across 51 allowlist arms and 101 shipped use records, and 281 served ids have no in-tree client.
- **Annotator batches (8C-1b):** `POST /api/v1/tasks/annotator-batches` (`task-annotator-batch-create`, HTTP only) is served with no in-tree client until the owning thread and the Annotator (8F) send batches; operators reach it over HTTP. Shipped calls still reach 67 served ids, and 282 served ids have no in-tree client.
- **Mac Tools installer:** the Orbit macOS app's `AgentClient` searches, installs and adopts tools for its own node and polls the install's operation: `GET /api/v1/tools/search` (`tool-search`), `GET /api/v1/tools` (`tool-list`), `POST /api/v1/tools` (`tool-install`), `POST /api/v1/tools/adopt` (`tool-adopt`), `GET /api/v1/operations/{id}` (`operation-show`) and `GET /api/v1/tool-managers` (`tool-manager-list`). It edits manager preferences with `GET`, `PUT` and `DELETE /api/v1/tool-preferences` (`tool-preferences`, `-set`, `-reset`). Orbit's own clients now reach 14 served ids.
- **Nested fleet's message bus:** the Agent's nested fleet reads `GET /api/v1/realtime` (`realtime-show`) to see whether the inner Hub can use its message bus. The call has `scope` `local`. Orbit's own clients now reach 15 served ids.
- **Retirement candidates (1):** the Agent's nested fleet reads `GET /api/v1/gateway/status` after a `404` from `GET /api/v1/hub/status`: a copy of a seed keeps the seed's recorded inner runtime, which may be from before the Hub's routes moved. The call has `scope` `local`: it goes to the nested fleet's own Hub, never to the Hub that manages the node, so it needs no Conn decision. 2D-3 removed managed mode and its five POSTs under `/api/v1/conn/managed`, and 2D-7 removed the thread title upload's POST `/api/v1/conn/environments/{env}/threads` (`conn-thread-record`).
- **Deferred (0):** 2D-4 removed the iPhone's push registration and its two calls under `/api/v1/conn/me`, with its APNs entitlement. Hub serves no push route.
- **Test-only (0):** 3L removed `GET /api/v1/conn/panels` (`OrbitProfileClient::list_panels`). Panels come from the profile settings `panels` section.
- **Classified non-calls (0):** `list_panels` left with 3L, and the native attention sender with 2D-3.

The `unsupported` baseline holds that one call. No shipped call to the Hub reaches an operation that `docs/openapi.json` does not serve, and `GET /api/v1/instances/resolve` is served. The `/conn/projects` and `/conn/tasks` paths, branch and instance-name checks named in older docs are not sent by any shipped client (only doc comments and a fixture name them). The fixtures in `fixtures.rs` are not calls.

The release 2214 list of 46 ids is history, not coverage. This file uses it to name the requests Conn Server retired and, below, to list the requests Conn once made that Hub does not serve.

## Conn decisions

A Conn client is Conn for Mac, the iPhone app or the shared core they use (`conn-orbit`, `conn-ffi`). The `conn_client` block in `callers.json` decides each request that a Conn client makes or made and that `docs/openapi.json` does not serve (Orbit plan 227, Phase 2D-5). It adds no route and changes no client.

A request is either a live gap call (a status in `GAP_STATUSES`) from a client in `conn_client.clients`, or a release 2214 id that `operations.txt` marks `unsupported`. A live call is matched by client, method, path shape, file and status. A decision or an exclusion for one live call names `file`, `status` and the number of `sites`. The check counts real source sites, so one row whose `count` covers two sites still needs `sites: 2`. A new file, a new status or an extra site is therefore a new, unclassified call. Each request ends in exactly one state:

| State | Meaning | What the check requires |
| --- | --- | --- |
| `replaced` | Served operations now do the work | Each `with` operation is served under that operationId, method and path. Each one is a shipped `supported` call inside the `call_site` `fn`, or inside a helper in the same file that `fn` calls and that `via` names. The function and the helper call are looked up in shipped code, never in tests, with `//` and `/* … */` comments removed (string and char literals are kept). `equivalence` says what the derivation does. The request itself is not served. |
| `replaced` with `lost` | As above, but fields or behavior are gone | `lost` names `what`, `owner` and `impact`. It stays `adopted: false` with `decide: "Nick"`, because the lost part is a removal. |
| `removal` | No served operation does the work | `owner` and `impact`, `adopted: false`, `decide: "Nick"`. `partial` may name served operations that keep part of it. |
| `excluded` | Another slice owns it | Only a call in `callers.py`'s `EXCLUDABLE`, under its owning slice. The list is empty since 2D-4 removed the iPhone's push pair, so no call can be excluded. `test_callers.py` plants a synthetic pair to keep proving the rule. |
| `conn_server` | Conn Server owns it | A GAP id with its `inventory.json` retirement, or a `conn_client.station` entry with an owner and a reason. |

`conn_client` also fails, with `coverage incomplete`, when the scan has any other problem, such as a call that no row covers. The check fails on a gap call from a client in neither `clients` nor `conn_server_clients`, on an unclassified Conn call, on an unsupported id with no state or with two, on a decision whose request Hub serves, and on a decision or exclusion whose call is gone. A decision is not an approval. Nothing here authorizes a removal: Nick decides each `removal` and `lost` before any adoption.

### Before and after

With `decisions`, `excluded` and `conn_server` emptied in a disposable copy, `conn_client` exits 1 with 30 unresolved requests: the 30 unsupported release 2214 ids (none is a GAP id since 2D-7). No live gap call is left since 2D-4. `test_callers.py` asserts that exact list.

At this tree, `conn_client` lists 30 requests and exits 0: 0 unresolved, 7 replaced (5 with loss), 10 removals, 0 excluded and 13 Conn Server (0 GAP).

### Replaced

| Request | Served replacement | Call site | Lost (Nick decides) |
| --- | --- | --- | --- |
| `GET /conn/tasks` (`conn-task-list`) | `task-list` `GET /api/v1/tasks` | `conn-orbit/src/client.rs` `list_page` | The iPhone shows merged or closed pull requests as open because the response omits `pull_request.state`. |
| `GET /conn/tasks/{task}` (`conn-task-show`) | `task-show` `GET /api/v1/tasks/{task}` | `client.rs` `get_task` | The iPhone detail lacks `metrics` and linked agents. Running timers use `started_at` from the summary. `task-agent-list` is served, but no client calls it. Subtask `attention` (`subtask_view` sends none): with neither it nor a linked agent, a subtask waiting for input can show as In progress instead of Needs input on the iPhone. `pull_request.state`: a merged or closed pull request shows as open. |
| `GET /conn/projects` (`conn-project-list`) | `project-list` and `instance-list` | `thread_start.rs` `conn_projects_including_unavailable`, via `instances` | Readiness checks, `node_id`, domain suffix and the reason a Project cannot start |
| `POST /conn/projects/{project}/instances` (`conn-instance-create`) | `instance-create` `POST /api/v1/instances` | `thread_start.rs` `create_thread_instance` | A new branch from another base (refused with `instance.branch_base_unsupported`) and the result's pairing |
| `GET /conn/environments` (`conn-environment-list`) | `node-list`, `instance-list` and `project-list` | `fleet.rs` `list_fleet` | `registered_at`, `server_version` and the registered versus `session_expired` status: every target reads as registered. Also registrations that are neither a Node nor an Instance. The one shipped caller, the Desktop toolbar, uses only the Instance link. |
| `GET /conn/realtime` (`conn-realtime-show`) | `realtime-show` `GET /api/v1/realtime` | `realtime.rs` `get_config` | none |
| `PUT /conn/profiles/{profile}/settings` (`conn-profile-settings-update`) | `conn-profile-settings-patch` `PATCH`, with a version per section | `profile.rs` `send_section_patches` | none: no client sends `PUT` |

The tasks extension also sends `pull_request` on each task (`crates/ext-tasks/src/tasks.rs`), and the iPhone shows it. `docs/openapi.json` does not document the field. That is a documentation gap, not a lost field. Its `TaskPullRequest` (`crates/extension/src/host.rs`) carries only `number`, `url` and `commit`, so the state is lost.

No shipped Desktop or iPhone screen calls the thread-start exports (`projects`, `project_branches`, `check_instance_name`, `start_project_thread`, the reservations) at this tree. They exist in `conn-orbit` and as UniFFI exports only. Their losses would show only if a thread-start screen returns.

### Removals proposed (not adopted)

| Request | Owner | Impact |
| --- | --- | --- |
| `GET /conn/projects/{project}/branches` | Orbit Hub | Derived from `project-list` and `instance-list`: only the default branch and branches with an Instance, and never a pull request |
| `GET /conn/projects/{project}/instances/check` | Conn shared core | The local name rules and `instance-list` stay. The domain preview and `DomainInvalid` are lost, and `instance-create` remains the real gate. |
| The four `/conn/…reservations` requests | Conn shared core | The stubs return `Unsupported` or do nothing. No pre-warmed Instance; a start creates its Instance on demand. |
| `POST /conn/instances/{id}/destroy` | Conn shared core | No caller. `instance-destroy` (`DELETE /api/v1/instances/{instance}`) is served, but the allowlist has no arm for it. |
| `GET /conn/instances/{id}/work` | Conn shared core | No caller and no served operation |
| `GET /conn/threads` | Conn shared core | No caller and no served operation. Threads come from each Conn Server. |
| `POST /instances/{instance}/complete` | Conn (`operations.txt`) | No caller, and this tree names no earlier one |

Doc comments in `conn-orbit`, `conn-ffi` and the generated `conn_ffi.swift` still name the old `/conn/projects`, `/conn/tasks`, branch and instance-check routes. The code behind them calls the served routes above. The comments are Rust, which is outside this slice.

### Conn Server, 2D-4 and document 245

The `unsupported` baseline from the production caller guard (#192) held 9 entries: 6 Conn Server calls, the 2D-4 push pair and one Conn call, `GET /api/v1/conn/panels`. 2D-3 removed managed mode and its 5 calls, 2D-7 the Conn Server `threads` POST, 3L the panels call, and 2D-4 the push pair with the iPhone's push registration, so none is left.

Orbit document 245 (version 897) lists ten historical `/api/v1/conn` gaps:

- `POST managed/realtime`, `managed/authority`, `managed/introspect` and `managed/ack`;
- `POST environments/{environment}/pairings` and `GET environments/{environment}/pairings/{pairing}`;
- `POST environments/{environment}/threads`;
- `POST managed/attention`;
- the iPhone's push registration pair, `PUT` and `DELETE` under `me`.

The migration lead read this list from the document and relayed it here. Compared by method and path shape, it equals the 6 Conn Server calls, the 2D-4 push pair and the two Conn Server pairing calls. The pairing calls left the baseline when 2B-7 removed `environment link-orbit`, their only caller, the five managed calls when 2D-3 removed managed mode, the `threads` POST when 2D-7 removed the thread title upload, and the push pair when 2D-4 removed the iPhone's push registration. The baseline is now empty. Every baseline entry is in 245: the only one that was not, the test-only Conn call `GET /api/v1/conn/panels`, left with 3L. Every request that 245 names has an owner elsewhere. `test_callers.py` pins this comparison.

Of release 2214's 30 unsupported ids, none is a GAP id. 13 are Conn Server's with no caller (environment cleanup and renew, managed ack, authority, introspect, realtime, broadcasting auth and tokens, pairing create, show, list and revoke, and thread record; 2B-7 retired pairing create and show with `environment link-orbit`, 2D-3 the four managed calls with managed mode, and 2D-7 thread record with the thread title upload), and 17 are decided above.

## Limits

The scanner checks source text, not runtime behavior:

- A call whose path is built entirely at runtime, with no literal, no listed join, no allowlist arm and no pinned boundary, is not seen. Every Conn path into the Hub today passes through one of these.
- A boundary is pinned by its own pattern. A change that keeps the pattern but changes what the guard admits elsewhere in the function is not seen.
- A method is read from code near the call. A method passed in from far away (a variable set in another function) shows as `?`, and the row says which calls it makes.
- External and custom panels that hold `api.send` can relay requests (including below `/api/v1`) through the panel bridge. Their calls are unknown here. Only the grants are inventoried.
- `dev_scope` is not checked for calls.
- Nothing here measures live traffic.
- A Conn decision's `equivalence` and `lost` compare fields with `docs/openapi.json` and the code that builds the response (for tasks, `crates/ext-tasks/src/tasks.rs`). They are read from source, not from a live Hub. The check proves that each replacement is served, called from its call site and not itself a gap. It does not prove that the meaning is the same.
- Without `--catalogue`, the router is read statically (`hub_inventory.py`). Exporting the catalogue needs a Hub test build.
