# Automated Conn iOS Signing and Polar In-Place Release

This folder owns the standalone Python 3 stdlib signing and Polar delivery script embedded and invoked by the trusted `nick` Orbit Agent (`crates/agent/src/macos/polar_release.rs`):

| Script | Runs where | Embedded & invoked as |
| --- | --- | --- |
| `conn/apps/ios/scripts/ios_release.py` | Physical signing Mac (`nick`) only (`kern.hv_vmm_present == 0`) | `/usr/local/bin/python3 -I <staged>/ios_release.py status` and `release ...` |

No untrusted script from a checkout or build artifact is ever executed on physical `nick`. `ios_release.py` uses only Python 3's standard library (zero PyYAML or third-party dependencies) and fixed standard Apple tool paths.

## End-to-End CI-Artifact Flow (Zero VMPal VMs)

1. **CI Build, Attest & Verify (`.github/workflows/apple-signing-inputs.yml`)**: on a green `push` to protected `refs/heads/main` on `hardimpactdev/orbit`, `Build iOS unsigned (ios-arm64)` compiles `ConnCore.xcframework` and unsigned Release `Conn.app` (`CODE_SIGNING_ALLOWED=NO`, `OrbitAppCommit` stamped to `$GITHUB_SHA`), `Attest iOS unsigned provenance` attests the archive on GitHub-hosted Ubuntu, and `Verify iOS unsigned provenance` verifies the attestation, bundle layout (`Frameworks/WebRTC.framework` is the only nested code), `Info.plist`, and thin arm64 iOS Mach-O of both before uploading `apple-signing-verified-commander-ios-arm64-<run_id>-<run_attempt>`.
2. **Hub Discovery & Staging (`crates/hub/src/hub_release/polar.rs`)**: reuses the single `SigningInspection` from `signing.rs`, gates dispatch on `nick` advertising `macos.polar_release.ci_artifact`, downloads the verified outer ZIP (checking GitHub's immutable `sha256:` digest), extracts the single inner `conn-<ver>-ios-arm64-unsigned.zip`, stages it into `nick`'s JetStream in-bucket (`<prefix>-in-nick`), dispatches `PolarOrder::Prepare`, and deletes the staged object on every exit path.
3. **Host Prepare on `nick` (`crates/agent/src/macos/polar_release.rs`)**: streams the unsigned ZIP from `nick`'s JetStream in-bucket, verifies `(sha256, bytes)`, inspects ZIP members + `Info.plist` (`OrbitAppCommit == source_commit`) + thin arm64 iOS Mach-O, reads live Polar installed build and ledger high-water via `ios_release.py status`, allocates a strictly monotonic decimal `CFBundleVersion` (`> max(installed_polar, 144, local_high_water)`), extracts with `/usr/bin/ditto`, stamps ONLY `CFBundleVersion` into `Conn.app/Info.plist` via `/usr/bin/plutil`, repacks with `/usr/bin/ditto`, verifies all non-`Info.plist` files are byte-identical and all other `Info.plist` keys are unchanged, assembles immutable v2 `evidence.json` (`conn-ios-unsigned-release-evidence/2`), and privately retains `(unsigned.zip, evidence.json)`.
4. **Host Sign & Deliver on `nick` (`ios_release.py release`)**: revalidates the retained bundle and v2 evidence, signs with `Conn-Release.xcent` and pinned `conn.mobileprovision`, performs strict post-sign verification (certificate chain, entitlements, profile, non-executable file byte equality, stripped Mach-O equality), retains the signed archive privately, and installs in-place onto `Polar` (`app_launched: false`).

## Exact Orbit Agent Worker Contract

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
    "build_number": "197",
    "ci_artifact_id": 424242,
    "ci_unsigned_sha256": "<64-hex>",
    "commit": "<40-hex>",
    "release_id": "polar-<40-hex>",
    "signed_archive_sha256": "<64-hex>",
    "signed_at": "2026-12-20T10:00:00+00:00",
    "unsigned_archive_sha256": "<64-hex>",
    "version": "0.1.0"
  },
  "last_verified_install": {
    "build_number": "197",
    "ci_artifact_id": 424242,
    "ci_unsigned_sha256": "<64-hex>",
    "commit": "<40-hex>",
    "installed_at": "2026-12-20T10:00:15+00:00",
    "release_id": "polar-<40-hex>",
    "signed_archive_sha256": "<64-hex>",
    "unsigned_archive_sha256": "<64-hex>",
    "version": "0.1.0"
  },
  "ledger_high_water_build": "197",
  "pending_install": null,
  "polar_installed_build": "197",
  "polar_installed_version": "0.1.0",
  "schema": "conn-ios-polar-release-result/1",
  "status": "ok"
}
```

Historical `state.json` records written under evidence v1 (carrying `designkit_commit`) remain readable for status and monotonic ledger comparison without migration.

### 2. Host Signing, Strict Verification, Retention & Polar In-Place Delivery (`ios_release.py release`)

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

## Private Retention

Verified signed device archives and `.sha256` files are retained privately under `~/.local/state/conn-ios-signing/archives/` (`0700`/`0600`), with atomic `state.json` updates under exclusive lock `~/.local/state/conn-ios-signing/lock`.

## Offline Verification

Run from `conn/` (executed automatically by `.github/workflows/conn-ios-checks.yml` on Linux):

```sh
python3 -I -m unittest discover -s apps/ios/scripts -p 'test_*.py' -v
```
