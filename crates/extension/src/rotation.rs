use std::fmt;

use laravel::{
    crypt::{Encryptable, Encrypted},
    db::{AssertSqlSafe, Transaction},
    model::FillValue,
};
use serde_json::Value;

/// A SQLite text column holding an encrypted value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum EncryptedColumn {
    /// A column written with `Encrypted<String>`.
    Text(&'static str),
    /// A column written with `Encrypted<Value>`.
    Json(&'static str),
}

/// A SQLite table and its columns encrypted with the application key.
///
/// The table must have SQLite's implicit `rowid` available. SQL NULLs are left as NULL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct EncryptedTable {
    /// The table's SQL identifier.
    pub name: &'static str,
    /// The encrypted columns in this table.
    pub columns: &'static [EncryptedColumn],
}

impl EncryptedTable {
    /// Declares a table's encrypted columns.
    pub const fn new(name: &'static str, columns: &'static [EncryptedColumn]) -> Self {
        Self { name, columns }
    }

    /// Rewrites values encrypted with previous keys in the caller's transaction.
    ///
    /// # Errors
    ///
    /// Returns a redacted error if a value cannot be read, decrypted, or rewritten.
    pub async fn rotate_keys(&self, tx: &mut Transaction<'_>) -> Result<usize, KeyRotationError> {
        let mut written = 0;
        for column in self.columns {
            written += match column {
                EncryptedColumn::Text(name) => self.rotate_column::<String>(tx, name).await?,
                EncryptedColumn::Json(name) => self.rotate_column::<Value>(tx, name).await?,
            };
        }
        Ok(written)
    }

    async fn rotate_column<T: Encryptable>(
        &self,
        tx: &mut Transaction<'_>,
        column: &'static str,
    ) -> Result<usize, KeyRotationError> {
        let error = |action| KeyRotationError {
            action,
            table: self.name,
            column,
        };
        // Only quoted schema identifiers enter SQL. Values are always bound.
        let table = quote(self.name);
        let field = quote(column);
        let select = format!(
            "SELECT records.rowid, records.{field} FROM {table} AS records WHERE records.{field} IS NOT NULL"
        );
        let update = format!("UPDATE {table} SET {field} = ?2 WHERE rowid = ?1");
        let rows = tx
            .query(AssertSqlSafe(select))
            .select()
            .await
            .map_err(|_| error("read"))?;

        let mut written = 0;
        for row in rows {
            let rowid: i64 = row.try_get(0).map_err(|_| error("read row ID for"))?;
            let value: Encrypted<T> = row.try_get(1).map_err(|_| error("decrypt"))?;
            if value.uses_previous_key() {
                let encrypted = FillValue::<Encrypted<T>>::fill(value.into_inner())
                    .await
                    .map_err(|_| error("encrypt"))?;
                let updated = tx
                    .query(AssertSqlSafe(update.as_str()))
                    .bind(rowid)
                    .bind(encrypted)
                    .update()
                    .await
                    .map_err(|_| error("update"))?;
                if updated != 1 {
                    return Err(error("update"));
                }
                written += 1;
            }
        }
        Ok(written)
    }
}

fn quote(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

/// A key rotation error containing only the operation and schema identifiers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyRotationError {
    action: &'static str,
    table: &'static str,
    column: &'static str,
}

impl fmt::Display for KeyRotationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "could not {} {}.{}",
            self.action, self.table, self.column
        )
    }
}

impl std::error::Error for KeyRotationError {}

#[cfg(test)]
mod tests {
    use laravel::{
        Application,
        config::{
            Env,
            database::{ConnectionConfig, SqliteOptions},
        },
        crypt::{Cipher, Encrypter, encrypt_string},
        db,
    };

    use super::*;
    use crate::Extension;

    struct Fixture;

    impl Extension for Fixture {
        fn slug(&self) -> &'static str {
            "fixture"
        }

        fn description(&self) -> &'static str {
            "Key rotation fixture."
        }

        fn encrypted_tables(&self) -> &'static [EncryptedTable] {
            const {
                &[EncryptedTable::new(
                    "secrets",
                    &[EncryptedColumn::Text("text"), EncryptedColumn::Json("json")],
                )]
            }
        }
    }

    #[tokio::test]
    async fn rotation_updates_previous_key_values_and_keeps_current_values_and_nulls() {
        let old = Encrypter::generate_key(Cipher::Aes256Cbc);
        let new = Encrypter::generate_key(Cipher::Aes256Cbc);
        let previous = Encrypter::new(&old, Cipher::Aes256Cbc).expect("old encrypter");
        let current = Encrypter::new(&new, Cipher::Aes256Cbc).expect("new encrypter");
        let app = Application::configure()
            .replace_env(Env::from_iter([
                ("APP_KEY", new),
                ("APP_PREVIOUS_KEYS", old),
            ]))
            .with_config(|config, _| {
                let database = ConnectionConfig::sqlite(SqliteOptions::new().in_memory(true))
                    .max_connections(1);
                config.database.add_connection("primary", database);
                config.database.default = "primary".into();
            })
            .create();

        app.scope(async || {
            let connection = db::default_connection().expect("SQLite connection");
            connection
                .query("CREATE TABLE secrets (text TEXT NOT NULL, json TEXT)")
                .statement()
                .await
                .expect("fixture table");
            let current_text = encrypt_string("current").expect("current-key ciphertext");
            connection
                .query("INSERT INTO secrets VALUES (?1, ?2), (?3, NULL)")
                .bind(previous.encrypt_string("old").expect("old text ciphertext"))
                .bind(
                    previous
                        .encrypt_string("null")
                        .expect("old JSON ciphertext"),
                )
                .bind(&current_text)
                .statement()
                .await
                .expect("fixture rows");

            // `rotate_keys` takes the Gateway's transaction handle. This test runs without a Gateway or its lock map.
            #[expect(
                clippy::disallowed_methods,
                reason = "rotate_keys needs a Transaction handle and this test has no Gateway"
            )]
            let written = connection
                .transaction(async |tx| {
                    Fixture
                        .rotate_keys(tx)
                        .await
                        .map_err(|error| laravel::Error::msg(error.to_string()))
                })
                .await
                .expect("rotation");
            assert_eq!(written, 2);

            let rows = connection
                .query("SELECT text, json FROM secrets ORDER BY rowid")
                .select()
                .await
                .expect("rotated rows");
            let text: String = rows[0].try_get(0).expect("rotated text");
            let json: String = rows[0].try_get(1).expect("rotated JSON");
            assert_eq!(current.decrypt_string(&text).expect("new-key text"), "old");
            assert_eq!(current.decrypt_string(&json).expect("new-key JSON"), "null");
            assert_eq!(
                rows[1].try_get::<String>(0).expect("current text"),
                current_text
            );
            assert_eq!(
                rows[1].try_get::<Option<String>>(1).expect("SQL NULL"),
                None
            );
        })
        .await;
    }
}
