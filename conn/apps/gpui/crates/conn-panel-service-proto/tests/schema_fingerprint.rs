//! Fails when a wire type changes without a `PANEL_SERVICE_PROTOCOL_VERSION` bump, or when the
//! frozen preamble changes at all.
//!
//! The fingerprint is the SHA-256 of the wire modules' source with comment lines and whitespace
//! removed, so documentation edits and reformatting pass and any change to a type, field, variant,
//! serde attribute or limit fails. After changing a wire type: bump
//! `PANEL_SERVICE_PROTOCOL_VERSION` in `src/lib.rs` and pin the new `(version, fingerprint)` pair
//! printed by the failing test in `PINNED_SCHEMA` below.

use sha2::{Digest as _, Sha256};
use std::collections::BTreeSet;

/// Versioned wire modules: they change only together with `PANEL_SERVICE_PROTOCOL_VERSION`.
const VERSIONED_SOURCES: &[(&str, &str)] = &[
    ("codec.rs", include_str!("../src/codec.rs")),
    ("relay.rs", include_str!("../src/relay.rs")),
    ("session.rs", include_str!("../src/session.rs")),
];

/// The frozen preamble: it never changes, whatever the version.
const FROZEN_SOURCES: &[(&str, &str)] = &[("preamble.rs", include_str!("../src/preamble.rs"))];

/// Source files that hold no wire types.
const NON_WIRE_SOURCES: &[&str] = &["lib.rs"];

/// `(PANEL_SERVICE_PROTOCOL_VERSION, fingerprint of VERSIONED_SOURCES)`.
const PINNED_SCHEMA: (u32, &str) = (
    5,
    "15c78771c452119c6622dbf45453e2e18cae136b7d4106784bd365d67ea3c615",
);

/// Fingerprint of FROZEN_SOURCES. Never update it.
const FROZEN_PREAMBLE: &str = "428950171c7e2ac043a29cf39a9bb059ba726c5a90e84e66cc0951810d2b3650";

/// The source without comment lines and without any whitespace.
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
        conn_panel_service_proto::PANEL_SERVICE_PROTOCOL_VERSION,
        fingerprint(VERSIONED_SOURCES),
    );
    assert_eq!(
        (actual.0, actual.1.as_str()),
        PINNED_SCHEMA,
        "the wire schema changed: bump PANEL_SERVICE_PROTOCOL_VERSION and pin \
         PINNED_SCHEMA = ({}, \"{}\") (with the bumped version) in tests/schema_fingerprint.rs",
        actual.0,
        actual.1,
    );
}

#[test]
fn the_preamble_is_frozen() {
    assert_eq!(
        fingerprint(FROZEN_SOURCES),
        FROZEN_PREAMBLE,
        "the preamble must never change: every Commander and service must read it"
    );
}

#[test]
fn every_source_file_is_classified() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
    let on_disk: BTreeSet<String> = std::fs::read_dir(dir)
        .expect("src")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    let classified: BTreeSet<String> = VERSIONED_SOURCES
        .iter()
        .chain(FROZEN_SOURCES)
        .map(|(name, _)| (*name).to_owned())
        .chain(NON_WIRE_SOURCES.iter().map(|name| (*name).to_owned()))
        .collect();
    assert_eq!(
        on_disk, classified,
        "classify every new source file as versioned, frozen or non-wire"
    );
}

#[test]
fn the_frozen_preamble_encoding_is_stable() {
    use conn_panel_service_proto::{Hello, HelloReply, Preamble, ShutdownReason};
    let hello = serde_json::to_string(&Preamble::Hello(Hello {
        protocol_version: 1,
        channel: "dev".into(),
    }))
    .expect("encode");
    assert_eq!(
        hello,
        r#"{"type":"HELLO","protocol_version":1,"channel":"dev"}"#
    );
    let shutdown = serde_json::to_string(&Preamble::Shutdown {
        reason: ShutdownReason::Replaced,
    })
    .expect("encode");
    assert_eq!(shutdown, r#"{"type":"SHUTDOWN","reason":"replaced"}"#);
    let reply: HelloReply = serde_json::from_str(
        r#"{"protocol_version":9,"channel":"release","refused":"protocol_mismatch"}"#,
    )
    .expect("decode");
    assert_eq!(
        reply.refused,
        Some(ShutdownReason::ProtocolMismatch),
        "refusal"
    );
    let unknown: ShutdownReason = serde_json::from_str(r#""from_the_future""#).expect("decode");
    assert_eq!(unknown, ShutdownReason::Other, "unknown reasons decode");
}
