# conn-provider-acp

The ACP provider for Conn Server: agents that speak the Agent Client Protocol (JSON-RPC on
stdio). The runtime is shared, with a small flavor for each agent.

**State (2026-11-14): Grok, offered by the server.** The server lists upstream's default `grok`
instance, off until `providerInstances.grok` enables it, and probes the CLI as upstream does (see
"Server entry"). `/compact` is served as upstream serves it (see "Compaction"), and so are Grok's
background work and subagents (see "Background work and subagents").

**State (2026-11-20): Antigravity, offered by the server** (see "Antigravity"). Kiro, fx and
the ACP registry are not built (see "Not built").

## Trial: the official crates or our own JSON-RPC?

Asked before the crate took shape: can the official schema crate send what the upstream server
sends, and what does it cost? Rule 4 of `AGENTS.md` decides.

| | Result |
| --- | --- |
| `agent-client-protocol-schema` 1.17.0 (crates.io, updated 2026-11-10, 6.9 M downloads), `unstable_protocol_v2`, no default features | Cannot express upstream's `initialize`. effect-acp sends one negotiating request with both the v2 fields (`info`, `capabilities`) and the v1 fields (`clientCapabilities`, `clientInfo`). Round-tripped through the v1 type it loses `info` and `capabilities`, gains `clientCapabilities.auth`, and reorders keys; through the v2 type it loses `clientCapabilities` and `clientInfo`. Upstream's replay matcher compares key sets, so the frame fails. `session/new` and `session/prompt` round-trip unchanged. |
| Its cost, measured on the release build of `conn-server` (decode of 7 types, encode of 1) | 12,855,648 → 13,433,904 bytes: **+578,256 bytes (565 KiB)**; 148 → 171 packages in the normal dependency tree (+23, most of them proc macros) |
| `agent-client-protocol` 5.2.0 (the full crate) | Not used: it numbers requests with UUID strings and defaults to version 1. Upstream numbers them from 2^30 (see "Wire"). |
| **Choice** | **Our own JSON-RPC and `serde_json::Value` reads**, as in the Codex provider: no new dependency, and frames that match upstream's byte for byte. |

The workspace's `serde_json` sorts object keys (no `preserve_order`), so every frame we
write is built from `ordered::J`, which keeps upstream's key order.

## Layout

| Module | Holds |
| --- | --- |
| `protocol`, `ordered` | JSON-RPC frames, written with upstream's key order |
| `connection` | request ids, replies, and the agent's other frames on one bounded channel |
| `mapper` | the turn state machine: frames → `ProviderEvent`s and replies (pure, replay-tested) |
| `tools`, `diff` | tool call state and projection (`runtimeModel.ts`, `toolActivity.ts`), jsdiff-style unified diffs |
| `policy` | `acpPermissionDisposition` (allow, ask, deny under the runtime policy) |
| `prompt`, `instructions` | upstream's prompt wrapper and runtime notes (`instructions.rs` is generated) |
| `session` | `Session`: process, handshake, model switch, prompts, Stop, close |
| `flavor`, `grok` | what differs per agent; Grok's tool normalizer, questions and model switch |
| `grok_background` | Grok's background signals (`xaiAcpExtension.ts`): task ids, get-output and kill results, monitor text, lifecycle notifications, subagent updates |
| `mapper_background`, `mapper_subagents` | the background part of the turn machine (deferred finalize, wake buffer, continuation) and native subagents (child threads, messages, tools) |
| `grok_status`, `probe` | Grok's `ServerProvider` entry: the CLI probes and the entry upstream builds from them |

## Wire

- **Launch:** `grok` (or the configured binary), argv from `grokAcpSpawnArgs` of
  `grokLaunchRuntimeMode` (`agent --always-approve stdio` in full access;
  `--permission-mode default agent stdio` when the policy has its own approval or sandbox
  setting), environment inherited plus the instance's entries plus
  `GROK_OAUTH2_REFERRER=conn`, in a new process group, working folder = the thread's cwd.
- **Requests:** `{"jsonrpc","method","params","id","traceId","spanId","sampled":true}`, ids
  from 2^30 counting up, as upstream's Effect RPC client writes them; the trace ids are random per
  request on both sides. Replies to agent requests: `{"jsonrpc","id","result"}`.
