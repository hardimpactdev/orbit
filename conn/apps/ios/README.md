# Conn iPhone app

Run these commands from `conn/` in a [disposable Apple build guest](../../AGENTS.md#build-and-verification) with a dedicated simulator.

1. `apps/ios/scripts/ios-bindings.sh` builds the host `conn-ffi` library and generates the
   Swift bindings, C header and modulemap into `apps/ios/ConnCore/Generated/`.
2. `apps/ios/scripts/build-core.sh` builds `conn-ffi` (release) for `aarch64-apple-ios` and
   `aarch64-apple-ios-sim`, installing missing Rust targets, and packages
   `apps/ios/build/ConnCore.xcframework`. It needs step 1 first, and `rustup` and `xcodebuild`.
3. Build `apps/ios/Conn.xcodeproj` with the `Conn` scheme (`xcodebuild -project
   apps/ios/Conn.xcodeproj -scheme Conn`), passing your simulator's UDID as the destination.
   The scheme's tests are `ConnTests` and `ConnUITests`.

`Conn.xcodeproj` is generated from `apps/ios/project.yml` with XcodeGen
(`xcodegen generate --spec apps/ios/project.yml` from `conn/`);
commit both. The project also needs the private `DesignKit` package at
`../../../../design-kit/DesignKit` relative to `apps/ios`: a `design-kit` checkout beside the
monorepo checkout, never inside it. `scripts/check_project.py` checks that path without opening it.

### What CI proves, and what it does not

The root `CI` workflow runs `Conn iOS` (`.github/workflows/conn-ios-checks.yml`) for every change
under `conn/apps/ios/`, to the shared core that `conn-ffi` builds from, and to the CI definitions:

- on Linux, `scripts/ios-bindings.sh --check` regenerates the UniFFI bindings from `conn-ffi` into a
  temporary folder and fails when `ConnCore/Generated/` differs;
- on a GitHub-hosted macOS runner, without secrets: the project file references
  (`scripts/check_project.py`), a Swift parse of every app and test file, `scripts/build-core.sh`
  (the iOS device and simulator `conn-ffi` builds and `ConnCore.xcframework`), and an iOS SDK
  typecheck of the generated bindings with the files `scripts/designkit_free.py` selects.

DesignKit is private and never reaches pull request CI, so CI does not build the full app, link
it, or run `ConnTests` and `ConnUITests`. Before an iPhone release, build and test the `Conn`
scheme on the maintainer's Mac with DesignKit checked out, and keep that result with the release.

### Thread inventory fixture

`scripts/thread-inventory-fixture.mjs` runs the inventory UI tests (`testAtomicThreadInventory`,
`testChildArtifactFollowUpProject`, `testSavedSleepingMachineInventory`) against local synthetic Conn
Servers and a mock Orbit Gateway. Run it with Bun from `conn/` in the Apple build guest:
`bun apps/ios/scripts/thread-inventory-fixture.mjs <simulator UDID> [inventory|child-project|archived-child-project|sleeping|session-open]`.

`session-open` runs `testHeldSessionOpensLinkedThread`, the focused proof that the app opens a linked Instance
thread through the shared client's held session. It needs no cached history. The Gateway first refuses the session
(403 `node_access.required`), then cancels its hold (`operation.cancelled`), then answers 409 `conn.session_pending`
once, 202 with a running hold and 200 with the held bearer. The linked server accepts only that bearer. The test reads
the fixture's redacted proof: the session reads, the holds, the Instance wakes, any retired calls, and which threads
were subscribed with the held bearer.

The Gateway mock is `scripts/thread-inventory-gateway.mjs`. By default it serves the current held-session
contract (`dev/conn-client.md` at the monorepo root): the core node, Instance and Project lists,
`GET /api/v1/conn/environments/{environment}/session` with its `conn.session_hold` Operation, `operation:show`,
`operation:cancel` and `instance:wake`. Its Operations carry the producer's public fields: a v4 UUID, the Instance's
node, and the input `{held_id, instance_id, consumer}` with `held_id` from the held row. Retired discovery and pairing routes answer 404, and the run fails if the app calls them.
`CONN_FIXTURE_GATEWAY=legacy-pairing-v0` replays the retired pairing Gateway for old builds only. Held bearers
are random per run and never printed. Check the mock on Linux with
`node --test apps/ios/scripts/thread-inventory-gateway.test.mjs`; the iOS script tests
(`scripts/test_scripts.py`) run it in CI, and it also compares the held-session answers with
`contracts/conn-session.json` at the monorepo root.

The app's custom symbols (`Conn/ConnSymbols.xcassets`, `Conn/ConnSymbolNames.swift`) are hand-owned.
To add one, add its `.symbolset` and list its SF name in `ConnSymbolNames.swift`.

The feature inventory, ported from the legacy mobile app: [docs/features.md](docs/features.md).

Automated signing on `nick`, disposable `nick-vm` unsigned builds, and in-place Polar updates: [docs/polar-release.md](docs/polar-release.md) (`scripts/ios_release.py`, `scripts/ios_guest_build.py`).

Conn’s superheroicons are distributed under their [MIT license](../gpui/crates/conn-assets/assets/icons/superhero/LICENSE).
