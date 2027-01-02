# Orbit sidecar API

Read routes for a process on the same host as a Conn Server: Orbit's agent (`orbit-agent`) in
a task instance. The agent follows the server's events, pulls usage, line diffs, unpushed
work and the task history export, and relays them to the Hub over NATS. **The Conn
Server never calls the Hub for these.** Code: `crates/conn-server/src/routes/orbit.rs`
and `src/orbit_events.rs`; `crates/conn-engine/src/usage.rs`, `checkpoint.rs` (`line_diff`,
`workspace_line_diff`), `task_history.rs` and `store/task_history.rs`;
`crates/conn-vcs/src/work.rs` and `workspace_diff.rs`.

## Task review access

Only the Agent prompt session with `orchestration:operate` can launch a task reviewer. After the Hub probes `task.review.ready`, the Agent uses `orbit_review_launch`, checks `orbit_review_ready` on every turn and sends through `orbit_review_send`. An explicit refusal stops delivery. A temporary Agent outage leaves the turn pending for retry. The immutable `mcp:review:` thread ID keeps the read-only policy through configuration, resume and retry. The Agent supplies the checked commit, task base and optional round and repair bases. Conn binds these to the handoff in the run’s user message ID and verifies HEAD before dispatch. When the delivery has evidence files, the Agent also supplies `evidence`: the `delivery` handoff ID and the `digest` of its declared files. Conn binds both the same way and refuses the reviewer’s own handoff ID there.

The engine applies `readOnly` and `never` after resolving the provider. Claude uses read tools and a strict MCP configuration, Codex disables shell and delegation, and Grok ACP denies non-read permissions. Other drivers fail closed. An implementer keeps the ordinary writable task launch. A reviewer’s Conn credential exposes two tools for its running provider and checked HEAD.

- `orbit_review_read` pages through changed paths (`files`), a binary-capable patch (`diff`), a committed blob or directory listing (`file`, omit `path` or pass `.` for the root tree, optional `line` to start at a match), tracked paths by name (`paths`) or committed text (`search`). `paths` and `search` cover the whole tree. They take a `pattern`, an extended regex or literal text with `fixed_strings: true`, and an optional literal `path` filter. `search` shows 400 characters per line, skips lines with NUL bytes and ignores uncommitted `.gitattributes`. A page of either holds whole rows, up to 12,000 bytes. `truncated` is true and `next_offset` is set while more rows follow, so following it covers each match once. A search that passes 10 seconds returns `search_timeout`, never a partial or empty result, and a `path` filter that is not in the tree returns `path_unavailable`. `file`, `paths` and `search` read the candidate, or with `at` the bound `task`, `round` or `repair` base. They return the `commit` they read. An unbound base returns `base_unavailable`; a revision is never accepted. The task, round and repair scopes compare the candidate with the task base, the previous approval or pre-fixup head, and the last rejected candidate or the approved head whose CI failed, respectively. Git reads symlinks as link text and never reads uncommitted working-tree files. Continue from each byte `next_offset` until null. Pages contain `text` or `base64` for non-UTF-8 data.
- View `evidence` of `orbit_review_read` reads the files that the implementer attached to the bound delivery, and nothing else outside Git objects. Without `path` it lists them with their `id`, path and size. The ID counts from `E1` in the receipt’s order and always opens the file, also when its path is redacted because it looks like a credential, as a name of 64 hex digits does. With that `id`, or an exact path, as `path` it returns a log as redacted text in pages of up to 12,000 bytes, or a PNG or JPEG screenshot as an MCP image without `structuredContent`. Conn reads `<git-common-dir>/orbit/receipts/<delivery>.json` and accepts it only if it names the checked commit and its `attachments` have the bound digest: SHA-256 over one `<sha256> <bytes> <path>` line per file. The file comes from `orbit/evidence/<delivery>/`, is opened without following a link and must have the declared size and SHA-256. A log is at most 1 MiB and a screenshot at most 3 MiB. A delivery without files returns `evidence_unavailable`, an undeclared path `path_unavailable`, and a missing, changed, oversized or linked file `evidence_changed`. Each answer carries the delivery, the commit and a note that the content is untrusted.
- `orbit_review_receipt` accepts a structured verdict for the active handoff and commit and runs the installed validator. The caller cannot select a path or command. Its optional `unrelated_defects` is offered and accepted only if the installed validator takes it, so an older Orbit never receives it. The reviewer gets bounded field diagnostics for invalid verdicts. A stale handoff or HEAD receives a generic refusal.

