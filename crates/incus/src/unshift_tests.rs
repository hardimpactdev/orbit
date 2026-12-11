//! `incus.instance.ensure` with `unshift` (feature `incus.instance.unshift`): a copy's root shifted back by its source's
//! recorded id map before its first start, against the fake Incus of `tests.rs` and a scratch pool folder.
//!
//! An unprivileged test cannot chown to another user, so each root holds a file whose POSIX ACL names shifted ids: the
//! owner may set those, and the walk rewrites them as it rewrites owners.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::instance::{walk, TEST_DEFAULT_SOCKET, UNSHIFT_KEY};
use super::instance_ensure;
use super::shift::{self, Range};
use super::tests::{copy_order, Fake};

const ACCESS_ACL: &str = "system.posix_acl_access";
const BASE: u32 = 131_072;
const UUID: &str = "uuid-of-copy-1";

/// The map a source on a Node without idmapped mounts records: 65536 ids from `BASE`.
fn recorded() -> Value {
    json!({"volatile.last_state.idmap": format!(
        r#"[{{"Isuid":true,"Isgid":false,"Hostid":{BASE},"Nsid":0,"Maprange":65536}},{{"Isuid":false,"Isgid":true,"Hostid":{BASE},"Nsid":0,"Maprange":65536}}]"#
    )})
}

fn ranges(hostid: u32, nsid: u32, maprange: u32) -> Vec<Range> {
    vec![
        Range {
            isuid: true,
            isgid: false,
            hostid,
            nsid,
            maprange,
        },
        Range {
            isuid: false,
            isgid: true,
            hostid,
            nsid,
            maprange,
        },
    ]
}

/// An access ACL with one named user and one named group.
fn acl(user: u32, group: u32) -> Vec<u8> {
    let mut value = 2_u32.to_le_bytes().to_vec();
    for (tag, id) in [
        (0x01_u16, u32::MAX),
        (0x02, user),
        (0x04, u32::MAX),
        (0x08, group),
        (0x10, u32::MAX),
        (0x20, u32::MAX),
    ] {
        value.extend(tag.to_le_bytes());
        value.extend(6_u16.to_le_bytes());
        value.extend(id.to_le_bytes());
    }
    value
}

/// The named user and group of a file's access ACL.
fn named(path: &Path) -> (u32, u32) {
    let value = shift::get(&path.display().to_string(), ACCESS_ACL)
        .expect("a read")
        .expect("an ACL");
    let id = |at: usize| u32::from_le_bytes(value[at..at + 4].try_into().expect("four bytes"));
    (id(4 + 8 + 4), id(4 + 24 + 4))
}

fn shifted_file(path: &Path, user: u32, group: u32) {
    std::fs::write(path, "kept").expect("a file");
    rustix::fs::setxattr(
        path,
        ACCESS_ACL,
        &acl(user, group),
        rustix::fs::XattrFlags::empty(),
    )
    .expect("an ACL on the scratch file system");
}

/// A scratch pool folder that holds the root of `throwaway/copy-1` in Incus's layout, with `etc/file`, whose ACL names the
/// shifted ids of user 5 and group 6.
struct Pool {
    dir: tempfile::TempDir,
    /// The folder that holds `containers`: the scratch folder itself, or Incus's mount of a file-backed pool in it.
    base: PathBuf,
}

impl Pool {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("a scratch pool");
        let base = dir.path().to_path_buf();
        Self::laid_out(dir, base)
    }

    /// A file-backed pool: `orbit-releases.img` is its source, and `storage-pools/default` stands in for Incus's mount
    /// of it, which this thread's `unshift` reads in place of `/var/lib/incus/storage-pools`.
    fn file_backed() -> Self {
        let dir = tempfile::tempdir().expect("a scratch pool");
        std::fs::write(dir.path().join("orbit-releases.img"), "image").expect("an image");
        let mounts = dir.path().join("storage-pools");
        let base = mounts.join("default");
        super::instance::TEST_STORAGE_POOLS
            .with(|pools| *pools.borrow_mut() = Some(mounts.display().to_string()));
        Self::laid_out(dir, base)
    }

    fn laid_out(dir: tempfile::TempDir, base: PathBuf) -> Self {
        let pool = Self { dir, base };
        std::fs::create_dir_all(pool.root().join("etc")).expect("the root");
        shifted_file(&pool.file(), BASE + 5, BASE + 6);
        pool
    }

    fn source(&self) -> String {
        self.dir.path().display().to_string()
    }

    fn image(&self) -> String {
        self.dir
            .path()
            .join("orbit-releases.img")
            .display()
            .to_string()
    }

    fn root(&self) -> PathBuf {
        self.base.join("containers/throwaway_copy-1/rootfs")
    }

    fn file(&self) -> PathBuf {
        self.root().join("etc/file")
    }

    fn untouched(&self) -> bool {
        named(&self.file()) == (BASE + 5, BASE + 6)
    }
}

