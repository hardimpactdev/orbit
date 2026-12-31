# Voice calls

A client can hold one live voice call on an existing Codex thread. The client owns the WebRTC
media: microphone, speaker and peer connection. Conn Server passes the SDP offer to the thread's
own Codex session and the answer back, and holds the call until it ends. No key, audio or ICE
credential stays on the server or the phone.

**Voice calls are off in production.** `Deps::voice_calls` (`crates/conn-server/src/methods/mod.rs`)
is the one switch and defaults to off, so both methods answer "not supported". ORB-1004 turns it
on, once Conn tracks the turns a spoken request starts.

## Start

`orchestration.startVoiceCall`, a stream. Scope: `orchestration:operate`.

```json
{"callId": "call-1", "threadId": "thread:…", "sdp": "v=0\r\n…"}
```

| Field | Rule |
| --- | --- |
| `callId` | 1 to 128 characters. The client's name for the call. Use a new one for each call on a connection. Two connections may use the same one. |
| `threadId` | An idle Codex thread that has had at least one message. |
| `sdp` | The complete offer from its `v=0` line on, with its ICE candidates and CRLF line endings, at most 65,536 characters. Configure audio and the realtime events data channel before you create it. There is no trickle ICE. |

The stream carries at most two items, then ends:

```json
{"kind": "answer", "callId": "call-1", "sdp": "v=0\r\n…"}
{"kind": "ended", "callId": "call-1", "reason": "stopped"}
```

Set `answer.sdp` as the remote description. Close the peer connection on `ended`, whatever the
reason. A call that is stopped while it starts ends without an answer.

| `reason` | Meaning |
| --- | --- |
| `stopped` | This client stopped it. |
| `closed` | Codex ended it. |
| `failed` | Codex reported an error on it. |
| `lost` | The thread's Codex session went away: the process stopped, or the thread was archived, deleted or switched. |

After `ended` the thread takes a new call or message at once. When Codex is still completing the call
([What is said](#what-is-said)), the message queues and the call waits.

## Context

The call knows what the thread's conversation said before it. Conn sends the newest visible messages
as the call's `initialItems`, oldest first, as `{role, text}` only:

- What the person wrote and what Codex answered in this thread since its last fresh start, with
  what was said in earlier calls. The rest stays out: tools, reasoning, attachments and their
  context, instructions that agents or the server sent, and other threads.
- At most 128 items and 8,192 estimated tokens in total (Codex counts four bytes a token, rounded
  up for each item). The last message of each side is always there, cut if it must be.
- Secrets that Conn recognizes are replaced first, by the rules for provider failures
  (`conn_provider_support::redact`) and by the session's own credentials (`EventRedactor`).

These items are part of the start only. Conn stores none of them again, so a second try adds nothing
to the thread.

## What is said

Each finished segment of speech becomes an ordinary user or assistant message of the thread, with its
turn item and without a run (`runId: null`). Secrets are replaced as above. It arrives on the thread's
usual subscription, and is stored under the thread, the realtime session and the item, so a repeat
changes nothing while the same words said twice stay twice.

Codex completes the last segments only after the stop. They are stored before the call's stream
reports `ended`, before the next turn starts, and before the server stops.

When Codex takes longer than five seconds to close a call, `ended` comes first and the thread waits
for the rest:

- A message, or an answer sent as one, queues. It starts once Codex has closed the call, so it stands
  after the last segments and Codex knows them. After 15 more seconds it starts without them.
- A new call waits, so it starts from the last segments too. After 30 seconds it is refused as
  `timed-out`.
- Sending a queued message now, resuming the queue and a rollback are refused as during the call.
- A server that stops, or a thread whose session closes, waits for the same 15 seconds.

Segments that come later still are stored when they come.

Codex keeps the same words in its own conversation (`sessionInputSaved`, reason `sessionEnd`), so the
next text turn knows them. Conn sends nothing for that, the hang-up starts no turn, and Codex's
wrapped copy is not shown or stored. A switch to another provider hands the messages over with the run they followed.

Only direct speech is covered. A spoken request that starts a turn is ORB-1004.

## Stop

`orchestration.stopVoiceCall` `{"callId", "threadId"}`, on the connection that started the call.
Scope: `orchestration:operate`. It answers `null` once the stop is under way; the stream then
reports `ended`. It works while the call starts, and repeats or a stop for a call that has ended
change nothing.

Send the stop only on the call's own connection. When that connection is gone, the call is over:
do not keep the stop for the next one.

The call also stops when the client interrupts the stream or its connection closes. A call that
stops before its offer went to Codex is never sent there, and the thread takes messages again at
once, also while Conn still loads it. Nothing is
resumed or sent again after a reconnect. To go on, start a new call with a new offer.

## Refusals

A start that fails ends the stream with this error in place of an item:

```json
{"_tag": "OrchestrationVoiceCallError", "threadId": "thread:…", "reason": "busy",
 "message": "This thread is working or in another call. Try again when it is idle.", "retryable": true}
```

| `reason` | `retryable` | When |
| --- | --- | --- |
| `unsupported` | no | The thread is not on Codex, has no conversation yet, or the installed Codex has no voice calls. |
| `thread-not-found` | no | The thread does not exist or is archived. |
| `busy` | yes | A turn, an active goal or another call runs on the thread. It is left alone. |
| `not-owner` | no | Only for a stop: another connection owns the call. |
| `timed-out` | yes | Codex sent no answer within 30 seconds, or has not confirmed the end of the thread's last call. |
| `failed` | yes | Codex or its session refused the call. |

`message` is safe to show. Treat an unknown `reason` as `failed`.

Two more answers are possible:

- `EnvironmentAuthorizationError`: the session lacks the scope.
- A defect named `ConnServerNotSupported`: an older server, or one with voice calls off. Hide or
  disable the call button. A payload over a limit is a defect too.

## Messages during a call

While the call runs, `orchestration.dispatchCommand` refuses what a person sends on that thread: a
new message, a queued message sent now, `queue.resume`, an answer to an asynchronous question
(`runtime-request.respond` on a request whose `responseCapability.type` is `message`) and a
rollback. The error is the usual
`OrchestrationV2DispatchCommandError` with this `cause`:

```json
{"_tag": "OrchestrationThreadInVoiceCallError", "threadId": "thread:…", "retryable": true}
```

Keep the draft or the answer; the question stays open. The refusal is not recorded, so the same `commandId` goes through after the call.
Messages that were queued before stay queued as they were. What agents, schedules and wakes send
queues behind the call.

## Privacy

SDP holds ICE credentials. It goes to the owner's connection and to Codex, and into no log, error,
stored event or other subscription. Codex's own error text is dropped, as it may quote either.
Clients must not log SDP: `conn-client` and the contract types leave it out of `Debug`.

## From Rust and Swift

`conn-client` has `Connection::start_voice_call(thread_id, sdp) -> VoiceCall` with `next` and
`stop`. Without a connection, also while one is being set up, a call fails at once as
`Disconnected` and is not kept for later. `stop` returns at once when the call or its connection is
gone. Dropping the `VoiceCall`
hangs up. `conn-ffi` does not expose it yet.
