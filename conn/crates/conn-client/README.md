# conn-client

WebSocket and HTTP RPC transport talking to `conn-server` (`apps/server`).

- **Uses:** `conn-ws` (Effect RPC framing, `Ack`, `Ping`/`Pong`, `frame_parts`) and `conn-contract` (typed `rpc::*` schemas, `ORCHESTRATION_PROTOCOL_VERSION`).
- **Must not depend on:** `gpui` or `gpui-kit`.
- **References:** `apps/server/crates/conn-ws/src/lib.rs`, `apps/server/crates/conn-server/tools/effect-client.mjs`, `.refs/threadbear/desktop/client/src/runner.rs`.

## Screen sessions

The Instance client verifies the Remote Control descriptor and uses the same address for the authenticated WebSocket and optional UDP video. The [transport contract](../../../contracts/screen-transport/src/lib.rs) defines negotiation, packet layout and feedback. Both carriers deliver ordered `ScreenClientEvent` values through the same bounded queue. The host screen client uses Conn Server’s WebSocket alone.
