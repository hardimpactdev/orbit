//! Compiles the Swift shim (`swift/`) into a static archive on macOS and links the system Swift
//! runtime from `/usr/lib/swift`, so the app bundles no Swift dylibs. On every other target this
//! script does nothing: the crate then builds its `Unavailable` stub.

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Matches `LSMinimumSystemVersion` in `scripts/bundle-app.sh`.
const MACOS_MIN: &str = "27.0";

fn main() {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let manifest = PathBuf::from(var("CARGO_MANIFEST_DIR"));
    let out = PathBuf::from(var("OUT_DIR"));
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("x86_64") => "x86_64",
        other => fail(&format!("unsupported macOS architecture {other:?}")),
    };

    // The fixture is test-only code: production builds compile the client alone.
    let mut sources = vec![manifest.join("swift/Shim.swift")];
    if env::var_os("CARGO_FEATURE_FIXTURE").is_some() {
        sources.push(manifest.join("swift/Fixture.swift"));
    }
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=swift/Shim.swift");
    println!("cargo:rerun-if-changed=swift/Fixture.swift");

    let sdk = xcrun(&["--sdk", "macosx", "--show-sdk-path"]);
    let swiftc = xcrun(&["--find", "swiftc"]);
    let archive = out.join("libconn_vault_xpc_shim.a");
    let status = Command::new(&swiftc)
        .args(["-emit-library", "-static", "-parse-as-library", "-target"])
        .arg(format!("{arch}-apple-macos{MACOS_MIN}"))
        .arg("-sdk")
        .arg(&sdk)
        .args(["-O", "-module-name", "ConnVaultXpcShim", "-o"])
        .arg(&archive)
        .args(&sources)
        .current_dir(&out)
        .status()
        .unwrap_or_else(|err| fail(&format!("cannot run swiftc: {err}")));
    if !status.success() {
        fail(&format!("swiftc failed ({status})"));
    }

    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=conn_vault_xpc_shim");
    // The shim's autolink entries name the Swift libraries. The toolchain and SDK hold their
    // link stubs; the libraries themselves load from the OS at `/usr/lib/swift`.
    if let Some(bin) = Path::new(&swiftc).parent() {
        println!(
            "cargo:rustc-link-search=native={}",
            bin.join("../lib/swift/macosx").display()
        );
    }
    println!("cargo:rustc-link-search=native={sdk}/usr/lib/swift");
    println!("cargo:rustc-link-search=native=/usr/lib/swift");
    println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");
}

fn var(name: &str) -> String {
    env::var(name).unwrap_or_else(|_| fail(&format!("{name} is not set")))
}

fn xcrun(args: &[&str]) -> String {
    let output = Command::new("xcrun")
        .args(args)
        .output()
        .unwrap_or_else(|err| fail(&format!("cannot run xcrun: {err}")));
    if !output.status.success() {
        fail(&format!("xcrun {args:?} failed ({})", output.status));
    }
    match String::from_utf8(output.stdout) {
        Ok(text) => text.trim().to_owned(),
        Err(_) => fail(&format!("xcrun {args:?} printed non-UTF-8 output")),
    }
}

fn fail(message: &str) -> ! {
    panic!("conn-vault-xpc: {message}")
}
