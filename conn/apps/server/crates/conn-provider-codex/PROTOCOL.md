# How the TS server talks to `codex app-server`

Read from `CodexAdapterV2.ts`, `provider/CodexProvider.ts`, `provider/codexLaunchArgs.ts`,
`provider/Drivers/CodexHomeLayout.ts` and the recordings in
`apps/server/src/orchestration-v2/testkit/fixtures/*/codex_transcript.ndjson` (CLI 0.156.1).
Method names were checked against the schema that CLI 0.174.0 prints with
`codex app-server generate-json-schema --experimental --out <dir>`. Every method below is in
it (`thread/backgroundTerminals/*` only with `--experimental`).

## Transport

JSON-RPC 2.0 without the `"jsonrpc"` member, one JSON object per line on stdin and stdout.
stderr is logging only.

| Frame               | Shape                                                                          |
| ------------------- | ------------------------------------------------------------------------------ |
| client request      | `{"id": n, "method": m, "params": p}`                                          |
| client notification | `{"method": m}` (only `initialized`)                                           |
| response to client  | `{"id": n, "result": r}` or `{"id": n, "error": {"code", "message", "data"?}}` |
| server notification | `{"method": m, "params": p}`                                                   |
| server request      | `{"id": n, "method": m, "params": p}`; the server numbers its own ids from 0   |
| client reply        | `{"id": n, "result": r}`                                                       |

Both sides can use the same id numbers. A frame with `method` and `id` is a server request; one
with `id` and no `method` is a response.

## Launch

- **Executable:** `CodexSettings.binaryPath`, default `codex` on PATH, `~` expanded.
- **argv:** `app-server -c thread_unload_delay_secs=0 <launch args>`. The launch args come from
  `CONN_CODEX_LAUNCH_ARGS` or else `CodexSettings.launchArgs`, split like a shell.
- **Environment:** the host environment, plus the instance's own entries, then:
  - `CODEX_INTERNAL_ORIGINATOR_OVERRIDE=Conn`, which leaves the model catalog in the default
    `models_cache.json` (the instance env can override it)
  - `CODEX_HOME=<homePath>` only when a home path or shadow home is set
  - nothing is removed
- **Process:** TS runs one `app-server` per provider instance, shared by every thread. The
  provider session id is `provider-session:provider-instance:codex:shared`. On Linux it wraps
  the spawn in a systemd agent scope, with a 2 s force-kill after SIGTERM.
- **Conn only:** before the first spawn, it waits up to 120 s for `*.orbit` MCP hosts in
  `config.toml` to accept TCP (`codexMcpNetworkGate.ts`). This crate does the same.
- **Stop:** stdin closed, SIGTERM to the process group, SIGKILL after 2 s. Same here.
- **Linux agent scope (same here, `conn_provider_support::agent_scope`):** on Linux, with
  `XDG_RUNTIME_DIR` set, `systemd-run` and `systemctl` on PATH, and a probe `systemd-run
  --user --scope --quiet --collect --slice=app-conn-agents.slice
  --property=TimeoutStopSec=10s --property=Delegate=yes [--property=OOMPolicy=stop] -- true`
  succeeding, the app-server starts as `/bin/sh -c '<raise oom_score_adj to 300>; :
  "${XDG_RUNTIME_DIR:=$1}"; export XDG_RUNTIME_DIR; shift; exec "$@"' conn-agent <runtime dir>
  <systemd-run> --user --scope --quiet --slice=app-conn-agents-<sha256(stateDir)[:12]>.slice
  --unit=conn-codex-<8 hex>.scope --property=TimeoutStopSec=10s --property=Delegate=yes
  --property=OOMPolicy=continue --collect -- <codex> app-server ...` (shared process: it
  keeps running after a tool's OOM kill, and no thread owns its result; `OOMPolicy` is left
  out on systemd before 253). Before the first scope the server stops a populated leftover
  slice, and sets `MemoryHigh`/`MemoryMax` on `app-conn-agents.slice` and `CPUWeight=10
  IOWeight=10 TasksMax=25%` on `app-conn.slice`. Without systemd it still wraps the command
  in `/bin/sh -c '<oom score>; exec "$@"' conn-agent <codex> ...`. On macOS it does nothing.
  After the app-server exits, the scope is stopped to reap what it left. One difference: upstream
  passes the launching thread, so on systemd before 253 a Codex OOM kill fails that thread's
  turn as out of memory; here the shared scope names no thread.