/// A fake that stands in for the Node's own Incus on this thread: an `unshift` takes no `socket`.
fn local() -> Fake {
    let fake = Fake::new();
    TEST_DEFAULT_SOCKET.with(|socket| *socket.borrow_mut() = Some(fake.socket.clone()));
    fake
}

/// An order without `socket`, which reaches the fake [`local`] made.
fn without_socket(mut order: Value) -> Value {
    order.as_object_mut().expect("an object").remove("socket");
    order
}

/// A fake whose seed records `recorded()`, whose copy gets `UUID`, and whose `default` pool is btrfs at `pool`.
fn fake(pool: &Pool) -> Fake {
    fake_at(&pool.source())
}

/// [`fake`] with its `default` pool at `source`.
fn fake_at(source: &str) -> Fake {
    let fake = local();
    fake.config("seed", &recorded());
    fake.config("copy-1", &json!({"volatile.uuid": UUID}));
    fake.pool(
        "default",
        &json!({"name": "default", "driver": "btrfs", "config": {"source": source}}),
    );
    fake
}

fn unshift_order(fake: &Fake) -> Value {
    let mut order = without_socket(copy_order(fake, "running"));
    order["unshift"] = json!({"project": "seeds", "instance": "seed"});
    order
}

/// An order for an existing stopped copy of `seeds/seed/base`.
fn existing(fake: &Fake) -> Value {
    fake.with("throwaway", "copy-1", "Stopped", Some("seeds/seed/base"));
    let mut order = without_socket(fake.order(&json!({"state": "running"})));
    order["unshift"] = json!({"project": "seeds", "instance": "seed"});
    order
}

/// Each request as its method, its target with an operation wait's seconds dropped, which the clock decides, and its body.
fn requests(fake: &Fake) -> Vec<(String, String, Value)> {
    fake.requests()
        .iter()
        .map(|request| {
            let mut parts = request.splitn(3, ' ');
            let (method, target, body) = (
                parts.next().unwrap_or_default(),
                parts.next().unwrap_or_default(),
                parts.next().unwrap_or_default(),
            );
            let target = target
                .split_once("/wait?timeout=")
                .map_or(target.to_owned(), |(operation, _)| {
                    format!("{operation}/wait")
                });
            (
                method.to_owned(),
                target,
                serde_json::from_str(body).expect("a JSON body"),
            )
        })
        .collect()
}

fn targets(fake: &Fake) -> Vec<String> {
    requests(fake)
        .into_iter()
        .map(|(method, target, _)| format!("{method} {target}"))
        .collect()
}

fn patched(fake: &Fake) -> bool {
    targets(fake)
        .iter()
        .any(|target| target.starts_with("PATCH"))
}

#[test]
fn without_unshift_every_request_body_and_the_root_are_as_before() {
    let pool = Pool::new();
    let fake = fake(&pool);

    assert_eq!(
        incus_fixture!(instance_ensure, &copy_order(&fake, "running")),
        Ok(2)
    );
    assert_eq!(
        incus_fixture!(instance_ensure, &copy_order(&fake, "running")),
        Ok(0)
    );

    let get = |target: &str| ("GET".to_owned(), target.to_owned(), Value::Null);
    let copy = "/1.0/instances/copy-1?project=throwaway";
    assert_eq!(
        requests(&fake),
        vec![
            get(copy),
            get("/1.0/instances/seed/snapshots/base?project=seeds"),
            get("/1.0/instances/seed?project=seeds"),
            (
                "POST".to_owned(),
                "/1.0/instances?project=throwaway".to_owned(),
                json!({"name": "copy-1", "type": "container", "profiles": ["default"], "config": {"user.source_snapshot": "seeds/seed/base"},
                    "source": {"type": "copy", "source": "seed/base", "project": "seeds"}}),
            ),
            get("/1.0/operations/op-1/wait"),
            get(copy),
            (
                "PUT".to_owned(),
                "/1.0/instances/copy-1/state?project=throwaway".to_owned(),
                json!({"action": "start", "force": false})
            ),
            get("/1.0/operations/op-1/wait"),
            get(copy),
            get(copy),
            get(copy),
        ]
    );
    assert!(pool.untouched(), "no file changes without the option");
}

