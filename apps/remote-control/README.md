# Remote Control

Remote Control serves a Mac or macOS VM’s screen, keyboard, mouse and clipboard to one viewer at a time. Hub approves each connection with a [short-lived, single-use token](../../docs/concepts/remote-control.mdx) that grants full control.

```text
Host   viewer ──► Mac WireGuard address:3780 ──► Orbit helper
VM     viewer ──► Orbit Agent’s private route ──► guest:3780 ──► VM helper
```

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

The helper needs Screen Recording, Accessibility and event posting. On an opted-in host, open **Orbit → … → Settings… → Remote Control** and click **Allow** on either row. Grant Screen Recording and Accessibility to **Orbit Remote Control Helper** in System Settings. The Accessibility checkmark requires both Accessibility and event posting. Routine checks never prompt.

## Contract

Both modes serve `GET /screen/ws` and `GET /.well-known/remote-control`. They share the viewer protocol, replay protection, close codes and UDP transport. They use separate identities and helper paths.

### Mac host

Enable `remote_control` on a managed Mac and run `node:converge`. The Orbit Agent waits for the signed app and a logged-in console user. It writes `hub.pub` and `node.json` with mode 0600 under `~/.orbit/remote-control/`, then runs `install --host` in that user’s GUI session. An update or a changed intent reloads both LaunchAgents. An order that repeats the saved intent with the same app installed changes nothing, so a live viewer stays connected. When launchd stops the helper, it releases any virtual display before it exits. Opting out and converging unloads the jobs and removes their plists and `node.json`. If the setup record is missing, cleanup waits for a console user. The Orbit Agent reports the off setting only after cleanup succeeds. The bundle stays installed.

An example `node.json` for a host on the fleet network follows.

```json
{"node":"mini","wireguard_ip":"10.44.0.9","wireguard_network":"10.44.0.0/24"}
```

- The service waits for the Orbit Agent to confirm the node identity and retries binding TCP port 3780 on that address, logging at most every 30 seconds while it waits. It then binds UDP on the same address once. If UDP fails, it logs why and serves TCP and WebSocket alone. The descriptor returns `{"version":1,"node":"mini"}`.
- Only a v2 Hub token for this node works. The TCP peer must be in the configured WireGuard network and match the signed viewer `wireguard_ip`. Only this address can use the UDP offer. VM tokens work only in a VM.
- **Allow Remote Control** writes `~/.orbit/remote-control/config.json`. First install creates it with `{"enabled":true}`. Reinstall preserves the switch. Turning it off closes the current stream with 4403 and refuses connections until you turn it back on. It leaves Hub settings unchanged. The helper uses `screen.sock` and answers permission probes on `status.sock` in the same folder. A host ignores socket overrides.
- The service connects to the root Orbit Agent at `/var/run/orbit-remote-control.sock`. The Orbit Agent checks the console UID and validates the connecting process’s audit token against the delivered Developer ID team and bundle identifier. The [local link](../../crates/proto/src/host_link.rs) carries readiness, the local switch, individual permission flags, the viewing node and revocations. Orbit Agent pushes changes to Orbit.app on its existing local subscription. A red menu bar dot indicates a live viewer. Open the flyout to see which node is watching. Only readiness goes to Hub. Video goes directly to the viewer.
- Losing the link immediately ends the viewer and blocks new admissions. The service retries every 250 ms. After a disconnect, only tokens issued after reconnection work. An unscoped `remote_control.drop_peer` ends that viewer’s TCP and UDP session and blocks its address for 70 seconds. The Orbit Agent saves the deadline before acknowledging the order, even while the app is offline. It replays the remaining time before each activation, including after a restart. An order naming an Instance affects only that VM.
- The node reports `ready` when the service is listening, the switch is on, the helper answers and all three permissions are granted. A missing grant produces `needs_permissions`. A paused host or unavailable service or helper produces `not_running`. While paused, the service still checks permissions for Settings.