In a container, Codex reaches models through whatever the inherited environment and
`config.toml` configure. No sign-in call is made.

## Handshake

1. `initialize` with
   `{"clientInfo": {"name": "Conn", "title": "Conn", "version": <server version>},
   "capabilities": {"experimentalApi": true, "optOutNotificationMethods":
   ["turn/diff/updated"], "extensions": {"io.modelcontextprotocol/ui": {"mimeTypes":
   ["text/html;profile=mcp-app"]}}}}`. The result carries `userAgent`
   (`Conn/<version> ...`), `codexHome`, `platformFamily` and `platformOs`.
   `-32600 "Already initialized"` counts as success.
2. The `initialized` notification.

Done once per process, before the first thread call. Nothing else goes to the session's
process before a thread call (the TS server lists models in a separate probe process).

## The status probe's process

A process of its own per probe, as upstream's `probeCodexAppServerProvider` (`README.md`, "Status
probe"): the same argv, the session's environment plus `MISE_OFFLINE=1`, in the server's
folder. `initialize` carries `capabilities: {experimentalApi: true}` only (no
`optOutNotificationMethods`, no `extensions`). Then `initialized`, `account/read` `{}`,
`skills/list` `{cwds}`, `model/list` `{}` / `{cursor}`, `config/read` `{includeLayers: false}`,
`account/rateLimits/read` with `params: null`. Results read:

| Request | Fields read |
| --- | --- |
| `initialize` | `userAgent` (the version after the first `/`), `codexHome` (where `models_cache.json` is) |
| `account/read` | `account` (`type`: `apiKey`, `chatgpt` with `email` and `planType`, `amazonBedrock`; or null), `requiresOpenaiAuth` |
| `skills/list` | `data[]` `{cwd, skills[] {name, path, enabled, description, scope, shortDescription, interface {displayName, shortDescription}}}` |
| `model/list` | `data[]` `{model, displayName, isDefault, defaultReasoningEffort, supportedReasoningEfforts[].reasoningEffort, serviceTiers[] {id, name, description}, additionalSpeedTiers, defaultServiceTier, availableAccessPrograms.cyber}`, `nextCursor` |
| `config/read` | `config` `{model_provider, openai_base_url, model_providers{}.base_url, service_tier, daybreak, features.api_key_cyber_access_programs}` |
| `account/rateLimits/read` | `rateLimits` / `rateLimitsByLimitId.codex` `{limitId, planType, primary, secondary {usedPercent, resetsAt, windowDurationMins}, individualLimit}`, `rateLimitResetCredits`, `accountId` |

The process ends with the probe: stdin closed, SIGTERM to the group, SIGKILL after 2 s.

## Threads

- **Start:** `thread/start` `{"cwd", "model", "config": {...}}`. `config` holds:
  - `tools.update_plan.enabled: true`
  - `mcp_optional_startup_grace_ms: 10000`
  - `features.concurrent_reasoning_summaries: true`
  - `model_reasoning_effort`: the selected effort, else the model catalog's default for the
    model, else the model family's own override (`gpt-6-astra` and Bedrock's
    `openai.gpt-6-astra`: `medium`; not variants such as `gpt-6-astra-mini`); left out when none.
    Without it Codex would use config.toml's effort, which the model may reject (upstream #45953)
  - `shell_environment_policy.set.CONN_THREAD_ID: <app thread id>`
  - with upstream MCP: `mcp_servers.conn` and `mcp_servers.conn-direct` (URL, bearer header,
    65-minute tool timeout)

  The result is `{"thread": {"id", "createdAt", "updatedAt", ...}, "model", ...}`. The native
  thread id goes into `ProviderThread.nativeThreadRef`. `model`, here and in the resume
  answer, is the thread's model until Codex reports another.

