//! `account.ensure` against an account database in a scratch root: `/etc/passwd` and `/etc/group` as the files source, lines
//! another NSS source holds beside them, and a `/proc` of process statuses. The change commands edit the files as the shadow
//! tools do.

use std::cell::RefCell;
use std::fs;
use std::path::Path;

use serde_json::json;

use super::*;

struct Db {
    root: tempfile::TempDir,
    /// Passwd and group lines that only another source, such as LDAP, answers.
    remote: RefCell<(Vec<String>, Vec<String>)>,
    /// Every change command, as it ran.
    changed: RefCell<Vec<Vec<String>>>,
    /// A change program that fails.
    fail: RefCell<Option<&'static str>>,
    /// A change program that answers success and changes nothing.
    ignore: RefCell<Option<&'static str>>,
    /// A name another source resolves to a canonical one, such as a case-folded directory name.
    alias: RefCell<Option<(&'static str, &'static str)>>,
}

impl Db {
    fn new() -> Self {
        let db = Self {
            root: tempfile::tempdir().expect("a scratch root"),
            remote: RefCell::default(),
            changed: RefCell::default(),
            fail: RefCell::default(),
            ignore: RefCell::default(),
            alias: RefCell::default(),
        };
        fs::create_dir_all(db.path("/etc")).expect("etc");
        fs::create_dir_all(db.path("/proc/1")).expect("proc");
        fs::write(db.path("/proc/1/status"), "Name:\tinit\nUid:\t0\t0\t0\t0\n").expect("init");
        db.write(
            "passwd",
            &[
                "root:x:0:0:root:/root:/bin/bash",
                "www-data:x:33:33:www-data:/var/www:/usr/sbin/nologin",
            ],
        );
        db.write("group", &["root:x:0:", "www-data:x:33:"]);
        db
    }

    fn lines(&self, database: &str) -> Vec<String> {
        fs::read_to_string(self.path(&format!("/etc/{database}")))
            .expect("database")
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn write(&self, database: &str, lines: &[&str]) {
        fs::write(
            self.path(&format!("/etc/{database}")),
            lines.iter().flat_map(|line| [*line, "\n"]).collect::<String>(),
        )
        .expect("database");
    }

    fn edit(&self, database: &str, edit: impl FnOnce(&mut Vec<Vec<String>>)) {
        let mut rows = self
            .lines(database)
            .iter()
            .map(|line| line.split(':').map(str::to_owned).collect())
            .collect();
        edit(&mut rows);
        self.write(
            database,
            &rows
                .iter()
                .map(|row: &Vec<String>| row.join(":"))
                .collect::<Vec<_>>()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
        );
    }

    fn process(&self, pid: u32, uid: u32) {
        fs::create_dir_all(self.path(&format!("/proc/{pid}"))).expect("proc");
        fs::write(
            self.path(&format!("/proc/{pid}/status")),
            format!("Name:\tphp\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
        )
        .expect("status");
    }
}

/// The value after `flag` in `argv`.
fn value<'a>(argv: &'a [String], flag: &str) -> Option<&'a str> {
    argv.iter()
        .position(|arg| arg == flag)
        .map(|at| argv[at + 1].as_str())
}

impl System for Db {
    fn root(&self) -> &Path {
        self.root.path()
    }

