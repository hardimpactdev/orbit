//! Whether a release can serve from the Hub's database, decided before the Hub switches to it.

use std::fs::File;
use std::io::Read as _;
use std::path::Path;

use anyhow::Result;
use orbit_hub_core::db::hub_names;

/// Whether the Hub `binary` knows the names of the Hub's records. A release from before them finds no records in any
/// database this Hub serves from or restores. A binary holds the names of its migrations.
pub(super) fn reads_database(binary: &Path) -> Result<bool> {
    contains(binary, hub_names::MIGRATION.as_bytes())
}

fn contains(file: &Path, needle: &[u8]) -> Result<bool> {
    let mut file = File::open(file)?;
    let mut kept = Vec::new();
    let mut block = vec![0; 1024 * 1024];
    loop {
        let read = file.read(&mut block)?;
        if read == 0 {
            return Ok(false);
        }
        kept.extend_from_slice(&block[..read]);
        if kept.windows(needle.len()).any(|bytes| bytes == needle) {
            return Ok(true);
        }
        // A match may begin in this block and end in the next one.
        kept.drain(..kept.len().saturating_sub(needle.len() - 1));
    }
}

#[cfg(test)]
mod tests {
    use laravel::config::Env;
    use rusqlite::Connection;

    use super::*;
    use crate::app;

    /// The helper renders the broker's config with this Hub's binary while the previous Hub still serves: making the
    /// missing Fleet Root CA must not upgrade its database.
    #[test]
    fn rendering_the_broker_config_does_not_upgrade_the_previous_hubs_database() {
        let dir = tempfile::tempdir().unwrap();
        let database = &dir.path().join("hub.db");
        let hub = || {
            let key = laravel::crypt::Encrypter::generate_key(laravel::crypt::Cipher::Aes256Cbc);
            app::configure(
                "127.0.0.1:8080",
                Env::from_iter([("APP_KEY", key)]),
                app::sqlite(database.to_str().unwrap()),
            )
            .create()
        };
        let rows = |query: &str| -> Vec<String> {
            let db = Connection::open(database).unwrap();
            db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
            db.prepare(query)
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        laravel::testing::__run(hub().scope(async || {
            app::migrate().await.unwrap();
            // As a Hub left it that does not hold this migration yet.
            for statement in [
                "DROP TABLE provider_updates",
                "DELETE FROM migrations WHERE migration = '2026_12_26_130000_provider_updates'",
            ] {
                crate::db::sql(statement)
                    .unwrap()
                    .statement()
                    .await
                    .unwrap();
            }
            laravel::db::default_connection().unwrap().close().await;
        }));
        let schema = "SELECT ifnull(sql, name) FROM sqlite_schema ORDER BY name";
        let previous = rows(schema);
        assert_eq!(rows("SELECT certificate FROM fleet_ca"), [""; 0]);
        let root = crate::nats_config::testing::root_of(&hub(), database).unwrap();
        assert_eq!(rows("SELECT certificate FROM fleet_ca"), [root.certificate]);
        assert_eq!(rows(schema), previous);
    }

    #[test]
    fn a_binary_from_before_the_present_names_reads_no_database() {
        let dir = tempfile::tempdir().unwrap();
        let [earlier, present] = ["earlier", "present"].map(|name| dir.path().join(name));
        // Across a block boundary, among other bytes.
        let mut bytes = vec![b'x'; 1024 * 1024 - 7];
        std::fs::write(&earlier, &bytes).unwrap();
        bytes.extend_from_slice(hub_names::MIGRATION.as_bytes());
        bytes.push(b'x');
        std::fs::write(&present, bytes).unwrap();
        assert!(!reads_database(&earlier).unwrap());
        assert!(reads_database(&present).unwrap());
        // The Hub itself holds the marker, as every one that runs the migration does.
        assert!(reads_database(&std::env::current_exe().unwrap()).unwrap());
    }
}
