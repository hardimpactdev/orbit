# Remote Control Helper

The Remote Control helper (executable `orbit-remote-control-helper`, bundle id `dev.hardimpact.orbit.remote-control.helper`) captures the Mac's main
display, encodes it as H.264 or HEVC and serves it on a Unix socket. It also injects keyboard and mouse input and
reads and writes the clipboard. The `remote-control` service connects to the socket and relays the stream to one
viewer on `GET /screen/ws` (see [../README.md](../README.md)).

It is a copy of `conn/apps/server/macos/ConnScreen`, Factory's helper, which Factory keeps until "Remote Control 9".
Keep fixes in step in both copies until then.

## Build

macOS 27 and a Swift 6 toolchain. No dependencies.

```sh
swift build -c release --package-path apps/remote-control/macos
swift test --package-path apps/remote-control/macos
```

The package uses the Swift 5 language mode. Its state lives on serial dispatch queues, which strict concurrency
cannot check.

## Bundle

`apps/remote-control/tools/build-app.sh` builds the helper and places it at
`Orbit Remote Control.app/Contents/Helpers/Orbit Remote Control Helper.app`. It copies `Resources/Info.plist` into the bundle
and replaces `__VERSION__` and `__BUILD__`. The helper needs its own bundle: macOS ties Screen Recording and
Accessibility grants to its bundle id, `dev.hardimpact.orbit.remote-control.helper`.

## Permissions

- **Screen Recording**, to capture. Without it the helper still serves input and the clipboard.
  It sends `hello`, `config` and an `error` with code `screen_capture_denied`.
- **Accessibility** and **event posting**, to inject input.

On a host, open **Orbit → … → Settings… → Remote Control**. Either **Allow** button opens a new instance of the helper bundle through LaunchServices with `--request-permissions`. It requests all three grants and exits. In **System Settings → Privacy & Security**, grant access to **Orbit Remote Control Helper**. Return to Orbit Settings to refresh missing permissions. The running helper reports the grants on `status.sock` and in each `hello`.

## Flags

| Flag | Effect |
| --- | --- |
| `--socket <path>` | The socket to bind when launchd did not pass one. Default `~/.conn/run/screen.sock`. |
| `--request-permissions` | Ask for the grants, print them, exit 0. |
| `--self-test` | Capture until the first IDR and its `avcC`, print their sizes, exit 0. Exit 1 on failure or after 10 s. |
| `--help` | Print the usage. |

## Socket

Under launchd the helper takes the `Listeners` socket with `launch_activate_socket`. Otherwise
it binds `--socket` itself. It creates the socket's folder with mode 0700 and refuses a folder
that is looser or that another user owns. The socket has mode 0600. A leftover socket file is
removed only when we own it and nobody answers on it.

Each connection must come from the same user (`getpeereid`). The helper serves one connection
at a time. A new connection replaces the old one, after the old one's keys and buttons are
released. Capture runs only while a connection is open.

## LaunchAgent

`Resources/dev.hardimpact.orbit.remote-control.helper.plist` is a LaunchAgent template; the bundle carries it in `Contents/Resources`.
`orbit-remote-control install` fills `__APP_PATH__`, `__SOCKET_PATH__` (`~/.conn/run/screen.sock`) and `__LOG_PATH__`
(`~/Library/Logs/remote-control-helper.log`), retires Factory's `com.nckrtl.conn-screen` job
and loads the Orbit helper with `launchctl bootstrap gui/$(id -u)`.

The agent has no `KeepAlive`. On macOS 27, launchd starts the helper once when it loads the agent, to set up the
socket. After the helper exits, the next connection starts it again. The helper captures only while a client is
connected.

## Protocol

`apps/remote-control/src/protocol.rs` (a copy of `conn/apps/server/crates/conn-ws/src/screen.rs`) defines the protocol: the framing, the tags,
the `mods` bits and every JSON message. This helper follows it.

In short: frames are `[u32 big-endian len][u8 tag][payload]`, with `len` from 1 to 16 MiB.
Tag 0x00 is JSON, 0x01 an `avcC` record, 0x02 an IDR and 0x03 a delta frame (AVCC, 4-byte NAL
lengths). Each configuration bumps the epoch. The helper then sends `config`, `avcC` and an
IDR, in that order. Every later IDR, also one forced by `request_keyframe`, follows its own
`avcC`, so a client or relay that dropped an `avcC` can decode the next IDR. Input from another
epoch is dropped and releases all held input.

Capture updates and display changes run one at a time. Only the newest `configure` that
arrives during one is applied after it, so a panel dragged through many sizes ends at the last
one, with one `config` for it. If a capture update fails, the helper reports `capture_failed`
and starts a fresh stream at the encoder's size, so frames are never resampled to the size the
old stream was stuck at.

## Display modes

`configure` picks one of two modes. Both stream at the display's full pixel size, 2x on a
Retina display, unless `max_width` and `max_height` ask for less. An encoded frame stays within
its codec's level: 9,437,184 pixels for H.264 (level 5.2), 35,651,584 for HEVC (level 6.0).

- **`fixed`** (the default, and what a client that sends no `mode` gets): the Mac's own main
  display, which the client fits into its view. A display above the codec's level is encoded
  scaled down to fit.
- **`dynamic`**, with `logical_width` and `logical_height`, the client's view in points: a
  virtual display (`VirtualDisplay.swift`, CoreGraphics' private `CGVirtualDisplay`) of that size
  at 2x, clamped to 480 to 3072 by 480 to 2560 points in even numbers (a 6K Pro Display XDR in
  landscape, a Studio Display in portrait). It is never resampled: a view whose 2x pixels are
  above `max_width` by `max_height` or the codec's level gets the largest display of its aspect
  ratio that fits both. When HEVC cannot be opened and H.264 takes over, or later bounds are
  smaller, the display shrinks to fit before its `config` and capture. A `configure` with no fit
  of at least 480 points a side is refused (`configure_refused`). The helper makes it the
  main display at (0, 0), never a mirror, and has every other display mirror it, so the whole
  desktop, windows already open included, lays itself out for the view. A new size resizes the
  same display, and the running stream follows it. Switching to `fixed`, or the last client
  leaving, removes the virtual display, and the main display gets its own mode back.

The helper changes the display off the main thread: there `applySettings` blocks for about
290 ms. It sends `config` only once the display reports its new size at 2x, and encodes no
frames while it changes. A change that does not settle at 2x (`virtual_display_failed`), a
resize of the running display included, removes the virtual display, and the main display is
streamed instead. A newer `configure` that came during the change, also one back to the size
before it, gets a fresh virtual display, verified at 2x like the first. `config` carries the `mode` in place. Pointer coordinates are normalized to the captured display.

Frames are full-range 4:2:0 (`420f`) with BT.601 coefficients in sRGB. The encoder tags the
stream the same way, so a client can hand the decoded planes to a renderer that applies the
BT.601 full-range matrix, as GPUI's `paint_surface` does, with no conversion in between.

`mods` is stateless, but macOS keeps the modifier flags of every posted event in the
system's flag state. After a key up, a button up or a scroll, the helper releases each flag
that no held modifier key backs, with a `flagsChanged` event, as a real key-up does. So a
`Cmd+V` from Paste leaves no Command held, also after the session ends.

When the socket backs up (8 frames or 8 MiB of video), the helper drops delta frames until the
next IDR and forces one. It never drops JSON. Forced keyframes come at most every 250 ms.