## Read access

- Every read route needs `Authorization: Bearer <session token>` with the `orchestration:read`
  scope. Orbit's held session for the Instance has it.
- No bearer or an unknown one: `401` with `{"_tag": "EnvironmentAuthInvalidError",
  "code": "auth_invalid", "reason": "missing_credential" | "invalid_credential"}`.
- A session without the scope: `403` with `"requiredPermission": "orchestration:read"`.
- Answers hold IDs, counts, times, model and provider names, error classes and codes, branch
  names, paths and commit subjects. They never hold message text, thread titles, error
  messages or credentials, except as the next two points say. The server logs no token.
- **Config and provider refresh** (section 8) answer what `server.getConfig` and
  `server.refreshProviders` answer the same scope: settings redacted for clients, and provider
  status messages. Any session subject may call them.
- **Observer session only:** the task history export (section 4) holds the text of user
  messages, assistant messages and proposed plans, and nothing else of the conversation. Its two
  routes, `/export` and `/children`, also need the observer session: the session's
  `Principal.subject` must be `orbit-agent-conn-observe`, the read-only relay session
  `orbit-agent` holds. Any other session, a generic `orchestration:read` bearer or one with
  every scope included, gets `403` with `{"_tag": "OrbitObserverRequiredError",
  "code": "forbidden", "reason": "observer_required"}`. The scope is checked first, so an
  observer session without `orchestration:read` gets the scope error above.

## 1. Events: `GET /api/orbit/events`

A server-sent event stream (`text/event-stream`). Each event is one frame:

```text
id: <eventId>
event: <type>
data: <one-line JSON>
```

A `: keep-alive` comment comes every 15 s. On connect the server sends the current state of
every followed thread with `initial: true`, then one `synchronized` event, then live events
with `initial: false`. After a disconnect, reconnect: the current state comes again. Event
IDs are stable, `<threadId>:<type>:<runId or requestId>`, so drop a repeated ID.

Followed threads: every live thread except provider subagents, side chats and archived
threads. A delegated thread is followed and has `delegated: true`.

Fields on every thread event:

| Field | Meaning |
| --- | --- |
| `version` | `1`. A change to an event's shape raises it. An optional field a reader may miss does not. |
| `eventId` | Stable ID, as above. |
| `type` | See below. |
| `threadId`, `projectId` | The thread and its project. |
| `delegated` | The thread was started by another thread. |
| `occurredAt` | RFC 3339: when the run started, the request was made or the run ended; the send time when unknown. |
| `initial` | Part of the state sent on connect. |

