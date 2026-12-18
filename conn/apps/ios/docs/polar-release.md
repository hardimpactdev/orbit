# Automated Conn iOS Signing and Polar In-Place Release

This folder owns the two standalone Python 3 stdlib scripts embedded and invoked by the trusted `nick` Technician (`crates/agent/src/macos/polar_release.rs`):

| Script | Runs where | Embedded & invoked as |
| --- | --- | --- |
| `conn/apps/ios/scripts/ios_release.py` | Physical signing Mac (`nick`) only (`kern.hv_vmm_present == 0`) | `/usr/local/bin/python3 -I <staged>/ios_release.py status` and `release ...` (Python 3.14.6) |
| `conn/apps/ios/scripts/ios_guest_build.py` | Disposable VMPal clone of stopped `nick-vm` only (`kern.hv_vmm_present == 1`, `hostname -s != nick`) | `/usr/bin/python3 -I polar-build.py --orbit-archive ...` (macOS guest Python 3.9.6+) |

No untrusted script from a checkout or guest output is ever executed on physical `nick`. Both scripts use only Python 3's standard library (zero PyYAML or third-party dependencies) and fixed standard Apple tool paths (`ios_guest_build.py` stays Python 3.9.6-compatible for the `nick-vm` guest while physical `nick` invokes `ios_release.py` via `/usr/local/bin/python3 -I`).

## Exact Technician Worker Contract

### 1. Host Status & High-Water Read (`ios_release.py status`)

Called by `polar_release.rs` before allocating a build number (in `prepare`) and when recovering an ambiguous `InProgress` delivery (in `deliver`):

```sh
/usr/local/bin/python3 -I <root-owned-in>/ios_release.py status
```

Redacted JSON stdout (`schema: "conn-ios-polar-release-result/1"`, exit `0`, zero UDIDs, CoreDevice UUIDs, certificate labels, profiles, local archive paths, or keys):

```json
{
  "bundle_id": "com.nckrtl.conn.ios",
  "device_name": "Polar",
  "host": "nick",
  "last_good_signed": {
    "build_number": "145",
    "commit": "<40-hex>",
    "designkit_commit": "74bd1a005da9718a6f100479e91149bcc96822c1",
    "release_id": "...",
    "signed_archive_sha256": "<64-hex>",
    "signed_at": "2026-12-15T22:10:00+00:00",
    "unsigned_archive_sha256": "<64-hex>",
    "version": "0.1.0"
  },
  "last_verified_install": {
    "build_number": "145",
    "commit": "<40-hex>",
    "designkit_commit": "74bd1a005da9718a6f100479e91149bcc96822c1",
    "installed_at": "2026-12-15T22:10:15+00:00",
    "release_id": "...",
    "signed_archive_sha256": "<64-hex>",
    "unsigned_archive_sha256": "<64-hex>",
    "version": "0.1.0"
  },
  "ledger_high_water_build": "145",
  "pending_install": null,
  "polar_installed_build": "145",
  "polar_installed_version": "0.1.0",
  "schema": "conn-ios-polar-release-result/1",
  "status": "ok"
}
```

### 2. Disposable `nick-vm` Guest Build & Offscreen Tests (`ios_guest_build.py`)

Copied into the disposable VMPal clone of stopped `nick-vm` alongside clean `git archive` tarballs of the pinned `hardimpactdev/orbit` commit and approved private `DesignKit` commit (`74bd1a005da9718a6f100479e91149bcc96822c1`, never published or included in Git/CI):

```sh
/usr/bin/python3 -I polar-build.py \
  --orbit-archive polar-orbit.tar.gz \
  --designkit-archive polar-design-kit.tar.gz \
  --build-number <strictly-increasing-decimal-int> \
  --output-zip polar-unsigned.zip \
  --work-dir polar-work-<build> \
  [--expected-marketing-version <X.Y.Z>] \
  [--output-report polar-build-report.json]
```

What `ios_guest_build.py` executes inside the guest (all fail closed, no signing material enters the guest):