- **Resume:** `thread/resume` `{"threadId", "excludeTurns": true, "cwd", "model", "config"}`.
  With a model selection, `config` carries its `model_reasoning_effort` as on start: a loaded
  thread runs at its load effort and ignores a higher `turn/start` effort (upstream #47811).
  `thread/fork` does the same. A reload that keeps the thread's saved model (a removed stdio
  MCP server) sends only the effort; the reloads for MCP apps, sign-in and rollback send
  neither.
  A "session … is archived" error leads to `thread/unarchive` and a retry. An "active writer"
  error (`-32600`) means another client holds the thread.
- **Unload:** `thread/unsubscribe` (Codex sends `thread/closed` later), or `thread/archive`.

## Turns

- **Start:** `config/read` `{"cwd", "includeLayers": false}` first, to pass the user's
  `model_reasoning_summary`. Then `turn/start` with:
  - `threadId`, `cwd`, `model`
  - `input`: `[{"type": "text", "text"}]`, plus image attachments as `localImage` items
  - `summary`: the configured value, or `auto`
  - `approvalPolicy`, `approvalsReviewer`, `sandboxPolicy`, from the runtime mode (table below)
  - `effort`: the same effort as the thread's `model_reasoning_effort`
  - `serviceTier`, when the model selection sets it
  - `collaborationMode: {"mode": <interaction mode>, "settings": {"model",
    "reasoning_effort"?}}`
  - `additionalContext`: with upstream MCP, upstream's entries; MCP app context as `{"kind": "untrusted"}`
  - `input: []` for a restart continuation (`restartContinuationOfRunId`): Codex resumes

  The result is `{"turn": {"id", "status": "inProgress", "startedAt": null | secs, ...}}`. A
  `turn/started` notification can come before the result.

- **Steer:** `turn/steer` `{"expectedTurnId", "input", "threadId"}` → `{"turnId"}`.
- **Interrupt:** `turn/interrupt` `{"threadId", "turnId"}` → `{}`. Also sent, once, for a turn
  whose start a Stop abandoned after `turn/start` was written, when its answer or a
  `turn/started` names it (not in upstream; README, "A Stop that abandons a start"). Codex then sends
  `turn/completed` with status `interrupted`. TS waits up to 10 s for it; without it the turn
  stays open and Stop fails with `ProviderAdapterInterruptTimeoutError` (Force stop), as here. Running background terminals are stopped with
  `thread/backgroundTerminals/terminate` `{"threadId", "processId"}`.
- **Model change:** none in session. Each `turn/start` carries the model and effort.
- **Runtime mode change:** none in session. Each `turn/start` carries the policies.

| Runtime mode        | `approvalPolicy` | `approvalsReviewer` | `sandboxPolicy`                |
| ------------------- | ---------------- | ------------------- | ------------------------------ |
| `approval-required` | `untrusted`      | `user`              | `{"type": "readOnly"}`         |
| `auto-accept-edits` | `on-request`     | `user`              | `{"type": "workspaceWrite"}`   |
| `auto`              | `on-request`     | `auto_review`       | `{"type": "workspaceWrite"}`   |
| `full-access`       | `never`          | `user`              | `{"type": "dangerFullAccess"}` |

## Server requests (approvals and questions)

Each one becomes a `node.updated` (`approval_request` or `user_input_request`, `waiting`), a
`turn_item.updated` and a `runtime_request.updated` (`pending`, live response capability). The
reply waits for the user. TS emits no event of its own when the user answers; the engine
marks the request resolved.