#[test]
fn shifts_a_stopped_copy_back_after_its_marker_and_before_its_start_then_a_repeat_changes_nothing()
{
    let pool = Pool::new();
    let fake = fake(&pool);

    assert_eq!(
        incus_fixture!(instance_ensure, &unshift_order(&fake)),
        Ok(3),
        "the copy, the shift and the start"
    );

    assert_eq!(named(&pool.file()), (5, 6));
    assert_eq!(
        std::fs::read_to_string(pool.file()).expect("the file"),
        "kept"
    );
    assert_eq!(
        fake.status("throwaway", "copy-1").as_deref(),
        Some("Running")
    );
    let requests = requests(&fake);
    let at = |method: &str, target: &str| {
        requests
            .iter()
            .position(|(seen, path, _)| seen == method && path == target)
            .unwrap_or_else(|| panic!("{method} {target} in {requests:?}"))
    };
    let patch = at("PATCH", "/1.0/instances/copy-1?project=throwaway");
    assert_eq!(requests[patch].2, json!({"config": {UNSHIFT_KEY: UUID}}));
    assert!(at("GET", "/1.0/storage-pools/default") < patch);
    assert!(patch < at("PUT", "/1.0/instances/copy-1/state?project=throwaway"));

    assert_eq!(
        incus_fixture!(instance_ensure, &unshift_order(&fake)),
        Ok(0)
    );
    assert_eq!(named(&pool.file()), (5, 6));
}

#[test]
fn a_file_backed_pool_is_walked_through_its_incus_mount() {
    let pool = Pool::file_backed();
    let fake = fake_at(&pool.image());

    assert_eq!(
        incus_fixture!(instance_ensure, &unshift_order(&fake)),
        Ok(3),
        "the copy, the shift and the start"
    );

    assert_eq!(named(&pool.file()), (5, 6));
    assert_eq!(
        fake.status("throwaway", "copy-1").as_deref(),
        Some("Running")
    );
}

#[test]
fn a_file_backed_pool_without_its_mount_refuses_before_any_change() {
    let pool = Pool::file_backed();
    let fake = fake_at(&pool.image());
    let order = existing(&fake);
    let mounts = pool.dir.path().join("storage-pools");
    std::fs::rename(&mounts, pool.dir.path().join("elsewhere")).expect("a move");
    std::fs::create_dir_all(&mounts).expect("the mounts");
    std::fs::write(mounts.join("default"), "not a folder").expect("a file");

    let failure = incus_fixture!(instance_ensure, &order).expect_err("no mount");

    assert_eq!(failure.code, "incus.idmap_unshift_failed", "{failure:?}");
    assert!(
        failure.detail.contains("storage-pools/default"),
        "{failure:?}"
    );
    assert!(!patched(&fake), "no marker");
    assert_eq!(
        fake.status("throwaway", "copy-1").as_deref(),
        Some("Stopped")
    );
}

#[test]
fn the_pool_folder_is_the_source_folder_or_the_mount_of_an_image() {
    let pool = Pool::file_backed();
    let source = pool.source();
    assert_eq!(
        super::instance::pool_folder("default", &source),
        Ok(source.clone())
    );
    assert_eq!(
        super::instance::pool_folder("default", &pool.image()),
        Ok(pool.base.display().to_string())
    );
    let missing = format!("{source}/missing");
    assert_eq!(
        super::instance::pool_folder("default", &missing),
        Ok(missing.clone()),
        "a missing source is left to the open of the root"
    );
    let link = pool.dir.path().join("link");
    std::os::unix::fs::symlink(pool.dir.path(), &link).expect("a link");
    assert!(super::instance::pool_folder("default", &link.display().to_string()).is_err());
    assert!(
        super::instance::pool_folder("other", &pool.image()).is_err(),
        "no mount for other"
    );
}

