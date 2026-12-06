use super::*;

#[test]
fn file_ensure_path_guard_publishes_and_unlinks_only_the_owned_file() {
    let mut system = Fake::new();
    let content = system.put(b"contents");
    let (uid, gid) = me();
    let create = json!({
        "state": "file", "path": "/entry", "content": content,
        "owner": {"user": "self", "group": "self", "mode": "0640"}, "expect_absent": true
    });
    let remove = json!({
        "state": "absent", "path": "/entry",
        "from_revision": {"sha256": sha256(b"contents"), "uid": uid, "gid": gid, "mode": "0640"}
    });
    assert_eq!(file_ensure(&system, &create), Ok(1));
    assert_eq!(file_ensure(&system, &create), Ok(0));
    assert_eq!(system.read("/entry"), b"contents");

    for (field, value) in [
        ("sha256", json!(sha256(b"other"))),
        ("uid", json!(uid ^ 1)),
        ("gid", json!(gid ^ 1)),
        ("mode", json!("0600")),
    ] {
        let mut wrong = remove.clone();
        wrong["from_revision"][field] = value;
        assert_eq!(file_ensure(&system, &wrong).expect_err(field).code, "owned_revision_conflict");
        assert_eq!(system.read("/entry"), b"contents");
    }

    fs::hard_link(system.path("/entry"), system.path("/alias")).expect("alias");
    for order in [&create, &remove] {
        assert_eq!(file_ensure(&system, order).expect_err("hard link").code, "owned_revision_conflict");
    }
    fs::remove_file(system.path("/alias")).expect("unlink alias");
    assert_eq!(file_ensure(&system, &remove), Ok(1));
    assert_eq!(file_ensure(&system, &remove), Ok(0));
    assert_eq!(fs::read_dir(system.root()).expect("root").count(), 0);

    let mut missing = remove;
    missing["path"] = json!("/missing/entry");
    assert_eq!(file_ensure(&system, &missing), Ok(0));
}

#[test]
fn file_ensure_path_guard_refuses_other_entries_and_conflicting_inputs() {
    let mut system = Fake::new();
    let content = system.put(b"contents");
    let (uid, gid) = me();
    let create = |path| json!({
        "state": "file", "path": path, "content": content,
        "owner": {"user": "self", "group": "self", "mode": "0640"}, "expect_absent": true
    });
    let remove = |path| json!({
        "state": "absent", "path": path,
        "from_revision": {"sha256": sha256(b"contents"), "uid": uid, "gid": gid, "mode": "0640"}
    });
    system.write("/real/file", b"unowned");
    std::os::unix::fs::symlink(system.path("/real/file"), system.path("/link")).expect("file link");
    std::os::unix::fs::symlink(system.path("/real"), system.path("/parent")).expect("parent link");
    for path in ["/link", "/parent/file", "/real", "/real/file"] {
        assert!(file_ensure(&system, &create(path)).is_err(), "{path}");
        assert!(file_ensure(&system, &remove(path)).is_err(), "{path}");
    }
    assert_eq!(system.read("/real/file"), b"unowned");
    assert!(fs::symlink_metadata(system.path("/link")).expect("kept").is_symlink());

    let mut conflicting = create("/new");
    conflicting["from_sha256"] = json!(sha256(b"contents"));
    let mut recursive = remove("/real");
    recursive["recursive"] = json!(true);
    for input in [&conflicting, &recursive] {
        assert_eq!(file_ensure(&system, input).expect_err("invalid guard").code, "host.input_invalid");
    }
    assert!(!system.path("/new").exists());
    assert!(system.path("/real/file").is_file());
}

#[test]
fn creates_a_complete_file_and_only_deletes_the_matching_revision() {
    let mut system = Fake::new();
    let content = system.put(b"complete contents");
    let create = json!({
        "path": "/entry", "content": content,
        "owner": {"user": "self", "group": "self", "mode": "0640"}
    });
    let delete = json!({"path": "/entry", "sha256": sha256(b"complete contents")});
    assert_eq!(file_create_if_absent(&system, &create).expect("create"), 1);
    let meta = fs::symlink_metadata(system.path("/entry")).expect("file");
    assert_eq!(system.read("/entry"), b"complete contents");
    assert_eq!(meta.mode() & 0o7777, 0o640);
    assert_eq!((meta.uid(), meta.gid()), me());
    assert_eq!(file_create_if_absent(&system, &create).expect("repeat"), 0);
    system.write("/entry", b"different contents");
    assert_eq!(
        file_create_if_absent(&system, &create)
            .expect_err("conflict")
            .code,
        "owned_revision_conflict"
    );
    assert_eq!(
        file_delete_if_digest(&system, &delete)
            .expect_err("conflict")
            .code,
        "owned_revision_conflict"
    );
    assert_eq!(system.read("/entry"), b"different contents");
    system.write("/entry", b"complete contents");
    assert_eq!(file_delete_if_digest(&system, &delete).expect("delete"), 1);
    assert_eq!(file_delete_if_digest(&system, &delete).expect("repeat"), 0);
    assert_eq!(
        fs::read_dir(system.root()).expect("root").count(),
        0,
        "scratch is removed"
    );
}