| `type` | Extra fields | When |
| --- | --- | --- |
| `turn_started` | `runId` | The thread's latest run is starting, running or capturing its result. |
| `waiting_for_input` | `kind` (`approval` or `input`), `requestId`, `runId` | The run waits on an approval, a question or a secret. `runId` is always set: a request that opens before its run is known is announced once the run is. |
| `input_resolved` | `requestId` | That request was answered or dropped. |
| `turn_finished` | `runId` | The run completed with nothing pending. A run whose completion a Monitor holds back is not finished yet. |
| `turn_failed` | `runId`, `errorClass`, `errorCode`, `errorReason` | The run failed. No error message is sent. `errorReason` is [why](#failure-reasons); a server from before it sends none. |
| `turn_interrupted` | `runId` | A run that had started was interrupted or cancelled. |
| `synchronized` | (only `version`, `eventId`, `type`, `occurredAt`) | The initial state is complete. |

`waiting_for_input`, `turn_finished` and `turn_failed` follow the attention rules
(`conn_engine::shell_need`), the same moments that raise an iOS push; snooze and "opened"
do not apply. The stream reads the shell stream (`orchestration.subscribeShell`), so it adds
no state to the engine. Each connection holds one small entry per followed thread.

### Failure reasons

`errorReason` is one word of the shared `TurnFailureReason` (`contracts/hub-shared-operations`).
The provider's mapper decides it from the provider's structured error and leaves it in the stored
failure's `reason` (`conn_provider_support::turn_failure`). The failure's message, and the class,
code or reset time a mapper reads from text, never decide it.

| `errorReason` | Evidence |
| --- | --- |
| `rate_limited` | A 429 or the provider's rate limit code, with no usage window reported as spent. |
| `server_error` | A 5xx or overload code. |
| `transport_lost` | A connection error without an HTTP answer. One with a status is named by it. |
| `quota_exhausted` | A usage window or allowance the provider reported as spent. |
| `process_exited`, `context_exhausted`, `auth_failed`, `fatal` | The provider's own code or status for that cause. |
| `unknown` | Anything else, a passing cause the provider already retried until it gave up, and codes read from printed text. |

A failure without `reason`, as from an ACP provider, can only name `quota_exhausted`, `auth_failed`
or `fatal` by its class.

## 2. One run: `GET /api/orbit/threads/{threadId}/runs/{runId}`

```json
{"threadId": "t1", "runId": "run:t1:4", "status": "failed", "completedAt": "…",
 "errorClass": "provider_error", "errorCode": "api_error_529", "errorReason": "server_error",
 "work": {"firstRunId": "run:t1:4", "lastRunId": "run:t1:4", "status": "failed"}}
```

The stored state of exactly that run, also once later runs followed it. The error fields are there
only when it failed.

`work` says where the run's work stands, as its own end need not be the end of that. A restart of this server ends a run
`cancelled` and goes on with it in a new one, and the notice of background work that ended starts a run too. Nobody sent
those a message, so they belong to `firstRunId`, the run whose message began the work. `lastRunId` is the newest run that
has it, with its `status`: the work is over only when that is, and its last reply is there. Every run of the work answers
the same `work`.

`404` with `"reason": "run_not_found"` for an unknown or deleted thread or run.

## 2a. Usage: `GET /api/orbit/threads/{threadId}/usage`

```json
{
  "threadId": "t1",
  "totals": {"inputTokens": 2400, "cachedInputTokens": 1600, "cacheCreationTokens": 200,
             "outputTokens": 600, "reasoningTokens": 100,
             "otherInputTokens": 0, "otherOutputTokens": 0, "turns": 2},
  "models": [{"provider": "claudeAgent", "model": "claude-opus-5-5", "inputTokens": 2400,
              "cachedInputTokens": 1600, "cacheCreationTokens": 200, "outputTokens": 600,
              "reasoningTokens": 100, "otherInputTokens": 0, "otherOutputTokens": 0,
              "turns": 2}],
  "turnsWithoutUsage": 0,
  "costUsd": null,
  "costSource": "unreported"
}
```

- Tokens are the sum of each provider turn's `turnTokenUsage`. `inputTokens` includes cached
  and cache-creation tokens, as the providers report it. `other*` is usage the provider
  counted apart from the main agent (subagents, background work).
- A running turn counts with the tokens its provider has reported so far (`usageStatus:
  "partial"`): Claude's API calls, each once; Codex's growth since the turn began; an ACP
  prompt's counters once it answers, which for most turns is their end. The turn's final usage
  replaces them. A context size alone is no token count.
- `models` has one row per provider (`driver`) and model; `"unknown"` when a turn named none.
- `turnsWithoutUsage`: turns whose provider has reported no tokens, or not yet.
- `costUsd` is the sum of USD costs providers reported (ACP providers do); `costSource` is
  `provider_reported`. Claude and Codex report none, so `costUsd` is `null` and `costSource` is
  `unreported`: the Hub prices the tokens with its model prices.
- `404` with `"reason": "thread_not_found"` for an unknown or deleted thread.

## 2b. Line diff: `GET /api/orbit/threads/{threadId}/line-diff`

```json
{"threadId": "t1", "turns": 2, "files": 2, "additions": 3, "deletions": 1}
```

Lines added and removed from before the thread's first turn to its latest completed turn,
from the thread's git checkpoints (the range `orchestration.getFullThreadDiff` shows).
Committed and uncommitted changes both count; files a pull brought in do not. `turns` is the
latest completed turn with a checkpoint; `0` (and zero counts) before the first one or in a
folder that is not a git repository. `404` as above.

With `?base=<commit>` the counts are the thread's checkout as it is now against that commit, also
while its first turn runs. `turns` keeps its meaning.

- It is a net diff: commits since `base`, staged and unstaged edits and untracked files are one
  change per file, and edits that cancel out count nothing. What a pull or merge brought in counts.
- Ignored untracked files and nested repositories are left out. A binary file counts in `files`,
  with no lines.
- The checkout's index and files are only read.
- `base` is a full commit ID (40 or 64 hexadecimal digits). Anything else is `400` with
  `"reason": "invalid_base"`. A commit the repository does not have is `404` with
  `"reason": "base_not_found"`. A checkout Git cannot read is `500` with
  `"reason": "orbit_line_diff_failed"`, never zero counts.

## 3. Unpushed work: `GET /api/orbit/work`

Served by the Instance's own Conn Server. It reads every checkout the server knows: each
project's root and the worktree of every thread that is not deleted, archived threads
included (archiving keeps the worktree). It does not read deleted threads: a deleted
thread's worktree that is still on disk can hold work this answer does not show. It reads at
most 32, in path order; `truncated` is `true` when it left some out.

```json
{
  "readAt": "2026-12-07T10:00:00.000Z",
  "state": "dirty",
  "truncated": false,
  "checkouts": [{
    "path": "/home/agent/app",
    "projectId": "…",
    "threadIds": [],
    "reason": null,
    "work": {
      "state": "dirty",
      "branch": "task/42",
      "headCommit": "<sha>",
      "hasRemote": true,
      "hasUpstream": false,
      "aheadOfUpstream": 0,
      "behindUpstream": 0,
      "unpushed": {"count": 3, "head": 2,
                   "branches": [{"name": "task/42", "count": 2}, {"name": "side", "count": 1}],
                   "commits": [{"sha": "<sha>", "subject": "Fix the build"}],
                   "truncated": false},
      "uncommitted": {"files": 2, "insertions": 5, "deletions": 1,
                      "paths": ["src/lib.rs", "new.txt"], "truncated": false,
                      "exact": true},
      "stashes": 1
    }
  }]
}
```

- Unpushed means on a local branch and on no remote-tracking branch (`--not --remotes`).
  Nothing is fetched first. With no remote, every commit is unpushed.
- `unpushed.count` covers every local branch; `head` only HEAD. `branches` checks at most 50
  branches; `commits` lists HEAD's newest 20.
- `uncommitted` counts changed and untracked files (at most 100 listed). Each file in a new
  folder counts by itself. Only another repository inside this one
  is named as a folder, with a trailing `/`: an untracked one, or a submodule with a changed or
  untracked file of its own, which `stashes` counts too. The read follows the project's own ignore
  files and `.git/info/exclude`, never `core.excludesFile`, as Orbit's check of a delivery does. A
  changed file whose name is not UTF-8 makes the checkout unreadable (`git_failed`): its name
  cannot be given exactly.
- `uncommitted.exact` says that this holds: each path names one file exactly, and an unmerged one
  would show in `state`. A server that does not send it proves neither, so Orbit asks no agent to
  commit those paths.
- A checkout's `state` is `dirty` when it has unpushed commits, uncommitted changes or
  stashes, and `conflicted` instead when a path is unmerged, so nobody commits a conflict by
  staging it. The top `state` is `dirty` when any listed checkout is either, `unknown` when none is but
  one could not be read or `truncated` is `true`, else `clean`. `clean` therefore means every
  checkout was read and none holds work.
- `work` is `null` with `reason` `not_a_repository` or `git_failed` when a checkout cannot be
  read.

## 4. Task history export

Orbit keeps one redacted, ordered copy of each task agent's conversation before it deletes
the task instance. The agent reads it here page by page. Both routes need the observer
session (see Access).

### 4a. `GET /api/orbit/threads/{threadId}/export?cursor=&limit=`

```json
{
  "version": 1,
  "threadId": "t1",
  "delegatedFrom": null,
  "items": [
    {"itemId": "turn-item:1", "runId": "run:t1:1", "type": "user_message", "role": "user",
     "status": "completed", "startedAt": "…", "completedAt": "…", "updatedAt": "…",
     "text": "Fix the build", "createdBy": "user", "inputIntent": "turn_start",
     "attachmentCount": 0},
    {"itemId": "turn-item:2", "runId": "run:t1:1", "type": "assistant_message",
     "role": "assistant", "status": "completed", "updatedAt": "…", "text": "Done.",
     "phase": "final_answer", "attachmentCount": 0, "streaming": false}
  ],
  "omittedItems": 3,
  "nextCursor": "eyJ2Ijox…",
  "hasMore": true
}
```

**Output allowlist.** Each entry is built from named fields only; no stored field passes
through by default.

| `type` | `role` | `text` from | Extra fields |
| --- | --- | --- | --- |
| `user_message` | `user` | `text` | `createdBy`, `inputIntent`, `attachmentCount` |
| `assistant_message` | `assistant` | `text` | `phase`, `attachmentCount`, `streaming` |
| `proposed_plan` | `assistant` | `markdown` | `streaming` |

- Every entry has `itemId`, `runId` (or `null`), `type`, `role` and `text`; and `status`,
  `startedAt`, `completedAt` and `updatedAt` when the item has them. `status`, `createdBy`,
  `inputIntent` and `phase` are copied only when they hold a known value.
- An item whose text was dropped from the store (`textOmitted`) has `"text": null` and
  `"textOmitted": true`.
- Every other turn item is omitted whole and counted in `omittedItems`: tool calls and their
  output, commands, reasoning, file changes, searches, approval, question, secret and link
  requests, notifications, notices, errors, compactions, handoffs, subagent and fork items. A
  type added later is omitted until this table names it.
- Never exported: thread titles, attachment names and contents, message context, linked
  sender labels, provider IDs and references, tool fields, error messages, credentials.

**Own rows only.** The export holds the thread's own stored turn items, in timeline order
`(ordinal, id)`, under the thread's visibility rule (rolled-back runs, cancelled queued
turns and superseded interrupt results stay hidden, as in the thread view). A fork's
inherited history and its "Forked from conversation" marker are never exported: the source
thread's own export holds them.

