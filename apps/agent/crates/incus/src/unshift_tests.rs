//! `incus.instance.ensure` with `unshift` and `rootfs` (feature `incus.instance.unshift`): a copy's root shifted back by its
//! source's recorded id map before its first start, against the fake Incus of `tests.rs` and a scratch root.
//!
//! An unprivileged test cannot chown to another user, so each root holds a file whose POSIX ACL names shifted ids: the
//! owner may set those, and the walk rewrites them as it rewrites owners.

use std::path::Path;
use std::time::Instant;

use serde_json::{json, Value};

use super::instance::walk;
use super::instance_ensure;
use super::shift::{self, Range};
use super::tests::{copy_order, Fake};
use crate::api::NodeSystem;

const ACCESS_ACL: &str = "system.posix_acl_access";
const BASE: u32 = 131_072;

/// The map a source on a Node without idmapped mounts records: 65536 ids from `BASE`.
fn recorded() -> Value {
    json!({"volatile.last_state.idmap": format!(
        r#"[{{"Isuid":true,"Isgid":false,"Hostid":{BASE},"Nsid":0,"Maprange":65536}},{{"Isuid":false,"Isgid":true,"Hostid":{BASE},"Nsid":0,"Maprange":65536}}]"#
    )})
}

/// An access ACL with one named user and one named group.
fn acl(user: u32, group: u32) -> Vec<u8> {
    let mut value = 2_u32.to_le_bytes().to_vec();
    for (tag, id) in [(0x01_u16, u32::MAX), (0x02, user), (0x04, u32::MAX), (0x08, group), (0x10, u32::MAX), (0x20, u32::MAX)] {
        value.extend(tag.to_le_bytes());
        value.extend(6_u16.to_le_bytes());
        value.extend(id.to_le_bytes());
    }
    value
}

/// The named user and group of a file's access ACL.
fn named(path: &Path) -> (u32, u32) {
    let value = shift::get(path, ACCESS_ACL).expect("a read").expect("an ACL");
    let id = |at: usize| u32::from_le_bytes(value[at..at + 4].try_into().expect("four bytes"));
    (id(4 + 8 + 4), id(4 + 24 + 4))
}

/// A scratch root with `etc/file`, whose ACL names the shifted ids of user 5 and group 6.
fn root() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("a scratch root");
    std::fs::create_dir(dir.path().join("etc")).expect("etc");
    let file = dir.path().join("etc/file");
    std::fs::write(&file, "kept").expect("a file");
    shift::set(&file, ACCESS_ACL, &acl(BASE + 5, BASE + 6)).expect("an ACL on the scratch file system");
    dir
}

fn file(root: &tempfile::TempDir) -> std::path::PathBuf {
    root.path().join("etc/file")
}

fn unshift_order(fake: &Fake, root: &tempfile::TempDir) -> Value {
    let mut order = copy_order(fake, "running");
    order["unshift"] = json!({"project": "seeds", "instance": "seed"});
    order["rootfs"] = json!(root.path().display().to_string());
    order
}

/// Each request as `<method> <path>`, an operation wait without the seconds left, which the clock decides.
fn targets(fake: &Fake) -> Vec<String> {
    fake.requests()
        .iter()
        .map(|request| {
            let target = request.splitn(3, ' ').take(2).collect::<Vec<_>>().join(" ");
            target.split_once("/wait?timeout=").map_or(target.clone(), |(operation, _)| format!("{operation}/wait"))
        })
        .collect()
}

fn btrfs(fake: &Fake) {
    fake.pool("default", &json!({"name": "default", "driver": "btrfs", "config": {"source": "/elsewhere"}}));
}

#[test]
fn without_unshift_the_requests_and_the_root_are_as_before() {
    let fake = Fake::new();
    fake.config("seed", &recorded());
    btrfs(&fake);
    let root = root();

    assert_eq!(instance_ensure(&copy_order(&fake, "running")), Ok(2));

    assert_eq!(
        targets(&fake),
        [
            "GET /1.0/instances/copy-1?project=throwaway",
            "GET /1.0/instances/seed/snapshots/base?project=seeds",
            "GET /1.0/instances/seed?project=seeds",
            "POST /1.0/instances?project=throwaway",
            "GET /1.0/operations/op-1/wait",
            "GET /1.0/instances/copy-1?project=throwaway",
            "PUT /1.0/instances/copy-1/state?project=throwaway",
            "GET /1.0/operations/op-1/wait",
            "GET /1.0/instances/copy-1?project=throwaway",
        ]
        .map(str::to_owned)
    );
    assert_eq!(named(&file(&root)), (BASE + 5, BASE + 6), "no file changes without the option");
}