- **Handshake:** `initialize` (protocol 2, the negotiating v2+v1 shape, `clientInfo`
  `conn` `0.0.0`, Grok's `_meta.clientType: extension`), then `session/new` with `cwd` and
  `mcpServers`, then `session/set_model` when the selection names another model than the
  session's or an effort was chosen (`_meta.reasoningEffort`). Unlike upstream, a refusal fails the
  turn with Grok's own words; the switch is not sent again without the effort.
- **`/mcp` (`acpMcpContext`, `sessionMcpServers`):** the `conn` server goes as the stdio
  bridge `{name, command, args: ["acp-mcp-bridge"], env: [ELECTRON_RUN_AS_NODE=1,
  CONN_ACP_MCP_ENDPOINT, CONN_ACP_MCP_AUTHORIZATION]}`; as `{type: http, …}` only when the
  agent offers HTTP and the flavor sets `mcpOverHttp` (upstream: Grok, Kiro and fx no;
  Antigravity yes; the registry only for Copilot). `conn-server acp-mcp-bridge` relays the
  agent's stdio MCP to `/mcp` as upstream's `AcpMcpStdioBridge` does (`crates/conn-server/src/
  acp_mcp_bridge.rs`). **Deliberate divergence for Antigravity:** Conn sends agy the stdio
  bridge on every version, without `CONN_ACP_MCP_AUTHORIZATION` in the entry (`env` is only
  `ELECTRON_RUN_AS_NODE` and `CONN_ACP_MCP_ENDPOINT`), and never the HTTP entry with its
  bearer header. agy 1.5.25 persists each conversation's MCP entries, `env` included, and
  on boot resumes other threads' unfinished conversations in the same process; MCP servers
  are keyed by name process-wide, so another thread's persisted `conn` entry could win and
  its bearer would act for the wrong thread (upstream issue 43012). Instead the agent's
  process environment carries the thread's bearer as `CONN_ACP_MCP_AUTHORIZATION`, which
  `acp-mcp-call` reads and the bridge inherits. Grok's entry carries both variables.
  **One more accepted difference:**
  `command` is this server's executable, not upstream's Node binary and script
  (`selfInvocationArgs`). `ELECTRON_RUN_AS_NODE=1` lets an Electron executable run as Node,
  our binary ignores it, and the agent sees upstream's list. Upstream's `acp` entry (MCP over ACP) is not
  built; no built flavor's agent offers `acp`. The bridge is one more process per agent
  session: 3.9 MiB resident, 2.0 MiB physical footprint while idle (release, macOS arm64).
- **Attachments:** each saved path in the prompt text (`providerMessageTextWithAttachmentPaths`,
  from `AcpConfig::attachments_dir`), and native images as `{type: image, data, mimeType}`
  blocks after the text (`supportsImagePrompts`: Grok sends them even without
  `promptCapabilities.image`).
- **Instance environment:** `~` is expanded only in `CODEX_HOME`, `CLAUDE_CONFIG_DIR` and
  `GROK_HOME` (`HOME_PATH_VARIABLES`).
- **Another endpoint (Orbit's AI router), proven live 2026-12-08 with grok 1.0.106 and
  1.0.107:** the instance variables `GROK_MODELS_BASE_URL` (`http://<router>/v1`) and
  `GROK_AUTH_PROVIDER_COMMAND`, a command that prints the router key from a sensitive
  variable of the instance (`printf %s "$ROUTER_TOKEN"`, with `ROUTER_TOKEN` marked
  `"sensitive": true`). The CLI then offers its `grok.com` method with
  `_meta.external_provider`, answers `session/new` with -32000 until the client sends
  `authenticate`, and does so (upstream's `authenticateAfterRequired`, `setup_call_authenticating`).
  **Deliberate difference from upstream:** with no configured method, Conn authenticates only with a
  method marked `_meta.external_provider: true`. Upstream takes any untyped method. A signed-out
  grok with no auth provider offers a plain `grok.com`, and authenticating with it starts a
  browser sign-in that never answers. Conn instead returns that agent's
  "Authentication required" at once. A configured method (Antigravity) is used as before.
  Text generation (titles, commit messages) follows the same rule on its own `session/new`
  (`auth_after_required`). An `authenticate` failure keeps its error untouched, labelled
  `authenticate`: it is redacted like every ACP failure and classified by the flavor.
  It lists models from `GET <base>/models` with the key as the bearer, and sends inference to
  `POST <base>/chat/completions`. **`XAI_API_KEY` does not work against the router:** the CLI
  probes the key at the endpoint's root and finds it unusable unless the endpoint answers as
  xAI's API does. 1.0.52, 1.0.77, 1.0.106 and 1.0.107 all refuse every session with it.
  `grok -p` refuses API keys altogether. **The router must answer `GET /v1/models` for the
  key.** Orbit's router answered 401 there on 2026-12-08, so the live run used a local stand-in
  that served the model list and forwarded the rest to the router unchanged. Leave
  `GROK_MODELS_BASE_URL` set: without it, the CLI sends the provider's token to xAI's hosted
  model catalog. The variables are passed through unchanged
  (`a_posted_grok_instance_launches_the_cli_with_the_router_url_and_key`, `conn-server`
  `http.rs`).
- **Prompt:** upstream's instruction wrapper on the first prompt and when the mode or tools change,
  the runtime notes until a prompt carrying them succeeds; Grok's `_meta.promptId` and
  `requestId` `conn-xai-prompt-N`. A prompt settles on its reply or Grok's `prompt_complete` /
  `turn_completed`, whichever comes first, in order with the updates before it.
- **Native transcript reads** use the peer's negotiated `session/load` capability.
  The active transcript retains application message IDs. Loading a saved conversation
  collects its replayed messages and reasoning IDs before the load reply. Other sessions'
  updates are excluded. An active session keeps at most 8 MiB or 16,384 transcript
  messages in its idle cache. Larger transcripts load on demand and are released
  after the read.
- **Stop (Grok):** the turn ends as interrupted, then SIGTERM to the process group, SIGKILL
  after 1 s; the next turn starts a new agent and loads the session (`session/load`).
- **Close:** `session/close` when the agent offers it, then SIGKILL to the process group at
  once (upstream's scope finalizer for an owned detached group), after the end of input: upstream's ACP
  writer stream completes and ends stdin just before the kill, so ours ends input first
  (waiting at most 200 ms for the pipe to close).

## Server entry

`AcpProvider::refresh_status` runs upstream's `checkGrokProviderStatus` with the instance's settings
entry; `server_provider_entry` returns the last result. The server calls it once it listens,
when `providerInstances.grok` changes, every `providerHealthRefreshInterval` (5 minutes), and on
`server.refreshProviders`, and sends `providerStatuses` on config streams (de-duped, then
debounced 200 ms, as upstream's `ws.ts`). The periodic probe follows upstream's managed provider loop
(`refresh_status_on_interval`): a disabled instance is not probed, and a failed check
(`error`, not signed out) over a ready entry keeps that entry and is checked again after 30 s
(`FAILED_CHECK_RECHECK_DELAY`); the recheck publishes what it finds.

- **Enabled:** `resolveProviderInstanceEnabled`: an explicit `false` on the envelope or in the
  config wins, then the envelope, then the config, then Grok's default: off. Off: no probe,
  `status: "disabled"`, "Grok is disabled in Conn settings."; a session on it is refused.
- **Probes**, in order, each in its own process group with the server's environment, the
  instance's entries, `MISE_OFFLINE=1` and `GROK_DISABLE_AUTOUPDATER=1`, stdin an open pipe:
  `grok --version` (10 s), `grok models` (10 s; once more after "not authenticated" when no
  `XAI_API_KEY` is set), `grok inspect --json` in the server's workspace (4 s, skills), and
  `grok agent stdio` with one `initialize` as client `conn-provider-probe` without the
  elicitation capability (20 s, models and slash commands), ended with SIGKILL to its group.
  A timeout sends SIGTERM to the group and SIGKILL after 1 s. `CONN_GROK_PROBE_TIMEOUT_MS`
  only lengthens a timeout.
- **Results:** a missing executable: installed `false`, "Grok CLI (`grok`) is not installed or
  not on PATH."; any other spawn failure: "Failed to execute Grok CLI health check."; a hang:
  "… timed out while running `grok --version`."; a non-zero exit: "… failed to run."; logged
  out: `error`, "Run `grok login`."; a failed ACP probe or no models: `warning`, "Model
  options may be incomplete." upstream has no minimum Grok version: an old CLI is reported with its
  version and whatever its probes give.
- **A disabled instance** is refused at dispatch by the engine, as upstream does; the provider's own refusal of the session stays as
  a second guard.
- **Not ported, on purpose:** `readGrokAccount` (it reads Grok's credentials file and calls
  xAI's billing API; this server never reads credentials) and the version advisory (it asks a
  package registry for the latest version). The demand gate on the periodic probe (upstream probes
  on the interval only while a client's activity lease asks for provider status) is served
  by the server for every provider (`crates/conn-server/src/methods/provider.rs`).
  `XAI_API_KEY` is checked for presence only; its value is never stored or sent anywhere.

## Supported (Grok)

Streamed text and reasoning (named and unnamed segments, the 50 ms flush), session titles and
context usage, `/compact` (see "Compaction"), background shell tasks, monitors and subagents
(see "Background work and subagents"), tool calls (merge, Grok normalization, the persist rule, read / execute / edit
/ generic projections, file diffs), todo plans and proposed-plan updates, permission requests
with upstream's disposition rules and Grok's choices, Grok's `ask_user_question`, prompt failures
(RPC errors and xAI `error` / `rate_limit` completions), model switch, Stop, close, agent
exit. Unknown methods and updates are skipped and logged once per kind; agent requests we do
not serve get a -32601 reply.

## Background work and subagents (Grok: `deferFinalizeForBackgroundWork`, `enablePostSettleContinuation`)

As upstream's adapter does for Grok (`makeAcpAdapterV2` with Grok's hooks):

- **Background tools.** A tool whose output is `BackgroundTaskStarted`, or a monitor, keeps its
  row running after the prompt settles; Grok's normalizer reopens the start ACK. A completed
  turn does not terminalize background or subagent tools.
- **Deferred finalize.** When the prompt settles with background work open, the turn stays
  open. `x.ai/task_completed`, a get-output result or a kill ends a task; the tool gets its
  output and status, and the turn finalizes 3 s after the last change
  (`ACP_DEFERRED_FINALIZE_DEBOUNCE`; `AcpConfig::finalize_debounce`), with the settled status.
  Monitor events in the agent's text hydrate the tool (60 s wait, 25 s for an injected report).
- **Wake and continuation.** Grok's own `task-completed-*` turn after the settle finalizes the
  waiting turn; its frames go to a wake buffer, and the first real wake evidence asks the
  engine for one continuation (`ProviderEvent::ContinuationRequested`). The continuation turn
  (`createdBy: agent`, `creationSource: provider`) sends **no** prompt: it replays the buffer
  through the update handler and finalizes after the debounce. Frames a turn already handled
  are dropped, as upstream drops them. Stop quarantines the run: its later frames wake nothing.
- **Subagents.** A spawn tool becomes a subagent row in the parent thread (node, turn item,
  `subagent.updated`) and a child app thread (`app_thread.created`) with the prompt. Once the
  child's ACP session id is known (`Agent ID:` / `subagent_id:` in the output), the child's
  provider thread appears and its assistant text and tools show in the child thread; earlier
  child frames are held until then. Hydration (get-output) and Grok's `subagent_finished` or
  an end notice finish the subagent; a running subagent holds the turn's finalize.
- **Bounds.** Per turn: one entry per background tool or subagent, dropped with the turn.
  Per session: at most 256 running, handled and unreported task ids each (upstream: no bound), 128
  ended-task tombstones (as upstream), 4,096 wake frames (upstream: no bound; more are dropped and
  logged), 1,024 held frames per child session (upstream: no bound).

## Compaction (Grok: `supportsCompaction`)

As upstream's adapter does for a flavor with `supportsCompaction`:

- `/compact` goes to Grok as a plain prompt, without upstream's instruction wrapper and runtime notes
  (a native slash command). A message `/compact` in any case and with no attachments is sent
  as exactly `/compact`, as upstream's orchestrator does through `compactThread`.
- A `/compact` turn that completes (also `/compact <instructions>`) marks the session
  compacted; so does a `compaction_update` with status `completed` (each compaction id once;
  the last 128 ids are kept, upstream keeps all) and a completed "Compact context" tool. The next
  prompt then sends upstream's instructions and runtime notes again. A prompt that carried them
  clears the mark only when it succeeds and no newer compaction came while it ran.
- Prompt delivery is recorded only when the prompt succeeds (not `cancelled`, `refusal`,
  `error`, or a failed request), as upstream records `promptInstructionStates` in the reply callback.
- `compaction_update` and `compaction_summary_chunk` become one "Compact context" tool per
  compaction id; its turn item has the type `compaction`, the summary, and the token count
  before. A completed one clears the session's context usage.
- A `/compact` turn that completes without such a tool gets upstream's "Context compacted" item
  (`<turn>:compaction`) and clears the context usage.

The native replay tests cover two scenarios derived from the recorded `multi_turn`
transcript. In `testdata/grok-scenarios/`, `grok_compact` omits the agent's compaction
updates and `grok_compact_update` includes them.

## Not built

Grok supports native interjection, plan capture, leading skill mentions, late
subagent completions and background completion notifications. Grok and Antigravity can load a saved conversation,
generate short text and accept external app context. Grok can fork a negotiated session head. Antigravity cannot,
because each thread has its own app-data folder (see Launch below). Its `fork_thread` is `Unsupported`, so the engine
sends portable history instead.
The engine handles a fork or rollback at a fixed historical boundary with the
kept conversation. Its native ACP thread stays immutable on rollback.

Remaining differences include the following.

- MCP tool presentation in Grok subagent rows, model slug aliases, ACP v2 reasoning effort, search and fetch projections,
  structured file changes, notices and retries.
- ACP v2 responses, MCP over ACP, registry client terminal callbacks, file writes
  and authentication on `auth_required`.
- **Linux launch:** upstream puts Grok's process tree in a cgroup wrapper on Linux
  (`ownDescendantProcessGroups`); we spawn it directly. macOS matches.
- **Flavors:** Kiro, fx, the ACP registry. Antigravity's gaps are listed under "Antigravity".
- **The ACP registry's download and install: not to be built (Nick, 2026-11-14).** This
  server installs nothing: no index download, no binary, npm or uv install. Of the registry's
  11 `server.*` methods only `uninstallAcpRegistryManagedBinary` and `acceptAcpRegistryUrlAuth`
  need neither network nor install; they and the user's own `local` agents are the only
  registry parts that may come here. The other nine stay unregistered and the capability stays
  unadvertised, as a lasting, deliberate gap (see the map below). None of the registry is
  built yet.

## Map: the ACP registry's download and install (upstream, read in part 3; not built)

Read from `packages/provider-acp-registry/src/server/AcpRegistrySupport.ts` (ARS) at the pin.
This server must not download or install; the choice is Nick's.

- **Index:** `https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json` (HTTPS
  only, 30 s, at most 1 MiB and 512 agents), cached at `<upstream home>/caches/acp-registry/
  registry.json`; search reuses it for 5 minutes, prepare always fetches, a failed fetch falls
  back to the cache.
- **Install** under `<upstream home>/tools/<agentId>/<version>/`, by `distribution` (`auto` tries
  binary, then npx, then uvx):
  - binary: the archive for `{darwin,linux,windows}-{aarch64,x86_64}` (20 min, at most 1 GiB),
    SHA-256 checked only when the index gives one, no signature; paths checked, `tar` or
    `unzip` into a temp folder, `chmod 755` on `cmd`, renamed into place; run as
    `<root>/<cmd>` with the index's `args` and `env`.
  - npx: `npm install --global <pkg@exact>` with `npm_config_prefix=<root>/npm`, lifecycle
    scripts run (no `--ignore-scripts`), from the user's npm registry; npx itself never runs.
  - uvx: `uv tool install --force <pkg==exact>` with `UV_TOOL_DIR`/`UV_TOOL_BIN_DIR` under
    `<root>/python`.
- **Who installs:** `server.prepareAcpRegistryAgent`, and any agent start (`resolve`), which
  the session, provider and logout methods do.
- **Uninstall** deletes only the binary platform folders; npm and uv installs, receipts and
  the cache stay. No update step: a new index version installs beside the old one.
- **Methods:** of the 11, only `uninstallAcpRegistryManagedBinary` and
  `acceptAcpRegistryUrlAuth` need no network and no install; the other nine fetch the index,
  install, or start the agent.

## Antigravity (`antigravity.rs`, `antigravity_provider.rs`)

Upstream's Antigravity driver for the `agy` CLI found on `PATH` or set as `binaryPath`
(`AntigravityDriver.ts`, `antigravityAuthSupport.ts`, `AntigravityAcpSupport.ts`,
`AntigravityAdapterV2.ts`). The server lists the default `antigravity` instance (off) and one
more per `providerInstances` entry with that driver (`supportsMultipleInstances`).

- **Credential:** the instance's `apiKey` setting, a settings secret as in upstream (moved out of
  `settings.json` into `<state>/secrets`), passed to the agent as `GEMINI_API_KEY`
  (`gemini-api-key`) or `GOOGLE_API_KEY` (`agent-platform`). Never logged. Other variables of
  the server's environment reach the agent, so a model endpoint the host sets (Orbit:
  `GOOGLE_GEMINI_BASE_URL`) applies.
- **Launch:** `agy acp --gemini-dir <profile> --app-data-dir <slot>`, profile
  `<state>/providers/antigravity/<sha256 of the instance id>` (0700) with
  `antigravity-acp/settings.json` naming the sign-in method; the driver's own keys removed
  from the inherited environment, then `GEMINI_HOME`, `AGY_ACP_FORCE_FILE_STORAGE`,
  `BROWSER`, `PYTHONUNBUFFERED`, `ELECTRON_RUN_AS_NODE`, and `TMPDIR` = a fresh
  `run-<random>` folder per process, removed after it ends.
- **App-data slots (a deliberate divergence from upstream):** upstream gives every process
  `--app-data-dir antigravity-acp`. agy resumes every unfinished conversation in its app-data
  folder on boot, so with a shared folder each new process also resumed other threads'
  conversations, with their persisted MCP entries, and sent their live conversations a
  "server restart" notice (upstream issue 43012). Conn gives each thread its own slot,
  `threads/<sha256(thread id)[..24]>`. A throwaway (model refresh, credential check, text
  generation) gets `disposable/<uuid>`, which is removed when its process ends
  (`src/antigravity_slot.rs`). A slot links the account files (`acp_token.json`,
  `antigravity-oauth-token`, `installation_id`, `mcp_oauth_tokens.json`, `plugin_data`) to
  `antigravity-acp/`. Before each spawn and after each exit, a file that agy wrote in place of
  a link (agy 1.5.27 rewrites OAuth files with a rename) moves back to the shared folder when
  it is newer. A slot keeps its own `settings.json`. Skills and `mcp_config.json` stay under
  `--gemini-dir`. Each process holds `<slot>/.conn.lock` (`flock`) for its lifetime. Under
  the lock, `conversation_summaries.db*` and `jetbox_summaries_proto.pb` are cleared before
  boot. On the first resume of a conversation that still lives in `antigravity-acp/`, its
  `.meta`, `.db`, `.db-wal` and `.db-shm`, its `brain/<id>` and its subagents' conversations
  are copied into the slot under staging names, and the `.db` is renamed last. A resume only
  reads the legacy folder. The copy runs before the boot when agy (re)starts anyway; when it
  copies into the slot of a running agy, agy is restarted once before the resume. Live check
  (agy 1.5.25, 2026-12-09): a slot resumes its own conversation with its history after the
  summaries were cleared, and resumes or loads a conversation copied in after boot. The work
  readers (`antigravity_work.rs`) read the slot.
- **Reclaiming disk space** (`src/antigravity_sweep.rs`): a committed thread delete empties the
  thread's slot in every instance. The server's scheduled retention sweep does the rest, by the
  engine's evidence alone (`conn_engine::retention_evidence`); what the evidence does not name
  stays. It empties the slots of deleted and expired threads, and in the slots of threads that
  are kept but quiet past `CONN_RETENTION_DAYS` it removes files that old from
  `brain/<id>/.system_generated/{logs,steps,tasks}`, for conversations that neither themselves
  nor through a subagent belong to another thread. Both hold `.conn.lock` without waiting, skip
  a slot in use until the next sweep, and leave the lock file, so an emptied slot stays as a
  folder. An account file agy wrote there in place of its link stays too: only a process start or
  exit reconciles sign-in. In `antigravity-acp/`, a conversation goes with its subagents'
  conversations and brains when nothing wrote to them within the window, no process has them
  open, each is named by at most one thread, and every such thread is gone. If one quiet thread
  is the only owner, a complete copy in its slot does as well: every database row, `.meta` and
  brain file with the same content. A copy whose old rows or files have changed since is not told
  from an incomplete one, so the legacy one then waits for the expiry. The owners' slots are held
  meanwhile, and the evidence is read again. `antigravity-acp/log` keeps the logs of running
  processes and the newest 64 others within the window. Shared account files and settings are
  never changed, and links are never followed. While a brain's subagent list is behind a link or
  unreadable, no conversation in that app-data folder is pruned or removed on its own; one linked,
  unreadable or contradictory entry in a list defers only the conversations it ties together. Without a turn store (`CONN_TURN_STORE=0`) only
  deleted threads and the logs are swept.
- **Wire:** `initialize` as client `conn` with `fs.readTextFile`; unlike upstream, no version is
  refused here, so an old agent's own error reaches the user; `authenticate` with the configured
  method before `session/new`; `session/new` with `additionalDirectories: [attachments]` and the
  pull request linking text as `_meta.antigravity.systemPrompt.append` when the agent offers it
  (then the runtime notes leave it out). `_meta` does not name Conn's MCP server: `agy` loads its
  tools on demand through `call_mcp_tool`, because the whole catalog exceeds its token budget and it
  then refuses the tools it drops; the model through `session/set_config_option` on the
  `model` option and the thinking level after it (every admitted choice goes out, offered by the
  session or not, and a refusal fails the turn); Stop as `session/cancel`, waiting for the
  prompt's reply; a restarted agent gets `session/resume`. `fs/read_text_file` is served inside
  the turn's workspace and the attachments folder (`conn-provider-support` `RootedFiles`).
- **Status:** the executable resolves and the sign-in is configured. While the account is
  unknown, the check opens a throwaway session in a scratch folder (as upstream's `loadModels`);
  that session, like every session, sets `ready` and the models (upstream's `onSessionStarted`).
  Once the account is known, the check starts no agent. The version is read fresh in every check with
  `<agy> --version` (5 s), so it follows the binary Orbit puts on `PATH`; upstream runs no
  `--version` and keeps the last version it saw. `setup.canInstall` is `false`: Orbit
  installs and updates the CLI (Nick, 2026-11-20); upstream says `true` for its managed runtime.
- **Model refresh** (`server.refreshProviders` with `refreshModels`, upstream's `refreshModels`
  and `publishCatalog`): the throwaway session selects each model, then the original again,
  and drains the agent's events before it closes. Each model lists the thinking levels it reported, kept until sign-out
  as in upstream. A selection's reply is
  dropped when the agent pushed `config_option_update` while it was in flight (upstream's
  `configOptionUpdates` rule). Only the root session's updates reach the entry; metadata
  sent before `session/new` answered is kept per session and applied for the root (upstream's
  `startupMetadata`); the entry hears it after the session is published, so a retry after a
  sign-in failure keeps its commands. The 90 s limit stops the agent before the refresh
  answers, also during `initialize`. An agent that exited is cleaned up without a signal.
- **Models:** the entry lists what the agent reports and the Hub's catalog. An exact ID goes to
  the agent through its `model` option, listed or not, and its refusal reaches the user. The
  default selection keeps the session's own model.
- **Commands:** `available_commands_update` sets the machine's slash commands and, for a
  thread's session, its workspace snapshot (at most 32).
- **Sign-in required:** an error reply that asks for a sign-in (`-32000`, or the native
  CLI's "No browser is available here"), or a valid Google sign-in URL on stdout (upstream's
  prefix) or stderr (prefix or our browser helper's marker), ends the session. The entry
  turns `unauthenticated` without models, commands or workspaces, and the config streams
  hear it, before the error returns; a refresh then fails with upstream's sign-in instruction.
  Health checks start no agent until a session proves the sign-in. A `python-socks` failure
  keeps upstream's diagnostic; other error details never reach the user.
- **Goals** (`src/antigravity_goal.rs`): `agy` keeps a `/goal` armed in its conversation, across
  turns, `session/cancel` and `session/resume`, until a reply holds `<!-- GOAL_COMPLETE -->` or
  `<!-- GOAL_CANCELLED -->`. The thread shows the goal as long; `/goal clear` also removes it there.
  A goal sent before `agy` lists its commands shows once `goal` is among them. While `agy` refuses a
  `/goal` prompt as busy, or when it never got it, the thread keeps the goal it had.
  `agy`'s own stop hook knows only its own subagents, so a goal that waits for delegated Conn work
  would poll. Conn keeps one `PreInvocation` hook, `conn-goal-yield`, in the profile's
  `config/hooks.json` next to any other hooks. `agy` runs `<self> antigravity-goal-hook` before
  each model call. When the last transcript step is the goal's block and the session answers, on a
  private socket, that delegated work will wake this conversation, the hook ends the turn. The goal
  stays armed for the wake. Any failure answers `{}`, which lets `agy` continue, and is not reported,
  as the hook's environment holds the API key. The block's wording is `agy` 1.6.4's
  (`testdata/antigravity/goal_block_transcript.jsonl`).
- **Slash commands** (`src/prompt.rs`): `agy` runs a `/command` anywhere in a prompt. In text the
  sender did not type (delegated results, PR notices, handed-over history, quoted replies, chip
  labels and contents, app context, captured windows) Conn puts a zero-width space before it.
  Markdown code spans and fences stay byte for byte, although `agy` 1.6.4 also takes a `/goal`
  between white space inside them for a command.
- **One accepted difference:** `BROWSER` runs this server (`<self> antigravity-browser -- %s`,
  which reports the URL on stderr with upstream's marker) where upstream runs its Node with an inline
  script.
- **Sign-in:** only the credential check (`credential_check`, for `gemini-api-key` and
  `agent-platform` with a configured key; never Application Default Credentials): a
  throwaway session that reports upstream's steps, stops its agent and removes both temp folders on
  cancel or failure, and maps known ACP errors to upstream's fixed texts. An agent's exit and an
  explicit stop share one cleanup (`Stopper` in `session.rs`), run once, awaited by both;
  after a confirmed exit it signals nothing. A finished throwaway session's files (the
  conversation database, `.meta` and `brain/`) go once the agent has closed, only when the
  `.meta` names the session's own scratch folder.
- The driver presents `interaction_*` questions and form elicitation, delivers
  negotiated media, records per-turn usage, and checks the current prompt's
  native error step before reporting completion. It recovers child work from
  the active instance's profile and reads that instance's shared Gemini settings
  and skills. The prompt inactivity limit is 15 minutes. An unacknowledged steer has
  its own 15-minute deadline, including after deferred prompt settlement. Expiry stops
  the agent and fails the turn before releasing the steer receipt for fallback delivery.
  A Stop confirmation timeout preserves the pending steer and its deadline, so a late
  cancellation reply can still end the turn and a silent agent is still stopped. An original
  prompt reply after Stop stays with the pending steer until that steer replies or expires.
  Steers wait while a prompt reply checks native state and settles, including recovery with
  `continue`; settlement wakes them to recheck whether the turn is still active.
  agy 1.5.25 sends no prompt echo, so an early steer waits for the first execution or
  permission request of the initial prompt, however long the first token takes. It
  declines only on a busy reply, and returns when the turn ends first so the engine starts
  it as the next turn. A steer sent after the prompt settled into background work is
  accepted by its own execution or permission request, before its reply; background
  `tool_call_update` frames from earlier work do not count.
  Busy replies close admission again, including after permission admission or recovery.
  During the one-second retry backoff, steers stay queued and draining execution or
  compaction updates cannot discard the retry payload. Echo candidates survive admission
  until the turn ends or a steer is accepted, so the retry can prove admission again.
- **Dropped Conn MCP results** (upstream #41552): agy 1.5.x may complete a Conn MCP call with no
  output or a summary although `/mcp` ran it. `/mcp` keeps each thread call's compact result
  (`conn_provider::McpToolResults`, at most 64 per thread, cleared at turn end and when the
  provider session changes); `mcp_recovery.rs` takes it back by call, tool and input, refuses
  ambiguous or failed matches, and keeps an error's envelope across summary replays. agy's
  `toolSummary` is dropped from Conn calls first. Conn calls go by `conn.<tool>`, so their
  `sentMessage` and recording id are read. `html_render` keeps no result here.
- Orbit supplies sign-in for routed instances. Upstream's browser sign-in and managed
  runtime installer, the stderr harness-failure filter and a full per-workspace
  catalog scan remain outside this adapter.

## Proofs

Run `cargo test --locked --offline -p conn-provider-acp` from the server workspace.

- **Replay.** `src/replay_tests.rs` drives the session against `src/replay_agent.rs`.
  It checks outbound frames and emitted events against the stored transcripts and
  expectations, including both compaction scenarios. Gates hold a frame until the
  preceding run ends. The tests check continuation requests before starting the next turn.
- **Provider status.** Native tests cover CLI discovery, credentials and model selection.
- **Bounded state:** `state_stays_bounded_over_many_turns` runs 200 turns with text, a tool
  call and an approval each; no turn, request or reply is left behind.
- **Unit tests.** Frame parsing, key order, the matcher, recorded prompt text
  (`testdata/instructions.json`), policy rules, diff format and compaction marks.

## Memory

One agent process per session, as upstream. The status probe holds one entry per instance and
starts at most one CLI at a time; each probe stream keeps at most 4 MiB of output (upstream keeps
all of it). Our side per session: one mapper (per-turn maps dropped
at the turn's end), one connection (a pending map with one entry per request in flight), two
bounded channels (256) and four small tasks (stdin writer, stdout reader, stderr tail,
supervisor) plus the reader that routes frames. Agent lines are capped at 64 MiB; longer ones
are dropped and logged. The compaction ids a session remembers are capped at 128 (upstream keeps
all).

Measured on macOS arm64 with `examples/idle_memory.rs` and a stub agent on 2026-11-14,
one idle session holds about 314 KiB of live
heap on our side after one turn (`simple` +320,981 B, `multi_turn` +321,155 B; +318 KB before
the background work); 11 KiB stays after close. Where it goes: two 64 KiB line readers
(stdout, and the stderr tail; `conn-provider-support` reads lines through a 64 KiB
`BufReader`), the event channel's first block (measured: 50,656 B, 32 slots of a 1,560-byte
`ProviderEvent`), the agent's `initialize` and `session/new` replies kept as
`serde_json::Value` (about 10 KB of JSON for Grok's model list, several times that in
memory), the other channels (measured: about 7 KB together), and the tasks, the mapper and the
provider thread row. The first two are about 180 KiB; the rest is estimated, not measured
piece by piece. The agent process is not counted. **Not
measured** on a live Grok: no agent may start in this step.

## Live proofs for a later step (Grok, cheapest model, behind a flag)

A turn with streamed text; an approval in supervised mode; Stop during a tool call and the
next turn after it (process restart and `session/load`); a model switch; a prompt that fails
(an unknown model); close leaving no process; the Linux cgroup launch.
