# Conn

Paths here start in `conn/`. Read the app's own `AGENTS.md` before changing it: [server](apps/server/AGENTS.md), [Mac](apps/gpui/AGENTS.md). For the iPhone app read [its guide](apps/ios/README.md).

Conn has three Cargo workspaces, each with its own lockfile and toolchain. Run commands in the one that owns the crate.

| Workspace | Owns | Used by |
| --- | --- | --- |
| `apps/server/` | the server and the wire types (`conn-contract`, `conn-ws`) | everything |
| `crates/` | shared client core, free of GPUI | Mac and iPhone |
| `apps/gpui/` | the Mac app and `panels/`, its Orbit-hosted web panels | |

- A wire type changes in the server workspace. Then check the Mac app, the iPhone app, and older installed clients and saved state.
- `crates/conn-ffi` is the iPhone app's Rust API. Regenerate its Swift bindings with `apps/ios/scripts/ios-bindings.sh`. Regenerate the Xcode project when `project.yml` changes. Commit both.
- Charts in `docs/flows/*.mmd` generate `docs/flows-data/`: run `python3 docs/flows/build.py`.

<a id="build-and-verification"></a>
<a id="build-safety"></a>

## Build safety

- Test servers use their own `--state-dir` and disposable projects, never an installed server's data, pairing or provider accounts. Stop only processes you started, by PID.
- For Desktop and iPhone builds, use the [VMPal clone and host-signing procedure](../monorepo/README.md#builds-and-releases). Create a disposable simulator, pass its UDID, and delete it afterwards.
- Follow [rust-build-hygiene](../.agents/skills/rust-build-hygiene/SKILL.md) for target folders, profiles, concurrency caps and disk use (`CARGO_INCREMENTAL=0` for one-shot builds; keep `CACHEDIR.TAG`; never clear another checkout's target or shared cache).
