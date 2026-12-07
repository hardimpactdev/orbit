//! The extension's tables, `conn_profiles` and `conn_profile_bindings`, on the Gateway's SQLite connection. Every
//! function joins the caller's transaction when there is one.

use laravel::db::{AnyQuery, AnyRow};
use orbit_extension::Refusal;
use serde_json::{Map, Value};

use crate::validation::Table;

/// A store failure as the API answers it: 500 `internal`, with the cause only in the log.
pub(crate) fn internal(error: &laravel::Error) -> Refusal {
    tracing::error!(%error, "conn database error");
    Refusal::new(500, "internal", "database error")
}

type Result<T> = std::result::Result<T, Refusal>;

fn sql(sql: &'static str) -> Result<AnyQuery<'static>> {
    Ok(laravel::db::default_connection()
        .map_err(|e| internal(&e))?
        .query(sql))
}

/// A named set of Conn settings that the nodes bound to it share.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Profile {
    pub id: i64,
    pub name: String,
    /// The settings document, as Conn wrote it.
    pub settings: Map<String, Value>,
    /// The document version: one more with every write.
    pub version: i64,
    /// Each written section's `{version, updated_at, updated_by}`. A section that is not listed is at version 0.
    pub sections: Map<String, Value>,
    pub updated_at: String,
}

/// `SELECT` of every profile column, then `$rest`.
macro_rules! select {
    ($rest:literal) => {
        concat!(
            "SELECT id, name, settings, settings_version, section_meta, updated_at FROM conn_profiles",
            $rest
        )
    };
}

fn object(row: &AnyRow, i: usize) -> Result<Map<String, Value>> {
    let text: String = row.try_get(i).map_err(|e| internal(&e))?;
    match serde_json::from_str(&text) {
        Ok(Value::Object(map)) => Ok(map),
        _ => Err(internal(&laravel::Error::msg(format!(
            "stored column {i} of a Conn profile is not a JSON object"
        )))),
    }
}

fn profile(row: &AnyRow) -> Result<Profile> {
    let get = |e: laravel::Error| internal(&e);
    Ok(Profile {
        id: row.try_get(0).map_err(get)?,
        name: row.try_get(1).map_err(get)?,
        settings: object(row, 2)?,
        version: row.try_get(3).map_err(get)?,
        sections: object(row, 4)?,
        updated_at: row.try_get(5).map_err(get)?,
    })
}

/// Every profile, by name.
pub(crate) async fn list() -> Result<Vec<Profile>> {
    sql(select!(" ORDER BY name"))?
        .select()
        .await
        .map_err(|e| internal(&e))?
        .iter()
        .map(profile)
        .collect()
}

/// The profile with this id.
pub(crate) async fn by_id(id: i64) -> Result<Option<Profile>> {
    sql(select!(" WHERE id = ?1"))?
        .bind(id)
        .select_one()
        .await
        .map_err(|e| internal(&e))?
        .as_ref()
        .map(profile)
        .transpose()
}

/// The profile a path names: by id when it is a number and one has that id, else by name.
pub(crate) async fn find(key: &str) -> Result<Option<Profile>> {
    if !key.is_empty()
        && key.bytes().all(|b| b.is_ascii_digit())
        && let Ok(id) = key.parse()
        && let Some(found) = by_id(id).await?
    {
        return Ok(Some(found));
    }
    sql(select!(" WHERE name = ?1"))?
        .bind(key.to_owned())
        .select_one()
        .await
        .map_err(|e| internal(&e))?
        .as_ref()
        .map(profile)
        .transpose()
}

/// Whether a profile has this name.
pub(crate) async fn name_taken(name: &str) -> Result<bool> {
    Ok(sql("SELECT 1 FROM conn_profiles WHERE name = ?1")?
        .bind(name.to_owned())
        .scalar::<i64>()
        .await
        .map_err(|e| internal(&e))?
        .is_some())
}

/// Records a new profile and answers its id.
pub(crate) async fn insert(name: &str, settings: &Value, now: &str) -> Result<i64> {
    sql("INSERT INTO conn_profiles (name, settings, settings_version, section_meta, created_at, updated_at)
         VALUES (?1, ?2, 1, '{}', ?3, ?3) RETURNING id")?
    .bind(name.to_owned())
    .bind(settings.to_string())
    .bind(now.to_owned())
    .insert_returning_id()
    .await
    .map_err(|e| internal(&e))?
    .ok_or_else(|| internal(&laravel::Error::msg("insert returned no id")))
}

/// Stores a profile's document, its section versions and its document version.
pub(crate) async fn save(profile: &Profile) -> Result<()> {
    sql("UPDATE conn_profiles SET settings = ?2, section_meta = ?3, settings_version = ?4, updated_at = ?5
         WHERE id = ?1")?
    .bind(profile.id)
    .bind(Value::Object(profile.settings.clone()).to_string())
    .bind(Value::Object(profile.sections.clone()).to_string())
    .bind(profile.version)
    .bind(profile.updated_at.clone())
    .statement()
    .await
    .map_err(|e| internal(&e))?;
    Ok(())
}

/// The id of the profile `node` is bound to.
pub(crate) async fn binding(node: &str) -> Result<Option<i64>> {
    sql("SELECT profile_id FROM conn_profile_bindings WHERE node = ?1")?
        .bind(node.to_owned())
        .scalar::<i64>()
        .await
        .map_err(|e| internal(&e))
}

/// Binds `node` to one profile. A node belongs to one profile, so this replaces any earlier binding.
pub(crate) async fn bind(node: &str, profile_id: i64, now: &str) -> Result<()> {
    sql("INSERT INTO conn_profile_bindings (node, profile_id, created_at, updated_at) VALUES (?1, ?2, ?3, ?3)
         ON CONFLICT (node) DO UPDATE SET profile_id = excluded.profile_id, updated_at = excluded.updated_at")?
    .bind(node.to_owned())
    .bind(profile_id)
    .bind(now.to_owned())
    .statement()
    .await
    .map_err(|e| internal(&e))?;
    Ok(())
}

/// Whether the Gateway has a row that `value` names in `table`.
pub(crate) async fn exists(table: Table, value: &str) -> Result<bool> {
    let query = match table {
        Table::Projects => sql("SELECT 1 FROM projects WHERE slug = ?1")?,
        Table::Nodes => sql("SELECT 1 FROM nodes WHERE name = ?1")?,
    };
    Ok(query
        .bind(value.to_owned())
        .scalar::<i64>()
        .await
        .map_err(|e| internal(&e))?
        .is_some())
}

/// Runs `work` in one database transaction, so a check and the writes it allows cannot interleave with another
/// request. Any error, a refusal included, rolls the writes back.
pub(crate) async fn transaction<T>(work: impl AsyncFnOnce() -> Result<T>) -> Result<T> {
    let mut refused = None;
    let done = laravel::db::transaction(async |_| match work().await {
        Ok(value) => Ok(value),
        Err(refusal) => {
            refused = Some(refusal);
            Err(laravel::Error::msg("rolled back"))
        }
    })
    .await;
    match (done, refused) {
        (_, Some(refusal)) => Err(refusal),
        (Ok(value), None) => Ok(value),
        (Err(error), None) => Err(internal(&error)),
    }
}