#[test]
fn releases_the_directory_lock_even_if_a_child_inherited_the_descriptor() {
    let system = Fake::new();
    system.write("/entry", b"contents");
    let digest = sha256(b"contents");
    let mut entry = crate::conditional::Entry::open(&system, "/entry").expect("parent directory");
    let _inherited = entry.folder.try_clone().expect("duplicate descriptor");
    assert_eq!(
        crate::conditional::delete_entry(&mut entry, &digest, None),
        Ok(1)
    );
    let contender = fs::File::open(system.root()).expect("independent directory descriptor");
    assert!(matches!(
        contender.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    drop(entry);
    let delete = json!({"path": "/entry", "sha256": digest});
    assert_eq!(file_delete_if_digest(&system, &delete), Ok(0));
}

#[test]
fn conditional_file_actions_refuse_links_and_link_parents() {
    let mut system = Fake::new();
    let content = system.put(b"bytes");
    system.write("/real/file", b"bytes");
    std::os::unix::fs::symlink(system.path("/real/file"), system.path("/link")).expect("file link");
    std::os::unix::fs::symlink(system.path("/real"), system.path("/parent")).expect("parent link");
    for path in ["/link", "/parent/file"] {
        let create = json!({"path": path, "content": content, "owner": {"user": "self", "group": "self", "mode": "0640"}});
        assert!(
            file_create_if_absent(&system, &create).is_err(),
            "{path} is refused"
        );
        let delete = json!({"path": path, "sha256": sha256(b"bytes")});
        assert!(
            file_delete_if_digest(&system, &delete).is_err(),
            "{path} is refused"
        );
    }
    assert_eq!(system.read("/real/file"), b"bytes");
}

#[test]
fn symlink_replay_compares_target_text_and_preserves_every_conflict() {
    let system = Fake::new();
    let input =
        |path| json!({"path": path, "target": "/release/current", "user": "self", "group": "self"});
    assert_eq!(
        symlink_publish_if_absent(&system, &input("/entry")).expect("publish dangling link"),
        1
    );
    assert_eq!(
        symlink_publish_if_absent(&system, &input("/entry")).expect("repeat"),
        0
    );
    std::os::unix::fs::symlink("/release//current", system.path("/different")).expect("other link");
    system.write("/regular", b"keep");
    for path in ["/different", "/regular"] {
        assert_eq!(
            symlink_publish_if_absent(&system, &input(path))
                .expect_err("conflict")
                .code,
            "owned_revision_conflict"
        );
    }
    assert_eq!(
        fs::read_link(system.path("/different"))
            .expect("link")
            .as_os_str(),
        "/release//current"
    );
    assert_eq!(system.read("/regular"), b"keep");
}

#[test]
fn apt_resolves_and_simulates_exact_versions_and_reports_dependencies() {
    let system = Fake::new();
    system.answers.replace(vec![
        ("/usr/bin/apt-cache", "example:\n  Installed: (none)\n  Candidate: 2:1.0~rc1-1\n".to_owned()),
        ("/usr/bin/apt-get", "Inst example (2:1.0~rc1-1 stable [amd64])\nInst dependency:amd64 [1.0] (2.0 stable [amd64])\nRemv conflicting [3.0]\nConf example (2:1.0~rc1-1 stable [amd64])\n".to_owned()),
    ]);
    let result =
        apt_plan(&system, &json!({"state": "present", "package": "example"})).expect("plan");
    assert_eq!(
        serde_json::to_value(result).expect("json"),
        json!({
            "candidate": "2:1.0~rc1-1",
            "install": [{"package": "example", "version": "2:1.0~rc1-1"}, {"package": "dependency:amd64", "version": "2.0"}],
            "remove": ["conflicting"]
        })
    );
    assert_eq!(
        system.ran.borrow()[1].last().expect("pin"),
        "example=2:1.0~rc1-1"
    );
    assert!(
        system.ran.borrow()[1].iter().any(|arg| arg == "--simulate"),
        "planning is read-only"
    );
    system.answers.replace(vec![(
        "/usr/bin/apt-get",
        "Remv reverse-dependency [2]\nRemv example [1]\n".to_owned(),
    )]);
    let result =
        apt_plan(&system, &json!({"state": "absent", "package": "example"})).expect("remove plan");
    assert_eq!(
        serde_json::to_value(result).expect("json"),
        json!({
            "candidate": null, "install": [], "remove": ["reverse-dependency", "example"]
        })
    );
    assert_eq!(
        system.ran.borrow()[2].last().expect("operand"),
        "?exact-name(example)"
    );
}

#[test]
fn apt_checks_archive_pins_and_redacts_command_failures() {
    let system = Fake::new();
    system.answers.replace(vec![
        (
            "/usr/bin/apt-cache",
            "example | 2:1.0-1 | https://example.invalid stable/main\n".to_owned(),
        ),
        (
            "/usr/bin/apt-get",
            "Inst example (2:1.0-1 stable [amd64])\n".to_owned(),
        ),
    ]);
    let result = apt_plan(
        &system,
        &json!({"state": "present", "package": "example", "version": "2:1.0-1"}),
    )
    .expect("exact");
    assert_eq!(
        serde_json::to_value(result).expect("json")["candidate"],
        "2:1.0-1"
    );
    let result = apt_plan(
        &system,
        &json!({"state": "present", "package": "example", "version": "1.0-1"}),
    )
    .expect("missing");
    assert_eq!(
        serde_json::to_value(result).expect("json"),
        json!({"candidate": null, "install": [], "remove": []})
    );
    assert_eq!(system.ran("/usr/bin/apt-get"), 1);
    system.fail.replace(vec!["/usr/bin/apt-get"]);
    system
        .fail_detail
        .replace(Some("private source diagnostic".to_owned()));
    let failure = apt_manager_version(&system, &json!({})).expect_err("failed tool");
    assert_eq!(failure.detail, "APT version read failed");
}

#[test]
fn apt_refresh_only_reads_the_named_system_source_and_disables_list_cleanup() {
    let system = Fake::new();
    let path = "/etc/apt/sources.list.d/debian.sources";
    system.write(path, b"source");
    assert_eq!(
        apt_index_refresh(&system, &json!({"source_list": path})).expect("refresh"),
        1
    );
    assert_eq!(
        system.ran.borrow()[0],
        [
            "/usr/bin/env",
            "LC_ALL=C",
            "DEBIAN_FRONTEND=noninteractive",
            "/usr/bin/apt-get",
            "-o",
            "Dir::Etc::sourcelist=/etc/apt/sources.list.d/debian.sources",
            "-o",
            "Dir::Etc::sourceparts=-",
            "-o",
            "APT::Get::List-Cleanup=false",
            "update",
            "--error-on=any",
        ]
    );
    std::os::unix::fs::symlink(system.path(path), system.path("/etc/apt/sources.list"))
        .expect("source link");
    for input in [
        json!({"source_list": "/tmp/source.list"}),
        json!({"source_list": "/etc/apt/sources.list"}),
        json!({"source_list": path, "args": ["--allow-insecure-repositories"]}),
    ] {
        assert!(
            apt_index_refresh(&system, &input).is_err(),
            "input is refused"
        );
    }
    assert_eq!(system.ran("/usr/bin/apt-get"), 1);
}

#[test]
fn apt_manager_version_uses_only_the_banner_line() {
    let system = Fake::new();
    system.answers.replace(vec![(
        "/usr/bin/apt-get",
        "apt 2.6.1 (amd64)\nSupported modules:\n".to_owned(),
    )]);
    let version = apt_manager_version(&system, &json!({})).expect("banner");
    assert_eq!(
        serde_json::to_value(version).expect("json"),
        json!({"version": "apt 2.6.1 (amd64)"})
    );
    assert_eq!(
        system.ran.borrow()[0].last().expect("argument"),
        "--version"
    );
}

#[test]
fn directory_publish_moves_the_checked_inode_and_recovers_its_result() {
    let system = Fake::new();
    let (uid, gid) = me();
    fs::create_dir_all(system.path("/staging/tree")).expect("staging");
    fs::create_dir(system.path("/published")).expect("parent");
    fs::write(system.path("/staging/tree/readme"), "published bytes").expect("file");
    let input = json!({"source":"/staging/tree","path":"/published/one","uid":uid,"gid":gid});
    let recorded = std::cell::RefCell::new(None);
    assert_eq!(crate::directory_publish::publish(&system, &input, None, &|value| {
        assert!(system.path("/staging/tree/readme").is_file());
        assert!(!system.path("/published/one").exists());
        recorded.replace(Some(value.clone()));
        Ok(())
    }), Ok(1));
    assert_eq!(fs::read(system.path("/published/one/readme")).expect("published"), b"published bytes");
    assert!(!system.path("/staging/tree").exists());
    assert_eq!(crate::directory_publish::publish(&system, &input, recorded.borrow().as_ref(), &|_| panic!("new note")), Ok(0));
    assert_eq!(crate::directory_publish::publish(&system, &input, None, &|_| panic!("new note")).expect_err("unowned replay").code,
        "owned_revision_conflict");
}

#[test]
fn directory_publish_an_entry_created_after_the_note_is_preserved() {
    let system = Fake::new();
    let (uid, gid) = me();
    fs::create_dir(system.path("/source")).expect("source");
    let input = json!({"source":"/source","path":"/destination","uid":uid,"gid":gid});
    let err = crate::directory_publish::publish(&system, &input, None, &|_| {
        fs::create_dir(system.path("/destination")).expect("competitor");
        Ok(())
    }).expect_err("occupied");
    assert_eq!(err.code, "owned_revision_conflict");
    assert!(system.path("/source").is_dir());
    assert!(system.path("/destination").is_dir());
}

#[test]
fn directory_publish_refuses_ownership_symlinks_and_an_unwritten_note_before_effects() {
    let system = Fake::new();
    let (uid, gid) = me();
    fs::create_dir(system.path("/source")).expect("source");
    std::os::unix::fs::symlink(system.path("/source"), system.path("/alias")).expect("link");
    for (from, path, owner, code) in [
        ("/source", "/published", uid ^ 1, "owned_revision_conflict"),
        ("/alias", "/published", uid, "owned_revision_conflict"),
        ("/source", "/alias", uid, "owned_revision_conflict"),
        ("/source", "/alias/published", uid, "directory.publish_failed"),
        ("/source", "/source/child", uid, "host.input_invalid"),
        ("/source", "/published", uid, "directory.publish_failed"),
    ] {
        let input = json!({"source":from,"path":path,"uid":owner,"gid":gid});
        assert_eq!(crate::directory_publish::publish(&system, &input, None, &|_| Err("no journal".to_owned()))
            .expect_err("refused").code, code);
    }
    assert!(system.path("/source").is_dir());
    assert!(!system.path("/published").exists());
}

#[test]
fn file_ensure_owner_line_writes_a_missing_or_marked_file_and_refuses_any_other() {
    let mut system = Fake::new();
    let marker = "X-Orbit-Process-ID=7";
    let unit = system.put(b"[Unit]\nX-Orbit-Process-ID=7\nDescription=new\n");
    let order = json!({
        "state": "file", "path": "/unit", "content": unit,
        "owner": {"user": "self", "group": "self", "mode": "0644"}, "owner_line": marker
    });
    // A missing file is written, and a repeat changes nothing.
    assert_eq!(file_ensure(&system, &order), Ok(1));
    assert_eq!(file_ensure(&system, &order), Ok(0));
    // An earlier render of the same Process (its marker, other bytes) is converged.
    system.write("/unit", b"[Unit]\r\nX-Orbit-Process-ID=7\r\nDescription=old\r\n");
    assert_eq!(file_ensure(&system, &order), Ok(1));
    assert_eq!(system.read("/unit"), b"[Unit]\nX-Orbit-Process-ID=7\nDescription=new\n");
    // Another Process's file, or one without the marker, is refused untouched; a marker inside a longer line is not the marker.
    for foreign in [&b"[Unit]\nX-Orbit-Process-ID=8\n"[..], b"[Unit]\nDescription=hand made\n", b"# X-Orbit-Process-ID=7 copied\n"] {
        system.write("/unit", foreign);
        assert_eq!(file_ensure(&system, &order).expect_err("foreign").code, "file.owner_mismatch");
        assert_eq!(system.read("/unit"), foreign);
    }
    // The line must be plain, alone as a guard, and held by the content itself.
    for (field, value) in [("owner_line", json!("")), ("owner_line", json!("a\nb")), ("expect_absent", json!(true)), ("from_sha256", json!(sha256(b"x")))] {
        let mut wrong = order.clone();
        wrong[field] = value;
        assert_eq!(file_ensure(&system, &wrong).expect_err(field).code, "host.input_invalid");
    }
    let mut unmarked = order;
    unmarked["owner_line"] = json!("X-Orbit-Process-ID=9");
    system.write("/unit", b"[Unit]\nX-Orbit-Process-ID=9\n");
    assert_eq!(file_ensure(&system, &unmarked).expect_err("content without the line").code, "host.input_invalid");
}
