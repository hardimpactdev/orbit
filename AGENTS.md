# Orbit Monorepo

This file is a map. Read the `AGENTS.md` in the folder of the project you change. `bin/docs-impact --paths <path>` names the page that owns a path; read the section that covers the behaviour you change.

| Change | Folder and rules | One test |
| --- | --- | --- |
| Gateway | `apps/gateway` | `vendor/bin/pest <file>` |
| CLI | `apps/cli` | `vendor/bin/pest <file>` |
| PHP SDK | `packages/php-sdk` | `vendor/bin/pest <file>` |
| Web app | `apps/web` | `bun run test:unit <file>`, or `test:browser` for `tests/browser` |
| Node agent | `apps/agent` | `scripts/check-crates test --locked <name>` |
| Desktop app | `apps/desktop` | none: Clippy and `bun run dev`, per its `AGENTS.md` |
| Docs | `docs/`; skill `writing-documentation` | `composer docs-lint` from the root |
| Docs tooling | `apps/docs` | `vendor/bin/pest <file>` |
| Swamp workflow | `swamp/`; skill `swamp-flow` | [Swamp tests](.agents/skills/swamp-flow/SKILL.md#swamp-tests) |
| Ansible phase | `swamp/ansible`; skill `ansible-phase` | as Swamp |
| Agent instructions | `AGENTS.md`, `.agents/skills` | ask a new `claude -p` session |

Run Pest, Bun and Cargo from the project folder. A command's flow starts at its chart, `docs/cli/<family>/<command>.mmd`; skill `preparing-commands`. Before you push a change under `swamp/`, run `bin/swamp-shape-gate`. A Gateway extension follows [Add a plug-in point](docs/reference/extensions.md#add-a-plug-in-point). Check a library API you are unsure of in its installed source under `vendor/` or `node_modules/`. Keep detailed tool procedures in references, and add a page only when it has lasting value.

## Build a feature end to end first

Build and prove every feature end to end in one Orbit container, a task copy with its nested fleet when the feature touches the fleet, before any PR opens. Then ship it in one PR. See [Build a feature in one copy](docs/reference/tasks.md#build-a-feature-in-one-copy).

## Rust builds and disk use

Follow these practices wherever you build a Rust workspace in this repo, including Nick's Mac, Beast, Sabre and Shark.

- Set `CARGO_BUILD_JOBS=2` for builds and tests. Keep a separate `target/` for each checkout or Instance so worktrees cannot reuse stale crates. Enable only the features you use. Build locally with `--release` only when the task needs a release binary.
- On Beast, Sabre and Shark, migration agents clean their Orbit Instance's `target/` when their branch or Instance is finished. Before any Cargo cleanup (teardown, local release-build cleanup, or cleanup after `rustup update`), run `cargo metadata --no-deps --format-version 1` from the same workspace directory and with the same Cargo configuration (environment and `--config` flags) as the cleanup command. Its `target_directory` and `build_directory` include environment and Cargo config overrides for that workspace.
- Run `cargo clean --workspace` or `cargo clean --release` from that same directory and configuration only if both reported directories belong exclusively to the checkout or Instance being cleaned up. If either is shared, remove only checkout-owned output, such as that workspace's own `target/`. Leave shared caches to their owner.
- After `rustup update`, uninstall unused toolchains with `rustup toolchain uninstall <toolchain>`. See [Managing Cargo build artifacts and disk space](https://laravel.com/rust/docs/development#managing-cargo-build-artifacts-and-disk-space).

## Quality bar

- Fix the root cause from first principles. Add no fallback, compatibility path, or legacy branch.
- Keep one rule in one place.
- Keep an Operation's logic in the Gateway. The Rust executor holds only primitives on one host resource ([Primitives](docs/reference/executor.md#primitives)). Never port an Operation, one of its steps, or a Swamp phase into an executor action.
- Guard against a race or crash window only when the [reviewer rule](docs/reference/tasks.md#the-reviewer-rule) and its impact bar would block on it.
- Every behaviour change has a test that fails without it. The documentation changes with the code.

This bar guides the implementer. The [reviewer rule](docs/reference/tasks.md#the-reviewer-rule) alone says what blocks a review, and it wins over this bar.

## Checks and resources

In an Orbit task, run the tests that cover the change in each changed project. Before you hand off, run the Project's task check (`bin/task-check` for Orbit) and fix what it reports. Do not run `composer check` or `bin/review-check`: the task check and CI cover them. Outside a task, follow [Work outside a task](docs/contributor-guide.md#work-outside-a-task).

Direct user instructions take precedence over repository rules. Platform and safety requirements still apply.
