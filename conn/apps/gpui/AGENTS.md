# Conn for Mac (conn-gpui)

Paths here start in `conn/apps/gpui/`. Read [scope](docs/scope.md), [architecture](docs/architecture.md) and [design](docs/design-spec.md) before changing a native surface.

## Workspace & safety constraints

- Keep `conn/crates/` (`conn-client`, `conn-orbit`, `conn-state`, `conn-theme`, `conn-ffi`) GPUI-free so the iPhone app builds on the same Rust core without a window server. Wire types come from `conn/apps/server` (`conn-contract`, `conn-ws`).
- `conn-cef-host` (`tests/dependency_allow_list.rs`) and `conn-panel-service` (`tests/dependency_graph.rs`) enforce strict dependency allowlists; keep GPUI/CEF/UI out of their production graphs.
- `#![forbid(unsafe_code)]` applies to `conn-client`, `conn-orbit`, `conn-state`, `conn-theme`, `conn-assets`, `conn-markdown`, `conn-settings-ui`, `conn-annotations`, `conn-web-proto`, `conn-cef-host`, `conn-panel-service-proto`, `conn-panel-service`, and `conn-panel-device`.
- `unsafe` is permitted only in `conn-app` (AppKit/Metal shims), `conn-panel-browser` (`screen_anchor.rs`), `conn-video` (VideoToolbox FFI, `src/distributed.rs` & `src/event_tap.rs`), `conn-vault-xpc` (`src/mac.rs`, `src/fixture.rs`), `conn-web` (CEF FFI, `src/ipc/`, `src/mac/renderer.rs`), and generated UniFFI scaffolding in `conn-ffi`. Every hand-written `unsafe` block needs a `// SAFETY:` comment (`undocumented_unsafe_blocks = "deny"`).
- Pin `gpui-kit = "=0.9.0"`. Upgrade only intentionally in a dedicated commit. Keep `conn-app`'s `__eh_frame` under 16 MiB ([dev loop](docs/dev-loop.md)).
- No `unwrap()` in production code; no continuously repainting animations; no Tokio runtime on GPUI's main thread (run `conn-client` on a dedicated Tokio runtime and bridge over bounded channels).
- Web-panel hosts can outlive closed tabs. Revoke their Nodes sessions on explicit tab close; switching tabs alone keeps them alive.

## Design & accessibility rules

- Follow `docs/design-spec.md` and `conn/tools/design-labs/lab-gpui`. Read semantic tokens from `conn-theme`; never hardcode hex colors in views.
- **Shell geometry:** 18px window radius, 4px shell inset, separate cards with four 14px corners (`--shell-corner`), one shared fill and a 4px gap of bare outer shell between them, 44px transparent glass header (`--shell-header-height`), macOS traffic lights centered on 44px, no line around a card, a 1×16px divider in the header between two cards side by side, no top highlight.
- **Typography & icons:** `13px` (`text-ui`, `20px` line height) for chrome/tree/controls, `tabular-nums` for aligned numbers, no uppercase section labels. Icons are superheroicons 16/solid mapped through `crates/conn-assets/src/superhero.rs` (do not hand-patch glyphs).
- **Accessibility:** Every new interactive element, card, row or section gets an AX element through `crates/conn-app/src/a11y.rs` (`.id(...)` + `a11y_button` / `a11y_group` / `a11y_tab` / ...) with a stable dotted id and human label. Nest separately selectable controls inside their row's group.

## Build safety

- Follow [Conn build safety](../../AGENTS.md#build-safety).
- Run Conn Server with a disposable `--state-dir`. Track PIDs of every `conn-server` or `conn-gpui` process you launch and stop only those PIDs. Never run `killall` or `pkill`.
- Launch `conn-app` windows or capture screenshots only when the task asks for it.
