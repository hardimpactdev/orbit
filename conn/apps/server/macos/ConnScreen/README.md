# Factory Portal

Factory Portal (built from the `ConnScreen` Swift package) is the macOS screen helper of Factory. It
captures the Mac's main display, encodes it as H.264 and serves it on a Unix socket. It also
injects keyboard and mouse input and reads and writes the clipboard. `conn-server` connects to
the socket and relays the stream to Commander on `GET /api/screen/ws`.

Status: proof of concept. It builds on macOS 27.2 with Swift 6.4. It was tested end to end
through `GET /api/screen/ws` in a VMPal clone, ad-hoc signed, with launchd activation and with
`--socket`, in both display modes.

## Build

macOS 15 or later, Swift 6 toolchain (Xcode 16 or later). No dependencies.

```sh
swift build -c release --package-path conn/apps/server/macos/ConnScreen
```

The package uses the Swift 5 language mode. Its state lives on serial dispatch queues, which
strict concurrency cannot check.

## Bundle

`tools/macos-app.sh --with-screen` builds the helper and places it at
`Conn Server.app/Contents/Helpers/Factory Portal.app`. The script copies `Resources/Info.plist`
into the bundle and replaces `__VERSION__` and `__BUILD__`. The helper needs its own bundle:
macOS ties Screen Recording and Accessibility grants to its bundle ID,
`com.nckrtl.conn-screen`.

## Permissions

- **Screen Recording**, to capture. Without it the helper still serves input and the clipboard.
  It sends `hello`, `config` and an `error` with code `screen_capture_denied`.
- **Accessibility** and **event posting**, to inject input.

`"Factory Portal.app/Contents/MacOS/ConnScreen" --request-permissions` asks for all three, prints their states and exits. `hello`
reports them on every connection.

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

`Resources/com.nckrtl.conn-screen.plist` is a LaunchAgent template; the bundle carries it in
`Contents/Resources`. To install it on a guest image (a Mac VM template), run this as the user
who logs in to the VM's desktop:

```sh
conn-server screen install-agent                                       # Factory Portal.app inside Conn Server.app
conn-server screen install-agent "/opt/conn-screen/Factory Portal.app" # or a helper elsewhere
conn-server screen enable                                              # turn the screen view on
```

`install-agent` does this, and nothing else:

1. Creates the socket's folder, `~/.conn/run` (or the folder of `socketPath` in
   `~/.conn/screen.json`), with mode 0700.
2. Fills the template's `__APP_PATH__` (the installed `Factory Portal.app`), `__SOCKET_PATH__`
   (`~/.conn/run/screen.sock`) and `__LOG_PATH__` (`~/Library/Logs/factory-portal.log`).
3. Boots out any older `com.nckrtl.conn-screen` job and removes any leftover LaunchAgent plist
   that still points at `ConnScreen.app`.
4. Writes `~/Library/LaunchAgents/com.nckrtl.conn-screen.plist` and loads it with
   `launchctl bootstrap gui/$(id -u)`.

It does not touch `screen.json`, so the screen view stays off until `conn-server screen
enable`. A host Mac that never runs these commands has no agent and no screen view. Release
signing does not change: the release signer still admits no nested bundle, so a helper for a
guest image comes from a signed local build (`tools/macos-app.sh --with-screen`).

The agent has no `KeepAlive`. On macOS 27, launchd starts the
helper once when it loads the agent, to set up the socket. After the helper exits, the next
connection starts it again. The helper captures only while a client is connected.

## Protocol

`conn/apps/server/crates/conn-ws/src/screen.rs` defines the protocol: the framing, the tags,
the `mods` bits and every JSON message. This helper follows it.

In short: frames are `[u32 big-endian len][u8 tag][payload]`, with `len` from 1 to 16 MiB.
Tag 0x00 is JSON, 0x01 an `avcC` record, 0x02 an IDR and 0x03 a delta frame (AVCC, 4-byte NAL
lengths). Each configuration bumps the epoch. The helper then sends `config`, `avcC` and an
IDR, in that order. Every later IDR, also one forced by `request_keyframe`, follows its own
`avcC`, so a client or relay that dropped an `avcC` can decode the next IDR. Input from another
epoch is dropped and releases all held input.

Capture updates and display changes run one at a time. Only the newest `configure` that
arrives during one is applied after it, so a panel dragged through many sizes ends at the last
one, with one `config` for it. If a capture update fails, the encoder switches to the size the
stream still has.

## Display modes

`configure` picks one of two modes. Both stream at the display's full pixel size, 2x on a
Retina display, unless `max_width` and `max_height` ask for less.

- **`fixed`** (the default, and what a client that sends no `mode` gets): the Mac's own main
  display, which the client fits into its view.
- **`dynamic`**, with `logical_width` and `logical_height`, the client's view in points: a
  virtual display (`VirtualDisplay.swift`, CoreGraphics' private `CGVirtualDisplay`) of that size
  at 2x, clamped to 480 to 1920 by 480 to 1500 points in even numbers. The helper makes it the
  main display at (0, 0), never a mirror, and has every other display mirror it, so the whole
  desktop, windows already open included, lays itself out for the view. A new size resizes the
  same display, and the running stream follows it. Switching to `fixed`, or the last client
  leaving, removes the virtual display, and the main display gets its own mode back.

The helper changes the display off the main thread: there `applySettings` blocks for about
290 ms. It sends `config` only once the display reports its new size at 2x. `config` carries
the `mode` in place. Pointer coordinates are normalized to the captured display.

Frames are full-range 4:2:0 (`420f`) with BT.601 coefficients in sRGB. The encoder tags the
stream the same way, so a client can hand the decoded planes to a renderer that applies the
BT.601 full-range matrix, as GPUI's `paint_surface` does, with no conversion in between.

`mods` is stateless, but macOS keeps the modifier flags of every posted event in the
system's flag state. After a key up, a button up or a scroll, the helper releases each flag
that no held modifier key backs, with a `flagsChanged` event, as a real key-up does. So a
`Cmd+V` from Paste leaves no Command held, also after the session ends.

When the socket backs up (8 frames or 8 MiB of video), the helper drops delta frames until the
next IDR and forces one. It never drops JSON. Forced keyframes come at most every 250 ms.
