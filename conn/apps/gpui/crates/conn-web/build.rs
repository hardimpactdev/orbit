//! Compiles the macOS AppKit and early malloc-zone shims the embedded CEF browser needs,
//! and propagates the compile-time official release build marker.

const OFFICIAL_RELEASE_ENV: &str = "CONN_WEB_OFFICIAL_RELEASE";

fn main() {
    println!("cargo:rerun-if-changed=native/appkit_hooks.m");
    println!("cargo:rerun-if-changed=native/early_malloc_zone.c");
    println!("cargo:rerun-if-env-changed={OFFICIAL_RELEASE_ENV}");
    println!("cargo:rustc-check-cfg=cfg(conn_web_official_release)");

    if let Some(raw) = std::env::var_os(OFFICIAL_RELEASE_ENV) {
        match raw.to_str() {
            Some("1") => println!("cargo:rustc-cfg=conn_web_official_release"),
            Some("" | "0") => {}
            _ => panic!("{OFFICIAL_RELEASE_ENV} must be unset, \"0\", or \"1\" (got {raw:?})"),
        }
    }

    let is_macos = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos");
    if is_macos {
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