#[test]
fn a_copy_that_records_a_map_or_a_source_without_one_is_started_as_it_is() {
    for (copy, seed) in [(recorded(), recorded()), (json!({}), json!({}))] {
        let pool = Pool::new();
        let fake = fake(&pool);
        let order = existing(&fake);
        let mut config = copy;
        config["volatile.uuid"] = json!(UUID);
        fake.config("copy-1", &config);
        fake.config("seed", &seed);

        assert_eq!(
            incus_fixture!(instance_ensure, &order),
            Ok(1),
            "only the start"
        );

        assert!(pool.untouched());
        assert!(!patched(&fake));
        assert!(
            !targets(&fake)
                .iter()
                .any(|target| target.contains("storage-pools")),
            "{:?}",
            targets(&fake)
        );
    }
}

#[test]
fn a_running_copy_is_not_walked() {
    let pool = Pool::new();
    let fake = fake(&pool);
    let order = existing(&fake);
    fake.with("throwaway", "copy-1", "Running", Some("seeds/seed/base"));

    assert_eq!(incus_fixture!(instance_ensure, &order), Ok(0));

    assert!(pool.untouched());
    assert_eq!(
        targets(&fake),
        [
            "GET /1.0/instances/copy-1?project=throwaway",
            "GET /1.0/instances/copy-1?project=throwaway"
        ]
    );
}

#[test]
fn the_root_pool_is_the_one_of_the_disk_mounted_at_root_whatever_its_name() {
    let pool = Pool::new();
    let fake = fake(&pool);
    let order = existing(&fake);
    fake.pool("other", &json!({"name": "other", "driver": "zfs"}));
    fake.devices("copy-1", &json!({"system": {"type": "disk", "path": "/", "pool": "default"}, "root": {"type": "disk", "path": "/data", "pool": "other"}}));

    assert_eq!(incus_fixture!(instance_ensure, &order), Ok(2));

    assert_eq!(named(&pool.file()), (5, 6));
}

#[test]
fn the_default_project_has_no_prefix_in_its_root_folder() {
    let pool = Pool::new();
    let fake = fake(&pool);
    fake.with("default", "copy-1", "Stopped", Some("seeds/seed/base"));
    std::fs::rename(
        pool.root().parent().expect("the folder"),
        pool.dir.path().join("containers/copy-1"),
    )
    .expect("a move");
    let mut order = without_socket(fake.order(&json!({"state": "running", "project": "default", "unshift": {"project": "seeds", "instance": "seed"}})));
    order["project"] = json!("default");

    assert_eq!(incus_fixture!(instance_ensure, &order), Ok(2));

    assert_eq!(
        named(&pool.dir.path().join("containers/copy-1/rootfs/etc/file")),
        (5, 6)
    );
}

#[test]
fn refuses_a_root_pool_that_is_not_btrfs_or_another_incus_before_any_change() {
    let pool = Pool::new();
    let fake = fake(&pool);
    fake.pool(
        "default",
        &json!({"name": "default", "driver": "zfs", "config": {"source": pool.source()}}),
    );

    let failure = incus_fixture!(instance_ensure, &unshift_order(&fake)).expect_err("a refusal");

    assert_eq!(failure.code, "incus.idmap_unshift_unsupported");
    assert!(pool.untouched());
    assert!(!patched(&fake));
    assert_eq!(
        fake.status("throwaway", "copy-1").as_deref(),
        Some("Stopped"),
        "the copy is kept and not started"
    );

    // The walk acts in the executor's own namespace: another Incus, by `socket`, `null` included, or by `socket_root`, refuses.
    let fake = local();
    for (key, value) in [
        ("socket_root", json!("/")),
        ("socket", json!(fake.socket)),
        ("socket", Value::Null),
    ] {
        let mut order = unshift_order(&fake);
        order[key] = value;
        assert_eq!(
            incus_fixture!(instance_ensure, &order).map_err(|failure| failure.code),
            Err("incus.idmap_unshift_unsupported"),
            "{key}"
        );
    }
    assert_eq!(
        fake.requests(),
        Vec::<String>::new(),
        "refused before any request"
    );
}

/// What a case gives the fake and its pool before the order.
type Given = fn(&Fake, &Pool);