    fn run(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("account.ensure runs no plain command: {argv:?}"))
    }

    #[expect(clippy::panic_in_result_fn, reason = "an argv without `--` before the name fails the test")]
    fn change(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        self.changed.borrow_mut().push(argv.to_vec());
        let [program, .., dashes, name] = argv else {
            return Err("no name".to_owned());
        };
        assert_eq!(dashes, "--", "the name follows `--`");
        if *self.fail.borrow() == Some(program.as_str()) {
            return Err("scripted failure".to_owned());
        }
        if *self.ignore.borrow() == Some(program.as_str()) {
            return Ok(String::new());
        }
        let name = name.clone();
        match program.as_str() {
            "/usr/sbin/groupadd" => self.edit("group", |rows| {
                rows.push(vec![
                    name,
                    "x".into(),
                    value(argv, "--gid").expect("gid").into(),
                    String::new(),
                ]);
            }),
            "/usr/sbin/groupmod" => {
                let gid = value(argv, "--gid").expect("gid").to_owned();
                let mut old = String::new();
                self.edit("group", |rows| {
                    rows.iter_mut()
                        .filter(|row| row[0] == name)
                        .for_each(|row| old = std::mem::replace(&mut row[2], gid.clone()));
                });
                self.edit("passwd", |rows| {
                    rows.iter_mut()
                        .filter(|row| row[3] == old)
                        .for_each(|row| row[3] = gid.clone());
                });
            }
            "/usr/sbin/useradd" => {
                let home = value(argv, "--home-dir").expect("home").to_owned();
                if argv.iter().any(|arg| arg == "--create-home") {
                    fs::create_dir_all(self.path(&home)).expect("home");
                }
                let row = vec![
                    name,
                    "x".into(),
                    value(argv, "--uid").expect("uid").into(),
                    value(argv, "--gid").expect("gid").into(),
                    String::new(),
                    home,
                    value(argv, "--shell").expect("shell").into(),
                ];
                self.edit("passwd", |rows| rows.push(row));
            }
            "/usr/sbin/usermod" => self.edit("passwd", |rows| {
                for row in rows.iter_mut().filter(|row| row[0] == name) {
                    for (flag, at) in [("--uid", 2), ("--gid", 3), ("--home", 5), ("--shell", 6)] {
                        if let Some(value) = value(argv, flag) {
                            row[at] = value.to_owned();
                        }
                    }
                }
            }),
            "/usr/sbin/userdel" => {
                let home = self
                    .lines("passwd")
                    .iter()
                    .find(|line| line.starts_with(&format!("{name}:")))
                    .map(|line| line.split(':').nth(5).expect("home").to_owned());
                self.edit("passwd", |rows| rows.retain(|row| row[0] != name));
                if let Some(home) = home.filter(|_| argv.iter().any(|arg| arg == "--remove")) {
                    fs::remove_dir_all(self.path(&home)).expect("remove home");
                }
                // USERGROUPS_ENAB: the user's own group goes with it when no one else uses it.
                self.edit("group", |rows| {
                    rows.retain(|row| row[0] != name || !row[3].is_empty());
                });
            }
            "/usr/sbin/groupdel" => self.edit("group", |rows| rows.retain(|row| row[0] != name)),
            other => return Err(format!("not a change program: {other}")),
        }
        Ok(String::new())
    }

    #[expect(clippy::panic_in_result_fn, reason = "a getent argv other than the fixed one fails the test")]
    fn status(&self, _seconds: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        let [program, dashes, database, key] = argv else {
            return Err("not a getent call".to_owned());
        };
        assert_eq!(
            (program.as_str(), dashes.as_str()),
            ("/usr/bin/getent", "--")
        );
        let remote = self.remote.borrow();
        let (at, remote) = if database == "passwd" {
            (2, &remote.0)
        } else {
            (2, &remote.1)
        };
        let key = self
            .alias
            .borrow()
            .filter(|(alias, _)| database == "passwd" && alias == key)
            .map_or_else(|| key.clone(), |(_, name)| name.to_owned());
        let numeric = key.bytes().all(|byte| byte.is_ascii_digit());
        let found = self
            .lines(database)
            .into_iter()
            .chain(remote.iter().cloned())
            .find(|line| line.split(':').nth(if numeric { at } else { 0 }) == Some(key.as_str()));
        Ok(found.map_or((Some(2), Vec::new()), |line| {
            (Some(0), format!("{line}\n").into_bytes())
        }))
    }

    fn blob(&self, _sha256: &str) -> Result<Vec<u8>, String> {
        Err("no blobs".to_owned())
    }
}

fn app() -> serde_json::Value {
    json!({"state": "present", "user": "app", "uid": 2001, "group": "app", "gid": 2001, "home": "/srv/app", "shell": "/bin/bash"})
}

fn with(mut input: serde_json::Value, key: &str, value: serde_json::Value) -> serde_json::Value {
    input[key] = value;
    input
}

fn gone() -> serde_json::Value {
    json!({"state": "absent", "user": "app", "group": "app"})
}

