//! The shared vectors in `fixtures/protocol-vectors.json`, which the helper's Swift
//! `ProtocolParityTests.swift` reads too, plus the Rust-only UDP extensions.

use screen_transport::{
    Barrier, CLOSE_HELPER_GONE, CLOSE_REPLACED, CLOSE_REVOKED, CLOSE_SCREEN_DISABLED,
    CLOSE_TOO_SLOW, Feedback, MAX_SCREEN_CLIPBOARD_BYTES, MAX_SCREEN_FRAME_BYTES, Offer,
    SCREEN_LENGTH_PREFIX_BYTES, SCREEN_PROTOCOL_VERSION, ScreenClientMessage, ScreenFrameError,
    ScreenServerMessage, ScreenTag, ServiceText, ViewerText, decode_uds_frame, encode_uds_frame,
    encode_ws_binary, mods, split_tagged,
};
use serde_json::Value;

const VECTORS: &str = include_str!("../fixtures/protocol-vectors.json");

fn vectors() -> Value {
    serde_json::from_str(VECTORS).expect("the vectors are JSON")
}

fn named<'a>(vectors: &'a Value, section: &str) -> impl Iterator<Item = (&'a str, &'a Value)> {
    vectors[section]
        .as_array()
        .unwrap_or_else(|| panic!("{section} is a list"))
        .iter()
        .map(|vector| (vector["name"].as_str().expect("a name"), vector))
}

fn hex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).expect("hex"))
        .collect()
}

fn type_of(json: &Value) -> &str {
    json["type"].as_str().unwrap_or_default()
}

#[test]
fn limits_tags_and_mods_match_the_vectors() {
    let v = vectors();
    let limits = &v["limits"];
    assert_eq!(limits["protocol_version"], SCREEN_PROTOCOL_VERSION);
    assert_eq!(limits["max_frame_bytes"], MAX_SCREEN_FRAME_BYTES);
    assert_eq!(limits["length_prefix_bytes"], SCREEN_LENGTH_PREFIX_BYTES);
    assert_eq!(limits["max_clipboard_bytes"], MAX_SCREEN_CLIPBOARD_BYTES);
    let tags = &v["tags"];
    for (name, tag) in [
        ("json", ScreenTag::Json),
        ("avc_config", ScreenTag::AvcConfig),
        ("key_frame", ScreenTag::KeyFrame),
        ("delta_frame", ScreenTag::DeltaFrame),
    ] {
        assert_eq!(tags[name], tag.byte(), "tag {name}");
        assert_eq!(ScreenTag::from_byte(tag.byte()), Some(tag));
    }
    assert_eq!(tags.as_object().unwrap().len(), 4, "every tag has a vector");
    let bits = &v["mods"];
    for (name, bit) in [
        ("shift", mods::SHIFT),
        ("control", mods::CONTROL),
        ("option", mods::OPTION),
        ("command", mods::COMMAND),
        ("caps_lock", mods::CAPS_LOCK),
        ("function", mods::FUNCTION),
        ("all", mods::ALL),
    ] {
        assert_eq!(bits[name], bit, "mods.{name}");
    }
}

#[test]
fn client_to_helper_vectors_round_trip_byte_for_byte() {
    let v = vectors();
    let mut types = std::collections::BTreeSet::new();
    for (name, vector) in named(&v, "client_to_helper") {
        let json = &vector["json"];
        let message: ScreenClientMessage = serde_json::from_value(json.clone())
            .unwrap_or_else(|err| panic!("{name} decodes: {err}"));
        assert_eq!(
            &serde_json::to_value(&message).unwrap(),
            json,
            "{name} re-encodes to the same JSON"
        );
        // The service relays it to the helper: it must not be taken for UDP feedback.
        assert_eq!(
            ViewerText::parse(&json.to_string()),
            Some(ViewerText::Client(message)),
            "{name} is a client message"
        );
        types.insert(type_of(json).to_owned());
    }
    for expected in [
        "configure",
        "request_keyframe",
        "pointer",
        "key",
        "raw_key",
        "text",
        "release_all",
        "set_clipboard",
        "get_clipboard",
        "claim_control",
        "ping",
        "pause",
        "resume",
    ] {
        assert!(types.contains(expected), "a vector covers {expected}");
    }
}

#[test]
fn invalid_client_to_helper_vectors_are_refused() {
    let v = vectors();
    for (name, vector) in named(&v, "invalid_client_to_helper") {
        let text = vector["json"].to_string();
        assert!(
            serde_json::from_str::<ScreenClientMessage>(&text).is_err(),
            "{name} is refused"
        );
        assert_eq!(ViewerText::parse(&text), None, "{name} is neither kind");
    }
}

#[test]
fn helper_to_client_vectors_round_trip_byte_for_byte() {
    let v = vectors();
    let mut types = std::collections::BTreeSet::new();
    for (name, vector) in named(&v, "helper_to_client") {
        let json = &vector["json"];
        let message: ScreenServerMessage = serde_json::from_value(json.clone())
            .unwrap_or_else(|err| panic!("{name} decodes: {err}"));
        assert_eq!(
            &serde_json::to_value(&message).unwrap(),
            json,
            "{name} re-encodes to the same JSON"
        );
        assert_eq!(
            ServiceText::parse(json.to_string().as_bytes()).unwrap(),
            ServiceText::Server(message),
            "{name} is not taken for a UDP barrier"
        );
        types.insert(type_of(json).to_owned());
    }
    for expected in [
        "hello",
        "config",
        "clipboard",
        "clipboard_ack",
        "error",
        "pong",
    ] {
        assert!(types.contains(expected), "a vector covers {expected}");
    }
}

