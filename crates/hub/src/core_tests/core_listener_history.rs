//! `2026_12_29_100000_firewall_exposures` on a database from before the Hub kept which websocket listener an Instance was
//! given: what its Operations tell is recovered for each side, and what they leave open is said.

use std::path::Path;

use orbit_hub_core::db::{hub_names, websockets as wdb};
use orbit_hub_core::firewall::exposures::Records;
use orbit_hub_core::operations::attach;
use serde_json::{Value, json};

use super::core_node_ids::{KEY, hub, open, start, texts, undo};
use crate::app;

/// The hour `hour` of the day the fixtures are about.
fn at(hour: u8) -> String {
    format!("2026-12-18 {hour:02}:00:00+00:00")
}

/// One Operation, which ran half an hour.
struct Did {
    kind: &'static str,
    node: &'static str,
    hour: u8,
    input: Value,
    status: &'static str,
    result: Value,
    error: Option<&'static str>,
    /// Its row in the history of releases: the commit it was to release, and the one on record as serving then.
    release: Option<(&'static str, Option<&'static str>)>,
}

fn did(
    kind: &'static str,
    node: &'static str,
    hour: u8,
    input: Value,
    status: &'static str,
) -> Did {
    Did {
        kind,
        node,
        hour,
        input,
        status,
        result: json!({}),
        error: None,
        release: None,
    }
}

/// `role` came to `node`.
fn added(node: &'static str, hour: u8) -> Did {
    did(
        "node.role_add",
        node,
        hour,
        json!({"role": "websocket"}),
        "succeeded",
    )
}

/// Its removal from `node`, where it was active.
fn removed(node: &'static str, hour: u8, status: &'static str) -> Did {
    let input = json!({"role": "websocket", "previous": "active"});
    did("node.role_remove", node, hour, input, status)
}

/// A change of Instance 1 on `web`.
fn change(kind: &'static str, hour: u8, status: &'static str) -> Did {
    did(kind, "web", hour, json!({"instance_id": 1}), status)
}

const C1: &str = "1111111111111111111111111111111111111111";
const C2: &str = "2222222222222222222222222222222222222222";
const C3: &str = "3333333333333333333333333333333333333333";

/// A release of `commit` in place of `from`, which the web node read back as retained.
fn released(hour: u8, commit: &'static str, from: Option<&'static str>) -> Did {
    Did {
        result: json!({"instance_id": 1, "action": "deploy", "commit": commit, "live": commit, "old": from}),
        release: Some((commit, from)),
        ..change("instance.deploy", hour, "succeeded")
    }
}

/// A rollback from `from` to `commit`.
fn returned(hour: u8, commit: &'static str, from: &'static str) -> Did {
    Did {
        kind: "instance.rollback",
        ..released(hour, commit, Some(from))
    }
}

/// A release of `commit` that failed, which leaves no result.
fn failed(hour: u8, commit: &'static str, from: &'static str, error: &'static str) -> Did {
    Did {
        status: "failed",
        result: Value::Null,
        error: Some(error),
        ..released(hour, commit, Some(from))
    }
}

/// Writes the row of `did` in the history of releases, for its Operation `id`.
fn write_release(db: &rusqlite::Connection, did: &Did, id: &str) {
    let Some((target, from)) = did.release else {
        return;
    };
    let kind = did.kind.trim_start_matches("instance.");
    let row = "INSERT INTO deployments (instance_id, operation, kind, origin, target_commit, from_commit, status, started_at)
               VALUES (1, ?1, ?2, 'manual', ?3, ?4, ?5, ?6)";
    let values = rusqlite::params![id, kind, target, from, did.status, at(did.hour)];
    db.execute(row, values).unwrap();
}

fn attached(hour: u8) -> Did {
    change("instance.websocket_add", hour, "succeeded")
}

fn relocated(from: &str, to: &'static str, hour: u8, status: &'static str) -> Did {
    let input = json!({"role": "websocket", "from": from, "instance_ids": [1]});
    did("node.role_relocate", to, hour, input, status)
}