| Request                                 | Request kind                                 | Reply                                                                            |
| --------------------------------------- | -------------------------------------------- | -------------------------------------------------------------------------------- |
| `item/commandExecution/requestApproval` | `command`; prompt `reason ?? command`        | `{"decision": "accept" \| "acceptForSession" \| "decline" \| "cancel"}`          |
| `item/fileChange/requestApproval`       | `file-change`; prompt from reason or changes | same                                                                             |
| `item/permissions/requestApproval`      | `file-change`, `file-read` or `command`      | `{"permissions": <granted or {}>, "scope": "turn" \| "session"}`                 |
| `item/tool/requestUserInput`            | `user_input` with questions                  | `{"answers": {"<question id>": {"answers": ["…"]}}}`                             |
| `mcpServer/elicitation/request`         | `mcp-elicitation` with `appName`, `options`  | the form's option: `{"action": "accept", "_meta"?: {"persist"}, "content"?}`, or `decline` / `cancel`; a URL or an unfillable form is declined at once |
| `execCommandApproval` (legacy)          | `command`                                    | `{"decision": "approved" \| "approved_for_session" \| {"denied": …} \| "abort"}` |
| `applyPatchApproval` (legacy)           | `file-change`                                | same                                                                             |

`acceptForSession` (and `acceptAlways`) is remembered per native thread and kind: the next
request of that kind is answered at once. The allowance resets when the runtime mode changes.
`serverRequest/resolved` follows each reply.

## Notifications → `ProviderEvent`

Ordinals: `providerTurnOrdinal * 100 + n`, where `n` counts the turn's items in first-seen
order. Assistant text and reasoning are buffered and flushed every 50 ms; plan text every
400 ms. A flush emits the row with `streaming: true`; item completion emits it completed.

