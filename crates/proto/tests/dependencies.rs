use orbit_proto::dependencies::{Inventory, Lockfile, Package};

const COMPOSER: &[u8] = include_bytes!("fixtures/dependencies/composer.lock");
const CARGO: &[u8] = include_bytes!("fixtures/dependencies/Cargo.lock");
const NPM: &[u8] = include_bytes!("fixtures/dependencies/package-lock.json");
const PNPM: &[u8] = include_bytes!("fixtures/dependencies/pnpm-lock.yaml");
const BUN: &[u8] = include_bytes!("fixtures/dependencies/bun.lock");
const BUN_BINARY: &[u8] = include_bytes!("fixtures/dependencies/bun.lockb");
const BUN_BINARY_V2: &[u8] = include_bytes!("fixtures/dependencies/bun-v2.lockb");

fn identities(packages: &[Package]) -> Vec<(&str, &str)> {
    packages
        .iter()
        .map(|p| (p.name.as_str(), p.version.as_str()))
        .collect()
}

#[test]
fn scans_real_composer_and_cargo_locks() {
    let composer = Lockfile::Composer.parse(COMPOSER).unwrap();
    assert_eq!(
        identities(&composer),
        [("psr/container", "2.0.2"), ("psr/log", "3.0.2")]
    );
    let cargo = Lockfile::Cargo.parse(CARGO).unwrap();
    assert_eq!(identities(&cargo), [("itoa", "1.0.15"), ("ryu", "1.0.20")]);
}

#[test]
fn javascript_managers_agree_on_scopes_aliases_and_multiple_versions() {
    let expected = [
        ("@types/is-number", "7.0.5"),
        ("escape-string-regexp", "5.0.0"),
        ("is-number", "6.0.0"),
        ("is-number", "7.0.0"),
    ];
    let mut files = Vec::new();
    for (file, bytes) in [
        (Lockfile::Npm, NPM),
        (Lockfile::Pnpm, PNPM),
        (Lockfile::Bun, BUN),
        (Lockfile::BunBinary, BUN_BINARY),
    ] {
        let packages = file.parse(bytes).unwrap();
        assert_eq!(identities(&packages), expected, "{file:?}");
        files.push((file, packages));
    }
    assert_eq!(
        identities(&Lockfile::BunBinary.parse(BUN_BINARY_V2).unwrap()),
        expected
    );
    assert_eq!(
        identities(&Inventory::from_lockfiles(files).packages),
        expected
    );
}

#[test]
fn malformed_locks_fail_without_returning_their_contents() {
    for file in Lockfile::ALL {
        let error = file.parse(b"corrupt-private-data").unwrap_err().to_string();
        assert!(error.starts_with(file.name()));
        assert!(!error.contains("corrupt-private-data"));
    }
    assert!(Lockfile::Cargo.parse(b"").is_err());
    for end in 0..2_295 {
        assert!(Lockfile::BunBinary.parse(&BUN_BINARY[..end]).is_err());
    }
}

#[test]
fn legacy_javascript_locks_keep_nested_versions_and_discard_peer_suffixes() {
    let npm = br#"{
        "lockfileVersion":1,"dependencies":{"outer":{"version":"1.0.0",
        "dependencies":{"is-number":{"version":"6.0.0"},"alias":{"version":"npm:is-number@7.0.0"}}}}}
    "#;
    assert_eq!(
        identities(&Lockfile::Npm.parse(npm).unwrap()),
        [
            ("is-number", "6.0.0"),
            ("is-number", "7.0.0"),
            ("outer", "1.0.0")
        ]
    );
    let pnpm = br#"
lockfileVersion: 5.4
packages:
  /@scope/pkg/1.0.0_peer@2.0.0:
    resolution: {integrity: sha512-example}
"#;
    assert_eq!(
        identities(&Lockfile::Pnpm.parse(pnpm).unwrap()),
        [("@scope/pkg", "1.0.0")]
    );
}
