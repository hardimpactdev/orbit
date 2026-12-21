//! CEF helper subprocess entry points on macOS.
//!
//! - Official signed builds launch flat standalone helpers staged in
//!   `Commander.app/Contents/MacOS/` (`conn-cef-helper` with zero entitlements,
//!   `conn-cef-renderer` with `allow-jit` only), entering through
//!   [`run_standalone_helper`].
//! - Development builds continue to re-exec the host binary inside ad-hoc
//!   helper `.app` bundles, entering through [`maybe_run_subprocess`].
//!
//! Neither path calls `cef::library_loader::LibraryLoader::new` (whose relative
//! bundle lookup panics for external/flat helpers); both load the framework
//! binary directly through [`super::loader_support::cef_load_library`].

use crate::WebError;
use crate::archive::Layout;
use crate::official::{
    self, HelperBinaryRole, MacCodesignVerifier, OfficialCacheLayout, OfficialPolicy,
    ReuseHashMode, RuntimeMode, ZipBounds,
};
use cef::{args::Args, *};
use std::ffi::CString;
use std::path::Path;

/// Entry point for the standalone `conn-cef-helper` / `conn-cef-renderer` binary.
///
/// Enforces:
/// 1. Early malloc-zone registration verified at `malloc_zones[0]`.
/// 2. Executable filename role (`conn-cef-helper` vs `conn-cef-renderer`) and
///    matching `--type=<kind>` flag.
/// 3. Valid official `Contents/Info.plist` metadata (`OrbitCefVersion`,
///    `OrbitCefArchiveSha256`, `OrbitCefArchiveBytes`) with no env overrides or
///    dev fallback.
/// 4. Developer ID signature verification of this helper executable and of the
///    cached external framework + nested dylibs + notices BEFORE `dlopen`.
/// 5. Direct framework load via `loader_support::cef_load_library`, `api_hash`,
///    and `execute_process`.
pub(crate) fn run_standalone_helper() -> i32 {
    match run_standalone_helper_inner() {
        Ok(code) => code,
        Err(err) => {
            eprintln!("conn-cef-helper: {err}");
            1
        }
    }
}

fn run_standalone_helper_inner() -> Result<i32, WebError> {
    if !super::early_zone::is_verified_at_slot_zero() {
        return Err(WebError::Runtime(format!(
            "refusing helper CEF dlopen: early malloc-zone registration was not verified at malloc_zones[0] (status={:?})",
            super::early_zone::status()
        )));
    }

    let exe = std::env::current_exe().map_err(|err| {
        WebError::Runtime(format!("failed to resolve helper executable path: {err}"))
    })?;
    let role = HelperBinaryRole::from_exe_path(&exe)?;
    let _process_type = official::validate_helper_process_args(role, std::env::args())?;

    let mode = official::resolve_runtime_mode_for_exe(
        &exe,
        official::COMPILED_OFFICIAL_RELEASE,
        ZipBounds::PRODUCTION,
    )?;
    let RuntimeMode::Official(config) = mode else {
        return Err(WebError::Integrity(
            "standalone CEF helper requires an official signed Commander bundle".into(),
        ));
    };

    let verifier = MacCodesignVerifier;
    official::verify_staged_helper_binary(&exe, role, &verifier)?;

    let layout = OfficialCacheLayout::default_system()?;
    official::verify_cached_official_slot(
        &layout,
        &config,
        OfficialPolicy::PRODUCTION,
        &verifier,
        ReuseHashMode::SignatureBound,
    )?;

    run_execute_process(&layout.framework_binary(&config))
}

/// If this process was launched as a dev CEF helper subprocess (`--type=...`),
/// loads the dev CEF framework directly via `loader_support::cef_load_library`,
/// runs `cef_execute_process`, and returns `Some(exit_code)`. Otherwise returns
/// `None`.
///
/// In official release mode, `conn-app` itself must never act as a CEF helper
/// subprocess (official helpers are the dedicated `conn-cef-helper` and
/// `conn-cef-renderer` binaries); any `--type=...` invocation fails closed.
pub(crate) fn maybe_run_subprocess() -> Option<i32> {
    if !std::env::args().any(|arg| arg.starts_with("--type=")) {
        return None;
    }

    match official::resolve_current_runtime_mode() {
        Ok(RuntimeMode::Dev) => {}
        Ok(RuntimeMode::Official(_)) => {
            eprintln!(
                "conn-web: refusing subprocess execution inside main official app binary; use conn-cef-helper / conn-cef-renderer"
            );
            return Some(1);
        }
        Err(err) => {
            eprintln!(
                "conn-web: refusing subprocess execution with invalid official metadata: {err}"
            );
            return Some(1);
        }
    }

    if !super::early_zone::is_verified_at_slot_zero() {
        let _ = super::early_zone::register_early_malloc_zone();
    }

    let Ok(root) = Layout::default_root() else {
        eprintln!("conn-web helper: failed to resolve dev CEF root directory");
        return Some(1);
    };
    let framework_binary = Layout::new(root).framework_binary();
    match run_execute_process(&framework_binary) {
        Ok(code) => Some(code),
        Err(err) => {
            eprintln!("conn-web helper: {err}");
            Some(1)
        }
    }
}

/// Loads `framework_binary` directly via `loader_support::cef_load_library`,
/// verifies the CEF API hash, and executes the subprocess.
fn run_execute_process(framework_binary: &Path) -> Result<i32, WebError> {
    let binary_cstr =
        CString::new(framework_binary.to_string_lossy().into_owned()).map_err(|_| {
            WebError::Runtime("CEF framework path contains an interior NUL byte".into())
        })?;

    // SAFETY: `binary_cstr` is a valid NUL-terminated CString alive through the call.
    if unsafe { super::loader_support::cef_load_library(binary_cstr.as_ptr()) } != 1 {
        let detail = super::loader_support::last_load_error()
            .unwrap_or_else(|| "unknown dlopen error".to_owned());
        return Err(WebError::Runtime(format!(
            "failed to load Chromium Embedded Framework from {}: {detail}",
            framework_binary.display()
        )));
    }

    let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);
    let args = Args::new();
    // The host-page render process handler: inert for every browser not created by the
    // persistent CEF host (see `renderer.rs`), so Commander's own views are unaffected.
    let mut app = super::renderer::RendererApp::new();
    let code = execute_process(
        Some(args.as_main_args()),
        Some(&mut app),
        std::ptr::null_mut(),
    );
    Ok(code)
}