/// A database of the previous release: the nodes `a`, `b`, `web`, `worker` and `new`; the split production Instance 1 on
/// `web` and `worker`, attached in hour 2 and released; the `websocket` role in each status of `roles`, since that hour; and
/// what `history` says. A listener is on record where the role is active.
fn before(path: &Path, roles: &[(&str, &str, u8)], history: &[Did]) {
    laravel::testing::__run(hub(path).scope(async || {
        app::migrate_without(&[hub_names::MIGRATION]).await.unwrap();
        app::to_present_names().await.unwrap();
        laravel::db::default_connection().unwrap().close().await;
    }));
    let db = open(path);
    for (last, node) in ["a", "b", "web", "worker", "new"].iter().enumerate() {
        let address = format!("10.44.0.{}", last + 10);
        let row =
            "INSERT INTO nodes (name, host, wireguard_ip, created_at) VALUES (?1, ?2, ?2, ?3)";
        db.execute(row, [*node, &address, &at(0)]).unwrap();
    }
    db.execute_batch(&format!(
        "INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at)
             VALUES (1, 'shop', 'shop', 'SHO', 'laravel-app', 'none', '{t}', '{t}');
         INSERT INTO instances (id, project_id, node, worker_node, name, status, kind, release_live, created_at, updated_at)
             VALUES (1, 1, 'web', 'worker', 'live', 'active', 'production', 'abc', '{t}', '{t}');
         INSERT INTO websocket_apps (id, name, app_id, key, secret, credential_generation, created_at, revision)
             VALUES (7001, 'chat', '1', 'k', 's', 1, '{t}', 1);
         INSERT INTO websocket_app_targets (instance_id, websocket_app_id, created_at, updated_at)
             VALUES (1, 7001, '{since}', '{since}');",
        t = at(0),
        // While the Operation that attached it ran.
        since = at(2).replace(":00:00+", ":20:00+"),
    ))
    .unwrap();
    for (node, status, since) in roles {
        let row = "INSERT INTO node_roles (node, role, status, created_at) VALUES (?1, 'websocket', ?2, ?3)";
        db.execute(row, [*node, *status, &at(*since)]).unwrap();
        if *status == "active" {
            let row = "INSERT INTO websocket_nodes (node, epoch, revision, address, applied_at)
                       SELECT name, 'e', 1, host, ?2 FROM nodes WHERE name = ?1";
            db.execute(row, [*node, &at(*since)]).unwrap();
        }
    }
    for (count, did) in history.iter().enumerate() {
        let row = "INSERT INTO operations (id, node, kind, params, status, result, created_at, finished_at, error)
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)";
        let ended = at(did.hour).replace(":00:00+", ":30:00+");
        let id = format!("00000000-0000-4000-8000-{count:012}");
        write_release(&db, did, &id);
        let values = rusqlite::params![
            id,
            did.node,
            did.kind,
            did.input.to_string(),
            did.status,
            did.result.to_string(),
            at(did.hour),
            ended,
            did.error,
        ];
        db.execute(row, values).unwrap();
    }
}

/// The listener of the web side and of the worker after the upgrade. `?` is an unresolved one and `-` is none.
fn given(path: &Path) -> String {
    start(path).unwrap();
    let sides = "SELECT group_concat(CASE
            WHEN EXISTS (SELECT 1 FROM websocket_unresolved_listeners u WHERE u.side = s.side) THEN '?'
            ELSE COALESCE((SELECT name FROM nodes WHERE id = s.listener), '-') END, ' ')
         FROM (SELECT 'web' AS side, listener_node AS listener FROM websocket_app_targets
               UNION ALL SELECT 'worker', worker_listener_node FROM websocket_app_targets) s";
    texts(&open(path), sides).remove(0)
}

fn upgraded(roles: &[(&str, &str, u8)], history: &[Did]) -> String {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    before(&path, roles, history);
    given(&path)
}

/// Before the Hub kept it, every change gave an Instance the listener on its own node, or else the first active one by name.
#[test]
fn an_attached_instance_has_the_listener_it_was_given() {
    // No Operation is needed where the listeners never changed since.
    let listeners = [("b", "active", 1), ("worker", "active", 1)];
    assert_eq!(upgraded(&listeners, &[]), "b worker");
    let one = [("b", "active", 1)];
    assert_eq!(upgraded(&one, &[added("b", 1), attached(2)]), "b b");
    // A listener that came later is not the one it has, until a deploy gave it that.
    let both = [("a", "active", 5), ("b", "active", 1)];
    let history = || vec![added("b", 1), attached(2), added("a", 5)];
    assert_eq!(upgraded(&both, &history()), "b b");
    let mut deployed = history();
    deployed.push(change("instance.deploy", 6, "succeeded"));
    assert_eq!(upgraded(&both, &deployed), "a a");
}

/// The removal failed and took the listener's record with it. Those who had it are found by what they were given, also where
/// another listener is active now.
#[test]
fn a_listener_whose_removal_failed_is_recovered_for_each_side() {
    let failed = [("a", "failed", 1)];
    let history = || vec![added("a", 1), attached(2), removed("a", 5, "failed")];
    assert_eq!(upgraded(&failed, &history()), "a a");
    let other = [("a", "failed", 1), ("b", "active", 1)];
    let with_other = || {
        let mut all = vec![added("b", 1)];
        all.extend(history());
        all
    };
    assert_eq!(upgraded(&other, &with_other()), "a a");
    // A change since then gave it the active one. A converge brought nothing back meanwhile.
    let mut later = with_other();
    later.push(did(
        "node.converge",
        "*",
        6,
        json!({"nodes": ["a", "b"]}),
        "failed",
    ));
    later.push(change("instance.database_add", 7, "succeeded"));
    assert_eq!(upgraded(&other, &later), "b b");
    // The worker has a listener of its own, and it is the one that stays.
    let own = [("worker", "failed", 1), ("b", "active", 1)];
    let history = [
        added("b", 1),
        added("worker", 1),
        attached(2),
        removed("worker", 5, "failed"),
    ];
    assert_eq!(upgraded(&own, &history), "b worker");
    // One that is gone is no listener any more.
    assert_eq!(
        upgraded(
            &[],
            &[added("a", 1), attached(2), removed("a", 5, "succeeded")]
        ),
        "a a"
    );
}

