//! Propagates the compile-time official release build marker and, with the `cef` feature, compiles
//! the macOS AppKit and early malloc-zone shims the embedded CEF browser needs.

const OFFICIAL_RELEASE_ENV: &str = "CONN_WEB_OFFICIAL_RELEASE";

fn main() {
    println!("cargo:rerun-if-changed=native/appkit_hooks.m");
    println!("cargo:rerun-if-changed=native/early_malloc_zone.c");
    println!("cargo:rerun-if-env-changed={OFFICIAL_RELEASE_ENV}");
    println!("cargo:rustc-check-cfg=cfg(conn_web_official_release)");

    // Every build, with or without CEF: the host IPC's socket name and peer authentication
    // depend on it.
    if let Some(raw) = std::env::var_os(OFFICIAL_RELEASE_ENV) {
        match raw.to_str() {
            Some("1") => println!("cargo:rustc-cfg=conn_web_official_release"),
            Some("" | "0") => {}
            _ => panic!("{OFFICIAL_RELEASE_ENV} must be unset, \"0\", or \"1\" (got {raw:?})"),
        }
    }

    // The native shims and the frameworks they need belong to the embedded runtime only. The host
    // IPC links its own frameworks (`CoreFoundation`, `Security`) in `src/ipc/sys.rs`.
    let cef = std::env::var_os("CARGO_FEATURE_CEF").is_some();
    let is_macos = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos");
    if cef && is_macos {
        cc::Build::new()
            .file("native/appkit_hooks.m")
            .flag("-fobjc-arc")
            .compile("conn_web_appkit");
        cc::Build::new()
            .file("native/early_malloc_zone.c")
            .warnings(true)
            .extra_warnings(true)
            .compile("conn_web_early_zone");
        println!("cargo:rustc-link-lib=framework=AppKit");
        println!("cargo:rustc-link-lib=framework=CoreFoundation");
        println!("cargo:rustc-link-lib=framework=Foundation");
    }
}
