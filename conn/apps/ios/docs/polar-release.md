# Automated Conn iOS Signing and Polar In-Place Release

`scripts/ios_release.py` signs a privately staged, already CI-verified unsigned Release build of `Conn.app` on the physical signing Mac (`nick`) and performs an in-place update on Nick's paired iPhone (`Polar`) only.

It uses only standard Apple tools on `nick` (`/usr/bin/codesign`, `/usr/bin/security`, `/usr/bin/ditto`, `/usr/bin/xcrun`, `/usr/sbin/scutil`, `/usr/sbin/sysctl`, `/bin/hostname`) and Python 3's standard library. It introduces no new services, executes no submitted code, never uninstalls or launches the app, never uploads to App Store Connect or TestFlight, never targets any other device, and never prints certificate labels, certificates, provisioning profiles, private IDs, UDIDs, or keys.

## Concrete Caller Interface

Only the trusted release orchestrator invokes this tool, after required CI checks and the unsigned Release build with `DesignKit` have succeeded and its SHA-256 digest has been pinned locally:

```sh
python3 -I conn/apps/ios/scripts/ios_release.py release \
  --artifact /abs/path/to/Conn-<version>-<build>-unsigned.zip \
  --evidence /abs/path/to/evidence.json \
  --expected-sha256 <64-char-lowercase-hex-sha256-of-artifact> \
  [--expected-evidence-sha256 <64-char-lowercase-hex-sha256-of-evidence>]
```

Read-only status inspection (redacted JSON, makes no changes):

```sh
python3 -I conn/apps/ios/scripts/ios_release.py status
```

There are **no** CLI flags or environment variables to override the signing host, signing identity, provisioning profile, entitlements, Polar device pin, downgrade check, verification checks, or tool paths.

### Exit Codes and Redacted JSON Output

Every invocation writes one redacted JSON document (`schema: "conn-ios-polar-release-result/1"`) to stdout:

| Exit code | `status` | Meaning |
| --- | --- | --- |
| `0` | `installed` | Verified newer build was signed, strictly verified, privately retained, installed in-place on Polar, and independently confirmed on Polar. App left closed (`app_launched: false`). |
| `0` | `already_installed` | Idempotent replay on lost reply (or crash-after-install recovery) for the exact same `unsigned_archive_sha256`, version, and build already verified on Polar. Does not re-sign or re-install. |
| `0` | `skipped_equal` | Polar already has the exact same `(version, build_number)` from a different or manual install. Skipped cleanly without signing or installing. |
| `3` | `refused_downgrade` | Candidate version or build number is older than (or does not strictly increase past) Polar's installed build or the recorded monotonic ledger. Refused without signing or installing; last good result preserved. |
| `4` | `lock_busy` | Another release invocation currently holds `~/.local/state/conn-ios-signing/lock`. Safe to retry later. |
| `1` | `refused` | Any host, config, profile, entitlement, identity, evidence, digest, archive, nested-code, Mach-O, signature, Polar discovery/app-read, or install verification failure. Isolated staging is removed and last good state is preserved. |

## Connection to the Unsigned Release Build

`conn/apps/ios/project.yml` and `Conn.xcodeproj` define the native `Conn` scheme (`ArchiveAction` / `Release`):

- App bundle: flat iOS `Conn.app/` (`CFBundleExecutable = Conn`, `CFBundlePackageType = APPL`, `CFBundleDisplayName = Conn`)
- App ID: `com.nckrtl.conn.ios` (no app extensions; no embedded frameworks — `ConnCore.xcframework` is statically linked with `embed: false`, and `DesignKit` is linked from `../../../../design-kit/DesignKit`)
- Team: `9SVJ4SYB9B`
- Versioning: `CFBundleShortVersionString` (`MARKETING_VERSION`) and `CFBundleVersion` (`CURRENT_PROJECT_VERSION`) from real `Conn.app/Info.plist`
- Device binary: thin `arm64` iOS `MH_EXECUTE` (`LC_BUILD_VERSION` `PLATFORM_IOS`, never `PLATFORM_IOSSIMULATOR` or `PLATFORM_MACOS`)