/// A relocation moved the web side alone. When it failed to retire the source, the worker still has that one.
#[test]
fn a_relocation_is_told_apart_for_each_side() {
    let moved = [("a", "failed", 1), ("b", "active", 5)];
    let history = |status| vec![added("a", 1), attached(2), relocated("a", "b", 5, status)];
    assert_eq!(upgraded(&moved, &history("failed")), "b a");
    // One that was undone cleanly leaves both where they were.
    let undone = [("a", "active", 1)];
    assert_eq!(upgraded(&undone, &history("failed")), "a a");
    // One that could not clean up may have left either.
    let stuck = [("a", "active", 1), ("b", "failed", 5)];
    assert_eq!(upgraded(&stuck, &history("failed")), "? a");
}

/// What the records leave open stays open: no side gets a listener by a guess.
#[test]
fn what_no_record_tells_is_unresolved() {
    let other = [("a", "failed", 1), ("b", "active", 1)];
    let history = |last: Did| {
        vec![
            added("a", 1),
            added("b", 1),
            attached(2),
            removed("a", 5, "failed"),
            last,
        ]
    };
    // A change that failed can have written the access before that.
    let failed = change("instance.database_add", 7, "failed");
    assert_eq!(upgraded(&other, &history(failed)), "? ?");
    // One that ran while the role went can have picked either.
    let beside = change("instance.deploy", 5, "succeeded");
    assert_eq!(upgraded(&other, &history(beside)), "? ?");
    // A rollback gave the web side the active one again, and woke the worker of before the last release, which has the one from
    // its attachment.
    let mut rolled = history(change("instance.deploy", 7, "succeeded"));
    rolled.push(change("instance.rollback", 8, "succeeded"));
    assert_eq!(upgraded(&other, &rolled), "b a");
    // Without Operations nothing says when it was given one, nor when the role failed.
    assert_eq!(upgraded(&other, &[]), "? ?");
    // The first release has yet to serve, so there is no container with a listener.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    before(&path, &other, &[]);
    open(&path)
        .execute("UPDATE instances SET release_live = NULL", [])
        .unwrap();
    assert_eq!(given(&path), "- -");
    // Unless one ran and nobody read back what became of it.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    let history = [
        added("b", 1),
        attached(2),
        change("instance.deploy", 4, "failed"),
    ];
    before(&path, &[("b", "active", 1)], &history);
    open(&path)
        .execute("UPDATE instances SET release_live = NULL", [])
        .unwrap();
    assert_eq!(given(&path), "? ?");
}

/// A first attachment that failed left none on record, and maybe a listener on either side. A later change that succeeded took
/// that away.
#[test]
fn a_failed_first_attachment_is_unresolved_until_a_later_change() {
    let unresolved = |last: Option<Did>| {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        let mut history = vec![added("b", 1), change("instance.websocket_add", 4, "failed")];
        history.extend(last);
        before(&path, &[("b", "active", 1)], &history);
        open(&path)
            .execute("DELETE FROM websocket_app_targets", [])
            .unwrap();
        start(&path).unwrap();
        let sides = "SELECT side FROM websocket_unresolved_listeners ORDER BY side";
        texts(&open(&path), sides).join(" ")
    };
    assert_eq!(unresolved(None), "web worker");
    let deployed = change("instance.deploy", 6, "succeeded");
    assert_eq!(unresolved(Some(deployed)), "");
}

/// The whole way: an upgrade after a failed removal, and what the Hub then declares for the retired listener. It keeps the
/// nodes that had it, and an Instance attached since does not get in.
#[test]
fn an_upgrade_after_a_failed_removal_keeps_its_consumers_and_admits_nobody_new() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    let roles = [("a", "failed", 1), ("b", "active", 1)];
    let history = [
        added("a", 1),
        added("b", 1),
        attached(2),
        removed("a", 5, "failed"),
    ];
    before(&path, &roles, &history);
    assert!(
        texts(
            &open(&path),
            "SELECT node FROM websocket_nodes WHERE node = 'a'"
        )
        .is_empty()
    );
    start(&path).unwrap();
    open(&path)
        .execute_batch(&format!(
            "INSERT INTO instances (id, project_id, node, name, status, created_at, updated_at)
                 SELECT 2, 1, id, 'default', 'active', '{t}', '{t}' FROM nodes WHERE name = 'new';
             INSERT INTO websocket_app_targets (instance_id, websocket_app_id, created_at, updated_at)
                 VALUES (2, 7001, '{t}', '{t}');",
            t = at(9),
        ))
        .unwrap();
    // The new one is given the active listener for certain.
    let b = json!({"hosts": [{"name": "reverb.test", "address": "10.44.0.11"}]});
    assert_eq!(
        admitted(&path, Some((2, "new", &b))),
        sets("web worker", "new", "")
    );
    // Then an address that no listener on record has. It is not taken for the retired one, and what was certain stays.
    let unknown = json!({"hosts": [{"name": "reverb.test", "address": "10.44.0.10"}]});
    let known = sets("web worker", "new", "2 web");
    assert_eq!(admitted(&path, Some((2, "new", &unknown))), known);
    assert_eq!(
        admitted(&path, Some((2, "new", &b))),
        sets("web worker", "new", "")
    );
}