**Pages.**

- `limit`: entries per page, `1` to `500`; `100` when absent.
- A page also stops at 1 MiB of encoded entries and after 2,000 stored rows read. The
  budget counts the redacted entries, never the stored rows: an omitted tool payload of any
  size costs nothing, and the first entry of a page always fits. A page can therefore hold
  fewer than `limit` entries, or none, with `hasMore: true`.
- `nextCursor` is opaque. Pass it back as `cursor` for the next page. It is `null` when
  `hasMore` is `false`. A cursor belongs to one thread and one route.
- A page is read once. A row that changes after its page was read is not sent again, and a
  row placed before the cursor later is not read. Export a settled thread, with no run
  active, for a final copy.

**`delegatedFrom`**: `{"environmentId", "threadId"}` of the thread that delegated this one,
or `null`. The parent's title is not sent.

### 4b. `GET /api/orbit/threads/{threadId}/children?cursor=&limit=`

The live threads on this server whose `delegatedFrom` is `(environmentId, threadId)`, where
`environmentId` is this server's own environment ID. Sorted by thread ID; `limit` as above.
Deleted children are left out; archived ones are listed. Export each child with its own
`/export`, and list its children the same way.

```json
{
  "version": 1,
  "threadId": "t1",
  "environmentId": "env-1",
  "children": [{"threadId": "t2", "projectId": "…", "createdAt": "…", "archived": false,
                "delegatedFrom": {"environmentId": "env-1", "threadId": "t1"}}],
  "nextCursor": null,
  "hasMore": false
}
```

