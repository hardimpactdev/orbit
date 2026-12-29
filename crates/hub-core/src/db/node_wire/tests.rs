use chrono::Utc;

use super::*;
use crate::db::{self, node_ids};

async fn node(name: &str) -> NodeId {
    db::insert_node(name, "h", &[], Utc::now()).await.unwrap();
    node_ids::require(name).await.unwrap()
}

async fn run(statement: &'static str) -> Result<()> {
    sql(statement)?.statement().await.map(drop)
}

/// Takes the migration back as a release that does not stay does, and runs it again after `before`.
async fn migrated_again(before: &[&'static str]) {
    let connection = laravel::db::default_connection().unwrap();
    let undone = connection
        .schema()
        .without_foreign_key_constraints(async |tx| {
            undo(tx).await?;
            tx.query("DELETE FROM migrations WHERE migration = ?1")
                .bind(MIGRATION)
                .statement()
                .await
                .map(drop)
        });
    undone.await.unwrap();
    for statement in before {
        run(statement).await.unwrap();
    }
    laravel::db::migrate().await.unwrap();
}

#[laravel::test(app = crate::testing::testing)]
async fn only_a_node_whose_agent_may_know_itself_by_its_name_keeps_it() {
    for name in ["keyed", "sealed", "seen", "added", "phone", "left"] {
        node(name).await;
    }
    // Every column, index and trigger. A later migration may have added columns too, so theirs need not come in the same order.
    let schema = async || {
        sql("SELECT group_concat(line, ';') FROM (
                 SELECT m.name || '.' || c.name || ' ' || c.type || ' ' || c.\"notnull\" || ' ' || ifnull(c.dflt_value, '') || ' ' || c.pk AS line
                 FROM sqlite_schema m, pragma_table_info(m.name) c WHERE m.type = 'table'
                 UNION ALL SELECT type || ' ' || name || ' ' || ifnull(sql, '') FROM sqlite_schema WHERE type <> 'table'
                 ORDER BY line)")
            .unwrap()
            .scalar::<String>()
            .await
            .unwrap()
    };
    let before = schema().await;
    migrated_again(&[
        "UPDATE nodes SET nats_key = 'k1' WHERE name = 'keyed'",
        "UPDATE nodes SET seal_key = 'k2' WHERE name = 'sealed'",
        "UPDATE nodes SET version = '0.1.0' WHERE name = 'seen'",
        "UPDATE nodes SET agent = 0 WHERE name = 'phone'",
        "UPDATE nodes SET agent = 0, nats_key = 'k3', version = '0.1.0' WHERE name = 'left'",
    ])
    .await;
    assert_eq!(schema().await, before);
    for (name, legacy) in [
        ("keyed", true),
        ("sealed", true),
        ("seen", true),
        ("added", false),
        ("phone", false),
        ("left", false),
    ] {
        let wire = of(name).await.unwrap().unwrap();
        assert_eq!(wire.legacy.as_deref(), legacy.then_some(name), "{name}");
        assert_eq!(wire.phase, None, "{name}");
    }
    // One that comes later never has a name there.
    node("later").await;
    let later = of("later").await.unwrap().unwrap();
    assert_eq!((later.legacy, later.phase), (None, None));
}

#[laravel::test(app = crate::testing::testing)]
async fn the_records_take_no_way_back_and_no_phase_without_a_name() {
    let (a, b) = (node("a").await, node("b").await);
    for refused in [
        "UPDATE nodes SET legacy_wire_name = 'a' WHERE name = 'a'",
        "UPDATE nodes SET legacy_wire_name = 'anything' WHERE name = 'a'",
    ] {
        let error = run(refused).await.unwrap_err().to_string();
        assert!(error.contains("node.wire_name_retired"), "{error}");
    }
    let phase = "UPDATE nodes SET wire_cutover_phase = 'migrating' WHERE name = 'a'";
    let error = run(phase).await.unwrap_err().to_string();
    assert!(error.contains("CHECK constraint failed"), "{error}");

    test_legacy("a", None).await;
    for refused in [
        "UPDATE nodes SET wire_cutover_phase = 'moved' WHERE name = 'a'",
        // The phase goes with the name.
        "UPDATE nodes SET legacy_wire_name = NULL, wire_cutover_phase = 'cutting_over' WHERE name = 'a'",
    ] {
        let error = run(refused).await.unwrap_err().to_string();
        assert!(error.contains("CHECK constraint failed"), "{error}");
    }
    test_legacy("b", None).await;
    let taken = "UPDATE nodes SET legacy_wire_name = 'a' WHERE name = 'b'";
    let error = run(taken).await.unwrap_err().to_string();
    assert!(error.contains("UNIQUE constraint failed"), "{error}");

    begin_cutover(a).await.unwrap();
    assert!(finish_cutover(a, "a").await.unwrap());
    let error = run("UPDATE nodes SET legacy_wire_name = 'a' WHERE name = 'a'").await;
    assert!(
        error
            .unwrap_err()
            .to_string()
            .contains("node.wire_name_retired")
    );
    assert_eq!(token("a").await.unwrap(), Some(a.to_string()));
    assert_eq!(token("b").await.unwrap().as_deref(), Some("b"));
    assert_ne!(a, b);
}

/// At each step at most one text means the node, and its display name never does by itself.
#[laravel::test(app = crate::testing::testing)]
async fn a_node_has_at_most_one_token() {
    let id = node("a").await;
    let text = id.to_string();
    let means = async |token: &str| named(token).await.unwrap().map(|wire| wire.id);
    let state = async || {
        let wire = of_id(id).await.unwrap().unwrap();
        (wire.token(), wire.for_orders())
    };
    let named = Some("a".to_owned());

    // New, or moved.
    assert_eq!(state().await, (Some(text.clone()), Some(text.clone())));
    assert_eq!((means("a").await, means(&text).await), (None, Some(id)));

    test_legacy("a", None).await;
    assert_eq!(state().await, (named.clone(), named.clone()));
    assert_eq!((means("a").await, means(&text).await), (Some(id), None));

    // The agent learned its identity: nothing new goes to the name.
    assert!(!begin_migration(id, "another").await.unwrap());
    assert!(begin_migration(id, "a").await.unwrap());
    assert!(
        begin_migration(id, "a").await.unwrap(),
        "asking again is no other step"
    );
    assert_eq!(state().await, (named.clone(), None));
    assert_eq!((means("a").await, means(&text).await), (Some(id), None));

    // It lost it, and is as before.
    abandon_migration(id).await.unwrap();
    assert_eq!(state().await, (named.clone(), named));

    // It came as its identity: neither counts until the name's belongings are gone.
    assert!(!finish_cutover(id, "a").await.unwrap(), "not begun");
    begin_cutover(id).await.unwrap();
    assert_eq!(state().await, (None, None));
    assert_eq!((means("a").await, means(&text).await), (None, None));
    assert!(!begin_migration(id, "a").await.unwrap());
    abandon_migration(id).await.unwrap();
    assert_eq!(state().await, (None, None), "there is no way back");

    assert!(!finish_cutover(id, "another").await.unwrap());
    assert!(finish_cutover(id, "a").await.unwrap());
    assert_eq!(state().await, (Some(text.clone()), Some(text.clone())));
    assert_eq!((means("a").await, means(&text).await), (None, Some(id)));
    assert!(!finish_cutover(id, "a").await.unwrap());
    begin_cutover(id).await.unwrap();
    assert_eq!(state().await.0, Some(text), "it moves once");
}

/// A node that loses its agent keeps no name for the next one.
#[laravel::test(app = crate::testing::testing)]
async fn a_node_without_an_agent_has_no_former_name() {
    let id = node("host").await;
    for phase in [None, Some(Phase::Migrating), Some(Phase::CuttingOver)] {
        test_legacy("host", phase).await;
        assert!(db::return_node_to_agentless("host").await.unwrap());
        let wire = of("host").await.unwrap().unwrap();
        assert_eq!((wire.legacy, wire.phase), (None, None));
        assert_eq!(token("host").await.unwrap(), Some(id.to_string()));
    }
}