/// An upgrade that leaves both sides open, with a listener that failed to go and another one active. Each side had the first one
/// for certain, and keeps it while in doubt. The other one lets nobody in until a change gives a side that for certain, and then
/// this side alone.
#[test]
fn an_ambiguous_upgrade_keeps_the_last_certain_listener_and_opens_no_other() {
    let roles = [("a", "failed", 1), ("b", "active", 1)];
    let upgraded = |attached: Did| {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        let history = [
            added("a", 1),
            added("b", 1),
            attached,
            removed("a", 5, "failed"),
            change("instance.database_add", 7, "failed"),
        ];
        before(&path, &roles, &history);
        start(&path).unwrap();
        (dir, path)
    };
    let (_dir, path) = upgraded(attached(2));
    let both = "1 web,1 worker";
    assert_eq!(admitted(&path, None), sets("web worker", "", both));
    let b = json!({"hosts": [{"name": "reverb.test", "address": "10.44.0.11"}]});
    let settled = sets("worker", "web", "1 worker");
    assert_eq!(admitted(&path, Some((1, "web", &b))), settled);
    // Without a change that surely gave it one there is none to keep.
    let (_dir, path) = upgraded(change("instance.deploy", 2, "failed"));
    assert_eq!(admitted(&path, None), sets("", "", both));
}

/// Writes what an earlier release does: it knows neither the listener columns nor the mark of an Operation. `ids` is whether it
/// has the identities of the nodes.
fn earlier(path: &Path, ids: bool, history: &[Did]) {
    let db = open(path);
    let node = |name: &str| match ids {
        true => texts(&db, &format!("SELECT id FROM nodes WHERE name = '{name}'")).remove(0),
        false => name.to_owned(),
    };
    for did in history {
        let count = texts(&db, "SELECT CAST(COUNT(*) AS TEXT) FROM operations").remove(0);
        let mut input = did.input.clone();
        if let Some(from) = input["from"].as_str().map(node) {
            input["from"] = json!(from);
        }
        let row = "INSERT INTO operations (id, node, kind, params, status, result, created_at, finished_at, error)
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)";
        let ended = at(did.hour).replace(":00:00+", ":30:00+");
        let id = format!("00000000-0000-4000-9000-{count:0>12}");
        write_release(&db, did, &id);
        let values = rusqlite::params![
            id,
            node(did.node),
            did.kind,
            input.to_string(),
            did.status,
            did.result.to_string(),
            at(did.hour),
            ended,
            did.error,
        ];
        db.execute(row, values).unwrap();
    }
}

/// The development default 2 on `new`, which attaches nothing.
fn default_on_new(path: &Path) {
    let row = format!(
        "INSERT INTO instances (id, project_id, node, name, status, created_at, updated_at)
             VALUES (2, 1, 'new', 'default', 'active', '{t}', '{t}')",
        t = at(0),
    );
    open(path).execute(&row, []).unwrap();
}

/// Attaches Instance 2 as an earlier release records it.
fn attach_2(path: &Path, hour: u8) -> Did {
    let row = "INSERT INTO websocket_app_targets (instance_id, websocket_app_id, created_at, updated_at) VALUES (2, 7001, ?1, ?1)";
    let since = at(hour).replace(":00:00+", ":20:00+");
    open(path).execute(row, [&since]).unwrap();
    Did {
        result: json!({"node": {"environment": {"status": "changed"}, "access": {"changed": true}}}),
        ..did(
            "instance.websocket_add",
            "new",
            hour,
            json!({"instance_id": 2, "name": "chat"}),
            "succeeded",
        )
    }
}

/// A release that does not stay leaves the upgrade in place, and the one before serves on: what that one attaches is found by the
/// next start, on the only listener it can have given. What was on record stays.
#[test]
fn an_attachment_from_after_a_rollback_is_taken_in_by_the_next_upgrade() {
    for identities_undone in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        before(&path, &[("b", "active", 1)], &[added("b", 1), attached(2)]);
        default_on_new(&path);
        start(&path).unwrap();
        assert_eq!(admitted(&path, None), sets("", "web worker", ""));
        if identities_undone {
            undo(&path);
        }
        let attached = attach_2(&path, 8);
        earlier(&path, !identities_undone, &[attached]);
        start(&path).unwrap();
        let known = sets("", "new web worker", "");
        assert_eq!(admitted(&path, None), known, "{identities_undone}");
        // The next start has nothing left to take in.
        let marks =
            "SELECT listeners_kept || ' ' || COUNT(*) FROM operations GROUP BY listeners_kept";
        assert_eq!(texts(&open(&path), marks), ["3 3"]);
        start(&path).unwrap();
        assert_eq!(admitted(&path, None), known);
    }
}

