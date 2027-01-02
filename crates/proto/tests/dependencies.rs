use orbit_proto::dependencies::{
    Ecosystem, Installed, Inventory, Lockfile, Manifest, Observed, Package,
};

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

/// Whether `bytes` prove each package to be of the public registry.
fn public(file: Lockfile, bytes: &[u8]) -> Vec<(String, bool)> {
    let inventory = Inventory::from_lockfiles([(file, file.parse(bytes).unwrap())]);
    let packages = inventory.packages.iter();
    packages
        .map(|package| (package.name.clone(), inventory.is_public(package)))
        .collect()
}

#[test]
fn real_locks_prove_the_public_registry_except_those_of_pnpm() {
    for (file, bytes) in [
        (Lockfile::Composer, COMPOSER),
        (Lockfile::Cargo, CARGO),
        (Lockfile::Npm, NPM),
        (Lockfile::Bun, BUN),
        (Lockfile::BunBinary, BUN_BINARY),
        (Lockfile::BunBinary, BUN_BINARY_V2),
    ] {
        let packages = public(file, bytes);
        assert!(packages.iter().all(|(_, public)| *public), "{packages:?}");
    }
    // pnpm names no registry, so a private one looks the same.
    assert!(
        public(Lockfile::Pnpm, PNPM)
            .iter()
            .all(|(_, public)| !public)
    );
}

#[test]
fn a_package_of_another_registry_stays_listed_and_is_not_verified() {
    let composer = br#"{"packages":[
        {"name":"a/private","version":"1.0.0","notification-url":"https://repo.customer.example/downloads/"},
        {"name":"b/silent","version":"1.0.0"},
        {"name":"c/public","version":"1.0.0","notification-url":"https://packagist.org/downloads/"},
        {"name":"drupal/public","version":"1.0.0","notification-url":"https://packages.drupal.org/8/downloads"}
    ]}"#;
    let cargo = br#"
        version = 4
        [[package]]
        name = "a-private"
        version = "1.0.0"
        source = "registry+https://registry.customer.example/index"
        [[package]]
        name = "b-sparse"
        version = "1.0.0"
        source = "sparse+https://index.crates.io.customer.example/"
        [[package]]
        name = "c-public"
        version = "1.0.0"
        source = "sparse+https://index.crates.io/"
    "#;
    let npm = br#"{"lockfileVersion":3,"packages":{
        "node_modules/a-private":{"version":"1.0.0","resolved":"https://registry.npmjs.org.customer.example/a.tgz"},
        "node_modules/b-silent":{"version":"1.0.0"},
        "node_modules/c-public":{"version":"1.0.0","resolved":"https://registry.npmjs.org/c-public/-/c-public-1.0.0.tgz"}
    }}"#;
    let pnpm = br#"
lockfileVersion: '9.0'
packages:
  a-private@1.0.0:
    resolution: {integrity: sha512-a, tarball: https://registry.customer.example/a.tgz}
  b-silent@1.0.0:
    resolution: {integrity: sha512-b}
  c-public@1.0.0:
    resolution: {integrity: sha512-c, tarball: https://registry.npmjs.org/c-public/-/c-public-1.0.0.tgz}
"#;
    let bun = br#"{"lockfileVersion":1,"packages":{
        "a-private":["a-private@1.0.0","https://registry.customer.example/a.tgz",{},"sha512-a"],
        "b-silent":["b-silent@1.0.0"],
        "c-public":["c-public@1.0.0","",{},"sha512-c"]
    }}"#;
    for (file, bytes) in [
        (Lockfile::Composer, &composer[..]),
        (Lockfile::Cargo, cargo),
        (Lockfile::Npm, npm),
        (Lockfile::Pnpm, pnpm),
        (Lockfile::Bun, bun),
    ] {
        let packages = public(file, bytes);
        let verified: Vec<_> = packages.iter().map(|(_, public)| *public).collect();
        assert_eq!(verified[..3], [false, false, true], "{packages:?}");
    }
}

#[test]
fn one_unverified_source_is_enough_and_an_older_agent_verifies_nothing() {
    let npm = |resolved: &str| {
        let lock = format!(
            r#"{{"lockfileVersion":3,"packages":{{"node_modules/same":{{"version":"1.0.0","resolved":"{resolved}"}}}}}}"#
        );
        Lockfile::Npm.parse(lock.as_bytes()).unwrap()
    };
    let inventory = Inventory::from_lockfiles([
        (
            Lockfile::Npm,
            npm("https://registry.npmjs.org/same/-/same-1.0.0.tgz"),
        ),
        (
            Lockfile::Bun,
            npm("https://registry.customer.example/same.tgz"),
        ),
    ]);
    assert_eq!(identities(&inventory.packages), [("same", "1.0.0")]);
    assert!(!inventory.is_public(&inventory.packages[0]));

    let older: Inventory = serde_json::from_str(
        r#"{"lockfiles":["Cargo.lock"],"packages":[{"ecosystem":"cargo","name":"itoa","version":"1.0.15"}]}"#,
    )
    .unwrap();
    assert_eq!(older.packages[0].ecosystem, Ecosystem::Cargo);
    assert!(!older.is_public(&older.packages[0]));
}

