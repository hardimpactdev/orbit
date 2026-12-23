# Remote Control

Remote Control serves a macOS VM's screen, keyboard, mouse and clipboard to one viewer at a time. It replaces the
screen view inside Factory, which keeps its own copy until "Remote Control 9" removes it.

```text
Commander ──► host Technician's private route ──► guest :3780 remote-control ──► ~/.conn/run/screen.sock helper
```

The stream never goes over vsock and never through Factory. The Hub approves every connection with a short-lived,
single-use signed token ([Remote Control tokens](../../docs/concepts/remote-control.mdx)). A token grants full control.

## The bundle

```text
Orbit Remote Control.app/Contents/
├── Info.plist
├── MacOS/orbit-remote-control
├── Resources/dev.hardimpact.orbit.remote-control.plist
└── Helpers/Orbit Remote Control Helper.app/Contents/
    ├── Info.plist
    ├── MacOS/orbit-remote-control-helper
    └── Resources/dev.hardimpact.orbit.remote-control.helper.plist
```

On each Mac or VM template, approve Screen Recording and Accessibility for Orbit Remote Control Helper
after installing the release. Grants for Factory’s helper do not carry over.

## Contract

Tasks "Remote Control 3", "6" and "7" rely on these values.

| What | Value |
| --- | --- |
| Guest port | TCP and UDP 3780 on every IPv4 address. The service accepts only the VM's default gateway (the host). It closes other TCP connections and ignores other datagrams. |
| Descriptor | `GET /.well-known/remote-control` → `{"instance_id": <u64>, "version": 1}`. `503 {"error": "not_configured"}` while `instance.json` is missing or invalid. |
| Stream | `GET /screen/ws` with `Authorization: Bearer <Hub token>`. It carries the screen protocol of `conn-ws::screen`, copied in `src/protocol.rs`. |
| Hub key | `~/.orbit/remote-control/hub.pub`: the Hub's 32-byte ed25519 public key as base64 (standard or URL-safe, padded or not) or 64 hex digits. Technician writes it. |
| Instance | `~/.orbit/remote-control/instance.json`: `{"instance_id": n}`. Technician writes it. |
| Screen switch | `~/.conn/screen.json`, shared with Factory: `{"enabled": true}` turns the screen view on. Off when missing. `socket_path` names another helper socket. |

The service watches all three files with FSEvents and polls nothing. A change takes effect without a restart,
including a write to a temporary file that is then renamed over the old one. When `hub.pub` or `instance.json` is
missing or invalid, every WebSocket is refused with `401`.

### VM state link

Once the viewer listener is bound and `instance.json` holds a valid ID, the macOS service connects to the host Technician on vsock CID 2, port 5780. The viewer can connect while the host link is down. Removing or invalidating the file closes the link. A new ID starts a fresh connection.

The guest sends `hello` with the Instance ID and protocol version, then `status` with the primary IPv4 address (or `null`) and `remote_control_ready`. It only repeats `status` on a change or reconnect. SCDynamicStore reports network changes. The service watches the helper socket and checks whether it accepts connections. A live viewer’s helper connection supplies that check without a second dial.

Both ends answer pings. The guest pings every 5 seconds and closes after 15 seconds without a pong. It retries after 1, 2, 5 and then 10 seconds, staying at 10 seconds until the host answers. The [wire protocol](../../crates/proto/src/vm_link.rs) carries only state.

### Admission

| Status | `error` | When |
| --- | --- | --- |
| `400` | | Not a WebSocket upgrade. |
| `401` | `missing_token` | No `Authorization: Bearer` header. |
| `401` | `not_configured` | `hub.pub` or `instance.json` is missing or invalid. |
| `401` | `malformed_token`, `bad_signature`, `unknown_version`, `unknown_scope`, `wrong_instance`, `expired` | `orbit_proto::remote_control::verify` refused the token. |
| `401` | `issued_before_start` | The token's `iat` (seconds × 1000) is at or before the service's start, in Unix milliseconds. |
| `401` | `replayed` | Its `jti` was accepted before. |
| `403` | `screen_disabled` | `screen.json` has the screen view off. |
| `502` | `helper_unavailable` | The helper's socket did not accept. |

Each `jti` is consumed atomically, once, and remembered until `exp` + 5 s, when the verifier refuses the token
anyway. A restart forgets the remembered nonces, so tokens from before the start are refused. A token minted in the
same second as the start counts as before it, and the client asks the Hub for a fresh one.

### Close codes

| Code | When |
| --- | --- |
| `4409` | A newer viewer took over. The old socket closes cleanly, so a viewer that reconnects replaces its own stale session. |
| `4401` | `hub.pub` or `instance.json` no longer hold what admitted this viewer. |
| `4403` | `screen.json` turned the screen view off. |
| `1011` | The helper went away, or another dialer took the helper over. |
| `1008` | The viewer did not read its control messages. |

