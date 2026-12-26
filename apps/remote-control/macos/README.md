# Remote Control Helper

The Remote Control helper (executable `orbit-remote-control-helper`, bundle id `dev.hardimpact.orbit.remote-control.helper`) captures the Mac's main
display, encodes it as H.264 or HEVC and serves it on a Unix socket. It also injects keyboard and mouse input and
reads and writes the clipboard. The `remote-control` service connects to the socket and relays the stream to one
viewer on `GET /screen/ws` (see [../README.md](../README.md)).

The Swift package and its executable are named `OrbitRemoteControlHelper`; `build-app.sh` installs the executable in the
bundle as `orbit-remote-control-helper`.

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
and replaces `__VERSION__`, `__BUILD__` and `__COMMIT__` (the checkout's HEAD, as `OrbitSourceCommit`). The helper needs
its own bundle: macOS ties Screen Recording and Accessibility grants to its bundle id,
`dev.hardimpact.orbit.remote-control.helper`.

Every log line starts with the UTC time to the millisecond and `pid=`, like the service's `orbit-remote-control.log` and
Conn's `handover.log`, and a serving helper first logs `starting version=… commit=…` from its `Info.plist`.

## Permissions

- **Screen Recording**, to capture. Without it the helper still serves input and the clipboard.
  It sends `hello`, `config` and an `error` with code `screen_capture_denied`.
- **Accessibility** and **event posting**, to inject input.

On a host, open **Orbit → … → Settings… → Remote Control**. Either **Allow** button opens a new instance of the helper bundle through LaunchServices with `--request-permissions`. It requests all three grants and exits. In **System Settings → Privacy & Security**, grant access to **Orbit Remote Control Helper**. Return to Orbit Settings to refresh missing permissions. The running helper reports the grants on `status.sock` and in each `hello`.

## Flags

| Flag | Effect |
| --- | --- |
| `--socket <path>` | The socket to bind when launchd did not pass one. Default `~/.orbit/remote-control/screen.sock`. |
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
`orbit-remote-control install` fills `__APP_PATH__`, `__SOCKET_PATH__` (`~/.orbit/remote-control/screen.sock`) and `__LOG_PATH__`
(`~/Library/Logs/orbit-remote-control-helper.log`), retires Conn Server's `com.nckrtl.conn-screen` job
and loads the Orbit helper with `launchctl bootstrap gui/$(id -u)`.

The agent has no `KeepAlive`. On macOS 27, launchd starts the helper once when it loads the agent, to set up the
socket. After the helper exits, the next connection starts it again. The helper captures only while a client is
connected.

## Protocol

[`contracts/screen-transport`](../../../contracts/screen-transport/src/lib.rs) defines the protocol in Rust: the
framing, the tags, the limits, the `mods` bits and every JSON message. `Sources/OrbitRemoteControlHelper/Protocol.swift` follows it.
[`protocol-vectors.json`](../../../contracts/screen-transport/fixtures/protocol-vectors.json) holds the messages the
viewer and this helper share. The Rust tests round-trip every vector; `Tests/OrbitRemoteControlHelperTests/ProtocolParityTests.swift`
decodes the viewer's messages, refuses the invalid ones and encodes the helper's own messages and frames to the same
JSON and bytes. CI runs both when the vectors change. Add a vector with every new message or field. The UDP carrier's
`udp_*` messages are Rust-only: the service consumes them, so the helper never sees them. `claim_control` is a legacy
no-op the helper still accepts.

In short: frames are `[u32 big-endian len][u8 tag][payload]`, with `len` from 1 to 16 MiB.
Tag 0x00 is JSON, 0x01 an `avcC` record, 0x02 an IDR and 0x03 a delta frame (AVCC, 4-byte NAL
lengths). Each configuration bumps the epoch. The helper then sends `config`, `avcC` and an
IDR, in that order. Every later IDR, also one forced by `request_keyframe`, follows its own
`avcC`, so a client or relay that dropped an `avcC` can decode the next IDR. Input from another
epoch is dropped and releases all held input.

A new connection waits up to 250 ms for the client's first `configure` before capture starts, so the
first epoch is already in the mode and codec the client asks for. Conn sends it right after
`hello`. Without one, capture starts on the main display with H.264.

Capture updates and display changes run one at a time. Only the newest `configure` that
arrives during one is applied after it, so a panel dragged through many sizes ends at the last
one, with one `config` for it. If a capture update fails, the helper reports `capture_failed`
and starts a fresh stream at the encoder's size, so frames are never resampled to the size the
old stream was stuck at.

## Display and lock state

A session starts with the connection's first message, which the service sends for every viewer. A connection that says
nothing, such as the service's readiness check, wakes and captures nothing.

The helper wakes a sleeping display when a session starts (`IOPMAssertionDeclareUserActivity`) and keeps it from idle
sleep while the viewer watches (`PreventUserIdleDisplaySleep`). It releases both on `pause`, disconnect, takeover by a new
connection, failed video and `SIGTERM`, or when it lacks Screen Recording, and takes them again on `resume`. Then the Mac's
own display timer applies. macOS drops them if the helper dies. The helper changes no saved setting and takes no assertion
against system sleep, but macOS itself does not idle-sleep while a display is kept on. With the lid open, the physical
display lights up while someone watches.

A sleeping display shows macOS's lock shield, which sets `CGSSessionScreenIsLocked` even when no password is required. The
shield clears shortly after the wake. So when the Mac looks locked, the helper holds `hello` back until it unlocks, at most
2 s; if it is still locked then, `hello` says `screen_locked: true`. Video starts after `hello`. The helper never unlocks a
Mac.

During the session it listens for `com.apple.screenIsLocked` and `com.apple.screenIsUnlocked`, reads the state again and
sends a new `hello` when it changed. A lock while paused is reported only if it outlasts the wake of `resume` by the same
2 s, since the display may just have slept. An unlock is always reported at once.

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
`Cmd+V` from Paste leaves no Command held, also after the session ends. A move's flags are
remembered the same way: the next key up, button up or scroll, a raw key whose `mods` no
longer names them, or a release of everything clears them, once.

### Pause

`hello` carries `pause: true`: this helper honours `pause` and `resume` (a helper that predates
them sends no `pause`, which means false). `pause` stops the stream, invalidates the encoder,
drops the newest frame and stops the stats line, but keeps the socket and the display in place,
the virtual one too, so resuming needs no new display. While paused, keyframe requests, capture
restarts and display changes do nothing (one already running finishes, and resume goes on from
there), input is dropped after releasing everything held, and a `configure` is only recorded.
`resume` applies it: another display or size goes through the usual display change, anything
else settles on the display in place. Either way a new epoch follows, with its `config`, decoder
record and keyframe. Disconnecting while paused releases the virtual display as always.

### Raw input

`hello` carries `raw_input: true`: this helper also replays the messages below like local
hardware input. A helper that predates them sends no `raw_input`, which means false, and a
viewer then sends only `key`, `text` and scroll events without the new fields.

- **`raw_key {epoch, phase, keycode, mods}`**: a physical key as a macOS virtual keycode
  (`kVK_*`, a `u16`). `phase` is `down`, `up` or `flags`, a modifier change: the helper presses
  that modifier key unless it holds it, then it releases it. It needs control, like `key`.
  Raw keys go through an `.hidSystemState` event source, posted at `.cghidEventTap`, so system
  shortcuts such as Cmd+Space and Cmd+Tab see their modifiers. `key` and `text` keep the
  session's private source.
  - A modifier key posts a real `flagsChanged` with the whole new set, left and right
    (`NX_DEVICE*KEYMASK`) included. With left and right Shift held, releasing one keeps Shift
    down. Modifier keys do not repeat; a second `down` of any other held key is an autorepeat.
  - Caps Lock is a toggle, never held: a press posts the lock state the `CAPS_LOCK` bit of
    `mods` gives, its release posts nothing. Every raw key carries that bit, too.
  - `mods` is the viewer's full set at each raw key. A modifier it names that no held key
    backs, such as one held before the view had focus or across a release of everything, is
    learned: it rides on that key and on every later event, clicks, scrolls, `key` and `text`
    included, which never release it. When a raw key's `mods` stops naming a modifier, the
    helper releases it on every raw-held side and what it learned, with a `flagsChanged`
    through the HID source, and one a click, scroll or `key` latched through the private
    source, so letting go of Option during a drag ends Option at once. So switching Shift hands after a press it never saw (right down,
    left up, right up) ends with no Shift held. The key's own modifier follows its press or
    release, and the Fn bit is ignored on keys that carry Fn by themselves.
  - A key keeps the flags macOS puts on it by itself: Fn on the arrow, function and navigation
    keys, the numeric-pad flag on the arrows and the keypad. That built-in Fn is never tracked
    or released as a held Fn key.
  - `flags` on a key that is not a modifier is refused with `invalid_key`.
- **Complete scroll events**: a `pointer` scroll with any of `fixed_dx`, `fixed_dy` (floats),
  `is_continuous` (bool), `scroll_phase` or `momentum_phase` is replayed field by field. `dx`
  and `dy` are then macOS's whole point deltas (`kCGScrollWheelEventPointDeltaAxis2`/`1`),
  `fixed_dx` and `fixed_dy` its fractional fixed-point deltas, set through the double-value
  field, and `precise` is ignored. A slow movement may have zero point deltas and a fractional
  fixed delta. `scroll_phase` takes macOS's values 0 (none), 1 (began), 2 (changed), 4 (ended),
  8 (cancelled) and 128 (may begin); `momentum_phase` 0 (none), 1 (begin), 2 (continue) and
  3 (end). An event with no movement but a phase still goes out: it starts or ends a gesture.
  A scroll without these fields keeps its old meaning. Non-finite deltas are refused with
  `invalid_pointer`, unknown phases with `bad_message`; the connection stays open.
- **`button: back` and `forward`**: buttons 4 and 5, posted as `otherMouseDown`/`Up` (and
  `otherMouseDragged`) with button numbers 3 and 4.

The session keeps one record of held keys for both sources and releases each key through the
source that pressed it. Every event carries the modifiers raw keys hold, so a click, a scroll,
`key` or `text` never releases one. A `key` up for a key a raw key holds changes nothing: the
raw hold stays until its raw release or a release of everything. `release_all`, a stale epoch, a display change and a
disconnect release raw keys, modifiers and all five buttons once, non-modifier keys first, and
end a scroll gesture (`ended`, or `cancelled` after `may begin`) or momentum (`end`) still open.

The helper never logs keycodes, typed text or clipboard content.

When VideoToolbox invalidates the encoder or encoding keeps failing, video on a virtual display
moves to the main display with a fresh encoder. On the main display the encoder is rebuilt in
place once, with a new epoch. If it fails again before it produces a frame, or no encoder can be
created, the helper closes the connection so the viewer reconnects instead of watching a frozen
picture. It does the same when there is no display to capture and no stream is running. A stream that stops, or cannot start, starts again after 2 s, up to three times; then the
connection closes as well, on the main display and on a virtual one alike. Served connections use 1 MiB socket buffers each
way, and launchd's `SIGTERM` removes any virtual display before the helper exits.

When the socket backs up (8 frames or 8 MiB of video), the helper drops delta frames until the
next IDR and forces one. It never drops JSON. Forced keyframes come at most every 250 ms.