#[test]
fn refuses_before_any_change_and_keeps_the_copy() {
    let cases: [(&str, Given); 14] = [
        ("source missing", |fake, _| {
            fake.with("throwaway", "copy-1", "Stopped", Some("seeds/gone/base"));
        }),
        ("pool missing", |fake, _| {
            fake.devices(
                "copy-1",
                &json!({"root": {"type": "disk", "path": "/", "pool": "nopool"}}),
            );
        }),
        ("source map", |fake, _| {
            fake.config("seed", &json!({"volatile.last_state.idmap": "not a map"}));
        }),
        ("copy map", |fake, _| {
            fake.config(
                "copy-1",
                &json!({"volatile.uuid": UUID, "volatile.last_state.idmap": "[{\"Isuid\": 1}]"}),
            );
        }),
        ("no uuid", |fake, _| fake.config("copy-1", &json!({}))),
        ("no root disk", |fake, _| {
            fake.devices(
                "copy-1",
                &json!({"root": {"type": "disk", "path": "/srv", "pool": "default"}}),
            );
        }),
        ("root disk without pool", |fake, _| {
            fake.devices("copy-1", &json!({"root": {"type": "disk", "path": "/"}}));
        }),
        ("invalid pool name", |fake, _| {
            fake.devices(
                "copy-1",
                &json!({"root": {"type": "disk", "path": "/", "pool": "../x"}}),
            );
        }),
        ("pool without source", |fake, _| {
            fake.pool("default", &json!({"name": "default", "driver": "btrfs"}));
        }),
        ("relative pool source", |fake, _| {
            fake.pool(
                "default",
                &json!({"name": "default", "driver": "btrfs", "config": {"source": "pool"}}),
            );
        }),
        ("missing root", |_, pool| {
            std::fs::remove_dir_all(pool.root()).expect("removed");
        }),
        ("symlinked component", |fake, pool| {
            let link = pool.dir.path().join("link");
            std::os::unix::fs::symlink(pool.dir.path(), &link).expect("a link");
            fake.pool("default", &json!({"name": "default", "driver": "btrfs", "config": {"source": link.display().to_string()}}));
        }),
        ("started marker without a map", |fake, _| {
            fake.config("copy-1", &json!({"volatile.uuid": UUID, UNSHIFT_KEY: UUID}));
        }),
        ("copy gone between reads", |fake, _| {
            fake.vanish("copy-1", 1);
        }),
    ];
    for (case, given) in cases {
        let pool = Pool::new();
        let fake = fake(&pool);
        let mut order = existing(&fake);
        given(&fake, &pool);
        if case == "source missing" {
            order["unshift"]["instance"] = json!("gone");
        }

        let failure = incus_fixture!(instance_ensure, &order).expect_err(case);

        assert_eq!(
            failure.code, "incus.idmap_unshift_failed",
            "{case}: {failure:?}"
        );
        if case != "missing root" {
            assert!(pool.untouched(), "{case}");
        }
        assert!(!patched(&fake), "{case}: no marker");
        assert!(
            fake.changing().is_empty(),
            "{case}: no change, no delete: {:?}",
            fake.changing()
        );
        if case != "copy gone between reads" {
            assert_eq!(
                fake.status("throwaway", "copy-1").as_deref(),
                Some("Stopped"),
                "{case}: the copy stays"
            );
        }
    }
}

#[test]
fn a_marker_the_copy_took_over_from_its_source_does_not_count() {
    let pool = Pool::new();
    let fake = fake(&pool);
    let order = existing(&fake);
    fake.config(
        "copy-1",
        &json!({"volatile.uuid": UUID, UNSHIFT_KEY: "uuid-of-the-seed"}),
    );

    assert_eq!(incus_fixture!(instance_ensure, &order), Ok(2));

    assert_eq!(named(&pool.file()), (5, 6));
    assert_eq!(fake.config_of("copy-1")[UNSHIFT_KEY], UUID);
}

#[test]
fn refuses_a_copy_from_another_source_before_any_change() {
    for marker in [
        Some("seeds/other/base"),
        Some("other/seed/base"),
        Some("seeds/seed"),
        None,
    ] {
        let pool = Pool::new();
        let fake = fake(&pool);
        let order = existing(&fake);
        fake.with("throwaway", "copy-1", "Stopped", marker);

        let failure = incus_fixture!(instance_ensure, &order).expect_err("a conflict");

        assert_eq!(failure.code, "incus.source_conflict", "{marker:?}");
        assert!(pool.untouched());
        assert!(
            fake.changing().is_empty(),
            "{marker:?}: {:?}",
            fake.changing()
        );
    }
}

#[test]
fn the_walk_never_follows_a_link_out_of_the_root() {
    let pool = Pool::new();
    let fake = fake(&pool);
    let order = existing(&fake);
    let outside = tempfile::tempdir().expect("an outside folder");
    shifted_file(&outside.path().join("file"), BASE + 5, BASE + 6);
    std::os::unix::fs::symlink(outside.path(), pool.root().join("etc/out")).expect("a link");

    assert_eq!(incus_fixture!(instance_ensure, &order), Ok(2));

    assert_eq!(named(&pool.file()), (5, 6));
    assert_eq!(
        named(&outside.path().join("file")),
        (BASE + 5, BASE + 6),
        "the target outside the root is untouched"
    );
}

