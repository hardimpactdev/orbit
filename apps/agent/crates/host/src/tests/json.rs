//! `json.ensure` against a scratch root.

use super::*;

const PATH: &str = "/app/settings.json";

fn ensure(fake: &Fake, keys: &serde_json::Value) -> Result<u32, Failure> {
    json_ensure(fake, &json!({"path": PATH, "owner": {"user": "u", "group": "g", "mode": "0640"}, "keys": keys}))
}

fn parsed(fake: &Fake) -> serde_json::Value {
    serde_json::from_slice(&fake.read(PATH)).expect("the file is JSON")
}

fn text(fake: &Fake) -> String {
    String::from_utf8(fake.read(PATH)).expect("text")
}

fn mode(fake: &Fake) -> u32 {
    fs::metadata(fake.path(PATH)).expect("meta").mode() & 0o7777
}

#[test]
fn json_ensure_sets_and_removes_keys_and_repeats_without_change() {
    let fake = Fake::new();
    fake.write(PATH, br#"{"z": 1, "editor": {"tabs": true, "font": 12}, "a/b": 0, "m~": [1, 2]}"#);
    let keys = json!([
        {"pointer": "/editor/font", "state": "present", "value": 14},
        {"pointer": "/new/deep", "state": "present", "value": {"x": "y"}},
        {"pointer": "/a~1b", "state": "present", "value": "slash"},
        {"pointer": "/m~0", "state": "absent"},
    ]);
    assert_eq!(ensure(&fake, &keys), Ok(4));
    assert_eq!(parsed(&fake), json!({"z": 1, "editor": {"tabs": true, "font": 14}, "a/b": "slash", "new": {"deep": {"x": "y"}}}));
    let written = fake.read(PATH);
    assert!(written.ends_with(b"\n}\n") && text(&fake).contains("\n  \"editor\": {\n    \"tabs\": true,"), "two-space layout");
    assert_eq!(ensure(&fake, &keys), Ok(0));
    assert_eq!(fake.read(PATH), written);
}

#[test]
fn json_ensure_keeps_the_names_it_does_not_manage_in_their_place() {
    let fake = Fake::new();
    fake.write(PATH, br#"{"z": 1, "\u0061lpha": 2, "m": {"q": 1, "b": 2}, "c": 3}"#);
    assert_eq!(ensure(&fake, &json!([{"pointer": "/m/b", "state": "present", "value": 5}, {"pointer": "/c", "state": "absent"}])), Ok(2));
    let text = text(&fake);
    let at = |needle: &str| text.find(needle).unwrap_or_else(|| panic!("{needle} in {text}"));
    assert!(at("\"z\"") < at("\"\\u0061lpha\"") && at("\"\\u0061lpha\"") < at("\"m\"") && at("\"q\"") < at("\"b\""), "{text}");
    assert_eq!(parsed(&fake), json!({"z": 1, "alpha": 2, "m": {"q": 1, "b": 5}}));
}

#[test]
fn json_ensure_keeps_every_number_it_does_not_manage_as_written() {
    let fake = Fake::new();
    let numbers = ["1e-400", "123456789012345678901234567890", "-0", "0.10", "1.50E+3", "2e400"];
    fake.write(PATH, br#"{"tiny": 1e-400, "big": 123456789012345678901234567890, "list": [-0, 0.10, 1.50E+3, [2e400]], "n": 1}"#);
    assert_eq!(ensure(&fake, &json!([{"pointer": "/n", "state": "present", "value": 2}])), Ok(1));
    let text = text(&fake);
    for number in numbers {
        assert!(text.contains(number), "{number} in {text}");
    }
    assert_eq!(ensure(&fake, &json!([{"pointer": "/n", "state": "present", "value": 2}])), Ok(0));
}

#[test]
fn json_ensure_compares_managed_numbers_by_their_exact_value() {
    let fake = Fake::new();
    let held = br#"{"b": 1e2, "c": [10.0, 0.0, -7], "e": 123456789012345678901234567890}"#;
    fake.write(PATH, held);
    let same = json!([{"pointer": "/b", "state": "present", "value": 100}, {"pointer": "/c", "state": "present", "value": [10, 0, -7]}]);
    assert_eq!(ensure(&fake, &same), Ok(0));
    assert_eq!(fake.read(PATH), held);
    let differ = json!([{"pointer": "/e", "state": "present", "value": 5}]);
    assert_eq!(ensure(&fake, &differ), Ok(1));
    assert_eq!(ensure(&fake, &differ), Ok(0));
    assert_eq!(parsed(&fake), json!({"b": 100.0, "c": [10.0, 0.0, -7], "e": 5}));
}

/// The input of a Gateway-shaped `json.ensure` order, signed and read back through the executor's own decoder.
fn decoded(input: &str) -> serde_json::Value {
    use base64::Engine as _;
    use ed25519_dalek::Signer as _;
    use orbit_executor_core::order::{check, Checks, PinnedKeys};
    let base64 = base64::engine::general_purpose::STANDARD;
    let key = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
    let payload = format!(r#"{{"action":"json.ensure","node":"7","target":"7","operation":"42","nonce":"c8d06ea69b6048d61dca3bc3e076e047","expires_ms":1800000005000,"input":{input}}}"#);
    let wire = format!("{}.{}", base64.encode(&payload), base64.encode(key.sign(payload.as_bytes()).to_bytes()));
    let keys = PinnedKeys::parse(&base64.encode(key.verifying_key().to_bytes())).expect("a key");
    let enabled = orbit_executor_core::action::Enabled::parse("host\n").expect("families");
    let node = "7".parse().expect("a Node id");
    check(wire.as_bytes(), &Checks { keys: &keys, enabled: &enabled, node: &node }, 1_800_000_000_000).expect("the order verifies").input().clone()
}

#[test]
fn json_ensure_takes_a_signed_number_only_as_the_decoder_kept_it_exactly() {
    let fake = Fake::new();
    fake.write(PATH, br#"{"list": [1, 2]}"#);
    let order = |list: &str| decoded(&format!(r#"{{"path":"{PATH}","owner":{{"user":"u","group":"g","mode":"0640"}},"keys":[{{"pointer":"/list","state":"present","value":{list}}}]}}"#));
    let exact = order("[123456789, -42]");
    assert_eq!(json_ensure(&fake, &exact), Ok(1));
    assert_eq!(json_ensure(&fake, &exact), Ok(0));
    assert_eq!(parsed(&fake), json!({"list": [123_456_789, -42]}));
    // The decoder reads these as f64, which rounds 123456789.01234567: each refuses before any write.
    for list in ["[123456789.01234567, -1]", "[1, -123456789.01234567]", "[1e2]", "[-0]", "[123456789012345678901234567890]", "{\"x\": [0.5]}"] {
        assert_eq!(json_ensure(&fake, &order(list)).expect_err("rounded").code, "json.number_inexact", "{list}");
        assert_eq!(parsed(&fake), json!({"list": [123_456_789, -42]}));
    }
}

#[test]
fn json_ensure_keeps_the_bytes_of_a_file_whose_keys_hold_and_repairs_only_its_mode() {
    let fake = Fake::new();
    let compact = br#"{"b":{"c":1},"a":2}"#;
    fake.write(PATH, compact);
    let keys = json!([{"pointer": "/b", "state": "present", "value": {"c": 1}}, {"pointer": "/gone/x", "state": "absent"}]);
    // The test file is 0640, as the input asks: nothing changes.
    assert_eq!(ensure(&fake, &keys), Ok(0));
    fs::set_permissions(fake.path(PATH), fs::Permissions::from_mode(0o666)).expect("mode");
    assert_eq!(ensure(&fake, &keys), Ok(1));
    assert_eq!(fake.read(PATH), compact);
    assert_eq!(mode(&fake), 0o640);
    assert_eq!(ensure(&fake, &keys), Ok(0));
}

#[test]
fn json_ensure_refuses_a_hard_linked_file_and_changes_neither_name() {
    let fake = Fake::new();
    let held = br#"{"a": 1}"#;
    fake.write(PATH, held);
    fs::set_permissions(fake.path(PATH), fs::Permissions::from_mode(0o666)).expect("mode");
    fs::hard_link(fake.path(PATH), fake.path("/app/alias.json")).expect("alias");
    for keys in [json!([{"pointer": "/a", "state": "present", "value": 1}]), json!([{"pointer": "/a", "state": "present", "value": 2}])] {
        assert_eq!(ensure(&fake, &keys).expect_err("hard link").code, "json.hard_linked");
        assert_eq!(fake.read(PATH), held);
        assert_eq!(mode(&fake), 0o666);
    }
    assert_eq!(fs::metadata(fake.path("/app/alias.json")).expect("meta").nlink(), 2);
}

#[test]
fn json_ensure_makes_a_missing_file_only_for_a_present_key() {
    let fake = Fake::new();
    fs::create_dir_all(fake.path("/app")).expect("folder");
    assert_eq!(ensure(&fake, &json!([{"pointer": "/a", "state": "absent"}])), Ok(0));
    assert!(!fake.path(PATH).exists());
    assert_eq!(ensure(&fake, &json!([{"pointer": "/a", "state": "present", "value": null}])), Ok(1));
    assert_eq!(parsed(&fake), json!({"a": null}));
    assert_eq!(mode(&fake), 0o640);
    assert_eq!(ensure(&fake, &json!([{"pointer": "/a", "state": "absent"}])), Ok(1));
    assert_eq!(parsed(&fake), json!({}));
}

#[test]
fn json_ensure_writes_only_what_it_can_read_again() {
    let fake = Fake::new();
    fake.write(PATH, b"{}");
    let pointer = |count: usize| "/k".repeat(count);
    let nested = |levels: usize| (0..levels).fold(json!(1), |inner, _| json!([inner]));
    assert_eq!(ensure(&fake, &json!([{"pointer": pointer(130), "state": "present", "value": 1}])).expect_err("deep pointer").code, "host.input_invalid");
    assert_eq!(ensure(&fake, &json!([{"pointer": pointer(110), "state": "present", "value": nested(20)}])).expect_err("deep result").code, "json.too_deep");
    assert_eq!(fake.read(PATH), b"{}");
    // The deepest result the reader takes: the top object, 99 objects on the path and 28 arrays.
    let deepest = json!([{"pointer": pointer(100), "state": "present", "value": nested(28)}]);
    assert_eq!(ensure(&fake, &deepest), Ok(1));
    assert_eq!(ensure(&fake, &deepest), Ok(0));
    assert_eq!(ensure(&fake, &json!([{"pointer": format!("{}/x", pointer(100)), "state": "absent"}])).expect_err("passes an array").code, "json.path_conflict");
}

#[test]
fn json_ensure_holds_a_guarded_file_to_its_digest() {
    let fake = Fake::new();
    let held = br#"{"a": 1}"#;
    fake.write(PATH, held);
    let guarded = |from: &[u8], value: u32| {
        json!({"path": PATH, "owner": {"user": "u", "group": "g", "mode": "0640"}, "from_sha256": sha256(from), "keys": [{"pointer": "/a", "state": "present", "value": value}]})
    };
    assert_eq!(json_ensure(&fake, &guarded(b"stale", 2)).expect_err("stale").code, "owned_revision_conflict");
    assert_eq!(fake.read(PATH), held);
    assert_eq!(json_ensure(&fake, &guarded(held, 2)), Ok(1));
    assert_eq!(parsed(&fake), json!({"a": 2}));
    // A file that already holds the result passes a stale guard, as in file.ensure.
    assert_eq!(json_ensure(&fake, &guarded(b"stale", 2)), Ok(0));
    fs::remove_file(fake.path(PATH)).expect("remove");
    assert_eq!(json_ensure(&fake, &guarded(held, 2)).expect_err("missing").code, "owned_revision_conflict");
    // A guard refuses a missing file for an order of absent keys too; unguarded, that order changes nothing.
    let absent = |guard: Option<String>| json!({"path": PATH, "owner": {"user": "u", "group": "g", "mode": "0640"}, "from_sha256": guard, "keys": [{"pointer": "/a", "state": "absent"}]});
    assert_eq!(json_ensure(&fake, &absent(Some(sha256(held)))).expect_err("missing").code, "owned_revision_conflict");
    assert_eq!(json_ensure(&fake, &absent(None)), Ok(0));
    assert!(!fake.path(PATH).exists());
}

#[test]
fn json_ensure_refuses_a_file_it_cannot_rewrite_faithfully_before_any_write() {
    let fake = Fake::new();
    let set = json!([{"pointer": "/a", "state": "present", "value": 1}]);
    let deep = format!("{{\"a\": {}{}}}", "[".repeat(128), "]".repeat(128));
    for content in [&b"{\"a\": "[..], b"[1, 2]", b"{\"x\": {\"k\": 1, \"k\": 2}}", b"{\"a\": 1} {}", b"{\"a\": 01}", b"{\"a\": \"\x01\"}", b"{\"\\ud800\": 1}", b"", deep.as_bytes()] {
        fake.write(PATH, content);
        assert_eq!(ensure(&fake, &set).expect_err("refused").code, "json.file_invalid", "{}", String::from_utf8_lossy(content));
        assert_eq!(fake.read(PATH), content);
    }
    let held = br#"{"a": "text", "b": [1]}"#;
    fake.write(PATH, held);
    for keys in [
        json!([{"pointer": "/b", "state": "present", "value": 2}, {"pointer": "/a/inner", "state": "present", "value": 1}]),
        json!([{"pointer": "/b/0", "state": "absent"}]),
    ] {
        assert_eq!(ensure(&fake, &keys).expect_err("conflict").code, "json.path_conflict");
        assert_eq!(fake.read(PATH), held);
    }
}

#[test]
fn json_ensure_refuses_a_link_and_leaves_its_target_alone() {
    let fake = Fake::new();
    fake.write("/elsewhere/real.json", b"{}");
    fs::create_dir_all(fake.path("/app")).expect("folder");
    std::os::unix::fs::symlink(fake.path("/elsewhere/real.json"), fake.path(PATH)).expect("link");
    assert_eq!(ensure(&fake, &json!([{"pointer": "/a", "state": "present", "value": 1}])).expect_err("link").code, "json.ensure_failed");
    assert_eq!(fake.read("/elsewhere/real.json"), b"{}");
    assert!(fs::symlink_metadata(fake.path(PATH)).expect("meta").file_type().is_symlink());
}

#[test]
fn json_ensure_refuses_a_key_without_one_desired_state() {
    let fake = Fake::new();
    fake.write(PATH, b"{}");
    for keys in [
        json!([]),
        json!([{"pointer": "", "state": "absent"}]),
        json!([{"pointer": "a", "state": "absent"}]),
        json!([{"pointer": "/a//b", "state": "absent"}]),
        json!([{"pointer": "/a~2", "state": "absent"}]),
        json!([{"pointer": "/a~", "state": "absent"}]),
        json!([{"pointer": "/a", "state": "present"}]),
        json!([{"pointer": "/a", "state": "absent", "value": 1}]),
        json!([{"pointer": "/a", "state": "absent"}, {"pointer": "/a", "state": "present", "value": 1}]),
        json!([{"pointer": "/a", "state": "present", "value": {}}, {"pointer": "/a/b", "state": "present", "value": 1}]),
        json!([{"pointer": "/a~1b", "state": "absent"}, {"pointer": "/a/b", "state": "absent"}, {"pointer": "/a/b", "state": "absent"}]),
    ] {
        assert_eq!(ensure(&fake, &keys).expect_err("invalid").code, "host.input_invalid", "{keys}");
    }
    for input in [
        json!({"path": "app/settings.json", "owner": {"user": "u", "group": "g", "mode": "0640"}, "keys": [{"pointer": "/a", "state": "absent"}]}),
        json!({"path": PATH, "owner": {"user": "u", "group": "g", "mode": "0640"}, "from_sha256": "abc", "keys": [{"pointer": "/a", "state": "absent"}]}),
    ] {
        assert_eq!(json_ensure(&fake, &input).expect_err("invalid").code, "host.input_invalid", "{input}");
    }
    assert_eq!(fake.read(PATH), b"{}");
}
