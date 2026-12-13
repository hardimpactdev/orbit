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

The app's custom symbols (`Conn/ConnSymbols.xcassets`, `Conn/ConnSymbolNames.swift`) are hand-owned.
To add one, add its `.symbolset` and list its SF name in `ConnSymbolNames.swift`.

The feature inventory, ported from the legacy mobile app: [docs/features.md](docs/features.md).

Conn’s superheroicons are distributed under their [MIT license](../gpui/crates/conn-assets/assets/icons/superhero/LICENSE).
