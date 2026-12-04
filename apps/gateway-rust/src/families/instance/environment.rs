//! Storage for the encrypted environment of an admitted Instance.

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::{Value, json};

use crate::activity_http::{Answer, error};

#[derive(laravel::db::FromRow)]
struct StoredValue {
    env_key: String,
    env_value: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct WriteResult {
    pub(crate) changed: bool,
    pub(crate) key_count: usize,
}

/// Merge values into an Instance's stored environment without touching the Node's runtime.
///
/// The caller owns the write transaction, placement and access checks, and any environment
/// operation lock. Acquire SQLite's write reservation before checking placement. Roll back the
/// caller's transaction on either refusal or database failure, including when writing several
/// attached Instances as part of one admission.
#[allow(
    dead_code,
    reason = "The Control branch calls this when attached rotation is integrated"
)]
pub(crate) async fn put_many(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    values: &[(&str, &str)],
) -> laravel::Result<Result<WriteResult, Answer>> {
    let rows = tx
        .query(
            "select env_key, env_value from instance_environment_values
             where instance_id = ? order by env_key",
        )
        .bind(instance)
        .select_as::<StoredValue>()
        .await?;
    let mut candidate = Vec::with_capacity(rows.len());
    for row in rows {
        let Ok(value) = laravel::crypt::decrypt_string(&row.env_value) else {
            return Ok(Err(error(
                StatusCode::CONFLICT,
                "env.configuration_unreadable",
                "The stored Instance environment configuration cannot be read.",
                json!({}),
            )));
        };
        candidate.push((row.env_key, value));
    }

    // The existing keys retain their validation order. New keys follow the supplied order.
    let stored = candidate.clone();
    for &(key, value) in values {
        if let Some((_, current)) = candidate.iter_mut().find(|(name, _)| name == key) {
            *current = value.to_owned();
        } else {
            candidate.push((key.to_owned(), value.to_owned()));
        }
    }
    if let Err(refusal) = validate(&candidate) {
        return Ok(Err(refusal));
    }

    let mut changed = false;
    for (index, (key, value)) in candidate.iter().enumerate() {
        if stored
            .get(index)
            .is_some_and(|(_, original)| original == value)
        {
            continue;
        }
        let ciphertext = laravel::crypt::encrypt_string(value)
            .map_err(|_| laravel::abort_with(503, "env.configuration_unavailable"))?;
        tx.query(
            "insert into instance_environment_values (instance_id, env_key, env_value, created_at, updated_at)
             values (?, ?, ?, datetime('now'), datetime('now'))
             on conflict(instance_id, env_key) do update set env_value = excluded.env_value, updated_at = excluded.updated_at",
        )
        .bind(instance)
        .bind(key)
        .bind(ciphertext)
        .statement()
        .await?;
        changed = true;
    }

    Ok(Ok(WriteResult {
        changed,
        key_count: candidate.len(),
    }))
}

fn validate(values: &[(String, String)]) -> Result<(), Answer> {
    if values.len() > 1_024 {
        return Err(invalid("key_count", None, None));
    }

    let mut generated = 0;
    for (key, value) in values {
        let mut bytes = key.bytes();
        if key.len() > 255
            || !bytes
                .next()
                .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
            || !bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return Err(invalid("key", Some(key), None));
        }
        if value.len() > 65_536 || value.contains('\0') {
            return Err(invalid("value", Some(key), None));
        }
        let expanded = value
            .replace("{{instance.domain}}", &"h".repeat(253))
            .replace("{{instance.environment}}", "development");
        if expanded.contains("{{") || expanded.contains("}}") {
            let placeholder = expanded.match_indices('{').find_map(|(start, _)| {
                let (name, _) = expanded[start..].strip_prefix("{{")?.split_once("}}")?;
                (!name.is_empty()
                    && name
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.')))
                .then(|| &expanded[start..start + 4 + name.len()])
            });
            return Err(invalid("placeholder", Some(key), placeholder));
        }
        generated += key.len() + 4 + 2 * expanded.len();
        if generated > 1_048_576 {
            return Err(invalid("file_size", Some(key), None));
        }
    }
    Ok(())
}

