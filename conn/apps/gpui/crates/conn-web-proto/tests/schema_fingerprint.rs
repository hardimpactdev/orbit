//! Fails when a wire type changes without a `HOST_PROTOCOL_VERSION` bump, or when the frozen
//! preamble changes at all.
//!
//! The fingerprint is the SHA-256 of the wire modules' source with comments and whitespace
//! normalized away, so documentation edits and reformatting pass and any change to a type, field, variant, serde
//! attribute or limit fails. After changing a wire type: bump `HOST_PROTOCOL_VERSION` in
//! `src/lib.rs` and pin the new `(version, fingerprint)` pair printed by the failing test in
//! `PINNED_SCHEMA` below.

use sha2::{Digest as _, Sha256};
use std::collections::BTreeSet;

/// Versioned wire modules: they change only together with `HOST_PROTOCOL_VERSION`.
const VERSIONED_SOURCES: &[(&str, &str)] = &[
    ("codec.rs", include_str!("../src/codec.rs")),
    ("control.rs", include_str!("../src/control.rs")),
    ("ids.rs", include_str!("../src/ids.rs")),
    ("input.rs", include_str!("../src/input.rs")),
    ("policy.rs", include_str!("../src/policy.rs")),
    ("snapshot.rs", include_str!("../src/snapshot.rs")),
];

/// The frozen preamble: it never changes, whatever the version.
const FROZEN_SOURCES: &[(&str, &str)] = &[("preamble.rs", include_str!("../src/preamble.rs"))];

/// Source files that hold no wire types.
const NON_WIRE_SOURCES: &[&str] = &["lib.rs"];

/// `(HOST_PROTOCOL_VERSION, fingerprint of VERSIONED_SOURCES)`.
const PINNED_SCHEMA: (u32, &str) = (
    3,
    "7838ff5c23f4ec791c48c7b7dd61ed92c3289e078ca956cee3f0190e842e4b80",
);

/// Fingerprint of FROZEN_SOURCES. Never update it.
const FROZEN_PREAMBLE: &str = "6ec8bc4b6b50f5cc795a00f6981de400a6e15186d341d16d4524d01758678cfd";

/// The source without comment lines and without any whitespace, so documentation edits and
/// `rustfmt` reflows leave the fingerprint alone.
fn normalize(source: &str) -> String {
    source
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with("//"))
        .flat_map(str::chars)
        .filter(|c| !c.is_whitespace())
        .collect()
}

fn fingerprint(sources: &[(&str, &str)]) -> String {
    let mut hasher = Sha256::new();
    for (name, source) in sources {
        hasher.update(name.as_bytes());
        hasher.update([0]);
        hasher.update(normalize(source).as_bytes());
        hasher.update([0]);
    }
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[test]
fn wire_schema_changes_bump_the_protocol_version() {
    let actual = (
        conn_web_proto::HOST_PROTOCOL_VERSION,
        fingerprint(VERSIONED_SOURCES),
    );
    assert_eq!(
        (actual.0, actual.1.as_str()),
        PINNED_SCHEMA,
        "the wire schema changed: bump HOST_PROTOCOL_VERSION and pin \
         PINNED_SCHEMA = ({}, \"{}\") (with the bumped version) in tests/schema_fingerprint.rs",
        actual.0,
        actual.1,
    );
}

#[test]
fn frozen_preamble_never_changes() {
    let actual = fingerprint(FROZEN_SOURCES);
    assert_eq!(
        actual, FROZEN_PREAMBLE,
        "src/preamble.rs is frozen across protocol versions; revert the change (got {actual})"
    );
}

#[test]
fn every_source_file_is_classified() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut on_disk = BTreeSet::new();
    for entry in std::fs::read_dir(src).expect("read src") {
        let entry = entry.expect("dir entry");
        assert!(
            entry.file_type().expect("file type").is_file(),
            "wire modules must be flat files in src/ ({:?})",
            entry.path()
        );
        on_disk.insert(entry.file_name().to_string_lossy().into_owned());
    }
    let classified: BTreeSet<String> = VERSIONED_SOURCES
        .iter()
        .chain(FROZEN_SOURCES)
        .map(|(name, _)| *name)
        .chain(NON_WIRE_SOURCES.iter().copied())
        .map(str::to_owned)
        .collect();
    assert_eq!(
        on_disk, classified,
        "add every new source file to VERSIONED_SOURCES, FROZEN_SOURCES or NON_WIRE_SOURCES"
    );
}

#[test]
fn normalization_ignores_comments_and_whitespace_only() {
    let a = "/// doc\npub struct A {\n    // note\n    pub x:   u32,\n}\n";
    let b = "pub struct A {\n pub x: u32,\n}";
    let c = "pub struct A {\n pub x: u64,\n}";
    assert_eq!(
        normalize(a),
        normalize(b),
        "comments and spacing must not matter"
    );
    assert_ne!(
        normalize(b),
        normalize(c),
        "a field type change must matter"
    );
}
