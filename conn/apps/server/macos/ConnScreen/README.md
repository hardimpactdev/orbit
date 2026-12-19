# ConnScreen

ConnScreen is the macOS screen helper of Conn Server. It captures the Mac's main display,
encodes it as H.264 and serves it on a Unix socket. It also injects keyboard and mouse input
and reads and writes the clipboard. `conn-server` connects to the socket and relays the stream
to Conn clients on `GET /api/screen/ws`.

Status: proof of concept. It builds on macOS 27.2 with Swift 6.4. It was tested end to end
through `GET /api/screen/ws` in a VMPal clone, ad-hoc signed, with launchd activation and with
`--socket`.

## Build

macOS 15 or later, Swift 6 toolchain (Xcode 16 or later). No dependencies.

```sh
swift build -c release --package-path conn/apps/server/macos/ConnScreen
```

The package uses the Swift 5 language mode. Its state lives on serial dispatch queues, which
strict concurrency cannot check.

## Bundle

`tools/macos-app.sh --with-screen` builds the helper and places it at
`Conn Server.app/Contents/Helpers/ConnScreen.app`. The script copies `Resources/Info.plist`
into the bundle and replaces `__VERSION__` and `__BUILD__`. The helper needs its own bundle:
macOS ties Screen Recording and Accessibility grants to its bundle ID,
`com.nckrtl.conn-screen`.

## Permissions

- **Screen Recording**, to capture. Without it the helper still serves input and the clipboard.
  It sends `hello`, `config` and an `error` with code `screen_capture_denied`.
- **Accessibility** and **event posting**, to inject input.

`ConnScreen --request-permissions` asks for all three, prints their states and exits. `hello`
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

`Resources/com.nckrtl.conn-screen.plist` is a LaunchAgent template. The installer replaces
`__APP_PATH__` and `__SOCKET_PATH__`, creates the socket folder with mode 0700, and loads the
agent in the user's GUI session. The agent has no `KeepAlive`. On macOS 27, launchd starts the
helper once when it loads the agent, to set up the socket. After the helper exits, the next
connection starts it again. The helper captures only while a client is connected.

## Protocol

`conn/apps/server/crates/conn-ws/src/screen.rs` defines the protocol: the framing, the tags,
the `mods` bits and every JSON message. This helper follows it.

In short: frames are `[u32 big-endian len][u8 tag][payload]`, with `len` from 1 to 16 MiB.
Tag 0x00 is JSON, 0x01 an `avcC` record, 0x02 an IDR and 0x03 a delta frame (AVCC, 4-byte NAL
lengths). Each configuration bumps the epoch. The helper then sends `config`, `avcC` and an
IDR, in that order. Input from another epoch is dropped and releases all held input.

`mods` is stateless, but macOS keeps the modifier flags of every posted event in the
system's flag state. After a key up, a button up or a scroll, the helper releases each flag
that no held modifier key backs, with a `flagsChanged` event, as a real key-up does. So a
`Cmd+V` from Paste leaves no Command held, also after the session ends.

When the socket backs up (8 frames or 8 MiB of video), the helper drops delta frames until the
next IDR and forces one. It never drops JSON. Forced keyframes come at most every 250 ms.
