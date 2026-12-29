//! `2026_12_29_100000_firewall_exposures` on a database from before the Hub kept which websocket listener an Instance was
//! given: what its Operations tell is recovered for each side, and what they leave open is said.

use std::path::Path;

use orbit_hub_core::db::{hub_names, websockets as wdb};
use orbit_hub_core::firewall::exposures::Records;
use orbit_hub_core::operations::attach;
use serde_json::{Value, json};

use super::core_node_ids::{KEY, hub, open, start, texts};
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
        let row = "INSERT INTO operations (id, node, kind, params, status, result, created_at, finished_at)
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)";
        let ended = at(did.hour).replace(":00:00+", ":30:00+");
        let values = [
            &format!("00000000-0000-4000-8000-{count:012}"),
            did.node,
            did.kind,
            &did.input.to_string(),
            did.status,
            &did.result.to_string(),
            &at(did.hour),
            &ended,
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
    // A rollback gave the web side the active one again, and woke a worker of before the last release.
    let mut rolled = history(change("instance.deploy", 7, "succeeded"));
    rolled.push(change("instance.rollback", 8, "succeeded"));
    assert_eq!(upgraded(&other, &rolled), "b ?");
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
    let agent = crate::bus::fake::Agent::new(|_, _| Ok(json!({})));
    let app = app::testing_on(&path, KEY, agent);
    laravel::testing::__run(app.scope(async || {
        let state = crate::api::tests::state(&app).await;
        let access = json!({"hosts": [{"name": "reverb.test", "address": "10.44.0.11"}]});
        let web = wdb::Side::Web;
        attach::bind_listener(2, web, "new", &access).await.unwrap();
        let records = async || Records::load(&state, None).await.unwrap();
        let admits = |records: &Records, node: &str| {
            let derived = records.derive(records.node(node).unwrap());
            let reverb = derived.exposures.into_iter();
            let mut reverb = reverb.filter(|declared| declared.exposure.name.starts_with("reverb"));
            let consumers = reverb.next().and_then(|declared| declared.consumers);
            consumers
                .unwrap_or_default()
                .into_keys()
                .collect::<Vec<_>>()
        };
        let now = records().await;
        assert_eq!(admits(&now, "a"), ["web", "worker"]);
        // Everyone's next change takes the active one.
        assert_eq!(admits(&now, "b"), ["new", "web", "worker"]);
        assert_eq!(now.derive(now.node("a").unwrap()).unresolved, []);

        // An address that no listener on record has is not taken for the retired one.
        let access = json!({"hosts": [{"name": "reverb.test", "address": "10.44.0.10"}]});
        attach::bind_listener(2, web, "new", &access).await.unwrap();
        let now = records().await;
        assert_eq!(admits(&now, "a"), ["web", "worker"]);
        // Nor does it get in to the active one, until a change gives it that for certain.
        assert_eq!(admits(&now, "b"), ["web", "worker"]);
        let unresolved = now.derive(now.node("a").unwrap()).unresolved;
        assert_eq!((unresolved.len(), unresolved[0].instance_id), (1, 2));
        let access = json!({"hosts": [{"name": "reverb.test", "address": "10.44.0.11"}]});
        attach::bind_listener(2, web, "new", &access).await.unwrap();
        let now = records().await;
        assert_eq!(admits(&now, "a"), ["web", "worker"]);
        assert_eq!(admits(&now, "b"), ["new", "web", "worker"]);
        laravel::db::default_connection().unwrap().close().await;
    }));
}