| Notification                                                  | Events                                                                                                               |
| ------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------- |
| `turn/start` result or `turn/started`                         | `provider_turn.updated` running                                                                                      |
| `item/started` `agentMessage`                                 | remembers the phase and reserves the ordinal                                                                         |
| `item/agentMessage/delta`                                     | buffered text; a flush gives `node` + `turn_item` (`assistant_message`, streaming)                                   |
| `item/completed` `agentMessage`                               | `node` + `message` + `turn_item`, completed; a repeated final answer is dropped                                      |
| `item/reasoning/summaryTextDelta`, `textDelta`                | buffered per part; `node` (`reasoning`) + `turn_item` (`reasoning`)                                                  |
| `item/completed` `reasoning`                                  | each part completed, using the item's summary and content as final text                                              |
| `item/started` / `completed` `commandExecution`               | `node` (`tool_call`) + `turn_item` (`command_execution`, input, output, exit code)                                   |
| `item/commandExecution/outputDelta`                           | `command_output.delta`                                                                                               |
| `item/completed` `fileChange`                                 | `node` + `turn_item` (`file_change`, first path, diff, changes)                                                      |
| `item/started` / `completed` `webSearch`                      | `node` + `turn_item` (`web_search`, patterns)                                                                        |
| `item/started` / `completed` `mcpToolCall`, `dynamicToolCall` | `node` + `turn_item` (`dynamic_tool`)                                                                                |
| `item/plan/delta`, `item/completed` `plan`                    | `node` (`plan`) + `plan.updated` (`proposed_plan`) + `turn_item` (`proposed_plan`)                                   |
| `turn/plan/updated`                                           | `node` (`todo_list`) + `plan.updated` (`todo_list`) + `turn_item` (`todo_list`)                                      |
| `item/started` / `completed` `contextCompaction`              | `turn_item` (`compaction`)                                                                                           |
| `thread/tokenUsage/updated`                                   | `provider_turn.updated` running with `tokenUsage` from `last` and a partial `turnTokenUsage`: the growth of `total` in this turn |
| `thread/settings/updated`, `model/rerouted`                   | the model reported on the completed turn                                                                             |
| `error` (`willRetry: false`)                                  | the failure the terminal reports                                                                                     |
| `error` (`willRetry: true`)                                   | a `provider_retry` turn item, completed when output resumes                                                          |
| `mcpServer/startupStatus/updated` `failed`                    | a `system_notice` turn item                                                                                          |
| `hook/completed` with `warning` entries                       | a `system_notice` turn item titled with the hook (upstream #51195)                                                         |
| `hook/completed` `stopped` with `stop` entries                | the reason on the turn's completed or interrupted `turn.terminal`                                                    |
| `turn/completed`                                              | buffers flushed, open command rows ended, `provider_turn.updated` (status, `turnTokenUsage`, model), `turn.terminal` |

`turn.terminal` status follows `turn.status`: `completed`, `interrupted` or `failed`. A
`completed` turn that the user stopped counts as `interrupted`. A failed turn's failure comes
from the last `error` notification or `turn.error`. `threadDisposition` is `reusable`.

A completed turn's model is the first of: the `toModel` of its own `model/rerouted`; the model
Codex last reported for the thread (a `thread/start` or `thread/resume` answer,
`thread/settings/updated`, `model/rerouted`); for a root turn, the model `turn/start` asked
for. A turn with none of them names no model.

`account/updated` clears the session account snapshot. A newer limit push or account change
takes precedence over an outstanding `account/rateLimits/read` response.

Ignored: `thread/started`, `thread/status/changed`,
`remoteControl/status/changed`, `configWarning`, `warning`, `deprecationNotice`,
`item/reasoning/summaryPartAdded`, the fuzzy-search and fs families, and the realtime family
but for the notifications under [Voice calls](#voice-calls-conn-only)
(all other `thread/realtime/*` frames are dropped before the session).

## Subagents

Child threads report on their own `threadId`; upstream maps them in `CodexAdapterV2`
(`registerSubagentThread`, `emitSubagentProviderTurnStarted`, `updateSubagentStates`).

| Frame | Effect |
| --- | --- |
| `item/completed` `collabAgentToolCall` `spawnAgent` | each `receiverThreadIds` entry becomes a child: `app_thread.created`, `node.updated` (`subagent`, and the child's `root_turn`), `provider_thread.updated`, the prompt as the child's first message, `subagent.updated` + `turn_item.updated` (`subagent`) |
| `item/started` `subAgentActivity` `started` (v2) | the same child, titled by `agentPath`, without a prompt |
| `collabAgentToolCall` `wait` / `sendInput` / `resumeAgent`, completed | `agentsStates` statuses (`pendingInit` pending, `errored`/`notFound` failed, `shutdown` cancelled) and messages update each task |
| `subAgentActivity` `completed` / `interrupted` | the task's status |
| `turn/started` on a child thread | the child's provider turn and root node (the second and later turns reopen the task); `turn/completed` ends them, sets the child's provider thread back to `idle`, ends the `subagent` node and the task |
| a server request on a child turn | an approval shows on the root turn under the subagent's node; a question on the child |

A direct child whose turn completes or fails after its root turn ended wakes the parent: the
next turn's text is `Subagent <status>: <label>` with its result (README, "Wakes"). A
background command that ends after its completed turn does the same with `Background command
completed (exit N): <command>` and its output tail.

Requests upstream sends for subagents: `thread/read` `{threadId, includeTurns: false}`, then
`thread/resume` `{threadId, excludeTurns: true}` when the read names no model (a child with
no model yet); `turn/interrupt` to each running child turn when the root turn is stopped,
and to a child turn that starts under a stopped turn.

## Text generation (`codex exec`)

Thread titles with Codex as the title model do not use the app-server: see the README,
"Text generation". `codex mcp list --json` prints `[{name, enabled}]`; `codex exec` reads
the prompt on stdin and writes the last message, a JSON object, to `--output-last-message`.

## Voice calls (Conn only)

`src/session/realtime.rs`, checked against CLI 0.180.0's `--experimental` schema. The client
holds the WebRTC media; Conn passes the SDP on and holds the call.

- **Start:** `thread/realtime/start` `{"threadId", "version": "v3", "outputModality": "audio",
  "transport": {"type": "webrtc", "sdp": <offer>}, "initialItems": <seed>}` on the loaded native thread, when no turn,
  active goal or other call runs there. The answer is `{}` at once.
- **Answer:** `thread/realtime/sdp` `{"threadId", "sdp"}`, before or after that reply. None within
  30 s ends the call.
- **Error:** `thread/realtime/error` `{"threadId", "message"}`. Nothing closes until a stop, so
  Conn sends one. The message can hold a private URL: it is never shown or logged.
- **Stop:** `thread/realtime/stop` `{"threadId"}`. Each stop gets one `thread/realtime/closed`
  `{"threadId", "reason": "requested"}`, also when no call runs. These frames name no call, so
  Conn sends one stop per call. From then on the thread owes one `closed`: until it comes, or
  `thread/closed`, every realtime frame on the thread is dropped and the next call, on any
  session, waits before its offer. The owner is free after 5 s all the same. A stop that fails
  (`-32603 "failed to stop realtime conversation: …"`) leaves the call running, so Conn sends it
  again until Codex takes it, `thread not found`, or the process ends. A `turn/start` waits for the
  owed `closed` too, up to 30 s, and a start's `initialItems` are read after it: Codex saves the
  carryover before it. Offers and stops go only
  to the process that has the thread loaded, and an offer that still waits for room in its input
  is taken back when the owner gives up.
- **Closed:** any other reason is Codex ending the call.
- **Seed:** `initialItems` `[{"role": "user" | "assistant", "text"}]`, the newest visible messages,
  oldest first; `includeStartupContext` alone gives the call no earlier text. At most 128 items
  and 8,192 tokens in total, where a text has one token for every 4 bytes of UTF-8, rounded up.
  Past either, Codex answers the start with `{}` and then sends `thread/realtime/error`. The
  last message of each side is always in it, shortened in the middle if it must be. Codex gives
  the seed to the realtime model only: it is in no later prompt, turn or transcript item.
- **Speech:** `thread/realtime/item/completed` `{"threadId", "item": {"id", "realtimeSessionId",
  "type": "transcriptSegment", "role", "text", "observedAtMs"?}}`. Each is one message of the
  thread, outside any run, known by its thread, realtime session and item id. Speech that is
  still open at a stop comes between the stop and its `closed`. `transcript/done` repeats a part
  of it, and `turnInputAccepted` and `sessionInputSaved` hold text wrapped for the model: Conn
  uses none of them. Credentials in a segment are replaced before it is mapped.
- **Carryover:** at the end Codex saves what no turn took to the native thread
  (`sessionInputSaved`, `reason: "sessionEnd"`; 0.180.0 may save it without reporting the item). It asks no
  model, and the next `turn/start` has it. This needs no `flushTranscriptTailOnSessionEnd`, which
  Conn does not send. The saved text is a native turn of its own in `thread/turns/list`, with no
  `turn/started`.

## Exit and errors

- The process exits: the event stream fails, so every open turn ends.
- A request error is `{"code", "message"}`. TS checks these codes:
  - `-32600 "Already initialized"`: success
  - `-32600` "already has an active writer": thread in use (`ProviderError::ThreadInUse` with
    upstream's `CODEX_THREAD_IN_USE_MESSAGE`, copied by hand)
  - `-32601`: unknown method; `thread/inject_items` falls back
  - `-32600 "thread not found:"` on terminate: nothing is left to stop
- A usage limit: the `error` notification or `turn.error` carries `codexErrorInfo` (HTTP
  429 or `usageLimitExceeded`). The failure class is `usage_limit`, and `resetAt` comes from
  `account/rateLimits/*`.

## Not used by upstream here

`review/start`, `command/exec`, the `fs/*`, `plugin/*` and `skills/*` families, and the
realtime methods (Conn uses them, see [Voice calls](#voice-calls-conn-only)). Rollback (`thread/read`, `thread/turns/list`, `thread/revert`) and fork (`thread/fork`)
use the native RPCs. The adapter also supports goals (`thread/goal/*`), compaction
(`thread/compact/start`) and history injection (`thread/inject_items`).