## One viewer

The service serves one viewer at a time (Nick, 2026-12-21). It started from Factory's viewer session in
`conn-server/src/routes/screen.rs`, without the multi-viewer fan-out, per-client queues and the control lease. The
one viewer always controls, so `claim_control` changes nothing.

- The service dials the helper for a viewer and hangs up when the viewer leaves, so the helper captures only while
  someone watches. A second viewer takes over the same helper connection: it gets the cached `hello`, `config` and
  decoder record, and the helper is asked for a keyframe.
- Every new viewer first makes the helper release all held keys and buttons.
- When the viewer's queue fills, delta frames are dropped until the next keyframe and one is requested. Keyframe
  requests are coalesced while one is unanswered.
- A clipboard reply goes only to the viewer that asked for it. A replaced viewer's pending reply goes to no one.

## Video transport

Video starts on the authenticated WebSocket. When UDP is available, the service adds a fresh one-time offer to the viewer’s first `hello`. The client has 300 ms to bind from the gateway through the Technician’s private route. A missing offer or unsuccessful bind leaves video on the WebSocket. VM connections need a UDP relay on that route to use this option. Host Macs using Conn Server’s `/api/screen/ws` keep using the WebSocket.

Only keyframes and deltas move to UDP. The WebSocket carries the decoder record, input, clipboard, requests and receiver reports. The [shared wire format](../../contracts/screen-transport/src/lib.rs) identifies the first frame after each decoder record, so even a keyframe that arrives ahead of its record waits for it. The viewer can request missing fragments or whole frames from the last 32 frames (up to 24 MiB). After 120 ms without repair it asks for one keyframe and skips dependent deltas.

The viewer reports completed video every 125 ms while frames arrive. If the oldest unacknowledged frame reaches 500 ms, the service switches back to the WebSocket and asks the helper for a fresh keyframe. An idle screen with no outstanding frames can stay on UDP indefinitely. Each second, `screen_transport` logs the carrier, frames, packets and resends. Closing or replacing the viewer discards the binding and resend history.

## Coexisting with Factory

The helpers share `~/.conn/run/screen.sock`. The installer boots out `com.nckrtl.remote-control` and
`com.nckrtl.conn-screen` and removes both plists from `~/Library/LaunchAgents` so they stay unloaded at login.

## Build

```sh
apps/remote-control/tools/build-app.sh --adhoc --test-frame   # prints the bundle path
```

It builds the service (`cargo build --release --locked`, offline) and the helper (`swift build -c release`),
assembles the bundle in `apps/remote-control/target/bundle/`, signs it ad hoc from the inside out, and checks both
identifiers. Use `--unsigned` alone for a release bundle ready for Developer ID signing.

With `--adhoc`, `--test-frame` runs `examples/frame_check.rs`. It starts the
bundled service in a temporary home with a fake helper and a test key, and checks that a viewer holding a token
receives one frame.

For a live check in a Mac VM, run the frame check against a real helper socket:

```sh
cargo build --release --locked --manifest-path apps/remote-control/Cargo.toml --example frame_check
apps/remote-control/target/release/examples/frame_check \
  "apps/remote-control/target/bundle/Orbit Remote Control.app/Contents/MacOS/orbit-remote-control" \
  --helper-socket ~/.conn/run/screen.sock
```

## Install

Run this as the user who logs in to the VM's desktop:

```sh
"/Applications/Orbit Remote Control.app/Contents/MacOS/orbit-remote-control" install
```

It writes and loads two LaunchAgents in `gui/<uid>`, booting out older copies first:

- `dev.hardimpact.orbit.remote-control`: the service, `orbit-remote-control serve`, with `RunAtLoad` and `KeepAlive`. It logs to
  `~/Library/Logs/remote-control.log`.
- `dev.hardimpact.orbit.remote-control.helper`: the helper, socket-activated on `~/.conn/run/screen.sock` (mode 0600, in a 0700 folder),
  with no `KeepAlive`. It logs to `~/Library/Logs/remote-control-helper.log`.

It creates `~/.orbit/remote-control` with mode 0700 and leaves `screen.json` alone.

## Service flags

| Flag | Effect |
| --- | --- |
| `--listen <addr:port>` | Listen elsewhere. Default `0.0.0.0:3780`. |
| `--gateway <ip>` | Accept only this peer instead of the looked-up default gateway. |
| `--home <dir>` | Read the files under another home. Default `$HOME`. |

## Checks

```sh
CARGO_INCREMENTAL=0 CARGO_NET_OFFLINE=true cargo test --locked --manifest-path apps/remote-control/Cargo.toml
swift test --package-path apps/remote-control/macos
apps/remote-control/tools/build-app.sh --adhoc --test-frame
```

The crate is its own Cargo workspace with a committed `Cargo.lock`. It depends on `crates/proto` by path for the
token verifier and VM state link.
