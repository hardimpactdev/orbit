# Native macOS ARM64 CI Scale Set Bootstrap (`nick`)

Auditable installation and verification assets for Orbit's opt-in native macOS CI Scale Set runner on `nick` (Apple Silicon ARM64, two host-wide concurrent slots, dedicated unprivileged headless `ci-runner` UID 503).

## Security & Operational Boundaries

- **Scale Set only — no standalone registration:** `orbit-agent` receives sealed `ci.scaleset_run` orders carrying a one-use GitHub Actions JIT configuration from the Hub. Never run `./config.sh` on the host.
- **Explicit opt-in on `nick` only (default off):** Native execution is disabled unless `/Library/Application Support/Orbit/agent/config.json` explicitly sets `"ci_scaleset": { "enabled": true, "trusted_host": true }` AND the enrolled node name is `"nick"`.
- **Headless runner account, active personal desktop allowed:** `ci-runner` (UID 503, non-admin/non-wheel) must remain strictly headless (no `/dev/console` login, no `gui/503` Aqua / Fast User Switching session). Nick's own normal console login (`primary_user`) is allowed without interaction. Jobs never enter Aqua, access keychains/signing, start VMs, or touch `/Users/<primary_user>`.
- **Dedicated root-owned locked controller tree (`/opt/orbit-ci`):**
  - `/opt/orbit-ci/lock/scaleset.lock` (`lock/` is `0700 root:wheel`; avoids `/private/var/run` which is group-writable `0775 root:daemon` on macOS)
  - `/opt/orbit-ci/libexec/orbit-ci-macos-bootstrap` (`0755 root:wheel`, exact SHA-256 verified at runtime)
  - `/opt/orbit-ci/runner/2.339.0/` (pristine `actions-runner-osx-arm64-2.339.0`, `root:wheel`, non-group/world-writable, verified via sibling `2.339.0.manifest.json` + pinned key-file & canonical tree SHA-256)
  - `/opt/orbit-ci/jobs/` (`0711 root:wheel`; private per-job `0700` `work`, `home`, `tmp`, `cache`, and staged `runner` directories deleted and verified absent on exit)
  - `/opt/orbit-ci/tools/bin/` (`0755 root:wheel`; optional independent root-owned CI tools prepended to `PATH`)

## Pinned Runner Release

- Version: `2.339.0` (`osx-arm64`)
- Tarball: `actions-runner-osx-arm64-2.339.0.tar.gz`
- Tarball SHA-256: `663c02b9a236af59c56083952e19e0e8a92db6118f6dd6bb57f65bb40085d1a0`
- Canonical extracted tree SHA-256: `8952b4b96344afb20314c52cd9ce0f07b1a559cfb73606142165ae9927874fc1`
- Bootstrap script SHA-256: `e7fd6cf8a7a540f6f52a7ca00ef70382696ea0feb584c082200a56bad265f1ce`

## Installation on `nick` (Operator Runbook — Do Not Run During Local Dev)

1. Confirm the dedicated unprivileged `ci-runner` (UID 503, non-admin/non-wheel) account exists and is not logged into GUI/Fast User Switching.
2. Install the pinned pristine runner bundle and bootstrap script as root:

```sh
sudo /usr/bin/python3 dev/macos-ci-scaleset/bootstrap.py install
```

3. Verify the installation, account, headless runner state, and agent config read-only:

```sh
sudo /usr/bin/python3 dev/macos-ci-scaleset/bootstrap.py verify \
  --check-account \
  --check-config "/Library/Application Support/Orbit/agent/config.json"
```

4. Explicitly opt in on `nick` by adding the following to `/Library/Application Support/Orbit/agent/config.json` (root-only `0600`) and restarting the `dev.hardimpact.orbit-agent` LaunchDaemon:

```json
{
  "ci_scaleset": {
    "enabled": true,
    "trusted_host": true
  }
}
```

## Hermetic Tests

```sh
python3 -m unittest discover -s dev/macos-ci-scaleset -p 'test_*.py'
```