## Immutable Release Evidence Contract

The trusted orchestrator passes `--evidence <path>` matching schema `conn-ios-unsigned-release-evidence/1`:

```json
{
  "schema": "conn-ios-unsigned-release-evidence/1",
  "release_id": "rel-0.1.0-b131-aaaaaaaa",
  "created_at": "2026-12-15T21:50:00Z",
  "source": {
    "repository": "hardimpactdev/orbit",
    "ref": "refs/heads/main",
    "commit": "<40-char-lowercase-hex>",
    "scheme": "Conn",
    "configuration": "Release",
    "project_path": "conn/apps/ios/Conn.xcodeproj",
    "designkit_commit": "<40-char-lowercase-hex>",
    "build_host": "nick-vm-clone-01"
  },
  "checks": {
    "ci_verified": true,
    "ci_workflow": ".github/workflows/ci.yml",
    "ci_run_id": 123456789,
    "ci_head_sha": "<must-equal-source.commit>",
    "xcode_tests_passed": true,
    "required_checks_passed": true
  },
  "artifact": {
    "filename": "Conn-0.1.0-131-unsigned.zip",
    "bundle_name": "Conn.app",
    "bundle_id": "com.nckrtl.conn.ios",
    "marketing_version": "0.1.0",
    "build_number": "131",
    "sha256": "<64-char-lowercase-hex>",
    "size_bytes": 12345678,
    "signed": false,
    "files": [
      {
        "path": "Conn.app/Info.plist",
        "sha256": "<64-char-lowercase-hex>",
        "size_bytes": 1234,
        "mode": "0644"
      },
      {
        "path": "Conn.app/Conn",
        "sha256": "<64-char-lowercase-hex>",
        "size_bytes": 123456,
        "mode": "0755"
      }
    ]
  }
}
```

Every archive member is inspected directly from the ZIP bytes before extraction: symlinks, `..` traversal, absolute paths, ZIP64, encryption, AppleDouble (`._*`), case-insensitive path collisions, group/world-writable or setuid modes, pre-existing `_CodeSignature`/`embedded.mobileprovision`, `PlugIns/`, `Frameworks/`, nested code bundles (`.appex`, `.framework`, `.dylib`, etc.), extra executables, and non-main Mach-O/ELF/script payloads are rejected. Pure-data SwiftPM resource bundles (such as `DesignKit_DesignKit.bundle`) are permitted only when they contain zero executables, binaries, or scripts.

## Local Provisioning on `nick` (Private, Never Committed)

The tool runs only on physical macOS host `nick` (`sysctl -n kern.hv_vmm_present == 0`, `scutil --get LocalHostName == nick`, `hostname -s == nick`).

All local signing inputs live under `~/.config/conn-ios-signing/` (`0700`, owned by the signing user, no symlinks along the path; every file `0600` or `0400`):

1. `~/.config/conn-ios-signing/conn.mobileprovision` — Apple Development provisioning profile for `9SVJ4SYB9B.com.nckrtl.conn.ios` authorizing Polar's UDID, sandbox push (`aps-environment: development`), team `9SVJ4SYB9B`, and keychain group `9SVJ4SYB9B.com.nckrtl.conn.ios`. Verified via `/usr/bin/security cms -D`.
2. `~/.config/conn-ios-signing/Conn.xcent` — Exact allowed Release entitlements plist:
   - `application-identifier`: `"9SVJ4SYB9B.com.nckrtl.conn.ios"`
   - `com.apple.developer.team-identifier`: `"9SVJ4SYB9B"`
   - `aps-environment`: `"development"`
   - `keychain-access-groups`: `["9SVJ4SYB9B.com.nckrtl.conn.ios"]`
   - `get-task-allow`: omitted or `false` (`true` is refused in production Release builds)
   - No other entitlement keys are allowed.