fn invalid(rule: &str, key: Option<&str>, placeholder: Option<&str>) -> Answer {
    let mut details = json!({"rule": rule});
    if let Some(key) = key.filter(|key| !key.is_empty()) {
        details["key"] = key.into();
    }
    if let Some(placeholder) = placeholder {
        details["placeholder"] = Value::String(placeholder.to_owned());
    }
    error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "env.configuration_invalid",
        "The complete Instance environment configuration is invalid.",
        details,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use laravel::crypt::{self, Cipher, Encrypter};

    #[tokio::test]
    async fn encrypted_merge_preserves_unchanged_values_and_rolls_back_with_admission()
    -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let path = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_config(move |config, _| {
                config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(path),
                );
            })
            .create();
        app.scope(async || {
            let db = crate::activity_http::gateway_db()?;
            db.query("create table instance_environment_values (
                    instance_id integer, env_key text, env_value text, created_at text, updated_at text,
                    unique(instance_id, env_key))")
                .statement()
                .await?;
            let mut tx = db.begin().await?;
            let initial = put_many(&mut tx, 1, &[("KEEP", "fixture"), ("ROTATE", "first")])
                .await?
                .unwrap();
            assert_eq!(initial, WriteResult { changed: true, key_count: 2 });
            tx.commit().await?;

            let select = "select env_value from instance_environment_values where instance_id=1 and env_key='ROTATE'";
            let before = db.query(select).scalar::<String>().await?.unwrap();
            let mut tx = db.begin().await?;
            let unchanged = put_many(&mut tx, 1, &[("ROTATE", "first")]).await?.unwrap();
            assert_eq!(unchanged, WriteResult { changed: false, key_count: 2 });
            assert!(tx.query(select).scalar::<String>().await?.as_deref() == Some(&before));

            let refused = put_many(&mut tx, 1, &[("ROTATE", "second"), ("INVALID", "{{unknown}}")])
                .await?
                .unwrap_err();
            assert_eq!(refused.0, StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(refused.1["error"]["details"]["rule"], "placeholder");
            assert!(tx.query(select).scalar::<String>().await?.as_deref() == Some(&before));

            let changed = put_many(&mut tx, 1, &[("ROTATE", "second")]).await?.unwrap();
            assert!(changed.changed);
            let updated = tx.query(select).scalar::<String>().await?.unwrap();
            assert!(updated != before && crypt::decrypt_string(&updated).unwrap() == "second");
            tx.rollback().await?;
            assert!(db.query(select).scalar::<String>().await?.as_deref() == Some(&before));

            db.query("update instance_environment_values set env_value='invalid' where env_key='KEEP'")
                .statement()
                .await?;
            let mut tx = db.begin().await?;
            let refused = put_many(&mut tx, 1, &[("ROTATE", "second")]).await?.unwrap_err();
            assert_eq!(refused.0, StatusCode::CONFLICT);
            assert_eq!(refused.1["error"]["code"], "env.configuration_unreadable");
            assert!(tx.query(select).scalar::<String>().await?.as_deref() == Some(&before));
            tx.rollback().await
        }).await
    }

    #[test]
    fn reports_an_unsupported_placeholder_in_the_php_error_shape() {
        let (_, body, _) = validate(&[("KEY".into(), "{{{unknown}}}".into())]).unwrap_err();
        assert_eq!(
            body["error"]["details"],
            json!({"key": "KEY", "rule": "placeholder", "placeholder": "{{unknown}}"})
        );
    }

    #[test]
    fn validates_the_expanded_environment_budget() {
        let expanded = "{{instance.domain}}".repeat(300);
        let values = (0..7)
            .map(|index| (format!("REVERB_{index}"), expanded.clone()))
            .collect::<Vec<_>>();
        let (_, body, _) = validate(&values).unwrap_err();
        assert_eq!(body["error"]["details"]["rule"], "file_size");
    }
}