#[test]
fn hard_links_are_translated_once() {
    let pool = Pool::new();
    // Host 100000 to namespace 0 over 1000000 ids: 200005 goes to 100005, which a second translation would take to 5.
    let file = pool.root().join("etc/linked");
    shifted_file(&file, 200_005, 200_006);
    std::fs::hard_link(&file, pool.root().join("etc/linked-too")).expect("a hard link");
    let root = shift::open_root(&pool.root().display().to_string()).expect("the root");

    assert_eq!(
        shift::back(&root, &ranges(100_000, 0, 1_000_000), &mut || false)
            .map_err(|error| error.to_string()),
        Ok(true)
    );

    assert_eq!(named(&file), (100_005, 100_006));
}

#[test]
fn the_deadline_stops_the_walk_in_the_middle_of_a_folder() {
    let pool = Pool::new();
    let folder = pool.root().join("many");
    std::fs::create_dir(&folder).expect("a folder");
    for n in 0..40 {
        shifted_file(&folder.join(format!("file-{n}")), BASE + 5, BASE + 6);
    }
    let root = shift::open_root(&pool.root().display().to_string()).expect("the root");
    let mut asked = 0;
    // The root, `etc`, `etc/file` and `many` come within the first few entries; the walk stops 10 entries into `many`.
    let shifted_in = |folder: &Path| {
        std::fs::read_dir(folder)
            .expect("a listing")
            .map(|entry| entry.expect("an entry").path())
            .filter(|path| named(path) == (5, 6))
            .count()
    };
    let mut expired = || {
        asked += 1;
        asked > 20
    };

    let failure =
        walk(&root, "rootfs", &ranges(BASE, 0, 65_536), &mut expired).expect_err("the deadline");

    assert_eq!(failure.code, "incus.operation_timeout");
    let done = shifted_in(&folder);
    assert!(
        done > 0 && done < 40,
        "{done} of 40 files shifted when the deadline passed"
    );
}

#[test]
fn refuses_unshift_input_outside_its_shape_before_any_request() {
    let fake = local();
    let base = unshift_order(&fake);
    let with = |key: &str, value: Value| {
        let mut order = base.clone();
        order[key] = value;
        order
    };
    for order in [
        with("state", json!("stopped")),
        with("unshift", Value::Null),
        with("unshift", json!({"project": "seeds"})),
        with(
            "unshift",
            json!({"project": "seeds", "instance": "seed", "map": "[]"}),
        ),
        with(
            "unshift",
            json!({"project": "../seeds", "instance": "seed"}),
        ),
        with("unshift", json!({"project": "seeds", "instance": "seed/x"})),
        with("unshift", json!({"project": "seeds", "instance": "other"})),
        with("unshift", json!({"project": "others", "instance": "seed"})),
        with("unshift", json!("seeds/seed")),
        with(
            "rootfs",
            json!("/var/lib/incus/storage-pools/default/containers/throwaway_copy-1/rootfs"),
        ),
    ] {
        assert_eq!(
            incus_fixture!(instance_ensure, &order).map_err(|failure| failure.code),
            Err("incus.input_invalid"),
            "{order}"
        );
    }
    let mut absent =
        without_socket(fake.order(
            &json!({"state": "absent", "unshift": {"project": "seeds", "instance": "seed"}}),
        ));
    absent["force"] = json!(true);
    assert_eq!(
        incus_fixture!(instance_ensure, &absent).map_err(|failure| failure.code),
        Err("incus.input_invalid")
    );
    assert_eq!(fake.requests(), Vec::<String>::new());
}