#[test]
fn account_ensure_creates_the_group_and_the_account_with_fixed_argv_and_no_home() {
    let db = Db::new();
    assert_eq!(account_ensure(&db, &app()).expect("created"), 2);
    assert_eq!(
        *db.changed.borrow(),
        [
            strings(&["/usr/sbin/groupadd", "--gid", "2001", "--", "app"]),
            strings(&[
                "/usr/sbin/useradd",
                "--uid",
                "2001",
                "--gid",
                "2001",
                "--no-user-group",
                "--home-dir",
                "/srv/app",
                "--shell",
                "/bin/bash",
                "--no-create-home",
                "--",
                "app"
            ]),
        ]
    );
    assert!(
        !db.path("/srv/app").exists(),
        "no home folder unless the input asks"
    );
    assert_eq!(
        account_read(&db, &json!({"user": "app"})).expect("read"),
        Account::Present {
            user: "app".into(),
            uid: 2001,
            gid: 2001,
            group: "app".into(),
            home: "/srv/app".into()
        }
    );
    // A repeat changes nothing.
    db.changed.borrow_mut().clear();
    assert_eq!(account_ensure(&db, &app()).expect("repeat"), 0);
    assert!(db.changed.borrow().is_empty());
}

#[test]
fn account_ensure_makes_the_home_folder_only_when_asked() {
    let db = Db::new();
    assert_eq!(
        account_ensure(&db, &with(app(), "create_home", json!(true))).expect("created"),
        2
    );
    assert!(db.changed.borrow()[1].contains(&"--create-home".to_owned()));
    assert!(db.path("/srv/app").is_dir());
}

#[test]
fn account_ensure_changes_only_the_fields_that_differ() {
    let db = Db::new();
    account_ensure(&db, &app()).expect("created");
    db.changed.borrow_mut().clear();
    assert_eq!(
        account_ensure(&db, &with(app(), "shell", json!("/usr/sbin/nologin"))).expect("shell"),
        1
    );
    assert_eq!(
        *db.changed.borrow(),
        [strings(&[
            "/usr/sbin/usermod",
            "--shell",
            "/usr/sbin/nologin",
            "--",
            "app"
        ])]
    );
    db.changed.borrow_mut().clear();
    // A new home changes the field only: `usermod` gets no `--move-home`, and no folder is made.
    assert_eq!(
        account_ensure(
            &db,
            &with(
                with(app(), "shell", json!("/usr/sbin/nologin")),
                "home",
                json!("/srv/other")
            )
        )
        .expect("home"),
        1
    );
    assert_eq!(
        *db.changed.borrow(),
        [strings(&[
            "/usr/sbin/usermod",
            "--home",
            "/srv/other",
            "--",
            "app"
        ])]
    );
    assert!(!db.path("/srv/other").exists());
}

#[test]
fn account_ensure_changes_a_uid_or_gid_only_when_the_input_allows_it() {
    let db = Db::new();
    account_ensure(&db, &app()).expect("created");
    db.changed.borrow_mut().clear();
    assert_eq!(
        account_ensure(&db, &with(app(), "uid", json!(2002)))
            .expect_err("uid")
            .code,
        "account.id_change_refused"
    );
    assert_eq!(
        account_ensure(&db, &with(app(), "gid", json!(2002)))
            .expect_err("gid")
            .code,
        "account.id_change_refused"
    );
    assert!(db.changed.borrow().is_empty(), "a refusal changes nothing");
    assert_eq!(
        account_ensure(
            &db,
            &with(
                with(app(), "uid", json!(2002)),
                "allow_id_change",
                json!(true)
            )
        )
        .expect("uid"),
        1
    );
    assert_eq!(
        *db.changed.borrow(),
        [strings(&[
            "/usr/sbin/usermod",
            "--uid",
            "2002",
            "--",
            "app"
        ])]
    );
    db.changed.borrow_mut().clear();
    // The group's gid changes with groupmod, and the account's primary gid follows it.
    let moved = with(
        with(with(app(), "uid", json!(2002)), "gid", json!(2003)),
        "allow_id_change",
        json!(true),
    );
    assert_eq!(account_ensure(&db, &moved).expect("gid"), 1);
    assert_eq!(
        *db.changed.borrow(),
        [strings(&[
            "/usr/sbin/groupmod",
            "--gid",
            "2003",
            "--",
            "app"
        ])]
    );
    assert_eq!(
        account_ensure(
            &db,
            &with(with(app(), "uid", json!(2002)), "gid", json!(2003))
        )
        .expect("repeat"),
        0
    );
}

