//! The image primitives of [`Local`] against the fake Incus.

use std::time::{Duration, Instant};

use serde_json::json;

use crate::fake::Fake;
use crate::{Local, RemoteImage};

const FP: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(10)
}

#[test]
fn only_images_of_the_images_remote_parse() {
    assert!(RemoteImage::parse("images:ubuntu/26.04").is_ok());
    for refused in [
        "ubuntu/26.04",
        "local:ubuntu",
        "images:",
        "images:ubuntu//26.04",
        "images:../x",
        "images:ubuntu 26.04",
    ] {
        let error = RemoteImage::parse(refused).expect_err(refused);
        assert_eq!(error.code, "incus.input_invalid", "{refused}");
    }
}

#[test]
fn an_alias_is_created_when_missing_moved_under_its_etag_and_left_when_current() {
    let fake = Fake::new();
    let local = Local::at(&fake.socket());
    let doc = "/1.0/images/aliases/stable?project=p";
    assert_eq!(local.image_alias("p", "stable", deadline()), Ok(None));
    assert_eq!(
        local.point_image_alias("p", "stable", FP, deadline()),
        Ok(true)
    );
    assert_eq!(fake.doc(doc).expect("created")["target"], FP);
    assert_eq!(
        local.point_image_alias("p", "stable", FP, deadline()),
        Ok(false)
    );
    assert_eq!(
        local.point_image_alias("p", "stable", OTHER, deadline()),
        Ok(true)
    );
    let put = fake
        .calls()
        .into_iter()
        .find(|c| c.method == "PUT")
        .expect("a move");
    assert_eq!(put.target, doc);
    assert!(put.if_match.is_some());
    assert_eq!(put.body, json!({"target": OTHER, "description": ""}));
    assert!(!fake.calls().iter().any(|c| c.method == "DELETE"));
}

#[test]
fn an_alias_or_fingerprint_outside_its_shape_is_refused_before_any_request() {
    let fake = Fake::new();
    let local = Local::at(&fake.socket());
    for fingerprint in ["", "AAAA", &FP[1..], &FP.to_uppercase()] {
        let error = local
            .point_image_alias("p", "stable", fingerprint, deadline())
            .expect_err(fingerprint);
        assert_eq!(error.code, "incus.input_invalid");
    }
    assert!(local.image_alias("p", "a/b", deadline()).is_err());
    assert_eq!(fake.calls(), Vec::new());
}

#[test]
fn a_stopped_container_publishes_under_its_alias_and_answers_the_fingerprint() {
    let fake = Fake::new();
    let local = Local::at(&fake.socket());
    fake.insert(
        "/1.0/instances/b?project=p",
        json!({"name": "b", "status": "Running", "config": {}}),
    );
    assert!(local.publish_image("p", "b", "v-1", deadline()).is_err());
    local
        .power("p", "b", crate::Power::Stop, deadline())
        .expect("a stop");
    assert!(local
        .builder("p", "b", deadline())
        .expect("a read")
        .is_some_and(|b| b.is_stopped()));
    let fingerprint = local
        .publish_image("p", "b", "v-1", deadline())
        .expect("a publish");
    let calls = fake.calls();
    let publish = calls
        .iter()
        .rfind(|c| c.method == "POST" && c.target == "/1.0/images?project=p")
        .expect("the publish");
    assert_eq!(
        publish.body,
        json!({"source": {"type": "instance", "name": "b"},
               "aliases": [{"name": "v-1", "description": ""}],
               "compression_algorithm": "zstd"})
    );
    assert_eq!(
        local
            .image_alias("p", "v-1", deadline())
            .expect("a read")
            .map(|a| a.fingerprint),
        Some(fingerprint.clone())
    );
    assert_eq!(local.image_exists("p", &fingerprint, deadline()), Ok(true));
    assert_eq!(local.image_exists("p", OTHER, deadline()), Ok(false));
}