#[test]
fn of_two_overlapping_calls_exactly_one_walks_and_the_other_refuses() {
    let pool = Pool::new();
    // Host 100000 to namespace 0 over 1000000 ids: 200005 goes to 100005, which a second walk would take to 5.
    let file = pool.root().join("etc/twice");
    shifted_file(&file, 200_005, 200_006);
    let fake = fake(&pool);
    fake.config("seed", &json!({"volatile.last_state.idmap":
        r#"[{"Isuid":true,"Isgid":false,"Hostid":100000,"Nsid":0,"Maprange":1000000},{"Isuid":false,"Isgid":true,"Hostid":100000,"Nsid":0,"Maprange":1000000}]"#}));
    let order = existing(&fake);
    // Each call reads the copy, then waits at the pool's read for the other: both read the copy before either claims it.
    fake.barrier("GET /1.0/storage-pools/default", 2);

    let answers: Vec<_> = std::thread::scope(|scope| {
        let calls: Vec<_> = (0..2)
            .map(|_| {
                scope.spawn(|| {
                    TEST_DEFAULT_SOCKET
                        .with(|socket| *socket.borrow_mut() = Some(fake.socket.clone()));
                    incus_fixture!(instance_ensure, &order)
                })
            })
            .collect();
        calls
            .into_iter()
            .map(|call| call.join().expect("a call"))
            .collect()
    });

    let walked: Vec<_> = answers.iter().filter(|answer| **answer == Ok(2)).collect();
    let refused: Vec<_> = answers
        .iter()
        .filter_map(|answer| answer.as_ref().err())
        .collect();
    assert_eq!((walked.len(), refused.len()), (1, 1), "{answers:?}");
    assert_eq!(refused[0].code, "incus.idmap_unshift_failed");
    assert!(
        refused[0].detail.contains("another walk claimed the copy"),
        "{}",
        refused[0].detail
    );
    assert_eq!(named(&file), (100_005, 100_006), "shifted once");
    assert_eq!(
        targets(&fake)
            .iter()
            .filter(|target| target.starts_with("PATCH"))
            .count(),
        2,
        "both claim, one claim holds"
    );
    assert_eq!(
        targets(&fake)
            .iter()
            .filter(|target| target.starts_with("PUT"))
            .count(),
        1,
        "only the walker starts the copy"
    );
    assert_eq!(fake.config_of("copy-1")[UNSHIFT_KEY], UUID);
    assert_eq!(
        fake.status("throwaway", "copy-1").as_deref(),
        Some("Running")
    );
}

#[test]
fn a_copy_read_without_an_etag_is_not_claimed() {
    let pool = Pool::new();
    let fake = fake(&pool);
    let order = existing(&fake);
    fake.no_etags();

    let failure = incus_fixture!(instance_ensure, &order).expect_err("no claim");

    assert_eq!(failure.code, "incus.idmap_unshift_failed");
    assert!(failure.detail.contains("ETag"), "{}", failure.detail);
    assert!(pool.untouched());
    assert!(fake.changing().is_empty(), "{:?}", fake.changing());
}

#[test]
fn an_unavailable_openat2_is_unsupported_and_other_walk_errors_fail() {
    let unsupported =
        std::io::Error::new(std::io::ErrorKind::Unsupported, "openat2 is unavailable");
    assert_eq!(
        super::instance::walk_failure("rootfs", &unsupported).code,
        "incus.idmap_unshift_unsupported"
    );
    assert_eq!(
        super::instance::walk_failure(
            "rootfs",
            &std::io::Error::other("a mount point inside the root")
        )
        .code,
        "incus.idmap_unshift_failed"
    );
    assert_eq!(
        super::instance::walk_failure(
            "rootfs",
            &std::io::Error::from(std::io::ErrorKind::TimedOut)
        )
        .code,
        "incus.operation_timeout"
    );
}

/// Runs [`mounts_in_a_namespace`] in a new mount namespace, where its bind mounts never reach the host: first in a user
/// namespace too, where a bind mount needs no privilege, else as root through `sudo -n`, as the CI's runner grants. A host
/// with neither fails the test: the mount proof is never skipped. The fixture is made here, outside the namespace, whose
/// map holds only the test's own user, and the targets outside the root are checked here after it.
#[test]
fn a_bind_mount_inside_the_root_fails_the_walk_and_its_target_is_unchanged() {
    let pool = Pool::new();
    let outside = tempfile::tempdir().expect("an outside folder");
    std::fs::create_dir(outside.path().join("folder")).expect("a folder");
    shifted_file(&outside.path().join("folder/file"), BASE + 5, BASE + 6);
    shifted_file(&outside.path().join("file"), BASE + 5, BASE + 6);
    std::fs::create_dir(pool.root().join("etc/mnt")).expect("a folder mount point");
    std::fs::write(pool.root().join("etc/bound"), "").expect("a file mount point");
    let test = std::env::current_exe().expect("the test binary");
    let inner = [
        "--exact",
        "unshift_tests::mounts_in_a_namespace",
        "--ignored",
        "--nocapture",
        "--test-threads=1",
    ];
    let mut tried = String::new();
    let mut proven = false;
    for launcher in [
        &["unshare", "--user", "--map-root-user", "--mount", "--"][..],
        &[
            "sudo",
            "-n",
            "--preserve-env=UNSHIFT_POOL,UNSHIFT_OUTSIDE",
            "unshare",
            "--mount",
            "--propagation",
            "private",
            "--",
        ][..],
    ] {
        let held = std::process::Command::new(launcher[0])
            .args(&launcher[1..])
            .arg(&test)
            .args(inner)
            .env("UNSHIFT_POOL", pool.source())
            .env("UNSHIFT_OUTSIDE", outside.path())
            .output()
            .expect("a launcher");
        let (out, err) = (
            String::from_utf8_lossy(&held.stdout),
            String::from_utf8_lossy(&held.stderr),
        );
        if out.contains("bind mounts made") {
            assert!(
                held.status.success() && out.contains("1 passed"),
                "{launcher:?}: {out}{err}"
            );
            proven = true;
            break;
        }
        let _ = writeln!(tried, "{launcher:?}: {out}{err}");
    }
    assert!(proven, "no launcher could make the bind mounts:\n{tried}");
    for target in [
        outside.path().join("folder/file"),
        outside.path().join("file"),
    ] {
        assert_eq!(
            named(&target),
            (BASE + 5, BASE + 6),
            "{} is unchanged",
            target.display()
        );
    }
}

/// A folder, then a single file, bind-mounted inside the root: each fails the walk with `incus.idmap_unshift_failed`.
#[test]
#[ignore = "runs inside the namespace that a_bind_mount_inside_the_root_fails_the_walk_and_its_target_is_unchanged makes"]
fn mounts_in_a_namespace() {
    let pool = std::env::var("UNSHIFT_POOL").expect("the pool");
    let outside = PathBuf::from(std::env::var("UNSHIFT_OUTSIDE").expect("the outside folder"));
    let root = Path::new(&pool).join("containers/throwaway_copy-1/rootfs");
    for (source, point) in [
        (outside.join("folder"), root.join("etc/mnt")),
        (outside.join("file"), root.join("etc/bound")),
    ] {
        assert!(
            std::process::Command::new("mount")
                .arg("--bind")
                .arg(&source)
                .arg(&point)
                .status()
                .expect("mount")
                .success(),
            "{}",
            point.display()
        );
        println!("bind mounts made");
        let fake = fake_at(&pool);
        let order = existing(&fake);

        let failure = incus_fixture!(instance_ensure, &order).expect_err("a mount crossing");

        assert_eq!(
            failure.code,
            "incus.idmap_unshift_failed",
            "{}: {failure:?}",
            point.display()
        );
        assert!(
            failure.detail.contains("a mount point inside the root"),
            "{}",
            failure.detail
        );
        assert_eq!(
            fake.status("throwaway", "copy-1").as_deref(),
            Some("Stopped"),
            "the copy is not started"
        );
        assert!(
            std::process::Command::new("umount")
                .arg(&point)
                .status()
                .expect("umount")
                .success(),
            "{}",
            point.display()
        );
    }
}

#[test]
fn config_then_the_unshift_each_change_the_copy_under_the_etag_they_read() {
    let pool = Pool::new();
    let fake = fake(&pool);
    let mut order = existing(&fake);
    order["source"] = json!({"project": "seeds", "instance": "seed", "snapshot": "base"});
    order["profiles"] = json!(["default"]);
    order["config"] = json!({"limits.cpu": "2"});

    assert_eq!(
        incus_fixture!(instance_ensure, &order),
        Ok(3),
        "the config, the shift and the start"
    );

    assert_eq!(named(&pool.file()), (5, 6));
    let patches: Vec<_> = requests(&fake)
        .into_iter()
        .filter(|(method, _, _)| method == "PATCH")
        .map(|(_, _, body)| body)
        .collect();
    assert_eq!(
        patches,
        [
            json!({"config": {"limits.cpu": "2"}}),
            json!({"config": {UNSHIFT_KEY: UUID}})
        ]
    );
    assert_eq!(fake.config_of("copy-1")["limits.cpu"], "2");
    assert_eq!(
        fake.status("throwaway", "copy-1").as_deref(),
        Some("Running")
    );
}