### 4c. Errors

| Status | `reason` | When |
| --- | --- | --- |
| `401` | `missing_credential`, `invalid_credential` | As in Access. |
| `403` | `requiredPermission: "orchestration:read"` | The session lacks the scope. |
| `403` | `observer_required` | The session is not the observer session. |
| `400` | `invalid_limit` | `limit` is not a whole number from 1 to 500. |
| `400` | `invalid_cursor` | The cursor is empty, malformed, or from another thread or route. |
| `400` | `invalid_query` | The query string cannot be read. |
| `404` | `thread_not_found` | The thread is unknown or deleted. |
| `500` | `orbit_export_failed`, `orbit_children_failed` | The store read failed; the cause is logged, never sent. |

## 5. Annotation delivery

The Orbit Agent sends `POST /api/orbit/annotations/deliver` with its `orbit-agent-conn-prompt`
bearer session and the `orchestration:operate` scope. The JSON body identifies the delivery.

```json
{"environmentId":"env-1","threadId":"t1","annotationId":42,"revision":3}
```

The Conn Server checks its environment and the live thread. It reads the annotation from
Hub as that owner, including a stored screenshot. On a busy thread the user message
waits behind the active turn. The engine records `annotation:42:3` with the command,
so the Orbit Agent can retry after a timeout or restart.

| HTTP status | Body | Meaning |
| --- | --- | --- |
| 200 | `{"posted":true}` | The engine accepted the message. |
| 200 | `{"posted":false}` | The engine already accepted this delivery or the annotation is done. |
| 404 | `{"reason":"thread_not_found"}` | The thread is missing or deleted. |
| 404 | `{"reason":"annotation_not_found"}` | Hub no longer shows this annotation to the owner. |
| 409 | `{"reason":"environment_mismatch"}` | The delivery names another Conn Server. |
| 502 | `{"reason":"hub_unavailable"}` | The Conn Server could not read from Hub. |

## 6. Task delivery

### Create an idle owner

