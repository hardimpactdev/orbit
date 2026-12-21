# conn-web

Embedded Chromium browser runtime (CEF-on-demand) for Conn's Browser panel and `html_render` surfaces.

- **Strategy:** Follow `.refs/threadbear/desktop/web/` (`cef` + `cef-dll-sys` with `features = ["dox"]`, `dlopen` loader in `src/mac/loader.rs`, `offscreen.rs`, `devtools.rs`, pinned CDN archive download on first use).
- **Important:** Do not block Phase 1–4 desktop builds on CEF; keep CEF loading lazy/on-demand.
- **`cef` feature** (on by default until Commander moves to `conn-cef-host`): the embedded runtime (`WebRuntime`, `BrowserView`, `PageControl`), the CEF download and unpacking, the AppKit shims and the `conn-cef-helper` binary. `--no-default-features` links no Chromium and keeps the host IPC (`ipc`), the client proxy (`proxy`), the wire helpers, and official-build verification and paths (`verify_official_cef_host`, `AppChannel`).
