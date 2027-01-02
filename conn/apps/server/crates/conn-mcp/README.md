# conn-mcp

`/mcp` for the Conn Server: the upstream tool server that agents inside a thread, and outside callers
such as the Orbit Agent, call over MCP. The upstream server (`apps/server/src/mcp/McpHttpServer.ts`) is
the reference; this crate is our own implementation on the `Engine` trait.

| Path                              | Holds                                                             |
| --------------------------------- | ----------------------------------------------------------------- |
| `src/transport.rs`                | Streamable HTTP, JSON-RPC, MCP sessions                           |
| `src/credentials.rs`              | Agent tokens per provider session                                 |
| `src/catalog.rs`, `catalog.jsonl` | The upstream tool definitions we serve, hand-owned; argument checks     |
| `src/null-arguments.txt`          | Arguments whose schema takes `null`                               |
| `src/running-task-next.txt`       | The `next` text of a running task                                 |
| `src/tools/`                      | The handlers: threads, tasks, projects and environment            |
| `src/view.rs`                     | Engine rows shaped as the tool results                            |
| `tools.implemented`               | The tools we serve, one per line                                  |
| `src/outside-hidden.txt`          | Tools that act as the calling thread, hidden from outside clients |
| `src/peers.rs`                    | Linked environments: forwarding, the fence, the link tools        |
| `src/linked-targets.txt`, `src/links-hidden.txt`, `src/preference-defaults.json` | Tools that run in a linked environment, tools hidden without peer links, upstream's preference defaults |
| `src/subagent-hidden.txt`         | Tools hidden from delegated children (the PR watch tools)         |
| `fixtures/ts-tools-list.json`     | A live upstream server's `tools/list` (42 tools, outside caller)        |
| `fixtures/tool-names.txt`         | Every tool `apps/server` registers                                |

The route is `crates/conn-server/src/routes/mcp.rs`; `serve.rs` builds the service.

## Transport

Measured on a live upstream server at the pinned commit.

- One endpoint, `POST /mcp`, protocol **2025-06-18**. Any `initialize` version gets 2025-06-18,
  as the upstream server answers. The upstream server also serves sessionless 2026-07-28; no upstream caller uses it.
- **Sessions:** `initialize` returns `Mcp-Session-Id`. Every later request names it: missing →
  400 with JSON-RPC `-32600` (`MCP-Session-Id header is required…`), unknown → 404, `DELETE` → 204. Ours are bound to the credential that opened them, capped at 256, idle after 24 h.
- Replies use JSON and a `mcp-protocol-version` header. A successful `tool_search` with
  matches sends SSE: `notifications/tools/list_changed` before the result. Notifications get
  202. `GET` is 405 (`allow: POST, DELETE`).
- Checks in the upstream order: auth 401, an `Origin` header 403, a content type other than JSON 415,
  an `Accept` without both `application/json` and `text/event-stream` 406, a bad body `-32700`,
  a JSON-RPC batch 400, an unknown `mcp-protocol-version` 400 (`-32022`).
- Methods: `initialize`, `ping`, `tools/list`, `tools/call`, `logging/setLevel`; others `-32601`.
  `tools/list` is not paged. A deferred client lists four direct tools plus its search results.