The Orbit Agent sends `POST /api/orbit/tasks/owner-thread` with an `orbit-agent-conn-prompt`
bearer session and the `orchestration:operate` scope. The session must serve `environmentId`.

```json
{
  "environmentId": "env-1",
  "requestId": "550e8400-e29b-41d4-a716-446655440000",
  "title": "ACME-3: Fix the menu",
  "model": {"instanceId": "codex", "model": "gpt-5.4", "effort": "high"},
  "runtimeMode": "full-access",
  "interactionMode": "default"
}
```

- Send a hyphenated RFC 4122 UUID as `requestId`. Conn trims the title to 1–256 characters and rejects ASCII controls.
- `model.instanceId` and `model.model` must be nonempty and free of outer whitespace and control characters.
  Conn resolves the selection against the enabled instance’s live catalog. Optional `effort` selects a listed
  reasoning option. Omit it to keep the model default.
- Optional `runtimeMode` accepts `approval-required`, `auto-accept-edits`, `auto` or `full-access` (default).
  Optional `interactionMode` accepts `default` (the default) or `plan`.

Conn creates the thread in General (`No project`, the Scratch project) without a message or run.
The Hub records ownership and project filing before sending the first wake through `/api/orbit/tasks/deliver`.
The command and thread share the ID `orbit-task-owner:<lowercase requestId>`. Retry the same request after
a lost response. An existing, active, undeleted Scratch thread replays even if the catalog has changed; an
archived one answers `409` with `"reason": "thread_archived"`.

A successful response is HTTP 200 with `{"threadId":"orbit-task-owner:550e8400-e29b-41d4-a716-446655440000","created":true}`.
On replay `created` is false. All responses carry `Cache-Control: no-store`.

| HTTP | Reason | Meaning |
|---|---|---|
| 400 | `invalid_request` | Invalid JSON, fields or modes. All 400 replies include a `message`. |
| 400 | `model_refused` | Unavailable provider instance or model, including a project-level restriction. |
| 400 | `effort_refused` | The model does not offer the requested effort. |
| 401 / 403 | Authentication or scope failure | The bearer session is missing, invalid or lacks the required subject or scope. |
| 409 | `environment_mismatch` | The request names another environment. |
| 409 | `thread_archived` | The existing owner thread for `requestId` is archived and cannot take wakes. |
| 500 | `owner_thread_failed` | Conn could not read settings or read/create the owner thread. Retry. |

### Deliver a task event

The Orbit Agent sends `POST /api/orbit/tasks/deliver` with the same session and scope for each event of a task that a
Conn thread owns. `eventKey` names the event. `sequence` is the Hub's own rising delivery number, from 1. A retry sends
both again. Optional fields can be left out or null.

```json
{"environmentId":"env-1","threadId":"t1","eventKey":"gate:9","sequence":812,"eventKind":"gate_reached","wake":true,
 "task":{"taskId":41,"taskKey":"ACME-3","projectSlug":"acme","title":"Fix the menu","mode":"manual",
  "status":"reviewing","stage":"reviewing","gate":"review_finished","queuePosition":null,"chainIndex":1,
  "chainTotal":2,"chainComplete":false,"needsAttention":false,"attentionReason":null,
  "taskInstanceEnvironmentId":"env-2","taskInstanceProjectId":"project:697001a97dde0d09",
  "branch":"menu","commit":"abc123","pullRequest":{"number":7,"url":"https://github.com/acme/app/pull/7","head":"abc123"},
  "nextTaskKey":"ACME-4","summary":"The review approved the change.","activeAgent":null,
  "updatedAt":"2026-01-01T00:00:00Z"}}
```

`task.activeAgent` names the agent turn that runs now. Each of its fields is a nonempty text of at most 2,000 bytes:

```json
{"environmentId":"env-2","threadId":"t9","runId":"run:t9:3","role":"implementer","title":"Implementer agent · Fix the menu"}
```

`task.finishedAgent` brings the result of a turn whose task instance sleeps or is gone. It has the same fields, a
`status` of `completed`, `failed` or `interrupted`, the run's last reply as `summary`, and an optional `attach`.

- The engine keeps one record per thread and task, also after `owner_unbound`, `merged` or `cancelled` removed the
  task. A delivery changes it only when `sequence`, then `updatedAt` to the nanosecond, then being `merged` or
  `cancelled` is higher, so a late retry never brings a task back.
- An older delivery is dropped when it or the newer record removed the task. The writes that link the pull request and
  admit the wake check this again, so a removal that lands in between stops them too. An older state of a task the
  thread still owns changes no record but still wakes the thread once.