/// What an earlier release did while it served can also leave a side open, and it can bring a role to an end or not.
#[test]
fn ambiguous_work_from_after_a_rollback_is_unresolved_and_keeps_what_was_certain() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    let roles = [("a", "active", 1), ("b", "active", 1)];
    before(&path, &roles, &[added("a", 1), added("b", 1), attached(2)]);
    default_on_new(&path);
    start(&path).unwrap();
    assert_eq!(admitted(&path, None), sets("web worker", "", ""));
    undo(&path);
    // The listener on `a` fails to go, while Instance 2 attaches. Then a change of Instance 1 fails on the way. Another role
    // comes and fails to go.
    open(&path)
        .execute_batch(&format!(
            "UPDATE node_roles SET status = 'failed' WHERE node = 'a' AND role = 'websocket';
             DELETE FROM websocket_nodes WHERE node = 'a';
             INSERT INTO node_roles (node, role, status, created_at) VALUES ('b', 'mail-dev', 'failed', '{}');",
            at(5),
        ))
        .unwrap();
    let mail = json!({"role": "mail-dev"});
    let gone = json!({"role": "mail-dev", "previous": "active"});
    let attached = attach_2(&path, 5);
    let work = [
        removed("a", 5, "failed"),
        attached,
        did("node.role_add", "b", 5, mail, "succeeded"),
        did("node.role_remove", "b", 6, gone, "failed"),
        change("instance.database_add", 7, "failed"),
    ];
    earlier(&path, false, &work);
    // This one was recorded before the rollback, and the earlier release ended it.
    let begun = "UPDATE operations SET listeners_kept = 1 WHERE kind = 'instance.database_add'";
    open(&path).execute(begun, []).unwrap();
    start(&path).unwrap();
    let open_sides = "1 web,1 worker,2 web";
    assert_eq!(admitted(&path, None), sets("web worker", "", open_sides));
    let ran = "SELECT n.name || ' ' || s.role FROM node_roles_served s JOIN nodes n ON n.id = s.node WHERE s.role = 'mail-dev'";
    assert_eq!(texts(&open(&path), ran), ["b mail-dev"]);
    // A change that this Hub finishes settles it, whatever the history says.
    let b = json!({"hosts": [{"name": "reverb.test", "address": "10.44.0.11"}]});
    let settled = sets("web worker", "new", "1 web,1 worker");
    assert_eq!(admitted(&path, Some((2, "new", &b))), settled);
    start(&path).unwrap();
    assert_eq!(admitted(&path, None), settled);
}

/// An earlier release rolled a split Instance back. The web side got the listener of that day, `a`. The worker that came back has
/// the one of its own release, `b`, also when another release took its place meanwhile.
#[test]
fn a_rollback_of_an_earlier_release_wakes_the_worker_with_its_own_listener() {
    let one = [("b", "active", 1)];
    let two = [("a", "active", 4), ("b", "active", 1)];
    let deployed = |hour| change("instance.deploy", hour, "succeeded");
    let rolled_back = |hour| change("instance.rollback", hour, "succeeded");
    let first = || vec![added("b", 1), attached(2), deployed(3)];
    let second = || vec![added("a", 4), deployed(5)];
    let split = sets("web", "worker", "");
    let again = |path: &Path| {
        assert_eq!(admitted(path, None), split);
        start(path).unwrap();
        assert_eq!(admitted(path, None), split, "after another start");
    };
    let fresh = || {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        (dir, path)
    };

    // Everything is from before the upgrade.
    let (_dir, path) = fresh();
    let mut all = first();
    all.extend(second());
    all.push(rolled_back(6));
    before(&path, &two, &all);
    start(&path).unwrap();
    again(&path);
    // Another rollback goes forward to the second release.
    all.push(rolled_back(7));
    assert_eq!(upgraded(&two, &all), "a a");

    // The first release is on record. Then the earlier release serves again and does the rest.
    for identities_undone in [true, false] {
        let (_dir, path) = fresh();
        before(&path, &one, &first());
        start(&path).unwrap();
        assert_eq!(admitted(&path, None), sets("", "web worker", ""));
        if identities_undone {
            undo(&path);
        }
        let column = if identities_undone { "name" } else { "id" };
        open(&path)
            .execute_batch(&format!(
                "INSERT INTO node_roles (node, role, status, created_at)
                     SELECT {column}, 'websocket', 'active', '{t}' FROM nodes WHERE name = 'a';
                 INSERT INTO websocket_nodes (node, epoch, revision, address, applied_at)
                     SELECT {column}, 'e', 1, host, '{t}' FROM nodes WHERE name = 'a';",
                t = at(4),
            ))
            .unwrap();
        let mut rest = second();
        rest.push(rolled_back(6));
        earlier(&path, !identities_undone, &rest);
        start(&path).unwrap();
        again(&path);
    }

    // Both releases are on record, and only the rollback is not.
    let (_dir, path) = fresh();
    let mut both = first();
    both.extend(second());
    before(&path, &two, &both);
    start(&path).unwrap();
    assert_eq!(admitted(&path, None), sets("web worker", "", ""));
    undo(&path);
    earlier(&path, false, &[rolled_back(6)]);
    start(&path).unwrap();
    again(&path);
}

