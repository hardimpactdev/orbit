# Agent setup audit (old Orbit -> Orbit Omega)

Inventory of every agent setup file, MCP config, Boost config, and skill in the old Orbit repo (`/Users/nckrtl/apps/orbit-omega-src-main`, commit `588b50cf5c3e`), plus user-level skills checked in `/Users/nckrtl/.claude/skills` and `/Users/nckrtl/.agents/skills`.

Absent in the old repo: `.cursor/`, `.claude/settings.json`, `.claude/commands/`, `.claude/agents/`, `boost.json`, and `.ai/`.

## Judgement table

| File | Decision | Reason | What was done |
| --- | --- | --- | --- |
| `AGENTS.md` | Keep, adapt | Most of it maps old PHP/Bun/CLI/task-copy projects, but the root-cause quality bar and Gateway-vs-executor boundary still apply. | Kept Omega's existing lines and added concise quality bar, Rust build/test/lint commands, and Mintlify checks in `AGENTS.md`. |
| `CLAUDE.md` (symlink -> `AGENTS.md`) | Keep, adapt | Claude Code reads `CLAUDE.md`; an `@AGENTS.md` include keeps one source of truth without relying on symlinks. | Created `CLAUDE.md` containing `@AGENTS.md`. |
| `apps/agent/AGENTS.md` (+ `CLAUDE.md` symlink) | Keep, adapt | Old SSH command mode, `/etc/orbit` paths, and `scripts/check-crates` are gone, but executor primitives, secret hygiene, and Cargo checks still apply. | Distilled the primitives boundary, secret hygiene, and Cargo commands into root `AGENTS.md`. |
| `apps/agent/REVIEW.md` | Drop | Point-in-time ADR 0267 slice B1 review report for old `orbit-agent`. | Not copied; its underlying BeautifulRust rules are installed as skills instead. |
| `apps/agent/clippy.toml` & `apps/agent/Cargo.toml` (`[workspace.lints]`) | Keep, adapt | BeautifulRust's clippy and workspace lint config is valuable for all-Rust Omega. | Flagged for Nick and the Cargo owner (`Cargo.toml` and root `clippy.toml` are outside our allowed paths in this shared checkout). |
| `apps/gateway/AGENTS.md` (+ `CLAUDE.md` symlink) | Drop | Laravel 13, PHP strict types, Pest, Horizon, WireGuard middleware, and Eloquent rules; Omega's Gateway is Rust (`axum`, SQLite WAL, NATS). | Not copied. |
| `apps/cli/AGENTS.md` (+ `CLAUDE.md` symlink) | Drop | Laravel Zero 13 CLI rules; Omega has no CLI. | Not copied. |
| `packages/php-sdk/AGENTS.md` (+ `CLAUDE.md` symlink) | Drop | Saloon 4 PHP SDK rules; Omega has no PHP SDK. | Not copied. |
| `apps/web/AGENTS.md` (+ `CLAUDE.md` symlink) | Drop | Old `apps/web` Vite/Playwright SPA rules; Omega's UI lives in `hardimpactdev/orbit-omega-panel`. | Not copied. |
| `apps/desktop/AGENTS.md` (+ `CLAUDE.md` symlink) | Drop | Tauri 2 shell around `apps/web`; does not exist in Omega. | Not copied. |
| `apps/docs/AGENTS.md` (+ `CLAUDE.md` symlink) | Drop | PHP/Composer docs linter and context generator; Omega uses Mintlify CLI directly. | Not copied. |
| `swamp/AGENTS.md` (+ `CLAUDE.md` symlink) | Drop | Links only to old-repo files (`swamp-shape.md`, CLI charts, `bin/swamp-shape-gate`) that do not exist in Omega; revisit if `swamp/` grows beyond bootstrap. | Not copied. |
| `.claude/skills` (symlink -> `../.agents/skills`) | Keep as is | Lets Claude Code (`.claude/skills`) and Codex/other agents (`.agents/skills`) share one canonical skill directory. | Created `.claude/skills` symlink pointing to `../.agents/skills`. |
| `.mcp.json` | Drop | Only registers `orbit-gateway-boost` (`php apps/gateway/artisan boost:mcp`). | Not copied. |
| `.codex/config.toml` | Drop | Only registers `mcp_servers.orbit-gateway-boost` (Laravel Boost). | Not copied. |
| `.codex/environments/environment.toml` | Drop | Runs `bin/bootstrap` (old PHP/Composer/Bun bootstrap), which does not exist in Omega. | Not copied. |
| `apps/gateway/config/boost.php` (and `laravel/boost` in `composer.json`) | Drop | Laravel Boost MCP tool/prompt config; Omega has no Laravel or PHP. | Not copied. |
| `.agents/skills/writing-documentation/` (`SKILL.md`, `templates/adr.md`) | Keep, adapt | Omega has a Mintlify docs site under `docs/`, and the prose, structure, headings, and unslop rules are stack-agnostic; Composer docs scripts and PHP ADR tooling are gone. | Copied and adapted `.agents/skills/writing-documentation/SKILL.md` for `docs/docs.json`, `docs/openapi.json`, and `npx mint validate` / `npx mint broken-links`; dropped PHP-coupled `templates/adr.md`. |
| `.agents/skills/grill-with-docs/` (`SKILL.md`, `agents/openai.yaml`) | Keep, adapt | Short, stack-agnostic design-before-code interview workflow that pairs with `writing-documentation`. | Copied and adapted `.agents/skills/grill-with-docs/SKILL.md` and `agents/openai.yaml` for Orbit Omega, dropping the CLI standard link. |
| `.agents/skills/reviewing-pull-requests/` (`SKILL.md`, `agents/openai.yaml`, `references/test-audit*.md`, `references/test-self-check.md`) | Drop | Built around old task copies, nested-fleet proofs, CLI/web verification, and PHP/Pest/Boost test audits; conflicts with Omega's direct-on-machine loop, and `rust-review` covers Rust code review. | Not copied; flagged for Nick in case a slim Omega PR-review or Rust test-audit skill is wanted later. |
| `.agents/skills/designing-cli-commands/` (`SKILL.md`, `templates/adoption-record.md`) | Drop | CLI UX standard, prompts, and `apps/cli` fixtures; Omega has no CLI. | Not copied. |
| `.agents/skills/verifying-cli-output/` (`SKILL.md`, `references/recorder.md`, `scripts/*`) | Drop | PTY terminal recorder (`pyte`) for Laravel Prompts CLI checks; Omega has no CLI. | Not copied. |
| `.agents/skills/preparing-commands/` (`SKILL.md`) | Drop | Stage 1 of the old CLI command pipeline (`docs/cli/*.mmd`, `swamp/proof/*.cases.yaml`, Composer docs scripts); Omega has no CLI or command pipeline. | Not copied. |
| `.agents/skills/developing-commands/` (`SKILL.md`) | Drop | Old task-copy / nested-fleet / CLI / Swamp command delivery pipeline. | Not copied. |
| `.agents/skills/verifying-commands/` (`SKILL.md`) | Drop | Nested-fleet `orbit proof` runner on PHP-FPM/Horizon/Swamp task copies; Omega has no CLI or task copies, and proofs come later. | Not copied. |
| `.agents/skills/flow-tighten/` (`SKILL.md`) | Drop | Critiques `docs/cli/<family>/<command>.mmd` CLI flow charts and Swamp shape steps. | Not copied. |
| `.agents/skills/verifying-web-ui/` (`SKILL.md`) | Drop | Playwright screenshot workflow (`bin/web-verify`) for old `apps/web`. | Not copied. |
| `.agents/skills/orbit-tasks/` (`SKILL.md`, `references/brief-examples.md`) | Drop | Policy for old Gateway Tasks engine, subtasks, and task copies. | Not copied. |
| `.agents/skills/swamp-flow/` (`SKILL.md`) | Drop | Tied to old CLI charts, Gateway admission/projection, `bin/swamp-shape-gate`, `bin/ci-units`, and task-copy proofs; Omega's `swamp/` is only node bootstrap for now. | Not copied. |
| `.agents/skills/ansible-phase/` (`SKILL.md`) | Drop | Rules for `swamp/ansible/` playbooks and nested-fleet proofs; Omega uses Rust in `crates/agent` and has no Ansible phases. | Not copied. |
| `.agents/swamp-upstream/` (`README.md`, `managed-section.md`, `swamp-source.json`, `skills/swamp*`) | Drop | 107 files (1.3 MB) of generic Swamp CLI docs; matches Omega's pinned `swampVersion: 20261114.210101.0`, but left out to keep Omega lean while `swamp/` only holds node bootstrap. | Not copied; flagged for Nick to decide if on-demand vendored Swamp reference docs are worth the 107 files. |
| BeautifulRust (`morganlinton/BeautifulRust`, referenced by old ADR 0267 P9 and `apps/agent/REVIEW.md`) | Keep as is | Old repo adopted BeautifulRust's `rust-best-practices`, `rust-review`, and `rust-port` rules for Rust, without vendoring the skill files into `.agents/skills/`. Directly valuable for all-Rust Omega. | Installed `rust-best-practices` (with `references/`), `rust-review`, and `rust-port` (with MIT `LICENSE`) from `morganlinton/BeautifulRust@b971843` into `.agents/skills/`. |
| User skill `~/.claude/skills/cleanup-host` (also `~/.agents/skills/cleanup-host`) | Drop | Not referenced by the old repo; already installed globally for the user. | Left at user level. |
| User skill `~/.claude/skills/read` | Drop | Not referenced by the old repo; already installed globally for the user. | Left at user level. |
| User skill `~/.agents/skills/shadcn` | Drop | Not referenced as a skill by the old repo (only appeared as an npm test fixture); Omega has no frontend UI. | Left at user level. |
| User skills `~/.agents/skills/ralph-tui-prd`, `ralph-tui-create-json` | Drop | Not referenced by the old repo; unrelated user-level workflow. | Left at user level. |

## Open decisions for Nick

1. **BeautifulRust lints in Cargo**: Should we copy `[workspace.lints]` from old `apps/agent/Cargo.toml` and `apps/agent/clippy.toml` into Omega's root `Cargo.toml` and `clippy.toml`? (Not touched here because `Cargo.toml` belongs to other agents in this shared checkout.)
2. **`rust-port` skill**: Installed alongside `rust-best-practices` and `rust-review` because Omega rewrites old Orbit behavior in Rust. Confirm if you want to keep it or trim to just `rust-best-practices` + `rust-review`.
3. **Slim PR review / test audit skill**: Dropped old `reviewing-pull-requests` (heavily tied to task copies, CLI, web-verify, and PHP). Once Omega moves past direct-on-machine iteration into PRs, do you want a lightweight Omega review skill alongside `rust-review`?
4. **Swamp upstream docs**: Deferred `.agents/swamp-upstream/` (107 files / 1.3 MB, matching `swampVersion: 20261114.210101.0`) to keep Omega lean while `swamp/` is just node bootstrap. Copy it over as on-demand reference docs, or skip it?