3. `~/.config/conn-ios-signing/polar-device.json` — Privately provisioned local pin for Polar (never committed to Git):
   ```json
   {
     "schema": 1,
     "deviceName": "Polar",
     "udid": "<Polar physical UDID>",
     "coreDeviceIdentifier": "<optional CoreDevice UUID from devicectl>",
     "platform": "iOS",
     "deviceClass": "iPhone"
   }
   ```
4. Existing `~/Library/Keychains/login.keychain-db` holding the single matching active `Apple Development` identity whose DER certificate appears in `conn.mobileprovision` (`DeveloperCertificates`) with `OU = 9SVJ4SYB9B`.

## Private Retention, In-Place Install, and Lost-Reply Safety

- **Isolated staging:** Each run stages in a fresh `0700` temp directory under `/private/tmp` and deletes it unconditionally on exit.
- **Strict verification:** After `codesign --force --sign <matched-sha1> --keychain <login-keychain> --entitlements <staged-xcent> --timestamp=none --generate-entitlement-der`, the tool zips `Conn.app` with `ditto --norsrc --noextattr --noacl`, validates the signed archive bytes, re-extracts it into a fresh directory, and verifies `codesign --verify --strict --deep --test-requirement`, `codesign -dvv` (Apple Development -> WWDR -> Apple Root CA, team `9SVJ4SYB9B`, bundle ID `com.nckrtl.conn.ios`), exact post-signing entitlements equal to `Conn.xcent`, exact embedded profile bytes + CMS re-validation, unchanged non-executable files, and `codesign --remove-signature` Mach-O equivalence (including Apple's 16 KiB `__LINKEDIT.vmsize` rounding).
- **Private retention:** Verified signed device archives and `.sha256` files are stored under `~/.local/state/conn-ios-signing/archives/` (`0700`/`0600`). State transitions are written atomically to `~/.local/state/conn-ios-signing/state.json` (`0600`) under an exclusive non-blocking lock (`~/.local/state/conn-ios-signing/lock`).
- **Polar in-place update:** `xcrun devicectl list devices --json-output` must uniquely match the pinned paired physical iPhone named `Polar`. `xcrun devicectl device info apps --bundle-id com.nckrtl.conn.ios --json-output` must uniquely report the installed build both before and after `xcrun devicectl device install app`. On any install or post-install verification failure, `last_verified_install` is preserved untouched.
- **Lost-reply safety:** Re-running with the exact same pinned artifact after a completed install returns `status: "already_installed"` (`idempotent_replay: true`) without re-signing or re-installing. If the process terminated after the install landed on Polar but before `state.json` committed `last_verified_install`, a retry with the exact same artifact recovers via `pending_install` and the verified retained archive.

## Offline Verification

Run from `conn/` on Linux or macOS (also executed automatically by `.github/workflows/conn-ios-checks.yml`):

```sh
python3 -I -m unittest discover -s apps/ios/scripts -p 'test_*.py' -v
```

## Pending Live Hardware Verification on `nick` + Polar

The offline suite exercises every check and refusal with synthetic fixtures and fake Apple tools. Before enabling unattended runs on `nick`, verify once on live hardware:

1. Confirm `~/.config/conn-ios-signing/Conn.xcent` sets `get-task-allow` to `false` (or omits it) and carries only the four required keys.
2. Provision `~/.config/conn-ios-signing/polar-device.json` (`0600`) with Polar's real UDID and CoreDevice identifier, and confirm `ios_release.py status` returns `status: "ok"` with zero sensitive fields printed.
3. Confirm Apple's WWDR intermediate OID (`1.2.840.113635.100.6.2.1`) and Apple Development leaf OID (`1.2.840.113635.100.6.1.2`) match `nick`'s live Apple Development certificate under `codesign --verify --strict --deep --test-requirement`.
4. Confirm `ditto --norsrc --noextattr --noacl` round-trip extraction of a signed iOS `Conn.app` passes `codesign --verify --strict --deep` and `xcrun devicectl device install app` in-place on Polar while leaving the app closed.