/// A lock update is the `hello` every installed viewer reads, with nothing else changed: no new
/// message type or field that an older viewer or service would refuse.
#[test]
fn a_lock_update_is_the_same_hello_with_only_the_lock_state_changed() {
    let v = vectors();
    let hello = |wanted: &str| {
        named(&v, "helper_to_client")
            .find(|(name, _)| *name == wanted)
            .map(|(_, vector)| vector["json"].clone())
            .unwrap()
    };
    let mut first = hello("hello_with_display");
    let update = hello("hello_again_after_a_lock");
    assert_eq!(
        (&first["screen_locked"], &update["screen_locked"]),
        (&Value::Bool(false), &Value::Bool(true))
    );
    first["screen_locked"] = Value::Bool(true);
    assert_eq!(first, update);
}

#[test]
fn frame_vectors_encode_decode_and_match_the_ws_message() {
    let v = vectors();
    for (name, vector) in named(&v, "frames") {
        let tag = ScreenTag::from_byte(u8::try_from(vector["tag"].as_u64().unwrap()).unwrap())
            .unwrap_or_else(|| panic!("{name} has a known tag"));
        let payload = hex(vector["payload_hex"].as_str().unwrap());
        let uds = hex(vector["uds_hex"].as_str().unwrap());
        assert_eq!(
            encode_uds_frame(tag, &payload).unwrap(),
            uds,
            "{name} encodes"
        );
        let decoded = decode_uds_frame(&uds).unwrap().unwrap();
        assert_eq!(
            (decoded.tag, decoded.payload, decoded.consumed),
            (tag, &payload[..], uds.len()),
            "{name} decodes"
        );
        let ws = encode_ws_binary(tag, &payload).unwrap();
        assert_eq!(
            ws,
            uds[SCREEN_LENGTH_PREFIX_BYTES..],
            "{name} on the WebSocket"
        );
        assert_eq!(split_tagged(&ws).unwrap(), (tag, &payload[..]));
    }
    for (name, vector) in named(&v, "invalid_frames") {
        let uds = hex(vector["uds_hex"].as_str().unwrap());
        let error = decode_uds_frame(&uds).expect_err(name);
        let kind = match error {
            ScreenFrameError::Empty => "empty",
            ScreenFrameError::TooLarge { .. } => "too_large",
            ScreenFrameError::UnknownTag(_) => "unknown_tag",
        };
        assert_eq!(vector["error"], kind, "{name}");
    }
}

#[test]
fn rust_only_udp_extensions_stay_out_of_the_shared_subset() {
    let v = vectors();
    let (_, hello) = named(&v, "helper_to_client")
        .find(|(name, _)| *name == "hello_with_display")
        .unwrap();
    let offer = Offer::new([7; 24]);
    let extended = offer.hello(&hello["json"].to_string()).unwrap();
    assert_eq!(Offer::parse_hello(extended.as_bytes()), Some(offer));
    assert_eq!(
        serde_json::from_str::<ScreenServerMessage>(&extended).unwrap(),
        serde_json::from_value::<ScreenServerMessage>(hello["json"].clone()).unwrap(),
        "a viewer without UDP reads the offer-bearing hello as the plain one"
    );
    for (text, feedback) in [
        (
            r#"{"type":"udp_report","session":3,"frame":8}"#,
            Feedback::UdpReport {
                session: 3,
                frame: 8,
            },
        ),
        (
            r#"{"type":"udp_nack","session":3,"frame":9,"missing":[1,2]}"#,
            Feedback::UdpNack {
                session: 3,
                frame: 9,
                missing: Some([1, 2]),
            },
        ),
        (
            r#"{"type":"udp_nack","session":3,"frame":9,"missing":null}"#,
            Feedback::UdpNack {
                session: 3,
                frame: 9,
                missing: None,
            },
        ),
    ] {
        assert_eq!(serde_json::to_string(&feedback).unwrap(), text);
        assert_eq!(
            ViewerText::parse(text),
            Some(ViewerText::Feedback(feedback))
        );
        assert!(
            serde_json::from_str::<ScreenClientMessage>(text).is_err(),
            "the helper never sees feedback: {text}"
        );
    }
    for (text, barrier) in [
        (
            r#"{"type":"udp_ready","epoch":2,"first":5}"#,
            Barrier::UdpReady { epoch: 2, first: 5 },
        ),
        (r#"{"type":"udp_stop"}"#, Barrier::UdpStop),
    ] {
        assert_eq!(serde_json::to_string(&barrier).unwrap(), text);
        assert_eq!(
            ServiceText::parse(text.as_bytes()).unwrap(),
            ServiceText::Barrier(barrier)
        );
        assert!(serde_json::from_str::<ScreenServerMessage>(text).is_err());
    }
    let names = [
        CLOSE_TOO_SLOW,
        CLOSE_HELPER_GONE,
        CLOSE_REVOKED,
        CLOSE_SCREEN_DISABLED,
        CLOSE_REPLACED,
    ];
    assert_eq!(
        names,
        [1008, 1011, 4401, 4403, 4409],
        "close codes are wire"
    );
}
