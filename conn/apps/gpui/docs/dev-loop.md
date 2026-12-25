# Fast iteration

Run these app-development commands in `conn/apps/gpui/` inside the [disposable Apple guest](../../../AGENTS.md#build-and-verification). GPUI has no hot reload by default; these are the fast paths, quickest first.

1. **Theme colors, live:** `CONN_GPUI_THEME_FILE=/path/theme.json scripts/run-app.sh`, or set it
   in the environment of a running `dev-watch.sh`. Edit and save the JSON (Conn's custom theme
   format, e.g. a copy of `crates/conn-theme/themes/dark-mono.json`): the app re-derives every
   token, shell tint and divider within ~0.3 s, no rebuild. Use it to tune contrast.
2. **Code, rebuild + relaunch with state:** `scripts/dev-watch.sh`. On every save under `crates/` it rebuilds
   incrementally (a few seconds), relaunches the bundled app and restores the selected thread,
   theme and right panel tab through the automation hook. A failed build leaves the app running.
3. **Rust hot patching:** `scripts/dev-hot.sh` runs the app under `dx serve --hot-patch`
   (`gpui-pre`'s `hot-reload` feature, Dioxus `subsecond`, debug builds only). Edits to render
   bodies and handlers in `crates/conn-app` patch into the running app in a few seconds. Changes
   to types, struct layouts or other crates still need a rebuild.

## Daily driver

`scripts/dev-daily.sh` builds `conn-app` with the `dev-daily` Cargo profile and installs it as a
real, signed `/Applications/Conn Dev.app`, beside the release `Conn.app` that Orbit installs. Use it for everyday work, and `dev-hot.sh` only while you
hot-patch UI.

- `dev-hot.sh` starts the app through `target/dx/.../Conn.app`, a symlink to
  `/Applications/Conn Dev.app`. macOS then logs `sandbox_extension_issue_file_to_process` failures and
  Chromium's signature check fails with -67030 (`errSecCSInfoPlistFailed`). `dev-daily.sh` installs
  a real folder and runs the binary from its real path. `dev-daily.sh` refuses a destination that is itself a symlink.
- At the `dev` profile's opt-level 0, `conn-app` has a `__eh_frame` of about 34 MiB. Apple's arm64
  unwinder addresses that section with 24 bits, so frames past 16 MiB cannot unwind and
  `catch_unwind` fails. `dev-daily` uses opt-level 1, which gave 13.6 MiB on 2026-12-03. The
  script prints the size and stops if it reaches 16 MiB.
- `dev-daily` turns debug assertions off, so a `debug_assert!` in `gpui-pre` cannot abort the
  daily app. `dev`, tests and CI keep them on.

```sh
scripts/dev-daily.sh          # build, stage, sign, install; prints the bundle path
scripts/dev-daily.sh --run    # the same, then runs the app in the foreground
CONN_APP_DEST=/tmp/ConnDailyTest.app scripts/dev-daily.sh   # try it without touching the installed app
```

The bundle holds `conn` (the `conn-app` crate's binary), `conn-browser-panel` and `conn-database-helper`, so the browser and
Database panels work when the app starts from the Dock, and it declares the `orbit-dev://` and
`conn-dev://` URL schemes. An ordinary install claims no scheme, so it never takes the production
`orbit://` or `conn://` from the installed `Conn.app`. Set
`CONN_URL_SCHEMES="orbit conn orbit-dev conn-dev"` to declare other schemes as well; the install
then makes the app their default handler, so `orbit://` and `conn://` links no longer open an
older app such as Conn Legacy (`CONN_CLAIM_URL_SCHEMES=0` only declares them). The two helpers are members of the Conn shared workspace only, so they build there with the
`dev-daily` profile in the `conn/Cargo.toml`. The script replaces what is at the destination only when its `Info.plist` states the
bundle id `dev.hardimpact.conn.dev`. A relative `CARGO_TARGET_DIR` is read against `apps/gpui`.

The bundle is built, signed and verified beside the destination and exchanged with it in one
atomic rename, so a failed run leaves the installed app as it was. An app that is running keeps
its old binary but loses its old bundle folder; restart it. `scripts/test-dev-daily.sh` checks
the script in a scratch tree.

`dev-hot.sh` and `dev-daily.sh` both own `/Applications/Conn Dev.app`, so run one at a time.
Both used to install at `/Applications/Conn.app`. Orbit refuses to install the release app over such
a leftover development bundle: quit it and move it away once. Unlike the current apps it does not
check for others (below), so do not open it beside `Conn Dev.app`.

`Conn.app` and `Conn Dev.app` keep drafts and session in the same files, so only one of them runs at
a time. Opening one while the other runs, `dev-hot.sh` included, brings the running app to the front,
passes on the `conn://` or `orbit://` link it was opened with, and ends. `dev-daily.sh --run` waits
instead and opens the app once the other one has quit. To run two side by side, give one its own
files with `CONN_GPUI_CONFIG_DIR`, as the automation launchers (`run-app.sh`, `vm-run.sh`,
`vm-parity.sh`, `dev-hot.sh --sandbox`) do. They also set `CONN_GPUI_CEF_DIR` and
`CONN_GPUI_CONTROL_STATE_DIR`: two development builds on one browser profile replace each other's
browser host, which closes its pages, and the last one started takes over a shared control socket. A
release `Conn.app` still never runs beside a release
`Commander.app`, whose browser profile and panel service it needs.
`dev-hot.sh` builds into the installed bundle through its link and replaces the daily build in
place. Run `dev-daily.sh` again afterwards to put the daily build back.

### Switching the supervisor

The launchd supervisor (`~/.cache/conn-gpui/dev-hot-supervise.sh`) starts `scripts/dev-hot.sh` in a
loop. To make the daily build the default, change the line that starts it:

```sh
scripts/dev-daily.sh --run </dev/null >> "$LOG" 2>&1 &
```

`--run` ends in `exec`, so the supervisor's child PID is the app. The rest of the loop works
unchanged: when the app exits the loop builds and starts it again, and touching
`.t3/dev-hot.rebuild` stops the app and rebuilds. The two checks for `dx` log lines no longer
match and can stay. To hot-patch for a while, stop the supervisor and run `scripts/dev-hot.sh`;
start the supervisor again when you are done.

## Unsigned release assembly (`macos.app_sign`)

`--install` replaces only a bundle with the same id. Default `scripts/bundle-app.sh [debug|release] [--install]` keeps its local dev-signing behavior
(signs with `--timestamp=none` and no hardened runtime so on-demand CEF works locally). Vault's
Connected Apps XPC service answers such a development-signed bundle only from a Debug Vault build,
and a production Vault requires Hardened Runtime with Developer ID, so a dev bundle shows Vault as
unavailable there. Conn decides which Vault it trusts from its own signature, not from the Cargo
profile: every bundle without Hardened Runtime (`debug`, `release`, `dev-daily`, `dx`) also trusts
a development-signed Debug Vault, and only the notarized `dev.hardimpact.conn` release pins production
Vault alone. Commander never falls back to another transport. Because Orbit's `macos.app_sign` signing contract rejects any input containing
`Contents/_CodeSignature`, use the explicit unsigned release mode to assemble a release input for
remote signing:

```sh
scripts/bundle-app.sh --unsigned-release \
  --version <semver> --commit <40-hex-sha> \
  [--out <dir>] [--zip <archive.zip>]
# equivalent:
scripts/bundle-app.sh release --unsigned \
  --version <semver> --commit <40-hex-sha> \
  [--out <dir>] [--zip <archive.zip>]
```

- Requires the `release` profile (`conn-app` built first), an approved semantic version
  (`--version`), and an exact 40-character lowercase hex Git SHA (`--commit`); refuses `--install`,
  `CONN_INSTALL_APPLICATIONS=1`, and any non-release `CONN_BUNDLE_ID`.
- Writes `CFBundleIdentifier=dev.hardimpact.conn`, `CFBundleName=Conn`, `CFBundleDisplayName=Conn`,
  `CFBundleExecutable=conn`, `CFBundleShortVersionString=<version>`,
  `OrbitSourceCommit=<commit>`, and URL schemes `orbit` and `conn` in canonical XML1 `Contents/Info.plist`.
- Builds and requires both approved helpers (`conn-browser-panel`, `conn-database-helper`) with
  `--locked --release`. It ships no web panels: Orbit hosts them.
- Stages in a fresh temporary directory, never invokes `codesign` or `security`, omits
  `Contents/_CodeSignature`, rejects symlinks / AppleDouble files / disallowed nested bundles or
  shared libraries, normalizes Unix modes (`0755` directories and the three approved executables,
  `0644` all other files), and packages `--zip` via
  `ditto -c -k --keepParent --norsrc --noextattr --noacl`.
- Offline fixture verification on Linux and macOS: `scripts/test-bundle-app.sh`.

> **Release blocker (CEF + hardened runtime):** `conn-app` currently downloads upstream CEF from
> Spotify's CDN into `~/Library/Application Support/conn-gpui/cef/` and loads it via `dlopen`
> (`crates/conn-web/src/mac/host.rs`, `loader_support.rs`), then creates ad-hoc-signed
> `Conn Helper*.app` bundles at runtime (`archive.rs`). Under `macos.app_sign`'s hardened runtime
> (`--options runtime`) with zero entitlements, macOS Library Validation blocks `conn-app` from
> `dlopen`ing the unsigned/third-party CEF framework. Do not release Commander under hardened
> runtime until an approved CEF signing/distribution or entitlement policy decision is in place and
> verified on Apple Silicon hardware.

## Panic log

Every panic appends an entry to `~/Library/Application Support/conn-gpui/crashes/panics.log`: UTC
time, build commit, PID, thread, location, payload and backtrace. The default stderr message
still prints. At 1 MiB the file moves to `panics.log.1`, replacing the previous one.
`CONN_GPUI_PANIC_LOG` names another file; with `CONN_GPUI_CONFIG_DIR` set the log is
`<dir>/crashes/panics.log`. The commit comes from `CONN_GIT_SHA` at build time, which
`dev-daily.sh` sets; other builds record the crate version.