#[test]
fn shifts_a_stopped_copy_back_before_its_start_then_a_repeat_changes_nothing() {
    let fake = Fake::new();
    fake.config("seed", &recorded());
    btrfs(&fake);
    let root = root();

    assert_eq!(instance_ensure(&unshift_order(&fake, &root)), Ok(3), "the copy, the shift and the start");

    assert_eq!(named(&file(&root)), (5, 6));
    assert_eq!(std::fs::read_to_string(file(&root)).expect("the file"), "kept");
    assert_eq!(fake.status("throwaway", "copy-1").as_deref(), Some("Running"));
    let targets = targets(&fake);
    let at = |target: &str| targets.iter().position(|seen| seen == target).unwrap_or_else(|| panic!("{target} in {targets:?}"));
    assert!(at("GET /1.0/storage-pools/default") < at("PUT /1.0/instances/copy-1/state?project=throwaway"), "{targets:?}");

    assert_eq!(instance_ensure(&unshift_order(&fake, &root)), Ok(0));
    assert_eq!(named(&file(&root)), (5, 6));
}

#[test]
fn a_copy_that_records_a_map_or_a_source_without_one_is_started_as_it_is() {
    for (copy, seed) in [(recorded(), recorded()), (json!({}), json!({}))] {
        let fake = Fake::new();
        fake.with("throwaway", "copy-1", "Stopped", Some("seeds/seed/base"));
        fake.config("copy-1", &copy);
        fake.config("seed", &seed);
        btrfs(&fake);
        let root = root();

        assert_eq!(instance_ensure(&unshift_order(&fake, &root)), Ok(1), "only the start");

        assert_eq!(named(&file(&root)), (BASE + 5, BASE + 6));
        assert!(!targets(&fake).iter().any(|target| target.contains("storage-pools")), "{:?}", targets(&fake));
    }
}

#[test]
fn a_running_copy_is_not_walked() {
    let fake = Fake::new();
    fake.with("throwaway", "copy-1", "Running", Some("seeds/seed/base"));
    fake.config("seed", &recorded());
    btrfs(&fake);
    let root = root();

    assert_eq!(instance_ensure(&unshift_order(&fake, &root)), Ok(0));

    assert_eq!(named(&file(&root)), (BASE + 5, BASE + 6));
    assert_eq!(targets(&fake), ["GET /1.0/instances/copy-1?project=throwaway", "GET /1.0/instances/copy-1?project=throwaway"]);
}

#[test]
fn refuses_a_root_pool_that_is_not_btrfs_before_any_file_or_start() {
    let fake = Fake::new();
    fake.config("seed", &recorded());
    fake.pool("default", &json!({"name": "default", "driver": "zfs"}));
    let root = root();

    let failure = instance_ensure(&unshift_order(&fake, &root)).expect_err("a refusal");

    assert_eq!(failure.code, "incus.idmap_unshift_unsupported");
    assert_eq!(named(&file(&root)), (BASE + 5, BASE + 6));
    assert_eq!(fake.status("throwaway", "copy-1").as_deref(), Some("Stopped"), "the copy is kept and not started");
}

/// What a case gives the fake.
type Given = fn(&Fake);

#[test]
fn fails_a_source_or_pool_incus_lacks_or_a_map_that_does_not_parse() {
    let cases: [(&str, Given); 4] = [
        ("source", |fake| {
            fake.config("seed", &recorded());
            btrfs(fake);
            fake.with("seeds", "other", "Stopped", None);
        }),
        ("pool", |fake| fake.config("seed", &recorded())),
        ("source map", |fake| {
            fake.config("seed", &json!({"volatile.last_state.idmap": "not a map"}));
            btrfs(fake);
        }),
        ("copy map", |fake| {
            fake.with("throwaway", "copy-1", "Stopped", Some("seeds/seed/base"));
            fake.config("copy-1", &json!({"volatile.last_state.idmap": "[{\"Isuid\": 1}]"}));
            fake.config("seed", &recorded());
            btrfs(fake);
        }),
    ];
    for (case, given) in cases {
        let fake = Fake::new();
        given(&fake);
        let root = root();
        let mut order = unshift_order(&fake, &root);
        if case == "source" {
            order["unshift"]["instance"] = json!("gone");
        }

        let failure = instance_ensure(&order).expect_err(case);

        assert_eq!(failure.code, "incus.idmap_unshift_failed", "{case}: {failure:?}");
        assert_eq!(named(&file(&root)), (BASE + 5, BASE + 6), "{case}");
        assert_eq!(fake.status("throwaway", "copy-1").as_deref(), Some("Stopped"), "{case}: no file changed, the copy stays");
    }
}