1. Verifies macOS VM guest (`kern.hv_vmm_present == 1`, `hostname -s != nick`) and validates all archive/work filenames are single safe `$HOME`-relative names (rejects path swaps and tar-slip/escaping symlinks).
2. Extracts `orbit` into `$HOME/<work-dir>/workspace` and `design-kit` into `$HOME/<work-dir>/design-kit`, verifying `project.yml` and sibling `../../../../design-kit/DesignKit/Package.swift`.
3. Runs `xcodegen generate --spec project.yml` from fixed guest paths (`/opt/homebrew/bin/xcodegen`, `/usr/local/bin/xcodegen`, `/usr/bin/xcodegen`; permits a Homebrew symlink only when it resolves strictly to `<prefix>/Cellar/xcodegen/<version>/bin/xcodegen` with no group/other write bits, refusing arbitrary links) and checks that generated `Conn.xcodeproj/project.pbxproj` agrees with `project.yml`.
4. Runs `apps/ios/scripts/ios-bindings.sh --check` and `apps/ios/scripts/build-core.sh` (release `conn-ffi` for `aarch64-apple-ios` and `aarch64-apple-ios-sim` -> `ConnCore.xcframework`) with isolated `CARGO_TARGET_DIR`, `CARGO_INCREMENTAL=0`, `CARGO_BUILD_JOBS=2`.
5. Selects an available iOS simulator runtime `>= deploymentTarget.iOS` (if a freshly cloned VM reports none on first query, performs at most one local guest-only `xcrun simctl runtime rescan` without downloading anything before failing closed), creates a dedicated disposable iOS simulator (`xcrun simctl create`), runs full `Conn` scheme simulator tests (`xcodebuild test -scheme Conn -configuration Debug -destination platform=iOS Simulator,id=<udid> CODE_SIGNING_ALLOWED=NO CODE_SIGNING_REQUIRED=NO CURRENT_PROJECT_VERSION=<build>`) offscreen (never opens Simulator.app), verifies `xcrun xcresulttool get test-results summary` and `tests` (`result == "Passed"`, `failedTests == 0`, `ConnTests` `passed > 0` with `0` skips/failures, `ConnUITests` `passed > 0` with `0` failures), and unconditionally shuts down and deletes the simulator in `finally:`.
6. Archives generic iOS Release `Conn.app` (`xcodebuild -scheme Conn -configuration Release -sdk iphoneos -destination generic/platform=iOS CODE_SIGNING_ALLOWED=NO CODE_SIGNING_REQUIRED=NO CODE_SIGN_IDENTITY= CODE_SIGNING_ENTITLEMENTS= PROVISIONING_PROFILE_SPECIFIER= CURRENT_PROJECT_VERSION=<build> archive`), verifies unsigned bundle/Info.plist/thin arm64 iOS Mach-O, and packages `$HOME/<output-zip>` with `/usr/bin/ditto -c -k --keepParent --norsrc --noextattr --noacl`.

Back on physical `nick`, `polar_release.rs` copies `polar-unsigned.zip` out via VMPal, deletes the disposable clone, inspects the ZIP/Info.plist/arm64 Mach-O in Rust without executing guest code, derives hashes outside the guest, constructs `evidence.json` (`conn-ios-unsigned-release-evidence/1`), and privately retains both.

### 3. Host Signing, Strict Verification, Retention & Polar In-Place Delivery (`ios_release.py release`)

```sh
/usr/local/bin/python3 -I <root-owned-in>/ios_release.py release \
  --artifact /abs/path/to/unsigned.zip \
  --evidence /abs/path/to/evidence.json \
  --expected-sha256 <64-char-lowercase-hex-sha256-of-artifact> \
  --expected-evidence-sha256 <64-char-lowercase-hex-sha256-of-evidence>
```

There are **no** CLI flags or environment variables to override the signing host, signing identity, provisioning profile, entitlements, Polar device pin, downgrade check, verification checks, or tool paths.

### Exit Codes, Aligned Error Codes, and Safe Retry Semantics

| Exit code | `status` | Aligned `error_code` / meaning | Pre-sign safe to retry? |
| --- | --- | --- | --- |
| `0` | `installed` | Verified newer build signed, strictly verified, retained, installed in-place on Polar, and independently confirmed (`app_launched: false`). | Complete |
| `0` | `already_installed` | Idempotent lost-reply replay or crash-after-install recovery for the exact same `unsigned_archive_sha256`, version, and build already on Polar. Zero fresh signing or re-install. | Complete |
| `0` | `skipped_equal` | Equal `(version, build_number)` already installed on Polar from another source. Skipped without signing or installing (`signed_archive_sha256` omitted). | Complete |
| `3` | `refused_downgrade` | `downgrade_refused`, `ledger_monotonicity_refused`. Refused before signing. | Non-retryable policy |
| `4` | `lock_busy` | `lock_busy` (`~/.local/state/conn-ios-signing/lock` held). | Yes (pre-sign) |
| `1` | `refused` | Pre-sign transient: `polar_not_found`, `polar_unavailable`, `polar_ambiguous`, `devicectl_list_failed` (including pre-sign list timeout), `devicectl_info_failed` (including pre-sign info timeout), `polar_app_not_installed`, `keychain_unavailable`, `keychain_locked` (explicit Apple `errSecInteractionNotAllowed` / `User interaction is not allowed` before retention/install; zero raw output), `identity_unavailable`. | Yes (pre-sign) |
| `1` | `refused` | Policy/evidence: `host_refused`, `evidence_invalid`, `evidence_digest_mismatch`, `evidence_stale` (>4 days), `evidence_future`, `digest_mismatch`, `source_refused`, `checks_refused`, `artifact_refused`, `profile_refused`, `entitlements_refused`, `nested_code_refused`. | Non-retryable |
| `1` | `refused` | Post-sign/install: `codesign_failed` (any unknown signing failure, never retried), `signature_verify_failed`, `polar_install_failed`, `post_install_verification_failed` (including post-install info timeout). | **Ambiguous**: never triggers fresh signing blindly; recover only via `status` proving Polar already has exact build matching retained `last_good_signed` / `pending_install`. |

