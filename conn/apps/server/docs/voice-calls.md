# Voice calls

The call contract for Conn's clients, first of all Conn for iPhone. A client talks to the agent
of a Codex thread over WebRTC. The voice runs on the thread's own Codex conversation
(`thread/realtime/*` of the official `codex app-server`), so it knows what was said, uses the
same tools and permissions, and leaves ordinary history behind.

Conn Server carries only the signaling. Audio goes between the device and the voice service.
The device gets no key.

## Before a call

| Check | Where |
| --- | --- |
| The server has voice calls | `capabilities.threadVoiceCalls` is `true` on the environment. An older server leaves it out. |
| This device may start one | The session has the scope `orchestration:operate`. |
| The thread is Codex's and idle | The server decides, see [Refusals](#refusals). |

## The call

1. Make an `RTCPeerConnection` with an audio track and the realtime events data channel, create the
   offer and gather its ICE candidates. There is no trickle ICE: the offer goes out once.
2. Open the stream `orchestration.startVoiceCall`:

   ```json
   { "threadId": "thread-1", "offerSdp": "v=0\r\n..." }
   ```

   `offerSdp` takes at most 65,536 characters. Send it unchanged, line ends included.
3. Read the stream. It has these items, in this order:

   | Item | Meaning |
   | --- | --- |
   | `{"type":"accepted","callId":"voice-call:…"}` | The thread is held for this call. Always first. |
   | `{"type":"answer","callId":"…","answerSdp":"v=0…"}` | Set it as the remote description. At most once. |
   | `{"type":"ended","callId":"…","reason":"…"}` | Always last. The call no longer holds the thread. |

4. Hang up with `orchestration.stopVoiceCall`, which works from `accepted` on:

   ```json
   { "threadId": "thread-1", "callId": "voice-call:…" }
   ```

   It answers `{"stopping": true}`, or `false` when that call already ended. Wait for `ended`, then
   close the peer connection. Cancelling the stream hangs up too, without an `ended`.

The answer normally comes within seconds. The server gives up 45 seconds after `accepted`,
whatever it still waits for. A hang-up or a lost connection frees the thread at once while the
thread still loads, and within seconds after that.

`callId` is for this stream and `stopVoiceCall` only. It appears nowhere else.

| `reason` | Meaning |
| --- | --- |
| `hung_up` | This client stopped the call. |
| `closed` | The voice service ended it. |
| `timed_out` | No answer came in time. |
| `unsupported` | This Codex version or account has no voice. |
| `provider_lost` | Codex or its session stopped, also when the thread was settled, archived or force-stopped. |
| `failed` | Anything else. Provider texts are never passed on, as they can quote the signaling. |

## Ownership

The call belongs to the connection that opened the stream. No other connection receives its items
or stops it, whatever request ids they use. It ends with its connection, also during set-up.
Nothing is replayed after a reconnect: make a new offer and start a new call. Never keep an offer
to send later.

## Refusals

A refused start fails the stream before `accepted`. The thread is unchanged.

```json
{ "_tag": "OrchestrationVoiceCallError", "threadId": "thread-1", "reason": "busy",
  "retryable": true, "message": "The agent is working. Call when it is done." }
```

| `reason` | When |
| --- | --- |
| `busy` | A turn or an active goal runs, the thread is a subagent at work, its last session is still closing, it is in a call, or a finished call [left work](#after-a-hang-up). Also when Codex leaves too many new calls unanswered. The only retryable one. |
| `unsupported` | The thread is not Codex's, or is a task review. |
| `unavailable` | The thread is archived, its provider is off, or its conversation has to be rebuilt by a text message first (after a provider switch or a fork). |
| `not_found` | No such thread. |
| `invalid_offer` | The offer is blank or, in bytes, over the limit. |
| `not_owner` | From `stopVoiceCall`: another connection owns the call. |

A session without the scope gets `EnvironmentAuthorizationError`. An offer over 65,536 characters
fails as an invalid payload, like any payload over its limit. A server without voice calls
answers with the defect `ConnServerNotSupported`.

## The thread during a call

- **Sending text is refused**, before anything is recorded. `orchestration.dispatchCommand` fails
  with this `cause`. Keep the draft. The same command, with the same `commandId`, goes through
  once the call ended:

  ```json
  { "_tag": "OrchestrationThreadBusyError", "threadId": "thread-1",
    "reason": "voice_call", "retryable": true }
  ```

  So do starting or steering with a queued message, a rollback, a merge back, an answer that is
  sent as a message, and a change of provider, permission mode or interaction mode. Approvals and
  Stop work as always.
- **Queued work stays.** Messages from agents, schedules and Conn Server wait in the queue and
  start after the call.
- **What is said** appears on `orchestration.subscribeThread` as ordinary `user_message` and
  `assistant_message` items, once per utterance. Words that start no work have `runId: null`,
  also when another run works meanwhile. Words that do get the id of their run in a later update
  of the same item.
- **Work the voice starts** is an ordinary run with its tools, approvals and results. It opens
  with a `notification` item whose `source.kind` is `voice`. A hang-up does not stop it. Stop does.
  When it fails, its error has a status and a class but not the provider's words. The same goes
  for a tool call that Codex could not make. What a tool itself answers is shown.
- **A settled thread** stays settled, and the call stays open from request to request. Settling the
  thread during a call ends the call.

The next text message continues the same Codex conversation, spoken words included. A hang-up
makes no model call.

### After a hang-up

Codex may have accepted a spoken request and not started on it when the call ends. That request
is kept. Its run appears after `ended`, once, also on a settled thread. Until then, for at most
30 seconds:

- a text message is taken and queued behind it;
- a new call, a rollback, a merge back and a change of provider or mode are refused as busy;
- Stop cancels the request.

## What the call knows

Conn Server starts the call with the thread's recent visible messages, from its user and its
assistant, after the last `/clear`: at most 128 messages and 8,192 estimated tokens, the newest
kept. Credentials are removed. Tools, reasoning, notices, attachments and messages of other
threads are left out. Codex adds its own start-up context.

## Rust clients

`conn_client::voice` (`conn/crates/conn-client/src/voice.rs`) is this contract, typed:
`Connection::start_voice_call`, `VoiceCall::next` and `VoiceCall::stop`. Dropping a `VoiceCall` hangs
up. It fails at once while offline and never sends an offer twice.
