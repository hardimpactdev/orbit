# Working on Conn

Paths and command examples here start in `conn/`, the Conn product root. Conn has three apps. The [desktop](apps/gpui/AGENTS.md) and [server](apps/server/AGENTS.md) have their own engineering instructions. Use the [iPhone guide](apps/ios/README.md) for SwiftUI, UniFFI and Xcode. Follow direct maintainer requests when they change a repository convention.

## Workspaces

- `crates/` is the shared Rust workspace. Desktop and iOS use it. A change to a wire type belongs in the server's `conn-contract` or `conn-ws` crate. Preserve compatibility with installed clients and saved state.
- `apps/gpui/` is the macOS workspace. Its Orbit-hosted web panels live in `panels/` and use their pinned Bun versions. The app bundle ships none of them. The reusable template lives in `tools/panel-starter/`; run its generator from `conn/`.
- `apps/ios/` contains the SwiftUI app and the scripts that build its Rust bindings. Regenerate its Xcode project when changing `project.yml` and commit both.
- `apps/server/` has a separate workspace and lockfile. Keep the server and its Linux releases independent of desktop dependencies.
- `tools/design-labs/` contains the desktop and iPhone design mocks and their shared fixtures. Run them with their own npm package from `conn/` (`cd conn` at the monorepo root).
- `docs/` is the Mintlify documentation site covering shared core, Desktop, iPhone, Server, and interactive sequence diagrams (`docs/flows/*.mmd`). After editing any `.mmd` diagram or placement, run `python3 docs/flows/build.py`.

<a id="build-and-verification"></a>

## Build safety

Use Linux feature Instances for docs. For Desktop and iPhone builds, use the [VMPal clone and host-signing procedure](../monorepo/README.md#builds-and-releases). Create a simulator in the disposable clone, pass its UDID to each iOS build or test, and delete it afterwards.

Use a separate state directory and disposable projects for server tests. Never start a test server on an installed server's database, pairing credentials or provider accounts. Track the processes you start and stop only those processes. Keep user state and build products out of Git.

Use a separate worktree for concurrent work. Do not force-push main. Open a pull request only when asked. Keep plans, scratch files and review screenshots out of the source tree.

### Build and disk hygiene

Follow [rust-build-hygiene](.agents/skills/rust-build-hygiene/SKILL.md) before any `cargo` run, on every build machine. Respect the host's disk floor, build concurrency cap and runtime limits.

Use `CARGO_INCREMENTAL=0` for one-shot builds. Reserve `--release` for the repository's build and release scripts. Clean only your own private target when your branch merges or you go idle. Keep `CACHEDIR.TAG` when copying a target. Never clear another checkout's target or a shared build cache. In a shared target, touch changed sources before you build.

Enable only the features you use. Change Cargo profiles and `.cargo/config.toml` only in a dedicated PR.