/// The listener of a release that no longer serves is no answer for the worker that a rollback brought back, when nothing tells
/// what that one was given.
#[test]
fn a_superseded_release_gives_a_woken_worker_no_listener() {
    let two = [("a", "active", 3), ("b", "active", 1)];
    let deployed = |hour| change("instance.deploy", hour, "succeeded");
    // The first release ran while `a` came, so it can have either.
    let history = [
        added("b", 1),
        attached(2),
        added("a", 3),
        deployed(3),
        deployed(5),
        change("instance.rollback", 6, "succeeded"),
    ];
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    before(&path, &two, &history);
    start(&path).unwrap();
    assert_eq!(admitted(&path, None), sets("web", "", "1 worker"));
    // Nor is there one when the release that came back is from before everything on record.
    let history = [
        added("b", 1),
        attached(2),
        change("instance.rollback", 6, "succeeded"),
    ];
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    before(&path, &[("b", "active", 1)], &history);
    start(&path).unwrap();
    assert_eq!(admitted(&path, None), sets("", "web", "1 worker"));
    // A rollback that failed can have left either release, and the one that served keeps its listener meanwhile.
    let history = [
        added("b", 1),
        attached(2),
        deployed(2),
        added("a", 4),
        deployed(5),
        change("instance.rollback", 6, "failed"),
    ];
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    before(&path, &[("a", "active", 4), ("b", "active", 1)], &history);
    start(&path).unwrap();
    assert_eq!(admitted(&path, None), sets("web worker", "", "1 worker"));
}

const STEP: &str = "after_activation step 1 (cache-warm) failed";

/// The commit on record as serving, as the last readback left it.
fn serves(path: &Path, commit: &str) {
    let row = "UPDATE instances SET release_live = ?1 WHERE id = 1";
    open(path).execute(row, [commit]).unwrap();
}

/// The second release switched to the listener `a` and failed after that. The third one replaced it, and a rollback brought it
/// back. The results name the release that served before the third and the one that came back, so nothing is open: the first
/// release, which had `b`, was discarded.
#[test]
fn a_release_that_failed_after_its_switch_comes_back_with_its_own_listener() {
    let two = [("a", "active", 4), ("b", "active", 1)];
    let first = || vec![added("b", 1), attached(2), released(3, C1, None)];
    let rest = || {
        vec![
            added("a", 4),
            failed(5, C2, C1, STEP),
            released(6, C3, Some(C2)),
            returned(7, C2, C3),
        ]
    };
    let both = sets("web worker", "", "");
    let fresh = || {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        (dir, path)
    };
    let again = |path: &Path| {
        assert_eq!(admitted(path, None), both);
        start(path).unwrap();
        assert_eq!(admitted(path, None), both, "after another start");
    };
    // The results of the releases alone are enough, for a history that was cut short.
    for history_of_releases in [true, false] {
        let (_dir, path) = fresh();
        let mut all = first();
        all.extend(rest());
        for did in &mut all {
            did.release = did.release.filter(|_| history_of_releases);
        }
        before(&path, &two, &all);
        serves(&path, C2);
        start(&path).unwrap();
        again(&path);
    }
    // The first release is on record, and the earlier release of the Hub did the rest after a switch back.
    let (_dir, path) = fresh();
    before(&path, &[("b", "active", 1)], &first());
    serves(&path, C1);
    start(&path).unwrap();
    assert_eq!(admitted(&path, None), sets("", "web worker", ""));
    undo(&path);
    open(&path)
        .execute_batch(&format!(
            "INSERT INTO node_roles (node, role, status, created_at) VALUES ('a', 'websocket', 'active', '{t}');
             INSERT INTO websocket_nodes (node, epoch, revision, address, applied_at) VALUES ('a', 'e', 1, '10.44.0.10', '{t}');",
            t = at(4),
        ))
        .unwrap();
    earlier(&path, false, &rest());
    serves(&path, C2);
    start(&path).unwrap();
    again(&path);
}

/// What is on record after a failed release tells whether it switched, and the results of later ones do too.
#[test]
fn the_releases_on_record_tell_how_a_failed_one_ended() {
    let two = [("a", "active", 4), ("b", "active", 1)];
    let upgraded = |rest: Vec<Did>, serving: &str| {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        let mut history = vec![
            added("b", 1),
            attached(2),
            released(3, C1, None),
            added("a", 4),
        ];
        history.extend(rest);
        before(&path, &two, &history);
        serves(&path, serving);
        start(&path).unwrap();
        admitted(&path, None)
    };
    // It is on record as serving: it switched.
    let switched = vec![failed(5, C2, C1, STEP)];
    assert_eq!(upgraded(switched, C2), sets("web worker", "", ""));
    // The worker did not follow for certain, and keeps what it had meanwhile.
    let error = "web switched to 2222 but worker activation failed (worker diverged): no answer";
    let diverged = vec![failed(5, C2, C1, error)];
    assert_eq!(upgraded(diverged, C2), sets("web", "worker", "1 worker"));
    // Nothing says that it switched, nor that it did not.
    let open = vec![failed(5, C2, C1, "public HTTPS returned 502")];
    assert_eq!(upgraded(open, C1), sets("", "web worker", "1 web,1 worker"));
    // The third release found the first one serving, and the rollback went back to it.
    let never = vec![
        failed(5, C2, C1, "public HTTPS returned 502"),
        released(6, C3, Some(C1)),
        returned(7, C1, C3),
    ];
    assert_eq!(upgraded(never, C1), sets("web", "worker", ""));
    // Several in a row, of which the last one that switched comes back.
    let several = vec![
        failed(5, C2, C1, STEP),
        failed(6, C3, C2, "public HTTPS returned 502"),
        returned(7, C1, C2),
    ];
    assert_eq!(upgraded(several, C1), sets("web", "worker", ""));
    // The release that came back is none that the records lead to, so nothing tells what its worker has.
    let stranger = vec![released(6, C3, Some(C1)), returned(7, C2, C3)];
    assert_eq!(upgraded(stranger, C2), sets("web", "", "1 worker"));
}