## Local Provisioning on Physical `nick` (Private, Never Committed)

All local signing material lives under `~/.config/conn-ios-signing/` (`0700`, owned by the signing user, no symlinks; every file `0600` or `0400`):

1. `~/.config/conn-ios-signing/conn.mobileprovision` — Apple Development provisioning profile for `9SVJ4SYB9B.com.nckrtl.conn.ios` authorizing Polar's UDID, team `9SVJ4SYB9B`, and `keychain-access-groups` granting `9SVJ4SYB9B.*` / `9SVJ4SYB9B.com.nckrtl.conn.ios` (literal `com.apple.token` is permitted in the profile only alongside the team grant; never permitted in the signed app). Verified via `/usr/bin/security cms -D`.
2. `~/.config/conn-ios-signing/Conn-Release.xcent` — Dedicated release entitlements file (preserves legacy `~/.config/conn-ios-signing/Conn.xcent` untouched):
   - `application-identifier`: `"9SVJ4SYB9B.com.nckrtl.conn.ios"`
   - `com.apple.developer.team-identifier`: `"9SVJ4SYB9B"`
   - `keychain-access-groups`: `["9SVJ4SYB9B.com.nckrtl.conn.ios"]`
   - `get-task-allow`: omitted (or `false`; `true` is refused in production Release builds)
   - No other keys allowed (no `aps-environment`, no `com.apple.token`, no wildcards). Conn registers for no push; the profile may still grant `aps-environment`, but neither the profile nor the app needs it.
3. `~/.config/conn-ios-signing/polar-device.json` — Concrete local pin for Polar (never committed to Git):
   ```json
   {
     "schema": 1,
     "deviceName": "Polar",
     "udid": "<Polar physical UDID>",
     "coreDeviceIdentifier": "<Polar CoreDevice UUID>",
     "platform": "iOS",
     "deviceClass": "iPhone"
   }
   ```
4. Existing `~/Library/Keychains/login.keychain-db` holding the single matching active `Apple Development` identity (`OU = 9SVJ4SYB9B`) listed in `conn.mobileprovision`'s `DeveloperCertificates`.

## Live `devicectl` Behavior & Validation

All `devicectl` calls pass `--omit-deprecated-fields-in-json` alongside `--json-output <tmp>` and `--quiet`:

- `list devices`: validates `identifier == coreDeviceIdentifier`, `properties.hardware.udid == udid`, `properties.hardware.productFamily == "iPhone"`, `properties.hardware.fidelity == "physical"`, `properties.hardware.osPlatform == "iOS"` (and refuses any conflicting legacy fields if present), `properties.state.name == "Polar"`, `properties.state.bootState == "booted"`, `properties.state.developerModeStatus.enabled.mode == 1`, and `properties.connection.pairingState == "paired"`. An idle paired Polar over `localNetwork` may report `properties.connection.state` as `"disconnected"` or `"connecting"`; the tool proceeds to the exact pinned `device info apps` read (which wakes CoreDevice's on-demand tunnel) and never installs if that query fails or mismatches.
- `device info apps --device <coreDeviceIdentifier> --bundle-id com.nckrtl.conn.ios`: enforces `result.deviceIdentifier == coreDeviceIdentifier`, `result.matchingBundleIdentifier == "com.nckrtl.conn.ios"`, exactly one matching app entry with `builtByDeveloper == true`, and valid `version` + `bundleVersion` both before and independently after `device install app`.
- `device install app`: in-place update only. Never uninstalls, never launches the app, never alters phone settings or prompts, never uploads to App Store Connect or TestFlight.

## Private Retention & Approved DesignKit Pin

- Approved private DesignKit commit pin: `74bd1a005da9718a6f100479e91149bcc96822c1` (enforced by `ios_release.py` and `polar_release.rs`; zero DesignKit content in Git or public CI).
- Verified signed device archives and `.sha256` files are retained privately under `~/.local/state/conn-ios-signing/archives/` (`0700`/`0600`), with atomic `state.json` updates under exclusive lock `~/.local/state/conn-ios-signing/lock`.

## Offline Verification

Run from `conn/` (executed automatically by `.github/workflows/conn-ios-checks.yml` on Linux):

```sh
python3 -I -m unittest discover -s apps/ios/scripts -p 'test_*.py' -v
```
