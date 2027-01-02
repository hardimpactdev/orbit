# conn-client

WebSocket and HTTP RPC transport talking to `conn-server` (`apps/server`).

- **Uses:** `conn-ws` (Effect RPC framing, `Ack`, `Ping`/`Pong`, `frame_parts`) and `conn-contract` (typed `rpc::*` schemas, `ORCHESTRATION_PROTOCOL_VERSION`).
- **Must not depend on:** `gpui` or `gpui-kit`.
- **References:** `apps/server/crates/conn-ws/src/lib.rs`, `.refs/threadbear/desktop/client/src/runner.rs`.

## Voice calls

`Connection::start_voice_call` carries the SDP of one WebRTC call on a Codex thread and returns a `VoiceCall`: `next` gives the answer and the end, `stop` hangs up, and dropping it hangs up too. The [call contract](../../apps/server/docs/voice-calls.md) defines the wire.

## Screen sessions

For both VMs and host Macs, the client verifies the Remote Control descriptor and uses the same address for the authenticated WebSocket and optional UDP video. The [transport contract](../../../contracts/screen-transport/src/lib.rs) defines negotiation, packet layout and feedback. Both carriers deliver ordered `ScreenClientEvent` values through the same bounded queue.