- `tools/call`: success is `{content: [text JSON], structuredContent, isError: false}`; a tool
  failure is `{content: [text OrchestratorMcpFailure JSON], isError: true}`; an unknown tool,
  an undeclared argument, a missing key, or a wrong type is JSON-RPC `-32602`
  (`Invalid parameters for tool 'X': Unknown argument "y". Accepted arguments: …`). `null` for an
  optional argument counts as omitted, unless its schema takes `null` (`src/null-arguments.txt`,
  such as `conn_queue`'s `beforeRunId`). Type, length, range and literal failures use Effect's
  words: `Expected string` (`| null` for an optional field), `Expected a value with a length of
  at most 4000`, `Expected a value between 1 and 100`, `Expected an integer`, `Expected "a" |
  "b"`, as the upstream server does. String lengths count UTF-16 units.
  `environmentId` naming another environment runs the tool there (see "Linked
  environments"); with linked environments off it is `capability_denied`, as in upstream.

## Auth

| Caller            | How it authenticates                                                                             | Scope                                                            |
| ----------------- | ------------------------------------------------------------------------------------------------ | ---------------------------------------------------------------- |
| Agent in a thread | `Authorization: Bearer <token>` from `McpService::issue_thread_credential`                       | Acts as its thread: default target, modes capped at the thread's |
| MCP OAuth client  | A session from `/oauth/mcp/*` of an outside agent. A stored peer link's session is refused (plan 227) | Its approved access, narrowed by `Conn-Mode-Limit` |
| Outside client    | An environment bearer session (the desktop's bootstrap session, `conn-server auth session issue`) with `orchestration:read`. A session an ordinary pairing code granted is refused (plan 227) | `orchestration:operate`: any runtime mode, narrowed by `Conn-Mode-Limit`; else read-only |
| Orbit held session | An environment bearer session the Orbit Hub holds: a host's, issued by the Orbit Agent through the CLI (subject `orbit-held-session`; a stored historical `orbitHeld` code grants the same), or an instance's, issued by the Node agent through the CLI (subject `orbit-held-<UUID>`). Never decided by a label | As an outside client. It also names its sender thread and a launch's `delegatedFrom`, and does not require Linked environments to be on |

- Agent tokens: 32 random bytes, hex, stored as SHA-256 per provider session; valid while used
  at least once in 24 h (`touch_thread` renews); revoked per thread or provider session; at
  most 1024. This is `McpSessionRegistry.ts`.
- **Differs from the upstream server.** There an outside caller needs an MCP OAuth client token,
  and an environment session is refused with 401. The Conn Server serves MCP OAuth (register, a
  `pairing-code` decision, the token; no browser approval page), but refuses the session of a
  stored peer link on `/mcp` with 401 (plan 227). It still takes an environment session from
  the desktop, the CLI or the Orbit Hub, and refuses one an ordinary pairing code granted.
  The Orbit Agent issues its own short sessions with `conn-server auth session issue` (`relay_args`
  in `crates/agent/src/conn_guest.rs`). A session that may already drive threads over `/ws`
  gains nothing new on `/mcp`. `Conn-Sender-Thread` is read, not stored (no `linkedSender`).
- Write tools check the caller as `McpToolAccess.ts` does (`tools/mod.rs`, `writing_caller` and
  `writes_threads`). A read-only client is refused. A thread caller must still be live: its
  thread exists, is not archived, is on the credential's provider instance, and has an active
  run or a pending background subagent of that instance (`parent_not_active` otherwise). Every
  target thread other than the caller's own may not run in broader modes than the caller.
  `conn_thread_launch` takes the live check; `send`, `interrupt`, `update`, `organize`, the
  `respond` action of `conn_pending_request`, the write actions of `conn_queue` and a model change
  in `conn_thread_configure` take both; `delegate_task`, `task_status`, `task_cancel`,
  `send_to_user` and `conn_background_wait` act as the caller and take the live check. Reads take neither. The engine records no
  background tasks yet, so the background-subagent exception never applies today.
- 401 carries `www-authenticate: Bearer` and no `resource_metadata`, so no agent starts a
  browser sign-in that this server cannot finish.

## Tools

The upstream server registers 87 tools. Context filters: `tool_search` is listed
only to clients that send `conn-tool-exposure: deferred`; `conn_environment_links` is
hidden while linked environments are off; `watch_pull_request`/`unwatch_pull_request` are hidden
from delegated children. Only main threads can discover or call Desktop tools. They can
still discover browser tools when Agent browser access is off. The server checks the
session’s `preview` capability when a tool tries to control a browser tab.

Served tool definitions are copies of `apps/server`'s, hand-owned since upstream
`05e3674636`; files listed above were generated until then. Each served tool has a unit test.

Where they differ, because the engine does not do it yet:

- The pull request link tools (`tools/pull_requests.rs`) read a project's `repositoryIdentity`,
  which this engine does not resolve yet (upstream's `RepositoryIdentityResolver`). A target named by
  `repository` and `number` without `host` therefore fails with "This thread's project has no
  recognised remote", where upstream uses the project's remote. URL targets and targets with a host
  answer as upstream's.

- `conn_thread_send` maps its modes as `ThreadManagementService` does. Only a run with a
  running provider turn can be steered (`latestSteerableRun`): `steer` and `restart` without one
  answer `thread_not_sendable`, unless the call replays an earlier send. `auto` steers that turn,
  else starts or queues its own run (`deliveryIntent: "auto"`, never a deferred steer); `queue`
  waits behind the active run. `freshContext` starts a new provider session and never steers.
  `conn_thread_send_attachments` sends as `auto`.
- `conn_thread_launch`: `root`, `existing_folder`, `existing_worktree` and `worktree` (the engine
  makes the worktree through the server's host before the thread exists). `existing_folder` takes
  an absolute `folderPath`; the thread works there and no folder is created. The engine's
  folder-launch switch is on by default; an engine with it set off refuses the option.
  `existing_worktree` binds only the project's root or one of its git worktrees
  (`conn_vcs::worktree::is_project_worktree`). The
  engine's launch applies the same rule to every client, `orchestration.launchThread` included. No
  `scratch`, no attachments on launch (the three attachment tools are served). The thread
  is recorded as `createdBy: user` (the engine's `launch` sets it). Without `modelSelection`
  a client gets the first ready provider's first model.
- `conn_thread_wait` ends on `waiting` too, as Orbit's driver expects; no restart chains, since the
  engine ends a run on restart. An agent never blocks on its own delegate, local or remote, whose
  end wakes it (`conn_engine::task_will_wake`): the call returns at once with the running task's
  `next`, also after the child's own turn ended while its task still waits on the child's work.
  With several open follow-ups on one thread, the named run's task answers, else the newest. An
  agent's wait that times out on any other thread returns a `next` that points to
  `attach_subagent`. Callers with no thread (Conn CLI, Orbit's driver, a linked server's
  follower) wait as asked and get no `next`.
- `conn_thread_update`: `rename` only.
- `conn_thread_search` follows `searchThreads` (`ThreadSearch.ts`): title hits among the
  project's active listed threads, matched as `scoreThreadSearch` matches them. Every word must
  sit in some field: the title (inside a word too, from four characters), a visible PR's number
  or one of the newest three PR titles, the branch without the worktree prefix, or the project's
  name. When no word is in the title, one field must explain the words left after the project's
  name (`matchHint`), so "lakebed #7483" finds a thread of project Lakebed linked to #7483.
  `owner/repo#N`, a PR URL and the thread id match by `matchReference`'s rule. The query folds
  as `foldSearchQuery` (wrapping quotes, NFC, case and accents), and so do the fields. Then
  message hits from the engine's index (one per thread, outside the title hits), with a fifth of
  the slots kept for messages. Not ported: typos and joined words ("vscode" for "VS Code"),
  upstream's title scoring and message ranking (`rankMessageMatches`, `compareHits`). Ours orders titles by activity and takes each thread's newest message hit;
  upstream takes the best match, then the user's words.
- `conn_thread_organize`: the own agent's settle mid-turn waits in the background for the run
  (`settleAfterRun`, 24 h, at most one wait per thread). It does not check upstream's "a watch
  started after the request keeps the thread active".
  `bind_orbit_task` sets the target thread as the task's owner in the Hub and shows it in the
  thread's `orbitTasks`, until the Hub's own delivery replaces it.
- Delegation: `delegate_task` dispatches the engine's `delegated_task.request`, which makes the
  child (lineage `subagent`) and wakes the parent (`always`; `settled_only` for `mode: wait`,
  upgraded when the wait gives up). Task ids are `node:delegated-task:<commandId>`.
  `isolation: worktree` (upstream `OrchestratorMcpService.delegate`): the tool resolves the parent
  checkout's `HEAD` (refused with upstream's texts when there is none, or when the project root lacks
  that commit), and sends `workspaceStrategy {type: worktree, baseRef: <sha>}`. The engine
  makes the child's worktree on a temporary `conn/<8 hex>` branch before the command commits,
  binds the child thread to it, and removes it again when the command is refused or was
  already accepted. Then the project's `runOnWorktreeCreate` script starts in the child's
  terminal, as the worktree handoff starts it. Not as upstream: the script does not hold the child
  back, and the branch keeps its temporary name (no generated name, as in a worktree launch).
  Remote targets: see "Linked environments".
- `orchestrator_capabilities`: no option descriptors, favourites or model preferences.
- `send_to_user` stores nothing, as in upstream: the provider records the call as a `dynamic_tool`
  item, and the client shows its `sentMessage`. Our engine sends tool items whole (no wire
  projection, no bounded history yet), so the item reaches the client with its output.
- Results keep the TS keys; serde_json sorts keys, so the `text` copy orders them differently.
- Device tools (`tools/devices.rs`): the logic is `conn_devices::tool_api`. A main thread has the
  `device` capability when the server reaches Macs through its Instance's host; other callers are
  not shown the tools. The old device settings neither grant nor withhold it. The Hub decides per
  Mac, on each operation.

A tool we do not serve is not listed: an unknown tool is `-32602 Tool 'x' not found`, as the upstream
server answers a hidden one.

### All 88 tools

"Rule" is the access rule in `McpToolAccess.ts`. "Named" says which text we send to an agent
names the tool: **O** the orchestration text (`instructions.txt`, Claude and Codex), **C**
Claude's own texts (`claude-instructions.txt`), **B** Codex's browser text (sent with browser access),
**D** Codex's device text (sent only with device tools), **P** the pull request text (Claude and
Codex). `preview_*` in **O** names all 13 preview tools.

| Tool | State | Rule | Needs | Named |
| --- | --- | --- | --- | --- |
| `orchestrator_capabilities` | served | reads | | O |
| `delegate_task` | served | actsAsCaller | | O |
| `task_status` | served | actsAsCaller | | O |
| `task_cancel` | served | actsAsCaller | | O |
| `conn_thread_list` | served | reads | | |
| `conn_thread_read` | served | reads | | O |
| `conn_thread_update` | served | writesThreads | | |
| `conn_thread_send` | served | afterForwarding(writesThreads) | | O |
| `conn_thread_wait` | served | reads | | O |
| `conn_thread_interrupt` | served | writesThreads | | O |
| `conn_thread_search` | served | reads | | |
| `conn_thread_launch` | served | startsThreads | | O |
| `conn_pending_request` | served | either(reads, writesThreads) | | |
| `conn_thread_organize` | served (new) | writesThreads | | O |
| `conn_queue` | served (new) | either(reads, writesThreads) | | |
| `conn_thread_configure` | served (new) | either(reads, writesThreads) | | |
| `send_to_user` | served (new) | actsAsCaller | | C |
| `propose_orbit_task_brief` | served (Conn only) | reads | checks an `orbitTaskBriefProposal` (`conn_contract::brief_proposal`) and returns it; no Hub request, task id, link, board change or command run | |
| `conn_project_list` | served | reads | | |
| `conn_project_read` | served | reads | | |
| `conn_environment_read` | served | reads | | |
| `create_threads` | served | actsAsCaller | top-level creation and parent timeline, with receipt replay | O |
| `conn_project_create` | served | writesEnvironment | nothing new: the engine's `projects.createNew` / `projects.mutate` | |
| `conn_project_update` | served | writesEnvironment | nothing new: `projects.mutate` | |
| `conn_project_delete` | served | writesEnvironment | nothing new: `projects.mutate` | |
| `conn_worktree_status` | served | readsAsCaller | thread binding and project defaults | |
| `conn_worktree_list` | served | reads (needs the `worktree` capability) | shared git refs, with project-root fallback for removed worktrees | |
| `conn_attachment_prepare_upload` | served | writes | shared client upload store; caller owns pending uploads | |
| `conn_attachment_discard` | served | writes | only the preparing caller may discard a pending upload | |
| `conn_thread_send_attachments` | served | writesThreads | canonical references and the engine attachment claims | |
| `conn_environment_preferences_update` | served (peer links) | writesEnvironment |  |  |
| `tool_search` | served | readsAsCaller | lists the four direct tools plus searched tools to deferred clients; at most 10 matches and 256 provider sessions | |
| `conn_thread_transfer` | served | either(reads, writesThreads) | engine: `thread.fork`, `thread.merge_back`, context transfers | |
| `conn_worktree_handoff` | served | actsAsCaller | guarded binding, continuation, session detach and setup terminal | |
| `conn_workflow_stop` | served | writesThreads | same workflow Stop as the client RPC | |
| `conn_background_wait` | served (new) | actsAsCaller | | C |
| `link_pull_request` | served (part 4) | writesWithCapability | | P |
| `link_pull_requests` | served (part 4) | writesWithCapability | | P |
| `unlink_pull_request` | served (part 4) | writesWithCapability | | |
| `unlink_pull_requests` | served (part 4) | writesWithCapability | | |
| `list_thread_pull_requests` | served (part 4) | reads | | |
| `watch_pull_request` | served (new) | writesThreads | hidden from delegated children | P |
| `unwatch_pull_request` | served (new) | writesThreads | hidden from delegated children | P |
| `write_pull_request_guides` | served (new) | writesWithCapability | the panel's guide writer (`guide_writer.rs`) | |
| `read_pull_request_guide` | served (new) | reads | the panel's stored guide | |
| `schedule_task` | served | either(writesEnvironment, writes) | | O |
| `list_scheduled_tasks` | served | reads | | |
| `delete_scheduled_task` | served | writes | | |
| `run_scheduled_task_now` | served | writesEnvironment | | |
| `preview_status` | served | readsAsCaller | `preview` | O, B |
| `preview_open` | served | actsAsCaller | `preview` | O, B |
| `preview_navigate`, `preview_resize`, `preview_set_appearance`, `preview_act`, `preview_evaluate`, `preview_dialog`, `preview_cdp_endpoint`, `preview_recording_start`, `preview_recording_stop` (9) | served | actsAsCaller | `preview` | O |
| `preview_snapshot`, `preview_wait_for` (2) | served | readsAsCaller | `preview` | O |
| `conn_preview_list` | served | readsAsCaller | `preview` | |
| `conn_preview_close` | served | actsAsCaller | `preview` | |
| `device_list` | served | readsAsCaller | `conn-devices` | D |
| `device_open` | served | actsAsCaller | `conn-devices` | D |
| `device_screenshot` | served | readsAsCaller | `conn-devices` | D |
| `device_close` | served | actsAsCaller | `conn-devices` | |
| `panel_open` | served | actsAsCaller | Desktop panel broker, plus `preview` for `url` or `tabId` | |
| `panel_close` | served (new) | actsAsCaller | Desktop panel broker, desktops that answer group actions only | |
| `database_query` | served | actsAsCaller | desktop client: panels (the database panel) | |
| `mcp_connect` | not served | actsAsCaller | desktop client: panels (the MCP panel) | |
| `mcp_call` | not served | actsAsCaller | desktop client: panels (the MCP panel) | |
| `html_preview` | served | readsAsCaller | server-side headless browser | O |
| `html_render` | served | actsAsCaller | `conn-files::html` publication | O |
| `annotations_list` | served | readsAsCaller | | |
| `annotations_claim` | served | actsAsCaller | | |
| `annotations_complete` | served | actsAsCaller | | |
| `annotations_release` | served | actsAsCaller | | |
| `request_credentials` | served | readsAsCaller | server: credentials | |
| `fill_credential` | served (test logins; no subdomain matching) | actsAsCaller | server: credentials | |
| `save_test_login` | served | actsAsCaller | server: credentials (test logins) | |
| `request_secret` | served | actsAsCaller | server: secret requests | O |
| `conn_environment_links` | served (peer links) | reads |  | O |
| `conn_environment_unlink` | not served (retired: Orbit grants the access; nothing here forgets a link) | writesEnvironment |  |  |
| `conn_theme_read` | not served | reads | server: themes | |
| `conn_theme_set` | not served | writesEnvironment | server: themes | |
| `conn_project_clone` | served (without `projectClone.*` tracking) | writesEnvironment | server: project clone tracking (`ProjectCloneTracker`, source control repositories) | |

## Linked environments

`src/peers.rs`, on the server's peer links (`conn-server/src/peers.rs`, through the `Peers`
port). Reference: `PeerForwarding.ts`, `McpToolAccess.routed`, the link handlers.

- A tool listed in `src/linked-targets.txt` (generated: its `environmentId` is
  `OrchestratorMcpEnvironmentTarget`) runs in the environment `environmentId` names. Its
  access rule checks the caller here (reads nothing; writes a live writing caller; environment
  writes full access), then the call goes with the caller's limits (`Conn-Mode-Limit`), its
  thread (`Conn-Sender-Thread`), a retry key scoped to the caller (`fwd:<sha256>`) and a wait
  cut to 45 s. A mode above the link's access is refused here; attachments cannot go.
- The peer's refusal keeps its own code; transport failures read "The linked environment
  stopped answering."
- A local `conn_thread_launch` keeps `delegatedFrom` only for a caller that acts for another
  environment's agents (an Orbit held session; a peer link no longer enters `/mcp`) or an agent
  naming its own thread in this environment (`delegate_task_launch`, below, is the remote
  task's launch). It requires string `environmentId`, `threadId`
  and `title`, drops malformed metadata and removes extra fields. The engine validates the
  same shape before persisting `thread.created`, so shell and thread streams stay readable.
- The fence (`linkOrigin.ts`): a peer link's launches carry its session as `linkOrigin`;
  below full access it may change only threads with that origin, and may not change the
  environment's links, settings or scheduled tasks. Work a link started never uses this
  environment's links.
- `conn_environment_links` is hidden only where the server has no peer links, an inert copy
  (`src/links-hidden.txt`). There is no Labs setting for it. Orbit handles node grants and
  sessions; agents cannot create or forget links, so
  `conn_environment_unlink` is absent from the served tools.
  `conn_environment_preferences_update` patches the settings; `conn_environment_read` reports them
  over upstream's defaults (`src/preference-defaults.json`).
- Remote delegation (`src/remote_tasks.rs`, upstream's `RemoteDelegation.ts`): `delegate_task` with
  `target.environmentId` launches the child there with the peer-to-peer `delegate_task_launch`
  (`src/delegate-launch.json`, never listed), whose `delegatedFrom` names the parent. There it
  keeps that parent for any client that may start threads, an Orbit held session included. A
  peer link and a session an ordinary pairing code granted no longer enter `/mcp` (plan 227).
  A parent in that environment, or one other than the sender thread a link
  names, is refused. A server from before the tool answers "not found" before it starts
  anything, and `delegate_task` fails with an upgrade message. It records the task here with
  the engine's internal
  `delegated_task.remote.request` (no child thread). A follower per open task waits on the
  thread there (`conn_thread_wait`, `untilDelegatedWorkSettled`, 45 s steps raced against the
  task ending here), reads its last reply (`conn_thread_read`) and completes the task
  (`delegated_task.remote.complete`), which wakes the parent as a local child does.
  `task_status` and `task_cancel` read and stop remote tasks; a Stop of the parent, or a
  cancel, stops the thread there, and the follower carries an unsent stop across restarts.
  A forwarded `conn_thread_send` that started or queued a run on a finished task's thread is a
  follow-up: a new task here, whose `taskId` the send returns (`RemoteDelegation.followUp`).
  An Orbit task's agent turns are followed the same way for the thread that owns the task
  (`McpService::attach_orbit_agent`, from [`/api/orbit/tasks/deliver`](../../docs/orbit-sidecar.md#6-task-delivery)).
  Each of those tasks is one run of the agent's thread: another run there is a task of its own, and
  a stop names the run. A run that goes on with it after a restart there is still that task's: its
  requests name the first run (`workRunId`), and waits and stops of the first run reach it. Such a task
  stays open when Orbit no longer knows its environment, as only the Hub knows how the turn ended.
  Any other task fails then.
  At most 1,024 followers run at once.

`tools.implemented` is the served set. `agent_texts_name_only_known_unserved_tools` checks
which unserved tools the agent instructions mention.

**`conn_background_wait`** (`tools/background.rs`; upstream: `toolkits/orchestrator/handlers.ts`,
`ThreadManagementService.awaitBackgroundTasks`): `actsAsCaller`, so a live thread caller only.
`taskIds` holds 1 to 20 strings, each trimmed as JavaScript trims; a blank one is `-32602`
(`Expected a non-blank string` at its index). `waiting` defaults to `true`. The engine
(`Engine::await_background_tasks`) asks the live session of the caller's active provider
thread, with a 15 s limit; Claude marks (or clears) the ids on its roster and reports it, so
the thread stays Working. Codex marks the running background commands the ids name (process
id or item id) and reports them as awaited commands until each ends and asks for its wake. The answer is `{matched, unmatched}`: matched ids once each, the
others in the given order. Refusals, with upstream's messages: no live session `orchestration_error`
(`unavailable`); a provider without a roster (Grok) `invalid_request`
(`unsupported`); marking that matches nothing `invalid_request` (`unmatched`); a provider
failure or timeout `orchestration_error` (`failed`). Clearing that matches nothing succeeds.

### What each caller may do with the new tools

| Tool | Thread caller (agent) | Session with `orchestration:operate` | Read-only session |
| --- | --- | --- | --- |
| `send_to_user` | while live | refused: `thread_credential_required` | refused: `thread_credential_required` |
| `conn_background_wait` | while live; only its own thread's tasks | refused: `thread_credential_required` | refused: `thread_credential_required` |
| `conn_thread_organize` | while live; other threads only within its modes; its own settle mid-turn waits for the turn | any thread | refused: `capability_denied` |
| `conn_queue` | `list`, `read` always; writes while live, other threads within its modes | any thread | `list`, `read` |
| `conn_thread_configure` | read always; set while live, other threads within its modes | any thread | read |

To serve one: add its name to `tools.implemented`, its definition to `src/catalog.jsonl`, a handler in
`src/tools/` and its name to `HANDLED`; the tests check both lists agree. Strike it from
`NAMED_NOT_SERVED` in `src/tests.rs` if a text names it.

## What Orbit needs

Paths here start at the repository root.

- **Task turns:** the Orbit Agent's relay (`crates/agent/src/conn_relay/http.rs`) calls `/mcp` with a
  bearer session. It uses `conn_thread_launch` (`existing_folder`, no project row needed),
  `conn_thread_configure`, `conn_thread_send`, `conn_thread_read` and `conn_thread_wait`, and the
  `orbit_review_*` tools for read-only reviews. A retried launch or send with the same
  `clientRequestId` and session must return the same run.
- **Not on `/mcp`:** events, open work, annotations and the model catalog go over `/api/orbit/*`,
  readiness over `/.well-known/conn/environment`, and session checks and revocation over `/api/auth/*`.
- **Live proofs:** `proofs/task/lifecycle.test.ts` runs task turns and a review, and
  `proofs/conn/session-events.test.ts` covers sessions and events. [proofs/README.md](../../../../../proofs/README.md)
  says how to run them.

## The SDK or our own

Measured 2026-11-13 against `rmcp` 3.10.0, the official SDK (released 2026-11-12, 28 M recent
downloads; protocols 2024-11-05 to 2026-07-28; a tower `StreamableHttpService` that fits axum and
a one-thread runtime). Both builds serve the same handlers; only the transport differs (the SDK
build is commit `35cfdba72b`). macOS arm64, release profile, `ps` RSS and `footprint`:

| Build         | Binary  | Idle            | 1 session    | +100 sessions |
| ------------- | ------- | --------------- | ------------ | ------------- |
| Before `/mcp` | 5.02 MB | 4.8 MB / 2.0 MB | —            | —             |
| Ours          | 5.31 MB | 4.9 MB / 2.1 MB | 5.7 / 2.6 MB | 6.5 / 3.4 MB  |
| `rmcp`        | 6.24 MB | 5.2 MB / 2.0 MB | 7.5 / 3.8 MB | 18.8 / 15 MB  |

`rmcp` brings 29 crates of its own (futures, schemars, chrono, tracing, tokio-util, uuid, ...), 0.94 MB, and
about 0.12 MB per open session: each session runs a worker task with its own channels until 5
idle minutes pass. Agents keep a session per CLI process, so that
is the cost that grows. It also always answers over SSE. Ours is about 300 lines (`transport.rs`,
`sessions.rs`). We keep ours. Revisit when upstream moves to a protocol revision we do not serve;
`35cfdba72b` shows the SDK wiring.

## Checks and drift

- `cargo test -p conn-mcp` (offline, the engine's fake provider): the transport statuses; an outside
  caller's flow including idempotent launch and send; read-only clients; an agent's credential, its
  delegated task and its wake; every result checked against the tool's TS `outputSchema`; the
  catalog equal to `fixtures/ts-tools-list.json`; bounded credentials and sessions.
- Edit the tool catalog by hand and test each changed schema and handler.

## Agent wiring

`McpService::issue_thread_credential(ThreadCredentialRequest { thread_id, provider_instance_id,
subagent })` returns an `McpServerEntry { url, authorization, .. }` for one provider session:

- Claude: `entry.claude_server()` is the `mcpServers["conn"]` value (`type: http`, `url`,
  `headers.Authorization`, `timeout` 65 min); `entry.claude_mcp_config()` is the whole
  `--mcp-config` JSON. Pre-approve `mcp__conn__*` as the upstream adapter does.
- Codex: the provider writes `mcp_servers.conn` (wait tool disabled) and
  `mcp_servers.conn-direct` (only `conn_thread_wait`, out of code mode) into its thread
  config (`conn-provider-codex/src/launch.rs`).
- Call `revoke_provider_session` when the session ends and `touch_thread` when a turn starts.

`crates/conn-server/examples/mcp_agent.rs` proves it: it serves one thread and writes that
thread's `--mcp-config`, and `claude -p --model claude-haiku-5-5 --strict-mcp-config
--mcp-config <file>` listed threads, launched one and waited for it.


## Pull request watches and guides

`watch_pull_request` and `unwatch_pull_request` follow `PullRequestWatchService.setWatching`:
the writer checks, the thread, the target, the subagent and merged refusals, then an
uncached `summary` through the server's GitHub panel (`McpConfig::pull_requests`), then the
engine's `thread.pull-request.watch`. Only a `PullRequestUnavailableError` from the host
refuses the watch, with its message; other host failures leave the watch to recover. Both
tools are hidden from delegated children (`src/subagent-hidden.txt`).
`read_pull_request_guide` follows the toolkit's `locateAll`: the panel names the project that
checks out the repository (`locateProject`), and the stored guide comes from the panel's
`reviewGuide`. `write_pull_request_guides` locates each target the same way and asks the
panel's `generateReviewGuide`, four at a time; each target fails alone. The watch loop that wakes the thread is the
server's (`conn-pull-requests/src/watches.rs`).

Nested array elements are type-checked field by field (`catalog::check_arguments`), as
Effect decodes `create_threads`' `threads`.

## HTML rendering

`html_render` publishes a finished page to the calling thread. It is hidden from outside
clients and checks that the caller still owns a live run. Plan mode may pass inline HTML;
only full-access threads may pass a file path. The files service prepares the page and saves
its attachment. The result is the normal client render reference and upstream's success message.
`html_preview` runs on the server without the session’s `preview` capability. Delegated
children can use it and ask their parent to publish with `html_render`.

## Secret requests and panels

Secret-provider reference answers are not advertised.

A main thread can use `panel_open` to show Files or the Browser panel with Agent browser
access off. Passing `url` or `tabId` to the Browser panel requires `preview`. Without it,
the server returns the [browser refusal](src/preview-unavailable.txt) before sending a
panel request or contacting a tab. With access, the [desktop relay](../conn-preview/README.md)
navigates the thread’s tab to `url` or selects the tab named by `tabId`. Either makes that
tab current for the agent.

`panel_open` with `panel: "devices"` answers with a `status`: `opening`, `connecting`, `live` or
`failed` with a `reason`. An optional `target` names the thread's host or one Mac. The desktop
resolves it, because only the desktop knows which Mac hosts this server and which Macs Devices
lists. A desktop that refuses, or stays silent for 15 seconds, is `failed`. A missing desktop fails
the call.

A window of its own holds a group of panels, which belongs to no thread. The desktop makes one id for
each of the calling thread's tabs (`tab-…`), each group (`group-…`) and each panel in one
(`panel-…`), unique across Macs. `panel_list_tools` lists them in `open`. It waits for every Mac, but
at most 2 seconds after the first answer, and names in `unanswered` the ones that are missing. The
add-on catalog keeps its own 15 seconds. When one of the two fails, the other is answered with
`panelsError` or `openError`, and the call fails only when both do.
`panel_open` with `panelId`, `panel_list_tools`, `panel_call_tool` and `panel_close` take the ids. The
server knows them by those prefixes, so any other `panelId` is an add-on's and goes to every
desktop as before. An installed add-on with such an id is left out of `panels` and named in
`conflicts`. A request with an id also goes to every Mac, but only the one that has it acts, and
its answer or refusal is the result. `panel_open` with `window: "new"` goes to exactly one Mac, by its
name in `mac` when several are connected. All of this reaches only desktops whose subscription
says `hostsPanelGroups`: an older one would open a tab in the thread. `url` with `window` needs
`preview` too.

`mcp_call` and `mcp_connect` go through the same panel broker, with upstream's 90-second action
timeout.

## Test logins and database panel

`save_test_login` and `request_credentials` use the shared test-login store. They return
metadata only. They are hidden from outside clients; saving requires a live calling
thread, while listing also works after its run ends. Both require the session’s `preview`
capability, captured from global or project “Agent browser access” at session start.
`fill_credential` also requires `preview` and can fill the current desktop tab through the relay.

`database_query` sends the SQL and connection name to the existing desktop panel broker,
waits up to 90 seconds, and returns the desktop's result with `shownOn`. The desktop owns
read-only enforcement, query limits and the 20-row preview, as in upstream. The Linux server
opens no database connection and needs no database driver. No desktop means a clear error.
