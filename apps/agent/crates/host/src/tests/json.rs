//! `json.ensure` against a scratch root.

use super::*;

fn ensure(fake: &Fake, keys: &serde_json::Value) -> Result<u32, Failure> {
    json_ensure(fake, &json!({"path": "/app/settings.json", "owner": {"user": "u", "group": "g", "mode": "0640"}, "keys": keys}))
}

#[test]
fn json_ensure_sets_keys_keeps_the_others_in_order_and_repeats_without_change() {
    let fake = Fake::new();
    fake.write("/app/settings.json", br#"{"z": 1, "editor": {"tabs": true, "font": 12}, "a/b": 0, "m~": [1, 2]}"#);
    let keys = json!([
        {"pointer": "/editor/font", "state": "present", "value": 14},
        {"pointer": "/new/deep", "state": "present", "value": {"x": "y"}},
        {"pointer": "/a~1b", "state": "present", "value": "slash"},
        {"pointer": "/m~0", "state": "absent"},
    ]);
    assert_eq!(ensure(&fake, &keys), Ok(4));
    let text = String::from_utf8(fake.read("/app/settings.json")).expect("text");
    assert_eq!(text, "{\n  \"z\": 1,\n  \"editor\": {\n    \"tabs\": true,\n    \"font\": 14\n  },\n  \"a/b\": \"slash\",\n  \"new\": {\n    \"deep\": {\n      \"x\": \"y\"\n    }\n  }\n}\n");
    assert_eq!(ensure(&fake, &keys), Ok(0));
    assert_eq!(fake.read("/app/settings.json"), text.as_bytes());
}

#[test]
fn json_ensure_keeps_the_bytes_of_a_file_whose_keys_hold_and_repairs_only_its_mode() {
    let fake = Fake::new();
    let compact = br#"{"b":{"c":1},"a":2}"#;
    fake.write("/app/settings.json", compact);
    let keys = json!([{"pointer": "/b", "state": "present", "value": {"c": 1}}, {"pointer": "/gone/x", "state": "absent"}]);
    // The test file is 0640, as the input asks: nothing changes.
    assert_eq!(ensure(&fake, &keys), Ok(0));
    fs::set_permissions(fake.path("/app/settings.json"), fs::Permissions::from_mode(0o666)).expect("mode");
    assert_eq!(ensure(&fake, &keys), Ok(1));
    assert_eq!(fake.read("/app/settings.json"), compact);
    assert_eq!(fs::metadata(fake.path("/app/settings.json")).expect("meta").mode() & 0o7777, 0o640);
    assert_eq!(ensure(&fake, &keys), Ok(0));
}

#[test]
fn json_ensure_makes_a_missing_file_only_for_a_present_key() {
    let fake = Fake::new();
    fs::create_dir_all(fake.path("/app")).expect("folder");
    assert_eq!(ensure(&fake, &json!([{"pointer": "/a", "state": "absent"}])), Ok(0));
    assert!(!fake.path("/app/settings.json").exists());
    assert_eq!(ensure(&fake, &json!([{"pointer": "/a", "state": "present", "value": null}])), Ok(1));
    assert_eq!(fake.read("/app/settings.json"), b"{\n  \"a\": null\n}\n");
    assert_eq!(fs::metadata(fake.path("/app/settings.json")).expect("meta").mode() & 0o7777, 0o640);
    assert_eq!(ensure(&fake, &json!([{"pointer": "/a", "state": "absent"}])), Ok(1));
    assert_eq!(fake.read("/app/settings.json"), b"{}\n");
}

#[test]
fn json_ensure_refuses_a_file_it_cannot_rewrite_faithfully_before_any_write() {
    let fake = Fake::new();
    let set = json!([{"pointer": "/a", "state": "present", "value": 1}]);
    for content in [&b"{\"a\": "[..], b"[1, 2]", b"{\"x\": {\"k\": 1, \"k\": 2}}", b"{\"a\": 1} {}"] {
        fake.write("/app/settings.json", content);
        assert_eq!(ensure(&fake, &set).expect_err("refused").code, "json.file_invalid", "{}", String::from_utf8_lossy(content));
        assert_eq!(fake.read("/app/settings.json"), content);
    }
    let held = br#"{"a": "text", "b": [1]}"#;
    fake.write("/app/settings.json", held);
    for keys in [
        json!([{"pointer": "/b", "state": "present", "value": 2}, {"pointer": "/a/inner", "state": "present", "value": 1}]),
        json!([{"pointer": "/b/0", "state": "absent"}]),
    ] {
        assert_eq!(ensure(&fake, &keys).expect_err("conflict").code, "json.path_conflict");
        assert_eq!(fake.read("/app/settings.json"), held);
    }
}

#[test]
fn json_ensure_refuses_a_link_and_leaves_its_target_alone() {
    let fake = Fake::new();
    fake.write("/elsewhere/real.json", b"{}");
    fs::create_dir_all(fake.path("/app")).expect("folder");
    std::os::unix::fs::symlink(fake.path("/elsewhere/real.json"), fake.path("/app/settings.json")).expect("link");
    assert_eq!(ensure(&fake, &json!([{"pointer": "/a", "state": "present", "value": 1}])).expect_err("link").code, "json.ensure_failed");
    assert_eq!(fake.read("/elsewhere/real.json"), b"{}");
    assert!(fs::symlink_metadata(fake.path("/app/settings.json")).expect("meta").file_type().is_symlink());
}

#[test]
fn json_ensure_refuses_a_key_without_one_desired_state() {
    let fake = Fake::new();
    fake.write("/app/settings.json", b"{}");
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
    let relative = json!({"path": "app/settings.json", "owner": {"user": "u", "group": "g", "mode": "0640"}, "keys": [{"pointer": "/a", "state": "absent"}]});
    assert_eq!(json_ensure(&fake, &relative).expect_err("relative").code, "host.input_invalid");
    assert_eq!(fake.read("/app/settings.json"), b"{}");
}
