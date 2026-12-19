//! Which Vault builds Conn trusts follows Conn's own signature, not the Cargo profile.
//!
//! `dev-daily` (Nick's daily `Conn.app`) and local `bundle-app.sh release` bundles build without
//! debug assertions but are signed without Hardened Runtime, so they must still trust a
//! development-signed Debug Vault. Run this file under each profile, for example
//! `cargo test -p conn-vault-xpc --test signing --profile dev-daily`.
#![cfg(target_os = "macos")]
#![expect(clippy::unwrap_used, reason = "test setup")]

use std::path::Path;
use std::process::Command;

use conn_vault_xpc::fixture::is_release_signed;
use conn_vault_xpc::trusts_development_vault;

#[test]
fn an_unhardened_build_trusts_a_development_vault_in_any_profile() {
    let exe = std::env::current_exe().unwrap();
    assert!(
        !is_release_signed(&exe),
        "this test binary is not a release build"
    );
    assert!(
        trusts_development_vault(),
        "debug_assertions = {}: an unhardened Conn must reach a Debug Vault",
        cfg!(debug_assertions)
    );
}

fn codesign(args: &[&str], path: &Path) -> String {
    let output = Command::new("codesign")
        .args(args)
        .arg(path)
        .output()
        .unwrap();
    assert!(output.status.success(), "codesign {args:?}: {output:?}");
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn hardened_runtime_alone_is_not_a_release_build() {
    let dir = tempfile_dir();
    let copy = dir.join("hardened-adhoc");
    std::fs::copy(std::env::current_exe().unwrap(), &copy).unwrap();
    codesign(&["--force", "--sign", "-", "--options", "runtime"], &copy);
    let details = codesign(&["-dv"], &copy);
    assert!(
        details.contains("runtime"),
        "the copy is hardened: {details}"
    );
    assert!(
        !is_release_signed(&copy),
        "ad-hoc stays a development build"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_app_store_signature_without_hardened_runtime_is_not_a_release_build() {
    // Xcode (needed to build this crate) is App Store signed without Hardened Runtime.
    let xcode = Path::new("/Applications/Xcode.app/Contents/MacOS/Xcode");
    if !xcode.exists() {
        return;
    }
    assert!(
        !is_release_signed(xcode),
        "Hardened Runtime is required too"
    );
}

fn tempfile_dir() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("conn-vault-xpc-signing-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