#[test]
fn a_root_the_walk_cannot_shift_fails_and_deletes_the_copy() {
    let fake = Fake::new();
    fake.config("seed", &recorded());
    btrfs(&fake);
    let root = root();
    let mut order = unshift_order(&fake, &root);
    order["rootfs"] = json!(root.path().join("missing").display().to_string());

    let failure = instance_ensure(&order).expect_err("a walk failure");

    assert_eq!(failure.code, "incus.idmap_unshift_failed");
    assert_eq!(fake.status("throwaway", "copy-1"), None, "the copy is deleted, so the next one starts from the snapshot");
    assert!(targets(&fake).contains(&"DELETE /1.0/instances/copy-1?project=throwaway".to_owned()));
}

#[test]
fn the_walk_stops_at_the_deadline_keeps_the_copy_and_a_next_walk_goes_on() {
    let fake = Fake::new();
    fake.with("throwaway", "copy-1", "Stopped", None);
    let root = root();
    let ranges: Vec<Range> = serde_json::from_str(recorded()["volatile.last_state.idmap"].as_str().expect("a map")).expect("ranges");
    let incus = NodeSystem::new(fake.socket.clone(), Instant::now() + std::time::Duration::from_secs(5));
    let rootfs = root.path().display().to_string();

    let failure = walk(&incus, "/1.0/instances/copy-1?project=throwaway", &rootfs, &ranges, Instant::now()).expect_err("the deadline");

    assert_eq!(failure.code, "incus.operation_timeout");
    assert_eq!(named(&file(&root)), (BASE + 5, BASE + 6));
    assert_eq!(fake.changing(), Vec::<String>::new(), "the copy is kept");
    assert_eq!(walk(&incus, "/1.0/instances/copy-1?project=throwaway", &rootfs, &ranges, Instant::now() + std::time::Duration::from_secs(5)), Ok(true));
    assert_eq!(named(&file(&root)), (5, 6));
    assert_eq!(walk(&incus, "/1.0/instances/copy-1?project=throwaway", &rootfs, &ranges, Instant::now() + std::time::Duration::from_secs(5)), Ok(false));
}

#[test]
fn refuses_unshift_input_outside_its_shape_before_any_request() {
    let fake = Fake::new();
    let root = root();
    let base = unshift_order(&fake, &root);
    let with = |key: &str, value: Value| {
        let mut order = base.clone();
        order[key] = value;
        order
    };
    let without = |key: &str| {
        let mut order = base.clone();
        order.as_object_mut().expect("an object").remove(key);
        order
    };
    for order in [
        without("rootfs"),
        without("unshift"),
        with("state", json!("stopped")),
        with("unshift", Value::Null),
        with("rootfs", Value::Null),
        with("rootfs", json!(7)),
        with("rootfs", json!("relative/rootfs")),
        with("rootfs", json!("")),
        with("rootfs", json!("/a/../rootfs")),
        with("rootfs", json!("/a/./rootfs")),
        with("rootfs", json!("/a//rootfs")),
        with("rootfs", json!("/a/rootfs/")),
        with("rootfs", json!("/a\u{0}/rootfs")),
        with("unshift", json!({"project": "seeds"})),
        with("unshift", json!({"project": "seeds", "instance": "seed", "map": "[]"})),
        with("unshift", json!({"project": "../seeds", "instance": "seed"})),
        with("unshift", json!({"project": "seeds", "instance": "seed/x"})),
        with("unshift", json!("seeds/seed")),
    ] {
        assert_eq!(instance_ensure(&order).map_err(|failure| failure.code), Err("incus.input_invalid"), "{order}");
    }
    let mut absent = without("source");
    absent.as_object_mut().expect("an object").remove("profiles");
    absent["state"] = json!("absent");
    assert_eq!(instance_ensure(&absent).map_err(|failure| failure.code), Err("incus.input_invalid"));
    assert_eq!(fake.requests(), Vec::<String>::new());
}