### VM guest

| What | Value |
| --- | --- |
| Guest port | TCP and UDP 3780 on every IPv4 address. The service accepts only the VM's default gateway (the host). It closes other TCP connections and ignores other datagrams. |
| Descriptor | `GET /.well-known/remote-control` → `{"instance_id": <u64>, "version": 1}`. `503 {"error": "not_configured"}` while `instance.json` is missing or invalid. |
| Stream | `GET /screen/ws` with `Authorization: Bearer <Hub token>`. It carries the screen protocol of `conn-ws::screen`, copied in `src/protocol.rs`. |
| Hub key | `~/.orbit/remote-control/hub.pub`: the Hub's 32-byte ed25519 public key as base64 (standard or URL-safe, padded or not) or 64 hex digits. Orbit Agent writes it. |
| Instance | `~/.orbit/remote-control/instance.json`: `{"instance_id": n}`. Orbit Agent writes it. |
| Screen switch | `~/.orbit/remote-control/config.json`: `{"enabled": true}` turns the screen view on. Off when missing. `socket_path` names another helper socket. |

The service watches all three files with FSEvents and polls nothing. A change takes effect without a restart,
including a write to a temporary file that is then renamed over the old one. When `hub.pub` or `instance.json` is
missing or invalid, every WebSocket is refused with `401`.

### VM state link

Once the viewer listener is bound and `instance.json` holds a valid ID, the macOS service connects to the host Orbit Agent on vsock CID 2, port 5780. The viewer can connect while the host link is down. Removing or invalidating the file closes the link. A new ID starts a fresh connection.

The guest sends `hello` with the Instance ID and protocol version, then `status` with the primary IPv4 address (or `null`) and `remote_control_ready`. It only repeats `status` on a change or reconnect. SCDynamicStore reports network changes. The service watches the helper socket and checks whether it accepts connections. A live viewer’s helper connection supplies that check without a second dial.

Both ends answer pings. The guest pings every 5 seconds and closes after 15 seconds without a pong. It retries after 1, 2, 5 and then 10 seconds, staying at 10 seconds until the host answers. The [wire protocol](../../crates/proto/src/vm_link.rs) carries only state.

### Admission

| Status | `error` | When |
| --- | --- | --- |
| `400` | | Not a WebSocket upgrade. |
| `401` | `missing_token` | No `Authorization: Bearer` header. |
| `401` | `not_configured` | The key or identity is missing or invalid, or the host lacks a matching Orbit Agent link. |
| `401` | `wrong_node`, `wrong_peer`, `access_revoked` | The target or viewer address failed the host check, or access ended during admission. |
| `401` | `malformed_token`, `bad_signature`, `unknown_version`, `unknown_scope`, `wrong_instance`, `expired` | `orbit_proto::remote_control::verify` refused the token. |
| `401` | `issued_before_start` | The token's `iat` (seconds × 1000) is at or before the service's start or the host's last reconnection, in Unix milliseconds. |
| `401` | `replayed` | Its `jti` was accepted before. |
| `403` | `screen_disabled` | `config.json` has the screen view off. |
| `502` | `helper_unavailable` | The helper's socket did not accept. |

Each `jti` is consumed atomically, once, and remembered until `exp` + 5 s, when the verifier refuses the token
anyway. A restart forgets the remembered nonces, so tokens from before the start are refused. A token minted in the
same second as the start counts as before it, and the client asks the Hub for a fresh one.

### Close codes

| Code | When |
| --- | --- |
| `4409` | A newer viewer took over. The old socket closes cleanly, so a viewer that reconnects replaces its own stale session. |
| `4401` | The key or identity changed, the host link closed or the Orbit Agent revoked the viewer. |
| `4403` | `config.json` turned the screen view off. |
| `1011` | The helper went away, or another dialer took the helper over. |
| `1008` | The viewer did not read its control messages, or sent nothing for 45 seconds. |

## One viewer