- A newer wake of a task cancels one that still waits behind a busy thread. A wake without a `gate` of the kinds
  `instance_ready`, `implement_finished` and `pr_published` tells an outcome that stays true: only a newer one of its
  kind, or the end of the ownership, cancels it.
- `bind_orbit_task` writes the record with `sequence` 0. Any delivery replaces it, and it changes no record that a
  delivery wrote: the thread then shows the task again with the Hub's next delivery.
- `orbitTasks` shows the 100 owned tasks that changed last. Every decision reads all the records.
- The pull request is linked to the thread once. The engine records that per thread and pull request for as long as the
  thread exists, so a link the user removed stays removed. An unreadable URL is logged and ignored.
- With `wake`, one user message steers into a running turn when the live session supports non-interrupting active
  steering without crossing a provider switch, stopping turn, or maintenance command; otherwise it starts a turn or
  waits behind the active turn (and a declined steer falls back to the front of the queue). Its id is `orbit-task-wake:`
  and a SHA-256 of the thread, task and `eventKey`. The write that admits it records the thread, `eventKey` and run for
  as long as the thread exists, so an event posts once per thread, also after the command's receipt expired. Two events
  for one thread, also of different tasks, therefore need different keys. The message leaves out `branch` and `taskId`:
  Orbit's branch names hold the numeric task id.
- `activeAgent` becomes a remote subagent of the thread, like one of `attach_subagent`: a `delegated_task.remote.request`
  with `completionWake: "always"`, which `follow_remote_task` follows. Its end, a question or an approval wakes the
  thread once.
  - `orbit-task-agent:{taskId}:{environmentId}:{threadId}:{runId}` names the turn in the row's id, so a repeat adds no
    second row, also after the command's receipt expired. A subagent of the thread that covers the run already is used
    instead. Only the newest recorded delivery of a task attaches its turn.
  - `orbitTaskId` in the row ties it to the task, also in a reused one. Each such row stands for one run of the agent's
    thread. A `conn_thread_send` that starts or queues another run there adds a row of its own, also while the first run
    goes on. One that steers the run adds none. A row ends with its own run, whatever a later run of the thread does,
    and reports only the requests its run waits on. A run that goes on with its work after a restart there counts as its
    own, also for a Stop: `conn_thread_read` names that work's first run in each pending request (`workRunId`). A run
    that still waits in the queue reports nothing.
  - An environment that Orbit no longer knows says nothing of how the turn ended, so the row stays open. The
    `finishedAgent` or the end of the task, which the Hub still sends, closes it.
  - The turn is attached after the event's wake, under the thread's active run, else its latest one. In a thread that
    never ran the row stands alone, and the turn's end can start the first run.
  - The agent's thread gets no call and no `delegatedFrom`: Orbit started it, and its events must stay those of an
    undelegated thread. Conn never wakes a sleeping Instance to follow it.
  - The answer's `attached` is `true` when the end of that turn wakes, or woke, the thread from here. The Hub then sends
    `review_finished` and `turn_failed` about it without a `wake`. It is `false` when the thread is archived or settled, or
    let this turn go before, and when Orbit lists no such environment. An event without
    `activeAgent`, and a dropped one, answer no `attached`. A failed listing is no such answer: for a turn the thread
    does not follow yet, the delivery answers `500` and the Hub retries it.
- `finishedAgent` ends the subagent of that turn with its result, which wakes the thread as its follower would have. The
  first result stands. With `attach: true` a thread without the turn gets the row with its result in the same write.
  Nothing is left to follow then, so the environment need not be listed any more. Otherwise a run the thread does not
  follow changes nothing.
- A Stop of the thread with its subagents, and `task_cancel`, stop the run that such a row stands for and no other. They
  pass over a row that has its result or was let go, as the agent's thread can run another turn by then.
- `owner_unbound`, `merged` and `cancelled` let the task's subagents go in the write that removes the task, with the
  follow-ups sent to their threads. Open rows end `interrupted`, and queued wakes about them are cancelled. A result that
  waits for its wake goes too, except after `merged`. Their threads are neither stopped nor called.
- `merged` with `chainComplete` settles a thread that owns no other task, once the turn of its wake completes. Without
  `wake` it waits for the last turn still open at the event, or settles an idle thread at once. The event's first
  delivery records that choice and its end, so a repeat never settles later work.
