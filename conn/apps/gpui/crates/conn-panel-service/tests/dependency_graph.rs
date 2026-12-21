//! The service and its protocol link no GPUI and no Chromium: `cargo tree` over their normal and
//! build dependencies, on the macOS target, names neither.

#![expect(clippy::expect_used, reason = "test assertions panic")]

use std::process::Command;

fn graph(package: &str) -> String {
    let manifest = concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.toml");
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let output = Command::new(cargo)
        .args([
            "tree",
            "--locked",
            "--offline",
            "--manifest-path",
            manifest,
            "-p",
            package,
            "--target",
            "aarch64-apple-darwin",
            "--edges",
            "normal,build",
            "--prefix",
            "none",
        ])
        .output()
        .expect("cargo tree");
    assert!(
        output.status.success(),
        "cargo tree: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("utf-8")
}

#[test]
fn neither_crate_links_gpui_or_cef() {
    for package in ["conn-panel-service-proto", "conn-panel-service"] {
        let graph = graph(package);
        assert!(graph.contains(package), "{package} is in its own graph");
        for line in graph.lines() {
            let name = line.split_whitespace().next().unwrap_or_default();
            assert!(
                !(name == "gpui"
                    || name.starts_with("gpui-")
                    || name == "cef"
                    || name == "cef-dll-sys"),
                "{package} links {line}"
            );
            assert!(
                !name.starts_with("conn-app") && !name.starts_with("conn-panel-browser"),
                "{package} links Commander code: {line}"
            );
        }
    }
}