/// Who the listeners let in after an upgrade, and after another start. `a` was created at `created`.
fn upgraded_with(roles: &[(&str, &str, u8)], created: &str, history: &[Did]) -> [String; 3] {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    before(&path, roles, history);
    let row = "UPDATE nodes SET created_at = ?1 WHERE name = 'a'";
    open(&path).execute(row, [created]).unwrap();
    start(&path).unwrap();
    let first = admitted(&path, None);
    start(&path).unwrap();
    assert_eq!(admitted(&path, None), first, "after another start");
    first
}

/// `b` was the only listener when Instance 1 was attached. Then `a` came without the role, and a relocation to it failed and left
/// it without. A node that was not there yet was no listener, so `b` keeps those it had.
#[test]
fn a_node_that_came_later_is_no_listener_from_before() {
    let one = [("b", "active", 1)];
    let enrolled = |node: &'static str, hour, roles: Value| {
        did("node.add", node, hour, json!({"roles": roles}), "succeeded")
    };
    let history = |came: Vec<Did>| {
        let mut all = vec![added("b", 1), attached(2)];
        all.extend(came);
        all.push(relocated("b", "a", 6, "failed"));
        all
    };
    let kept = sets("", "web worker", "");
    // The Hub records the node right before the Operation that enrolls it, or while that runs.
    for created in [at(4), at(4).replace(":00:00+", ":10:00+")] {
        let came = vec![enrolled("a", 4, json!([]))];
        assert_eq!(upgraded_with(&one, &created, &history(came)), kept);
    }
    // One that never was enrolled that way, such as a device, is no listener from before it came either.
    assert_eq!(upgraded_with(&one, &at(4), &history(vec![])), kept);
    // What happens to `a` afterwards does not take away that the rollback was clean: a converge, another relocation that fails, and
    // the role itself.
    let maintained = || {
        let outcome = json!({"status": "unchanged", "unchanged": []});
        converged(7, "succeeded", json!({"a": outcome, "b": outcome}))
    };
    let later = |last: Vec<Did>| {
        let mut all = history(vec![enrolled("a", 4, json!([]))]);
        all.push(maintained());
        all.extend(last);
        all
    };
    assert_eq!(upgraded_with(&one, &at(4), &later(vec![])), kept);
    let retried = later(vec![relocated("b", "a", 8, "failed")]);
    assert_eq!(upgraded_with(&one, &at(4), &retried), kept);
    let two = [("a", "active", 8), ("b", "active", 1)];
    assert_eq!(
        upgraded_with(&two, &at(4), &later(vec![added("a", 8)])),
        kept
    );
    // Unless the target still had the role in some status: then it may be the listener that the web side was left with.
    let stuck = [("a", "failed", 6), ("b", "active", 1)];
    let open = sets("", "web worker", "1 web");
    assert_eq!(upgraded_with(&stuck, &at(4), &later(vec![])), open);
    // One that is gone by now has no such time left, but its Operations. Whether it still had the role is not on record.
    let gone = [
        added("b", 1),
        attached(2),
        enrolled("aa", 4, json!([])),
        relocated("b", "aa", 6, "failed"),
        did("node.remove", "aa", 7, json!({}), "succeeded"),
    ];
    assert_eq!(upgraded_with(&one, &at(0), &gone), open);
    // It was enrolled while Instance 1 was attached, and never had the role then.
    let beside = [
        added("b", 1),
        enrolled("a", 2, json!([])),
        attached(2),
        relocated("b", "a", 6, "failed"),
    ];
    assert_eq!(upgraded_with(&one, &at(2), &beside), kept);
    // One that came with the role while Instance 1 was attached can be the listener it got.
    let two = [("a", "active", 2), ("b", "active", 1)];
    let either = [
        added("b", 1),
        enrolled("a", 2, json!(["websocket"])),
        attached(2),
    ];
    let open = sets("", "", "1 web,1 worker");
    assert_eq!(upgraded_with(&two, &at(2), &either), open);
}

/// A converge of the nodes in `outcomes`, each with its outcome.
fn converged(hour: u8, status: &'static str, outcomes: Value) -> Did {
    let nodes: Vec<_> = outcomes.as_object().unwrap().keys().cloned().collect();
    Did {
        result: json!({"nodes": outcomes, "duration_ms": 5}),
        ..did("node.converge", "*", hour, json!({"nodes": nodes}), status)
    }
}