The service serves one viewer at a time (Nick, 2026-12-21). It started from Conn Server's viewer session in
`conn-server/src/routes/screen.rs`, without the multi-viewer fan-out, per-client queues and the control lease. The
one viewer always controls: its `hello` carries `control_granted: true`, which installed viewers still require, and
the service accepts a legacy `claim_control` as a no-op.

- The service dials the helper for a viewer and hangs up when the viewer leaves, so the helper captures only while
  someone watches. Each viewer gets a connection of its own: when a second one takes over, the service closes the first
  viewer, hangs up its helper connection and dials again. The helper ends the old session, which releases its held keys,
  buttons, virtual display and awake display, and starts a new one with the current `hello`. The service caches nothing.
- Its first message on each connection is `release_all`. The helper starts a session only then, so a readiness check,
  which connects and hangs up, neither captures nor wakes the display.
- A viewer that sends nothing for 45 seconds is closed (`1008`) and its helper connection with it. Conn pings every 15
  seconds, also while parked. Without this a viewer that dropped off the network would keep the display awake.
- The helper sends `hello` again when the Mac locks or unlocks, and the service passes it on. Installed viewers read a
  repeated `hello` as an update. A helper that predates this sends one `hello`, with the state at the start. See
  [Display and lock state](macos/README.md#display-and-lock-state).
- When the viewer's queue fills, delta frames are dropped until the next keyframe and one is requested. Keyframe
  requests are coalesced while one is unanswered.
- A clipboard reply goes only to a viewer that asked for it. A replaced viewer's pending reply goes to no one.

## Pause

A helper whose `hello` reports `pause: true` honours two messages; one that predates them sends no `pause`, which
means false. The service passes both on only to a helper that reports it, and answers any other with a
`pause_unsupported` error.

| Message | Effect |
| --- | --- |
| `pause` | The helper stops capture and encoding but keeps the socket and the display in place, a virtual one too. It sends no video, ignores input and keyframe requests, and keeps the newest `configure` for `resume`. The service asks it for no keyframe meanwhile. |
| `resume` | The helper applies the kept `configure`, moving to another display or size if it names one, and sends a new `config`, decoder record and keyframe. A helper that is not paused ignores it. |

Nothing waits on a paused stream. The service stops waiting for reports of frames it sent before the pause, since
a lost last frame shows as a gap only once a later one arrives; it awaits them again from the resumed epoch's `config`,
so a pause never ends UDP. Conn's viewer client runs no keyframe recovery while paused, also for deltas it dropped just
before or during the pause, and starts a fresh one on `resume`.

A viewer that takes over (`4409`) from a paused one starts a session of its own like any other, and the replaced viewer
stays closed. The viewer leaving still hangs up, which removes the virtual display, paused or not. A paused VM stream keeps UDP: see [Video transport](#video-transport).

Conn parks a Remote Control session its viewer hides (another tab or thread, a closed panel) for up to five
minutes: it sends `release_all`, then `pause` to a helper that reports it, and on return `resume`, or a keyframe request
to an older helper. A parked socket that closes stays closed until the viewer reconnects.

## Raw input

The helper's `hello` reports `raw_input: true` when it replays raw keys, complete scroll events and the back and forward
buttons; the service passes it to the viewer unchanged. A helper that predates it sends none, which means false. The
service decodes and re-encodes every viewer message. [`contracts/screen-transport`](../../contracts/screen-transport/src/protocol.rs)
is the one Rust definition, used by this service and Conn's `conn-client`; the helper's `Protocol.swift` is held to
it by the shared [protocol vectors](../../contracts/screen-transport/fixtures/protocol-vectors.json), which the Rust
tests round-trip and the helper's `ProtocolParityTests` decode and encode. Add a vector for every field both sides
speak:

| Message | Fields |
| --- | --- |
| `raw_key` | `epoch`, `phase` (`down`, `up` or `flags`, a modifier change), `keycode` (macOS virtual keycode, `u16`), `mods` (the `mods` bits). |
| `pointer` scroll | Optional `fixed_dx`, `fixed_dy` (floats), `is_continuous` (bool), `scroll_phase` (0, 1, 2, 4, 8 or 128) and `momentum_phase` (0 to 3), macOS's own values. With any of them, `dx` and `dy` are whole point deltas and `fixed_dx` and `fixed_dy` the fractional fixed-point ones. Without them, a scroll means what it always did. |
| `pointer` button | `back` and `forward` as well: buttons 4 and 5 (button numbers 3 and 4). |

An unknown phase or other unreadable message gets an `invalid_message` error and the socket stays open. JSON has no NaN
or infinity, so Conn's viewer client refuses a pointer with a non-finite coordinate or delta before encoding it
(`ScreenSendError::NotFinite`) and keeps the socket open. Its queue merges only pointer moves; scroll events, with or
without movement, keep their order. How the helper replays
them is in [macos/README.md](macos/README.md#raw-input).

## Video transport

Video starts on the authenticated WebSocket. When UDP is available, the service adds a fresh one-time offer to the viewer’s first `hello`. The client has 300 ms to bind directly from the signed address on a host or through the Orbit Agent’s private route in a VM. It sends the bind datagram at 0, 30 and 80 ms until the service answers with `udp_ready` or media, so one lost datagram does not cost UDP. A missing offer or unsuccessful bind leaves video on the WebSocket. The service raises its UDP send buffer to 4 MiB and the client its receive buffer to 4 MiB, so a 10+ MP keyframe burst is not dropped by the kernel. VM connections need a UDP relay on that route to use this option.

Only keyframes and deltas move to UDP. The WebSocket carries the decoder record, input, clipboard, requests and receiver reports. The [shared wire format](../../contracts/screen-transport/src/lib.rs) identifies the first frame after each decoder record, so even a keyframe that arrives ahead of its record waits for it. The viewer can request missing fragments or whole frames from the last 32 frames (up to 24 MiB). It reassembles each frame into one buffer sized for all its fragments and charges that whole capacity, at the first fragment, against 32 frames and 24 MiB, so sparse, repeated or malformed fragments cannot hold more. It asks 8 ms after it sees a gap, a fragment or frame skipped while a later one arrived; each gap counts from when it was seen, so overlapping gaps in a reordered burst keep their own deadlines. The fragments after the newest one received may still be in flight: it asks for them only after 40 ms without a new fragment of that frame. When the frame the stream waits for goes 120 ms without a new fragment (a missing frame: 120 ms after the frames behind it arrived), the viewer asks for one keyframe and skips dependent deltas. A large keyframe that keeps arriving never times out. A turn of the client's loop reads at most 64 datagrams, and stops early once a frame is complete, so a burst never delays input or pings and no datagram is read and left unused. The 24 MiB budget counts each frame's payload buffer, its fragment bitset and its record of when each gap was seen.

While video waits for a recovery keyframe (deltas dropped, a lost frame, or Conn's decoder after VideoToolbox failed), the viewer and the service each ask again every second, up to three times after the first request, whichever entry point asked. A keyframe ends the wait. When all three go unanswered, the session closes and the viewer reconnects. A healthy or idle stream asks for nothing.

The viewer reports completed video every 125 ms while frames arrive. If the oldest unacknowledged frame reaches 500 ms, the service switches back to the WebSocket and asks the helper for a fresh keyframe. A new `config` epoch or decoder record clears the unacknowledged frames, since the viewer never reports the frames of an old one. Every fallback logs why: the service names the overdue frame or the missing bind, and Conn writes `event=udp_fallback reason=` with `udp_stop`, `socket_error` or `bind_failed` to `handover.log`. An idle screen with no outstanding frames can stay on UDP indefinitely. Since all feedback goes over the WebSocket, a still or paused screen sends no datagram either way, so the viewer sends its bind datagram again after each 25 s without one; the service ignores the repeat. It keeps a relay's flow open: the Orbit Agent's VM relay drops a flow after 60 s without traffic, which would otherwise end UDP for good on the next frame. Each second that carries video, `screen_transport` logs the carrier, frames, packets and resends; an idle second logs nothing. Closing or replacing the viewer discards the binding and resend history.

## Upgrading from earlier versions

`install` and `serve` move an earlier switch to `~/.orbit/remote-control/config.json` (mode 0600), with its state. A VM takes it from `~/.conn/screen.json`, or else from `~/.orbit/remote-control/screen.json`. A host takes it only from `~/.orbit/remote-control/screen.json`. Orbit.app does the same on a host when it reads or saves the switch. An existing `config.json` always wins and is never replaced, and `hub.pub`, `instance.json` and `node.json` stay as they are. A `socket_path` naming the old default `~/.conn/run/screen.sock` is dropped. `install` stops on an old switch it cannot read.

Run `install` after replacing the app in a VM: the LaunchAgents name the helper's socket and the logs. Then check that **Orbit Remote Control Helper** still has Screen Recording and Accessibility, on every managed Mac and in every VM template, and grant them again where macOS asks.

Host mode leaves Factory Portal, its switch, socket and LaunchAgent alone. The VM installer boots out `com.nckrtl.remote-control` and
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
  --helper-socket ~/.orbit/remote-control/screen.sock
```

## Install

Run this as the user who logs in to the VM's desktop:

```sh
"/Applications/Orbit Remote Control.app/Contents/MacOS/orbit-remote-control" install
```

It writes and loads two LaunchAgents in `gui/<uid>`, booting out older copies first:

- `dev.hardimpact.orbit.remote-control`: the service, `orbit-remote-control serve`, with `RunAtLoad` and `KeepAlive`. It logs to
  `~/Library/Logs/orbit-remote-control.log`: each line starts with the UTC time to the millisecond and `pid=`, and a
  serving process first logs `starting version=… commit=…`, the commit `build-app.sh` stamped as `OrbitSourceCommit`.
- `dev.hardimpact.orbit.remote-control.helper`: the helper, socket-activated on `~/.orbit/remote-control/screen.sock` (mode 0600, in a 0700 folder),
  with no `KeepAlive`. It logs to `~/Library/Logs/orbit-remote-control-helper.log`.

It creates `~/.orbit/remote-control` with mode 0700. It leaves an existing `config.json` alone, and in a VM creates none.

## Service flags

| Flag | Effect |
| --- | --- |
| `--host` | Pin host mode even when `node.json` is missing. A present `node.json` also selects host mode. |
| `--listen <addr:port>` | VM only. Listen elsewhere. Default `0.0.0.0:3780`. |
| `--gateway <ip>` | VM only. Accept only this peer instead of the looked-up default gateway. |
| `--home <dir>` | Read the files under another home. Default `$HOME`. |

`ORBIT_REMOTE_CONTROL_CONFIG_PATH` names another `config.json` by absolute path, for `serve` and `install`. `install` writes it into the service's LaunchAgent, and Orbit.app reads it there, so **Allow Remote Control** always changes the file the service uses. A later `install` without the variable, such as the Orbit Agent's on an update, keeps that path. To go back, run `install` with the variable naming `~/.orbit/remote-control/config.json`. On a host, a file that does not exist yet starts with the state of the switch used before. Nothing is migrated from a `screen.json` beside a file you chose. Opting out removes the LaunchAgent and the path with it.

## Checks

```sh
CARGO_INCREMENTAL=0 CARGO_NET_OFFLINE=true cargo test --locked --manifest-path apps/remote-control/Cargo.toml
swift test --package-path apps/remote-control/macos
apps/remote-control/tools/build-app.sh --adhoc --test-frame
```

The crate is its own Cargo workspace with a committed `Cargo.lock`. It depends on `crates/proto` by path for the
token verifier and VM state link.