#[test]
fn account_ensure_moves_an_account_to_its_group_only_when_allowed() {
    let db = Db::new();
    db.write("group", &["root:x:0:", "app:x:2001:", "staff:x:50:"]);
    db.write(
        "passwd",
        &[
            "root:x:0:0:root:/root:/bin/bash",
            "app:x:2001:50::/srv/app:/bin/bash",
        ],
    );
    assert_eq!(
        account_ensure(&db, &app()).expect_err("gid").code,
        "account.id_change_refused"
    );
    assert_eq!(
        account_ensure(&db, &with(app(), "allow_id_change", json!(true))).expect("moved"),
        1
    );
    assert_eq!(
        *db.changed.borrow(),
        [strings(&[
            "/usr/sbin/usermod",
            "--gid",
            "2001",
            "--",
            "app"
        ])]
    );
}

#[test]
fn account_ensure_refuses_a_uid_or_gid_another_account_or_group_holds() {
    let db = Db::new();
    assert_eq!(
        account_ensure(&db, &with(app(), "uid", json!(33)))
            .expect_err("uid")
            .code,
        "account.id_taken"
    );
    assert_eq!(
        account_ensure(&db, &with(app(), "gid", json!(33)))
            .expect_err("gid")
            .code,
        "account.id_taken"
    );
    assert!(db.changed.borrow().is_empty());
}

#[test]
fn account_ensure_removes_the_account_and_its_group_and_keeps_the_home() {
    let db = Db::new();
    account_ensure(&db, &with(app(), "create_home", json!(true))).expect("created");
    db.changed.borrow_mut().clear();
    assert_eq!(account_ensure(&db, &gone()).expect("removed"), 2);
    assert_eq!(
        db.changed.borrow()[0],
        strings(&["/usr/sbin/userdel", "--", "app"])
    );
    assert_eq!(
        account_read(&db, &json!({"user": "app"})).expect("read"),
        Account::Absent
    );
    assert!(!db
        .lines("group")
        .iter()
        .any(|line| line.starts_with("app:")));
    assert!(
        db.path("/srv/app").is_dir(),
        "the home folder stays unless the input asks"
    );
    db.changed.borrow_mut().clear();
    assert_eq!(account_ensure(&db, &gone()).expect("repeat"), 0);
    assert!(db.changed.borrow().is_empty());
}

#[test]
fn account_ensure_removes_the_home_and_a_group_userdel_left_when_asked() {
    let db = Db::new();
    account_ensure(&db, &with(app(), "create_home", json!(true))).expect("created");
    db.write("group", &["root:x:0:", "app:x:2001:app"]);
    db.changed.borrow_mut().clear();
    assert_eq!(
        account_ensure(&db, &with(gone(), "remove_home", json!(true))).expect("removed"),
        2
    );
    assert_eq!(
        *db.changed.borrow(),
        [
            strings(&["/usr/sbin/userdel", "--remove", "--", "app"]),
            strings(&["/usr/sbin/groupdel", "--", "app"])
        ]
    );
    assert!(!db.path("/srv/app").exists());
}

#[test]
fn account_ensure_refuses_to_remove_an_account_that_runs_processes() {
    let db = Db::new();
    account_ensure(&db, &app()).expect("created");
    db.process(4242, 2001);
    db.changed.borrow_mut().clear();
    assert_eq!(
        account_ensure(&db, &gone()).expect_err("in use").code,
        "account.in_use"
    );
    assert!(db.changed.borrow().is_empty());
}

#[test]
fn account_ensure_refuses_to_remove_a_group_another_user_uses() {
    for (passwd, group) in [
        ("other:x:2002:2001::/srv/other:/bin/sh", "app:x:2001:"),
        ("other:x:2002:2002::/srv/other:/bin/sh", "app:x:2001:other"),
    ] {
        let db = Db::new();
        db.write("passwd", &["app:x:2001:2001::/srv/app:/bin/bash", passwd]);
        db.write("group", &[group, "other:x:2002:"]);
        assert_eq!(
            account_ensure(&db, &gone()).expect_err(group).code,
            "account.group_in_use",
            "{passwd} {group}"
        );
        assert!(db.changed.borrow().is_empty());
    }
}

