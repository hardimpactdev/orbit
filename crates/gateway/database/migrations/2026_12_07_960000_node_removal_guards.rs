//! Node removal guards. Deleting a node that still owns Instances, database servers, Routes, firewall rules or
//! Processes is refused, so a removal can never take those records along. SQLite cannot change a foreign key's
//! `ON DELETE` without rebuilding the table, and dropping a table with foreign keys on deletes its rows through their
//! cascades; so a `BEFORE DELETE` trigger on `nodes` refuses instead, before any cascade runs.
//!
//! `node_removals` holds a node whose removal has passed its guards. While it is there, no Instance, database server,
//! Route, firewall rule or Process can be placed on the node, so the delete that ends the removal cannot fail on a
//! record that came in after the agent stopped. Only adds.

use laravel::db::{AnyTransaction, sqlx::AssertSqlSafe};

/// The tables whose rows a node owns, each with the error code that refuses the node's removal while one is there.
const OWNED: &[(&str, &str)] = &[
    ("instances", "node.has_instances"),
    ("database_servers", "node.has_database_servers"),
    ("routes", "node.has_routes"),
    ("firewall_rules", "node.has_firewall_rules"),
    ("processes", "node.has_processes"),
];

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE node_removals (
        node       TEXT PRIMARY KEY REFERENCES nodes (name) ON DELETE CASCADE,
        created_at TEXT NOT NULL
    )",
    )
    .statement()
    .await?;
    for (table, code) in OWNED {
        tx.query(AssertSqlSafe(format!(
            "CREATE TRIGGER nodes_delete_{table} BEFORE DELETE ON nodes
             WHEN EXISTS (SELECT 1 FROM {table} WHERE node = OLD.name)
             BEGIN SELECT RAISE(ABORT, '{code}'); END"
        )))
        .statement()
        .await?;
        for (event, name) in [("INSERT", "insert"), ("UPDATE OF node", "update")] {
            tx.query(AssertSqlSafe(format!(
                "CREATE TRIGGER {table}_{name}_removing_node BEFORE {event} ON {table}
                 WHEN EXISTS (SELECT 1 FROM node_removals WHERE node = NEW.node)
                 BEGIN SELECT RAISE(ABORT, 'node.removing'); END"
            )))
            .statement()
            .await?;
        }
    }
    Ok(())
}