/// The first install of the role on `b` failed, and a converge brought it up. Its outcome says so, and a later converge takes
/// nothing away from that. A converge that does not say it proves nothing.
#[test]
fn a_converge_that_brought_the_listener_up_says_so() {
    let one = [("b", "active", 1)];
    let first = || {
        did(
            "node.role_add",
            "b",
            1,
            json!({"role": "websocket"}),
            "failed",
        )
    };
    let brought = json!({"status": "converged", "roles": {"websocket": {"status": "converged"}}});
    let in_place = json!({"status": "unchanged", "unchanged": ["role:websocket"]});
    // The later converge is of another day than the attachment, in hour 2.
    let upgraded = |earlier: Vec<Did>, later: Option<Did>| {
        let mut all = vec![first()];
        all.extend(earlier);
        all.push(change("instance.database_add", 4, "succeeded"));
        all.extend(later);
        upgraded_with(&one, &at(0), &all)
    };
    let again = || Some(converged(5, "succeeded", json!({"b": in_place})));
    let kept = sets("", "web worker", "");
    for outcome in [&brought, &in_place] {
        let outcomes = json!({"b": outcome});
        let up = vec![converged(3, "succeeded", outcomes.clone())];
        assert_eq!(upgraded(up, again()), kept);
        // Another node of the same converge failed.
        let mut both = outcomes;
        both["web"] = json!({"status": "failed", "error_code": "node.offline"});
        assert_eq!(upgraded(vec![converged(3, "failed", both)], again()), kept);
    }
    // The outcome of another node is none of this one.
    let open = sets("", "", "1 web,1 worker");
    let other = json!({"web": brought, "b": {"status": "failed", "error_code": "node.offline"}});
    let silent =
        json!({"b": {"status": "converged", "roles": {"app-dev": {"status": "converged"}}}});
    let failed =
        json!({"b": {"status": "converged", "roles": {"websocket": {"status": "failed"}}}});
    for outcomes in [other, silent, failed, json!({"b": "converged"})] {
        for later in [again(), None] {
            let told = vec![converged(3, "succeeded", outcomes.clone())];
            assert_eq!(upgraded(told, later), open, "{outcomes}");
        }
    }
}

fn sets(a: &str, b: &str, unresolved: &str) -> [String; 3] {
    [a, b, unresolved].map(str::to_owned)
}

/// Who the listeners on `a` and `b` let in, and the unresolved sides, as a Hub finds them that starts on the database. First it
/// takes the access that a change just gave the web side of an Instance on a node.
fn admitted(path: &Path, given: Option<(i64, &str, &Value)>) -> [String; 3] {
    let agent = crate::bus::fake::Agent::new(|_, _| Ok(json!({})));
    let app = app::testing_on(path, KEY, agent);
    laravel::testing::__run(app.scope(async || {
        let state = crate::api::tests::state(&app).await;
        if let Some((instance, node, access)) = given {
            attach::bind_listener(instance, wdb::Side::Web, node, access)
                .await
                .unwrap();
        }
        let records = Records::load(&state, None).await.unwrap();
        let admits = |node: &str| {
            let derived = records.derive(records.node(node).unwrap());
            let mut reverb = derived.exposures.into_iter();
            let reverb = reverb.find(|declared| declared.exposure.name.starts_with("reverb"));
            let consumers = reverb.and_then(|declared| declared.consumers);
            let names = consumers.unwrap_or_default().into_keys();
            names.collect::<Vec<_>>().join(" ")
        };
        let unresolved = records.derive(records.node("b").unwrap()).unresolved;
        let sides = unresolved
            .iter()
            .map(|side| format!("{} {}", side.instance_id, side.side));
        let all = [
            admits("a"),
            admits("b"),
            sides.collect::<Vec<_>>().join(","),
        ];
        laravel::db::default_connection().unwrap().close().await;
        all
    }))
}

/// The development default 1 without an attachment: its first websocket one failed, maybe after its container took the access.
/// A deploy without attachments carried no access, so it proves nothing. One that did, and any change that always does, took
/// the listener away.
#[test]
fn a_deploy_without_attachments_leaves_a_failed_first_attachment_open() {
    let upgraded = |last: Did| {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        let history = [
            added("b", 1),
            change("instance.websocket_add", 4, "failed"),
            last,
        ];
        before(&path, &[("b", "active", 1)], &history);
        open(&path)
            .execute_batch(
                "DELETE FROM websocket_app_targets;
                 UPDATE instances SET kind = 'development', name = 'default', worker_node = NULL, release_live = NULL;",
            )
            .unwrap();
        start(&path).unwrap();
        admitted(&path, None)
    };
    let deployed = |phases: Value| Did {
        result: json!({"instance_id": 1, "deployed": true, "phases": phases}),
        ..change("instance.deploy", 6, "succeeded")
    };
    let open = sets("", "", "1 web");
    let without = json!({"checkout": {"state": "done"}, "seed": {"state": "done"}});
    assert_eq!(upgraded(deployed(without)), open);
    assert_eq!(upgraded(change("instance.deploy", 6, "failed")), open);
    let settled = sets("", "", "");
    let with = json!({"checkout": {"state": "skipped"}, "attach": {"state": "done"}});
    assert_eq!(upgraded(deployed(with)), settled);
    assert_eq!(
        upgraded(change("instance.database_add", 6, "succeeded")),
        settled
    );
}