#[test]
fn account_ensure_refuses_to_remove_an_account_whose_primary_group_is_another() {
    let db = Db::new();
    db.write("passwd", &["app:x:2001:33::/srv/app:/bin/bash"]);
    assert_eq!(
        account_ensure(&db, &gone()).expect_err("group").code,
        "account.group_conflict"
    );
}

#[test]
fn account_ensure_changes_no_account_another_nss_source_holds() {
    let db = Db::new();
    db.remote
        .borrow_mut()
        .0
        .push("app:x:2001:2001::/srv/app:/bin/bash".into());
    db.remote.borrow_mut().1.push("app:x:2001:".into());
    // It answers 0 when the account already holds the desired state, and refuses any change to it.
    assert_eq!(account_ensure(&db, &app()).expect("matches"), 0);
    assert_eq!(
        account_ensure(&db, &with(app(), "shell", json!("/bin/sh")))
            .expect_err("ldap")
            .code,
        "account.not_local"
    );
    assert_eq!(
        account_ensure(&db, &gone()).expect_err("ldap").code,
        "account.not_local"
    );
    // An alias that resolves to another canonical name.
    let db = Db::new();
    db.remote
        .borrow_mut()
        .0
        .push("app-ad:x:2001:2001::/srv/app:/bin/bash".into());
    db.remote.borrow_mut().1.push("app:x:2001:".into());
    *db.alias.borrow_mut() = Some(("app", "app-ad"));
    assert_eq!(
        account_ensure(&db, &app()).expect_err("alias").code,
        "account.not_local"
    );
    assert!(db.changed.borrow().is_empty());
}

#[test]
fn account_ensure_takes_only_its_typed_input() {
    let db = Db::new();
    let mut bad = vec![
        json!(["app"]),
        json!("app"),
        json!({}),
        with(app(), "argv", json!(["/bin/sh"])),
        with(app(), "state", json!("locked")),
        with(gone(), "uid", json!(2001)),
        with(app(), "uid", json!(u32::MAX)),
        with(app(), "uid", json!(-1)),
    ];
    for user in ["-app", "--help", "App", "a b", "a:b", ""] {
        bad.push(with(app(), "user", json!(user)));
        bad.push(with(app(), "group", json!(user)));
        bad.push(with(gone(), "user", json!(user)));
    }
    for path in ["srv/app", "/srv/../etc", "/srv/a:b", "/", "/srv/app\n"] {
        bad.push(with(app(), "home", json!(path)));
        bad.push(with(app(), "shell", json!(path)));
    }
    let mut missing = app();
    missing.as_object_mut().expect("object").remove("shell");
    bad.push(missing);
    for input in bad {
        assert_eq!(
            account_ensure(&db, &input).expect_err("refused").code,
            "host.input_invalid",
            "{input}"
        );
    }
    assert!(
        db.changed.borrow().is_empty(),
        "a refused input changes nothing"
    );
}

#[test]
fn account_ensure_fails_a_change_or_a_read_back_that_does_not_hold() {
    let db = Db::new();
    *db.fail.borrow_mut() = Some("/usr/sbin/useradd");
    assert_eq!(
        account_ensure(&db, &app()).expect_err("useradd").code,
        "account.ensure_failed"
    );
    let db = Db::new();
    account_ensure(&db, &app()).expect("created");
    *db.ignore.borrow_mut() = Some("/usr/sbin/usermod");
    assert_eq!(
        account_ensure(&db, &with(app(), "shell", json!("/bin/sh")))
            .expect_err("read-back")
            .code,
        "account.ensure_failed"
    );
}

#[test]
fn the_node_runs_a_change_command_in_a_clean_environment() {
    let system = NodeSystem::new("/nonexistent");
    let env = system
        .change(10, &strings(&["/usr/bin/env"]))
        .expect("env runs");
    assert_eq!(env, "PATH=/usr/sbin:/usr/bin:/sbin:/bin\n");
}