#[test]
fn a_large_lock_without_registries_still_fits_the_reply() {
    let mut lock = "lockfileVersion: '9.0'\npackages:\n".to_owned();
    for index in 0..8_000 {
        lock.push_str(&format!(
            "  '@example/module-{index:04}@1.0.0':\n    resolution: {{integrity: sha512-fixture}}\n"
        ));
    }
    let locked = Lockfile::Pnpm.parse(lock.as_bytes()).unwrap();
    let inventory = Inventory::from_lockfiles([(Lockfile::Pnpm, locked)]);
    assert!(inventory.fits_reply());
    let json = serde_json::to_string(&inventory).unwrap();
    assert!(json.len() < 750_000, "{}", json.len());
    assert_eq!(json.matches("@example/module-0000").count(), 1);
    let read: Inventory = serde_json::from_str(&json).unwrap();
    assert_eq!(read, inventory);
    assert_eq!(read.packages.len(), 8_000);
    assert!(read.packages.iter().all(|package| !read.is_public(package)));
}

#[test]
fn what_is_installed_is_told_apart_from_what_is_locked() {
    let lock = Lockfile::Composer.parse(COMPOSER).unwrap();
    let inventory = Inventory::from_lockfiles([(Lockfile::Composer, lock)]);
    let record = br#"{"packages":[
        {"name":"psr/log","version":"3.0.2","notification-url":"https://packagist.org/downloads/"},
        {"name":"acme/local","version":"1.0.0"}
    ],"dev":false,"dev-package-names":[]}"#;
    let manifest = Manifest::Composer;
    let installed = Installed::of(manifest, &inventory, manifest.parse(record).unwrap());
    assert_eq!(installed.manifest, "vendor/composer/installed.json");
    assert_eq!(identities(&installed.missing), [("psr/container", "2.0.2")]);
    assert_eq!(identities(&installed.extra), [("acme/local", "1.0.0")]);
    // npm and pnpm keep a lockfile of what they installed.
    for (manifest, bytes) in [(Manifest::Npm, NPM), (Manifest::Pnpm, PNPM)] {
        let packages = manifest.parse(bytes).unwrap();
        assert_eq!(packages.len(), 4, "{manifest:?}");
        // Without a lockfile all of it is extra.
        let installed = Installed::of(manifest, &Inventory::from_lockfiles([]), packages.clone());
        assert_eq!((installed.missing, installed.extra), (vec![], packages));
        assert_eq!(manifest.parse(b"secret-fixture"), None);
    }
}

#[test]
fn an_older_agent_leaves_unknown_what_it_does_not_tell() {
    let older: Inventory =
        serde_json::from_str(r#"{"lockfiles":["Cargo.lock"],"packages":[],"registries":true}"#)
            .unwrap();
    assert_eq!(older.observed, None);
    let partly: Inventory =
        serde_json::from_str(r#"{"lockfiles":[],"packages":[],"observed":{}}"#).unwrap();
    assert_eq!(partly.observed, Some(Observed::default()));
    // Without it the answer is the one that an older Hub reads.
    let json = serde_json::to_value(&older).unwrap();
    assert_eq!(
        json.as_object().unwrap().keys().collect::<Vec<_>>(),
        ["lockfiles", "packages", "registries"]
    );
}

#[test]
fn what_is_installed_goes_before_the_lockfiles_do_when_a_reply_is_full() {
    let package = |index: usize| Package {
        ecosystem: Ecosystem::Npm,
        name: format!("@example/{}-{index}", "x".repeat(60)),
        version: "1.0.0".into(),
        unverified: false,
    };
    let mut inventory =
        Inventory::from_lockfiles([(Lockfile::Npm, (0..5_000).map(package).collect())]);
    inventory.observed = Some(Observed {
        commit: Some("a".repeat(40)),
        release: None,
        installed: vec![Installed::of(Manifest::Npm, &inventory, Vec::new())],
        absent: vec![Manifest::Composer.path().to_owned()],
        gone: vec![Manifest::Composer.folder().to_owned()],
    });
    assert!(!inventory.fits_reply());
    let bounded = inventory.clone().bounded();
    assert!(bounded.fits_reply());
    assert_eq!(bounded.packages, inventory.packages);
    let observed = bounded.observed.unwrap();
    assert_eq!(observed.commit, Some("a".repeat(40)));
    assert!(observed.installed.is_empty());
    // What it leaves out is not proven to be gone.
    assert_eq!(observed.absent, [Manifest::Composer.path()]);
    assert_eq!(observed.gone, [Manifest::Composer.folder()]);
}
