//! Live proof of the persistent CEF host on real Chromium: one `conn-cef-host --backend cef`
//! session (its browser, GPU and renderer processes), driven through `conn_web::proxy`.
//!
//! The suite is opt-in. Without the pinned CEF runtime it reports itself skipped and passes,
//! unless `CONN_REQUIRE_CEF_HOST_LIVE=1`: then a missing runtime, a failed start, a timeout or any
//! skipped scenario fails the run.
//!
//! ```text
//! CARGO_INCREMENTAL=0 CONN_REQUIRE_CEF_HOST_LIVE=1 cargo test --locked --offline \
//!     -p conn-cef-host --test live_cef
//! ```
//!
//! macOS only (see `live_cef/macos.rs`); elsewhere this binary does nothing.

#[cfg(target_os = "macos")]
#[path = "live_cef/macos.rs"]
mod macos;

fn main() {
    #[cfg(target_os = "macos")]
    macos::main();
}
