# Managed CLI check

Isolated check of the Claude Code, Codex, Antigravity and Grok packages that [core.yaml](../../../../crates/core-yaml/core.yaml) pins. `core.yaml` is the only version authority: the check builds every expected path, version and request from its pins. It has three cases:

- Codex lists the router's catalogue in a development Instance (`forwarding-serves-codex-its-catalogue-in-a-dev-instance`).
- A fresh copy runs the pinned Claude Code (`fresh-copy-runs-the-pinned-claude-code`).
- Two nested guests each find both CLIs (`nested-default-staged-promoted-two-copies-retry-and-teardown`).

The check lives at [tools/provider-proofs/managed-cli/check.sh](../../../../tools/provider-proofs/managed-cli/check.sh) with its cases and helpers in [check.py](../../../../tools/provider-proofs/managed-cli/check.py) and offline unit tests in [test_check.py](../../../../tools/provider-proofs/managed-cli/test_check.py).

## Run the isolated check

From the repository root on a dedicated Linux x86_64 Orbit feature Instance (as an ordinary user with noninteractive `sudo` for private namespaces):

```bash
# Offline helper unit tests (no sudo, no network)
python3 -m unittest discover -s tools/provider-proofs/managed-cli -v

# Isolation and archive-safety self-test (no archive needed)
tools/provider-proofs/managed-cli/check.sh --self-test

# Full isolated check against the current core.yaml pins, from a read-only folder with all four archives
tools/provider-proofs/managed-cli/check.sh --cache-dir /path/to/archive-cache
```

The check downloads nothing. Give all four archives through `--cache-dir`, or with `--claude-archive`, `--codex-archive`, `--agy-archive` and `--grok-archive`. `--help` lists the file names the cache folder uses. The launcher never hardcodes versions: it reads the current pins and digests from `crates/core-yaml/core.yaml`.

Exit codes: `0` all positive checks and negative controls passed; `1` a proof assertion, command timeout/hang, or negative control failed; `2` setup, missing archive, SHA-256, isolated-runtime timeout, or isolation error.

## What is proved vs. simulated

**Proved in an isolated no-privilege private root (`uid/gid 60001`, `NoNewPrivs=1`, zero capabilities) and loopback-only network namespace:**

- Exact `core.yaml` SHA-256 verification (host + inside chroot) and safe tarball unpacking (rejecting Claude symlinks and escaping Codex symlinks) into private `/opt/orbit-runtime` without touching host files or installing anything globally.
- Installed binary and helper integrity (regular file + executable for `claude/<ver>/claude`, `codex/<ver>/bin/codex`, `codex/<ver>/bin/codex-code-mode-host`, plus `codex-path/rg` and `codex-resources/bwrap` when packaged, and `codex-package.json` version match).
- Managed CLI symlinks (`claude/current`, `bin/claude`, `codex/current`, `bin/codex`) and PATH resolution across `conn`, `/opt/orbit-runtime/bin`, and the simplified `/opt/orbit-runtime/current/bin` view.
- Real `codex debug models` using simulated private `/etc/codex/config.toml` (`auth.command` printing synthetic `ROUTER_TOKEN`, no `env_key`, no token in file) against a loopback-only stub on `127.0.0.1:8319`, asserting exact `GET /v1/models?client_version=<ver>`, `Bearer <synthetic-token>`, and `"slug":"proof-codex-model"`.
- The installed CLIs report exactly the versions `core.yaml` pins.
- Separate execution of the two nested-guest check outputs (`instance-staged` and `instance-one`) against clean scratch homes.
- Built-in negative controls (gated on unmutated baseline passing): wrong stub route/version, a stale expected version, removed `codex-code-mode-host`, directory replacing `codex-code-mode-host` (mode `0755`), non-executable helper (`0644`), broken/wrong symlinks (`claude/current`, `bin/claude`, `current/bin`, `codex/current`), unsafe archive symlinks, corrupt archive, and wrong SHA-256.

**Simulated only (only a proof run on a full fan-out clone proves these end to end):**

- Simulated `/etc/codex/config.toml` rendering (Python `render_orbit_codex_config` mirrors `crates/ai-forwarder/src/files.rs:codex_config`; Orbit Rust config rendering and obsolete user-config cleanup `without_obsolete_codex_provider` are not executed).
- Simplified `/opt/orbit-runtime/current/bin -> ../bin` view (production Orbit creates a 12-hex hashed view directory with `current -> <view>`, `<view>/bin -> ../bin`, and sibling PHP/Node/Composer/Vite+ links and pruning in `crates/agent/src/executor/roles/runtime.rs`).
- Guest limits: no Incus container creation/exec (`orbit-instances`, `orbit-nested`), shifted host mounts, or separate guest filesystems (`instance-staged` and `instance-one` run as two clean-home invocations against one private tmpfs runtime root, so per-guest mount drift, stale per-container `/usr/local` binaries, and nested-fleet convergence/retry/teardown are not proved).
- `systemd` `conn-server.service` `MainPID` `/proc/<pid>/environ` and `EnvironmentFile=` drop-in (replaced by clean `env -i` with Conn `PATH` and synthetic `ROUTER_TOKEN`).
- Orbit Gateway AI Router API, bridge forwarder (`:8319`), and Gateway relay (replaced by the direct loopback stub on `127.0.0.1:8319`).
- Root ownership (`stat %U == root` on `/etc/codex/config.toml` and `/opt/orbit-runtime/claude/<ver>/claude`; the unprivileged check verifies modes `644` and `755` instead).
