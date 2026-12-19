# Working on Conn

Paths and command examples here start in `conn/`, the Conn product root. Conn has three apps. The [desktop](apps/gpui/AGENTS.md) and [server](apps/server/AGENTS.md) have their own engineering instructions. Use the [iPhone guide](apps/ios/README.md) for SwiftUI, UniFFI and Xcode. Follow direct maintainer requests when they change a repository convention.

## Workspaces

- `crates/` is the shared Rust workspace. Desktop and iOS use it. A change to a wire type belongs in the server's `conn-contract` or `conn-ws` crate. Check both clients when changing protocol behavior. Preserve compatibility with installed clients and saved state.
- `apps/gpui/` is the macOS workspace. Its Orbit-hosted web panels live in `panels/` and are checked with their pinned Bun versions; the app bundle ships none of them. The reusable template lives in `tools/panel-starter/`; run its generator from `conn/`.
- `apps/ios/` contains the SwiftUI app and the scripts that build its Rust bindings. Regenerate its Xcode project when changing `project.yml` and commit both.
- `apps/server/` has a separate workspace and lockfile. Keep the server and its Linux releases independent of desktop dependencies.
- `tools/design-labs/` contains the desktop and iPhone design mocks and their shared fixtures. Run them with their own npm package from `conn/` (`cd conn` at the monorepo root). Check affected labs locally. They have no CI jobs.
- `docs/` is the Mintlify documentation site covering shared core, Desktop, iPhone, Server, and interactive sequence diagrams (`docs/flows/*.mmd`). After editing any `.mmd` diagram or placement, run `python3 docs/flows/build.py` and verify `cd docs && npx mint validate && npx mint broken-links`.
- Check vendor AI CLI and SDK releases with the monorepo-root [provider skill](../.agents/skills/audit-ai-cli-providers/SKILL.md). Its optional T3 reference check uses a separate checkout and dependencies, outside regular development and CI.

## Build and verification

Run focused tests during development. For shared Rust changes, run `cargo fmt --all -- --check`, `cargo clippy --locked --workspace --all-targets -- -D warnings`, and `cargo test --locked --workspace` in `conn/`. Use the app's own commands for app changes. Verify desktop panel changes in the packaged app as well as in the panel. Keep evidence of user-visible changes with the review.

Use Linux feature Instances for docs and Linux checks. For Desktop and iPhone builds, use the [VMPal clone and host-signing procedure](../monorepo/README.md#builds-and-releases). Create a simulator in the disposable clone, pass its UDID to each iOS build or test, and delete it afterwards.

Use a separate state directory and disposable projects for server tests. Never start a test server on an installed server's database, pairing credentials or provider accounts. Track the processes you start and stop only those processes. Keep user state and build products out of Git.

Use a separate worktree for concurrent work. Do not force-push main. Open a pull request only when asked. Explain the problem, the change and how you verified it. Keep plans, scratch files and review screenshots out of the source tree.

### Build and disk hygiene

Follow [rust-build-hygiene](.agents/skills/rust-build-hygiene/SKILL.md) before any `cargo` run, on every build machine. Each host's free-disk floor, Rust builder concurrency cap, shared targets and disk guard live in that host's configuration and in Recall, not here. A task instance has no Recall access. There, use the container's own `CARGO_BUILD_JOBS` and runtime limits instead.

**Build output.** Check free disk before each cargo build and stop under the host's floor. Use `CARGO_INCREMENTAL=0` for one-shot check, clippy and test runs. Don't run `--release` builds outside `tools/check.sh` and release scripts, and afterwards run `cargo clean --release` only on a private target you own, never on a shared `CARGO_TARGET_DIR`. Remove your own target when your branch merges or you go idle. When you seed a target by copying, keep its `CACHEDIR.TAG`. In a shared target, touch changed sources before you build and check the test count.

Stay within the host's concurrency cap. Never clear another checkout's target or a shared build cache. Enable only the features you use. Change Cargo profiles and `.cargo/config.toml` only in a dedicated PR. When you find a new build or disk pitfall, update the skill in a PR.
