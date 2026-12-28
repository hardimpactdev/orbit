# Native macOS ARM64 CI Scale Set Bootstrap (`nick`)

Auditable installation and verification assets for Orbit's opt-in native macOS CI Scale Set runner on `nick` (Apple Silicon ARM64, two host-wide concurrent slots, dedicated unprivileged headless `ci-runner` UID 503).

## Security & Operational Boundaries

- **Scale Set only — no standalone registration:** `orbit-agent` receives sealed `ci.scaleset_run` orders carrying a one-use GitHub Actions JIT configuration from the Hub. Never run `./config.sh` on the host.
- **Explicit opt-in on `nick` only (default off):** Native execution is disabled unless `/Library/Application Support/Orbit/agent/config.json` explicitly sets `"ci_scaleset": { "enabled": true, "trusted_host": true }` AND the enrolled node name is `"nick"`.
- **Headless runner account, active personal desktop allowed:** `ci-runner` (UID 503, non-admin/non-wheel) must remain strictly headless (no `/dev/console` login, no `gui/503` Aqua / Fast User Switching session; macOS `launchctl print gui/503` missing-domain exit `112` `"Could not find domain for user gui: 503"` is verified conservatively). Nick's own normal console login (`primary_user`) is allowed without interaction. Jobs never enter Aqua, access keychains/signing, start VMs, or touch `/Users/<primary_user>`.
- **Enforced personal home isolation (`staff` GID 20 boundary):** On macOS, both `nckrtl` (UID 501) and `ci-runner` (UID 503) share primary GID `20` (`staff`) and default home mode `0750` (`drwxr-x---`) with only `group:everyone deny delete`. Without an explicit deny ACL, dropping to `ci-runner:staff` allows listing and traversing `/Users/nckrtl`. Both `bootstrap.py verify --check-account` and `orbit-agent` preflight verify effective isolation under the actual reduced `ci-runner` identity (`open`, `lstat` traversal probe, `chdir`, and `access`) and fail closed (`ci.macos_personal_home_not_isolated`) on any access or ambiguity.
- **Dedicated root-owned locked controller tree (`/opt/orbit-ci`):**
  - `/opt/orbit-ci/lock/scaleset.lock` (`lock/` is `0700 root:wheel`; avoids `/private/var/run` which is group-writable `0775 root:daemon` on macOS)
  - `/opt/orbit-ci/libexec/orbit-ci-macos-bootstrap` (`0755 root:wheel`, exact SHA-256 verified at runtime)
  - `/opt/orbit-ci/runner/2.339.0/` (pristine `actions-runner-osx-arm64-2.339.0`, `root:wheel`, non-group/world-writable, verified via sibling `2.339.0.manifest.json` + pinned key-file & canonical tree SHA-256)
  - `/opt/orbit-ci/jobs/` (`0711 root:wheel`; private per-job `0700` `work`, `home` + `home/Library/Caches`, `tmp`, `cache`, and staged `runner` directories deleted and verified absent on exit; `CFFIXED_USER_HOME`, `RUSTUP_HOME`, `CARGO_HOME`, `CLANG_MODULE_CACHE_PATH`, `SWIFTPM_MODULECACHE_OVERRIDE`, `HOMEBREW_CACHE`/`TEMP`/`LOGS`, `DOTNET_CLI_HOME`, `GIT_CONFIG_GLOBAL`, and `NPM_CONFIG_CACHE` are scoped inside per-job dirs)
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

3. Enforce least-disruptive reversible personal home isolation for `ci-runner` (preserves `0750` mode bits, existing `0: group:everyone deny delete` ACL, and makes zero changes to files inside `/Users/nckrtl`):

```sh
# Inspect plan (read-only) and current ACL:
ls -led /Users/nckrtl
/usr/bin/python3 dev/macos-ci-scaleset/bootstrap.py isolate-home --home /Users/nckrtl --mode plan

# Apply single reversible user-specific deny list+search ACL and verify under reduced UID 503:
sudo /usr/bin/python3 dev/macos-ci-scaleset/bootstrap.py isolate-home --home /Users/nckrtl --mode apply
# Equivalent direct command:
# sudo chmod +a# 0 "user:ci-runner deny list,search" /Users/nckrtl

# Rollback (removes only the ci-runner ACE; preserves mode 0750 and deny-delete ACL):
# sudo /usr/bin/python3 dev/macos-ci-scaleset/bootstrap.py isolate-home --home /Users/nckrtl --mode rollback
# Equivalent direct command:
# sudo chmod -a "user:ci-runner deny list,search" /Users/nckrtl
```

4. Verify the installation, account, headless runner state, effective personal home isolation, and agent config read-only:

   For an existing installation, start here with the updated `bootstrap.py`. Skip installation and leave the existing ACL in place. `--verify` runs `verify --check-account`. A credential error names the failed step or mismatch. Check that the verifier ran as root and inspect that error before retrying. Credential errors do not establish home access.

```sh
sudo /usr/bin/python3 dev/macos-ci-scaleset/bootstrap.py --verify \
  --check-config "/Library/Application Support/Orbit/agent/config.json" \
  --check-state "/Library/Application Support/Orbit/agent"
```

5. Explicitly opt in on `nick` by adding the following to `/Library/Application Support/Orbit/agent/config.json` (root-only `0600`) and restarting the `dev.hardimpact.orbit.agent` LaunchDaemon:

```json
{
  "ci_scaleset": {
    "enabled": true,
    "trusted_host": true
  }
}
```

## Quarantine Diagnostics & Safe Operator Recovery

Transient detached `ci-runner` helpers get a bounded read-only grace window before a slot is durably quarantined (unknown PIDs are never signalled). If a helper outlives the grace window and quarantines one or both slots:

- **Automatic recovery:** On `orbit-agent` startup and before later job admission, the runtime calls `try_clear_quarantine` (read-only positive absence proof + descriptor-relative `job_dir` cleanup) so slots recover automatically once transient helpers exit or after a reboot.
- **Distinct refusal when stranded:** If both slots remain quarantined after pre-admission verification, admission fails closed with `ci.scaleset_quarantined` (distinct from busy `ci.slots_exhausted`), including per-slot reasons and recovery steps.
- **Operator inspection and manual unblock:**

```sh
# Inspect durable slot records and leftover job directories (read-only):
sudo /usr/bin/python3 dev/macos-ci-scaleset/bootstrap.py quarantine-status

# Inspect any remaining ci-runner (UID 503) processes (never signal unrelated processes):
ps -u ci-runner -o pid,ppid,pgid,stat,etime,command
```

Stop only verified stray `ci-runner` helper processes (or reboot the host). For a corrupt slot record (`UnknownBoot`), remove leftover files under `/opt/orbit-ci/jobs/<slot>` only after confirming zero `ci-runner` processes remain. The next job admission or `orbit-agent` restart will verify absence and clear the durable quarantine automatically.

## Hermetic Tests

```sh
python3 -m unittest discover -s dev/macos-ci-scaleset -p 'test_*.py'
```
