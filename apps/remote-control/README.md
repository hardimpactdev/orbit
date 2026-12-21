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
Remote Control.app/Contents/
├── Info.plist                                   com.nckrtl.remote-control
├── MacOS/remote-control                         the Rust service (src/)
├── Resources/com.nckrtl.remote-control.plist    the service's LaunchAgent template
└── Helpers/Remote Control Helper.app            the capture and input helper (macos/)
    ├── Contents/MacOS/ConnScreen                bundle id com.nckrtl.conn-screen
    └── Contents/Resources/com.nckrtl.conn-screen.plist
```

The helper is a copy of `conn/apps/server/macos/ConnScreen` with the HEVC negotiation and the 60 fps stream settings.
It keeps the bundle id `com.nckrtl.conn-screen`, so macOS's Screen Recording and Accessibility grants stay keyed to
the same id. Its socket protocol (`[u32 len][tag][payload]`) is unchanged. Only its user-visible name changed.

## Contract

Tasks "Remote Control 3", "6" and "7" rely on these values.

| What | Value |
| --- | --- |
| Guest port | TCP 3780, on every IPv4 address. Only the VM's default gateway (the host) may connect. Any other peer is closed before a byte is read. |
| Descriptor | `GET /.well-known/remote-control` → `{"instance_id": <u64>, "version": 1}`. `503 {"error": "not_configured"}` while `instance.json` is missing or invalid. |
| Stream | `GET /screen/ws` with `Authorization: Bearer <Hub token>`. It carries the screen protocol of `conn-ws::screen`, copied in `src/protocol.rs`. |
| Hub key | `~/.orbit/remote-control/hub.pub`: the Hub's 32-byte ed25519 public key as base64 (standard or URL-safe, padded or not) or 64 hex digits. Technician writes it. |
| Instance | `~/.orbit/remote-control/instance.json`: `{"instance_id": n}`. Technician writes it. |
| Screen switch | `~/.conn/screen.json`, shared with Factory: `{"enabled": true}` turns the screen view on. Off when missing. `socket_path` names another helper socket. |

The service watches all three files with FSEvents and polls nothing. A change takes effect without a restart,
including a write to a temporary file that is then renamed over the old one. When `hub.pub` or `instance.json` is
missing or invalid, every WebSocket is refused with `401`.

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

## Coexisting with Factory

Both helper LaunchAgents use the label `com.nckrtl.conn-screen` and the socket `~/.conn/run/screen.sock`, so
installing Remote Control replaces the agent Factory installed. The helper still serves one connection and the newest
replaces the older one. While both Factory and Remote Control have viewers, the most recent dialer owns the helper,
and the other side's viewers get a clean close (`1011`). This window lasts until Commander switches over in
"Remote Control 7".

## Build

```sh
apps/remote-control/tools/build-app.sh --adhoc --test-frame   # prints the bundle path
```

It builds the service (`cargo build --release --locked`, offline) and the helper (`swift build -c release`),
assembles the bundle in `apps/remote-control/target/bundle/`, signs it ad hoc from the inside out, and checks both
identifiers. Release signing is "Remote Control 8". `--test-frame` then runs `examples/frame_check.rs`: it starts the
bundled service in a temporary home with a fake helper and a test key, and checks that a viewer holding a token
receives one frame.

For a live check in a Mac VM, run the frame check against a real helper socket:

```sh
cargo build --release --locked --manifest-path apps/remote-control/Cargo.toml --example frame_check
apps/remote-control/target/release/examples/frame_check \
  "apps/remote-control/target/bundle/Remote Control.app/Contents/MacOS/remote-control" \
  --helper-socket ~/.conn/run/screen.sock
```

## Install

Run this as the user who logs in to the VM's desktop:

```sh
"/Applications/Remote Control.app/Contents/MacOS/remote-control" install
```

It writes and loads two LaunchAgents in `gui/<uid>`, booting out older copies first:

- `com.nckrtl.remote-control`: the service, `remote-control serve`, with `RunAtLoad` and `KeepAlive`. It logs to
  `~/Library/Logs/remote-control.log`.
- `com.nckrtl.conn-screen`: the helper, socket-activated on `~/.conn/run/screen.sock` (mode 0600, in a 0700 folder),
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
token verifier.