- Automatic settlement, here and in the sweep, never settles a thread that is pinned, opted out, or owns an Orbit task.
  The write that settles checks this. An explicit settle is not limited.

| HTTP status | Body | Meaning |
| --- | --- | --- |
| 200 | `{"posted":true,"synced":true}` | The engine accepted the message. |
| 200 | `{"posted":false,"synced":true}` | No wake was asked for, or the engine already accepted it. |
| 200 | `{"posted":…,"synced":true,"attached":true}` | The event names an `activeAgent`, which is a subagent of the thread. `false`: it is none. |
| 200 | `{"posted":false,"synced":false}` | A newer delivery is recorded and one of the two removed the task, so this one was dropped. |
| 400 | `{"reason":"invalid_event"}` | `eventKey` or `eventKind` is empty or longer than 200 bytes, `sequence` is 0 or above 2^63-1, `updatedAt` is not RFC 3339 with at most nine fraction digits, a field of `activeAgent` or `finishedAgent` is empty or too long, or its `status` is unknown. |
| 404 | `{"reason":"thread_not_found"}` | The thread is missing or deleted. Do not retry. |
| 409 | `{"reason":"environment_mismatch"}` | The delivery names another Conn Server. |
| 409 | `{"reason":"thread_archived"}` | The task was synced, but an archived thread takes no new wake. |
| 500 | `task_delivery_failed` | The store or Orbit's listing of environments failed. Retry. |

## 7. Rollout message

Before an Orbit rollout gives other machines a new AI Router, CLI or model version, the Orbit Agent sends
`POST /api/orbit/message` to the first machine's own Conn Server, with the same session and scope as an annotation
delivery.

```json
{"environmentId":"env-1","driver":"codex","model":"gpt-6.2-sol","router":"http://services.orbit:8317"}
```

Conn runs one short prompt through that driver's standard provider instance and its CLI, as it does for a generated
thread title. No thread starts, and the CLI works in an empty temporary folder. `model` is an exact model ID.

The answer must prove the machine's managed CLI and its path through the AI Router. Conn sends nothing when the provider
is off, has an executable, `PATH` or launch arguments of its own, or when its effective endpoint has another origin than
`router`. The endpoint comes from the environment and settings the CLI is launched with: for Claude, the config folder of
the standard instance, which its `CLAUDE_CONFIG_DIR` or `HOME` names, and not the one of the server's account. A
provider that would refuse before it starts its CLI, such as Antigravity with global hooks or MCP servers in its
profile, sends nothing either.

| HTTP status | Body | Meaning |
| --- | --- | --- |
| 200 | `{"answered":true}` | The model answered. |
| 200 | `{"answered":false,"sent":true,"reason":"..."}` | The CLI was asked and gave no answer within 120 seconds. The reason is redacted and at most 300 characters. |
| 200 | `{"answered":false,"sent":false,"reason":"..."}` | Nothing was sent: this provider cannot prove the versions. |
| 409 | `{"reason":"environment_mismatch"}` | The request names another Conn Server. |

## 8. Config and provider refresh

Two RPC methods over HTTP, for a process that holds no socket. Both need a bearer session with
`orchestration:read`, from any subject.

- `GET /api/orbit/config` answers `server.getConfig`: the `ServerConfig` object, with
  `environment.environmentId`, `providers` and the redacted `settings`.
- `POST /api/orbit/providers/refresh` runs `server.refreshProviders` and answers
  `{"providers": [...]}` when the probes end. The JSON body is that method's input: `instanceId`,
  `modelCatalogOnly`, `cwd`, `refreshModels`, `omitProviders`, `workspaceSnapshotsOnDemand` and
  `usageLimitsCommand`, all optional. An empty body is `{}`.

| Status | Body | When |
| --- | --- | --- |
| `401`, `403` | as in Read access | No valid session, or one without the scope. |
| `400` | `"reason": "invalid_body"` | The body is not a JSON object. |
| `502` | the method's error, such as `ProviderSetupError` | `refreshModels` failed for a provider. |
| `500` | `"reason": "orbit_config_failed"` or `"orbit_providers_refresh_failed"` | The method failed; the cause is logged, never sent. |

For one thread's state without a socket, `GET /api/orchestration/threads/{threadId}?bounded=1`
(with `x-conn-orchestration-protocol: 2`) answers the snapshot item `orchestration.subscribeThread`
opens with for `acceptBoundedSnapshot: true`: the newest window of history, with every provider
session, unfinished run and unfinished subagent. An unknown thread is an empty `404`.
