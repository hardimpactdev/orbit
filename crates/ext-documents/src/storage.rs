use std::net::IpAddr;

use axum::{
    Json,
    body::Bytes,
    http::header,
    response::{IntoResponse as _, Response},
};
use chrono::{SecondsFormat, Utc};
use laravel::{container::Inject, crypt::Encrypted, db::Connection, model::FillValue};
use orbit_extension::{Host, HostResult, Refusal};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use url::Url;

use crate::s3::{self, Credentials, Destination, S3};

pub(super) const LOCK_KEY: &str = "storage";
const MAX_ENDPOINT: usize = 255;
const MAX_REGION: usize = 63;
const MAX_BUCKET: usize = 63;
const MAX_CREDENTIAL: usize = 1024;
const BODIES_EXIST: &str = "SELECT EXISTS (SELECT 1 FROM project_document_versions)
                                     OR EXISTS (SELECT 1 FROM project_document_cleanup)";

pub(super) struct Config {
    destination: Destination,
    access_key_id: Encrypted<String>,
    secret_access_key: Encrypted<String>,
}

impl Config {
    pub(super) async fn load(db: &Connection) -> HostResult<Self> {
        let row = db
            .query(
                "SELECT endpoint, region, bucket, access_key_id, secret_access_key
                            FROM project_document_storages WHERE id = 1",
            )
            .select_one()
            .await
            .map_err(database_error)?
            .ok_or_else(|| {
                Refusal::conflict(
                    "project_documents.storage_not_configured",
                    "Document storage is not configured.",
                )
            })?;
        let endpoint: String = row.try_get(0).map_err(database_error)?;
        Ok(Self {
            destination: Destination {
                endpoint: https_origin(&endpoint).map_err(|_| storage_unavailable())?,
                region: row.try_get(1).map_err(database_error)?,
                bucket: row.try_get(2).map_err(database_error)?,
            },
            access_key_id: row.try_get(3).map_err(|_| storage_unavailable())?,
            secret_access_key: row.try_get(4).map_err(|_| storage_unavailable())?,
        })
    }

    pub(super) fn s3<'a>(&'a self, http: &'a reqwest::Client) -> S3<'a> {
        S3::new(
            http,
            &self.destination,
            Credentials {
                access_key_id: self.access_key_id.as_ref(),
                secret_access_key: self.secret_access_key.as_ref(),
            },
        )
    }

    pub(super) fn points_to(&self, endpoint: &Url, region: &str, bucket: &str) -> bool {
        self.destination.endpoint == *endpoint
            && self.destination.region == region
            && self.destination.bucket == bucket
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Update {
    #[serde(default, deserialize_with = "present_string")]
    endpoint: Option<String>,
    #[serde(default, deserialize_with = "present_string")]
    region: Option<String>,
    #[serde(default, deserialize_with = "present_string")]
    bucket: Option<String>,
    #[serde(default, deserialize_with = "present_string")]
    access_key_id: Option<String>,
    #[serde(default, deserialize_with = "present_string")]
    secret_access_key: Option<String>,
}

fn present_string<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

impl Update {
    pub(super) fn parse(body: &[u8]) -> HostResult<Self> {
        if body.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
            return Err(invalid("body", "Send a JSON object."));
        }
        serde_json::from_slice(body).map_err(|_| {
            invalid(
                "body",
                "Use only endpoint, region, bucket, access_key_id, and secret_access_key, each at most once and as a string.",
            )
        })
    }

    fn destination(&mut self, saved: &Status) -> HostResult<Destination> {
        let endpoint = configured(self.endpoint.take(), saved.endpoint.as_deref(), "endpoint")?;
        let region = configured(self.region.take(), saved.region.as_deref(), "region")?;
        let bucket = configured(self.bucket.take(), saved.bucket.as_deref(), "bucket")?;
        let endpoint = https_origin(&endpoint)?;
        if !(1..=MAX_REGION).contains(&region.len())
            || !region.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err(invalid("region", "Use 1 to 63 visible ASCII characters."));
        }
        if !valid_bucket(&bucket) {
            return Err(invalid("bucket", "Use a valid S3 bucket name."));
        }
        Ok(Destination {
            endpoint,
            region,
            bucket,
        })
    }
}

fn https_origin(value: &str) -> HostResult<Url> {
    let error = || {
        invalid(
            "endpoint",
            "Use an HTTPS origin without userinfo, path, query, or fragment.",
        )
    };
    let authority = value.strip_prefix("https://").ok_or_else(error)?;
    let authority = authority.strip_suffix('/').unwrap_or(authority);
    if value.len() > MAX_ENDPOINT
        || !value.is_ascii()
        || authority.is_empty()
        || authority.contains(['@', '/', '\\', '?', '#'])
        || authority
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(error());
    }
    let url = Url::parse(value).map_err(|_| error())?;
    if url.host().is_none() || url.port() == Some(0) {
        return Err(error());
    }
    Ok(url)
}

fn valid_bucket(bucket: &str) -> bool {
    let letter_or_digit = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    (3..=MAX_BUCKET).contains(&bucket.len())
        && bucket.bytes().next().is_some_and(letter_or_digit)
        && bucket.bytes().last().is_some_and(letter_or_digit)
        && bucket
            .bytes()
            .all(|b| letter_or_digit(b) || matches!(b, b'.' | b'-'))
        && bucket.parse::<IpAddr>().is_err()
        && !["..", ".-", "-."].iter().any(|part| bucket.contains(part))
        && !["xn--", "sthn-", "amzn-s3-demo-"]
            .iter()
            .any(|prefix| bucket.starts_with(prefix))
        && !["-s3alias", "--ol-s3", ".mrap", "--x-s3", "--table-s3"]
            .iter()
            .any(|suffix| bucket.ends_with(suffix))
}

fn configured(input: Option<String>, stored: Option<&str>, field: &str) -> HostResult<String> {
    input.or_else(|| stored.map(str::to_owned)).ok_or_else(|| {
        invalid(
            field,
            "This field is required when configuring document storage.",
        )
    })
}

pub(super) fn update_schema() -> Value {
    json!({
        "type": "object",
        "description": "Supply all five fields on the first update. Later updates may omit stored settings and must supply both credentials together if replacing them.",
        "properties": {
            "endpoint": {"type": "string", "format": "uri", "maxLength": MAX_ENDPOINT},
            "region": {"type": "string", "minLength": 1, "maxLength": MAX_REGION},
            "bucket": {"type": "string", "minLength": 3, "maxLength": MAX_BUCKET},
            "access_key_id": {"type": "string", "minLength": 1, "maxLength": MAX_CREDENTIAL, "writeOnly": true},
            "secret_access_key": {"type": "string", "minLength": 1, "maxLength": MAX_CREDENTIAL, "writeOnly": true}
        },
        "additionalProperties": false,
        "dependentRequired": {
            "access_key_id": ["secret_access_key"],
            "secret_access_key": ["access_key_id"]
        }
    })
}

#[derive(Default, Serialize)]
pub(super) struct Status {
    configured: bool,
    endpoint: Option<String>,
    region: Option<String>,
    bucket: Option<String>,
    credentials_configured: bool,
    updated_at: Option<String>,
}

impl Status {
    async fn load(db: &Connection) -> HostResult<Self> {
        let row = db
            .query("SELECT endpoint, region, bucket, updated_at FROM project_document_storages WHERE id = 1")
            .select_one()
            .await
            .map_err(database_error)?;
        let Some(row) = row else {
            return Ok(Self::default());
        };
        Ok(Self {
            configured: true,
            endpoint: row.try_get(0).map_err(database_error)?,
            region: row.try_get(1).map_err(database_error)?,
            bucket: row.try_get(2).map_err(database_error)?,
            credentials_configured: true,
            updated_at: row.try_get(3).map_err(database_error)?,
        })
    }

    fn response(self, count: u64, oldest: Option<String>) -> Response {
        #[derive(Serialize)]
        struct Data {
            #[serde(flatten)]
            status: Status,
            cleanup_state: &'static str,
            cleanup_generation: Option<String>,
            reconciliation_report_id: Option<String>,
            pending_cleanup_count: u64,
            oldest_pending_cleanup_at: Option<String>,
            last_cleanup_error_code: Option<String>,
        }

        #[derive(Serialize)]
        struct Envelope {
            data: Data,
        }

        let data = Data {
            status: self,
            cleanup_state: "paused",
            cleanup_generation: None,
            reconciliation_report_id: None,
            pending_cleanup_count: count,
            oldest_pending_cleanup_at: oldest,
            last_cleanup_error_code: None,
        };
        (
            [(header::CACHE_CONTROL, "no-store")],
            Json(Envelope { data }),
        )
            .into_response()
    }
}

pub(super) async fn show(host: Inject<dyn Host>) -> HostResult<Response> {
    let db = host.database()?;
    let (count, oldest) = cleanup_status(&db).await?;
    Ok(Status::load(&db).await?.response(count, oldest))
}

async fn cleanup_status(db: &Connection) -> HostResult<(u64, Option<String>)> {
    let row = db
        .query("SELECT count(*), min(created_at) FROM project_document_cleanup")
        .select_one()
        .await
        .map_err(database_error)?
        .ok_or_else(storage_unavailable)?;
    Ok((
        row.try_get(0).map_err(database_error)?,
        row.try_get(1).map_err(database_error)?,
    ))
}

pub(super) async fn update(
    host: Inject<dyn Host>,
    http: Inject<s3::ClientService>,
    body: Bytes,
) -> HostResult<Response> {
    let input = Update::parse(&body)?;
    let _lock = host.try_lock(super::SLUG, LOCK_KEY)?;
    let db = host.database()?;
    let status = configure(&db, input, &http.0).await?;
    let _ = crate::cleanup::reconcile_locked(&db, &http.0).await;
    let (count, oldest) = cleanup_status(&db).await?;
    Ok(status.response(count, oldest))
}

pub(super) async fn configure(
    db: &Connection,
    mut input: Update,
    http: &reqwest::Client,
) -> HostResult<Status> {
    let saved = Status::load(db).await?;
    let destination = input.destination(&saved)?;
    let endpoint = destination.endpoint.origin().ascii_serialization();
    if (
        saved.endpoint.as_deref(),
        saved.region.as_deref(),
        saved.bucket.as_deref(),
    ) != (
        Some(endpoint.as_str()),
        Some(&destination.region),
        Some(&destination.bucket),
    ) && db
        .query(BODIES_EXIST)
        .scalar::<i64>()
        .await
        .map_err(database_error)?
        == Some(1)
    {
        return Err(storage_in_use());
    }

    let (access_key_id, secret_access_key) = credentials(db, input, &saved).await?;
    S3::new(
        http,
        &destination,
        Credentials {
            access_key_id: access_key_id.as_ref(),
            secret_access_key: secret_access_key.as_ref(),
        },
    )
    .probe()
    .await
    .map_err(|_| storage_unavailable())?;

    let updated_at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    // Recheck the version guard in the write itself. No SQLite transaction spans the S3 probe.
    let written = db
        .query(
            "INSERT INTO project_document_storages
                (id, endpoint, region, bucket, access_key_id, secret_access_key, updated_at)
             SELECT 1, ?1, ?2, ?3, ?4, ?5, ?6
             WHERE (NOT EXISTS (SELECT 1 FROM project_document_versions)
                    AND NOT EXISTS (SELECT 1 FROM project_document_cleanup))
                OR EXISTS (SELECT 1 FROM project_document_storages
                           WHERE id = 1 AND endpoint = ?1 AND region = ?2 AND bucket = ?3)
             ON CONFLICT (id) DO UPDATE SET
                endpoint = excluded.endpoint, region = excluded.region, bucket = excluded.bucket,
                access_key_id = excluded.access_key_id, secret_access_key = excluded.secret_access_key,
                updated_at = excluded.updated_at",
        )
        .bind(&endpoint)
        .bind(&destination.region)
        .bind(&destination.bucket)
        .bind(access_key_id)
        .bind(secret_access_key)
        .bind(&updated_at)
        .update()
        .await
        .map_err(database_error)?;
    if written == 0 {
        return Err(storage_in_use());
    }
    Ok(Status {
        configured: true,
        endpoint: Some(endpoint),
        region: Some(destination.region),
        bucket: Some(destination.bucket),
        credentials_configured: true,
        updated_at: Some(updated_at),
    })
}

async fn credentials(
    db: &Connection,
    input: Update,
    saved: &Status,
) -> HostResult<(Encrypted<String>, Encrypted<String>)> {
    match (input.access_key_id, input.secret_access_key) {
        (Some(access_key), Some(secret_key)) => {
            let access_key = encrypt_credential(access_key, "access_key_id").await?;
            let secret_key = encrypt_credential(secret_key, "secret_access_key").await?;
            Ok((access_key, secret_key))
        }
        (None, None) if saved.configured => {
            let row = db
                .query("SELECT access_key_id, secret_access_key FROM project_document_storages WHERE id = 1")
                .select_one()
                .await
                .map_err(database_error)?
                .ok_or_else(storage_unavailable)?;
            Ok((
                row.try_get(0).map_err(|_| storage_unavailable())?,
                row.try_get(1).map_err(|_| storage_unavailable())?,
            ))
        }
        (None, _) => Err(invalid(
            "access_key_id",
            "Supply both S3 credentials together.",
        )),
        (_, None) => Err(invalid(
            "secret_access_key",
            "Supply both S3 credentials together.",
        )),
    }
}

async fn encrypt_credential(value: String, field: &str) -> HostResult<Encrypted<String>> {
    if !(1..=MAX_CREDENTIAL).contains(&value.len()) {
        return Err(invalid(field, "Use a credential of 1 to 1024 bytes."));
    }
    FillValue::<Encrypted<String>>::fill(value)
        .await
        .map_err(database_error)
}

fn invalid(field: &str, message: &str) -> Refusal {
    Refusal::new(422, "validation.failed", "The request data is invalid.")
        .with_details(json!({ field: [message] }))
}

fn database_error(_: laravel::Error) -> Refusal {
    Refusal::new(500, "internal", "Could not read or save document storage.")
}

fn storage_in_use() -> Refusal {
    Refusal::conflict(
        "project_documents.storage_in_use",
        "Document storage destination is in use.",
    )
}

fn storage_unavailable() -> Refusal {
    Refusal::new(
        503,
        "project_documents.storage_unavailable",
        "Document storage verification failed.",
    )
}

#[cfg(test)]
mod tests {
    use laravel::{
        Application,
        config::{
            Env,
            database::{ConnectionConfig, SqliteOptions},
        },
        crypt::{Cipher, Encrypter},
        db,
    };
    use laravel_database::db::migrations::Migrator;

    use super::*;
    use crate::s3::tests::{ACCESS_KEY, MockS3, REGION, SECRET_KEY};

    #[test]
    fn endpoint_validation_rejects_embedded_secrets_and_paths() {
        for endpoint in [
            "http://example.test",
            "https://user:password@example.test",
            "https://example.test/..",
            "https://example.test/?secret=key",
            "https://example.test/#secret",
            "https://example.test:0",
        ] {
            let error = https_origin(endpoint).expect_err("invalid origin");
            assert_eq!(error.code, "validation.failed");
            assert!(!error.to_string().contains(endpoint));
        }
        assert!(https_origin("https://example.test:443/").is_ok());
        assert!(valid_bucket("some.private-bucket"));
        assert!(!valid_bucket("192.0.2.1"));
    }

    #[tokio::test]
    async fn saves_after_a_private_probe_and_preserves_settings_on_failure() {
        let mock = MockS3::start().await;
        let app = Application::configure()
            .replace_env(Env::from_iter([(
                "APP_KEY",
                Encrypter::generate_key(Cipher::Aes256Cbc),
            )]))
            .with_config(|config, _| {
                let database = ConnectionConfig::sqlite(SqliteOptions::new().in_memory(true))
                    .max_connections(1);
                config.database.add_connection("primary", database);
                config.database.default = "primary".into();
            })
            .create();
        app.scope(async || {
            let db = db::default_connection().expect("SQLite connection");
            db.query("CREATE TABLE projects (id INTEGER PRIMARY KEY)")
                .statement()
                .await
                .expect("Projects fixture table");
            db.query("CREATE TABLE nodes (name TEXT PRIMARY KEY)")
                .statement()
                .await
                .expect("Nodes fixture table");
            Migrator { connection: db.clone(), migrations: &crate::documents_migrations() }
                .migrate(|_| ())
                .await
                .expect("Documents schema");

            let input = |value: Value| Update::parse(value.to_string().as_bytes()).expect("test input");
            let saved = configure(
                &db,
                input(json!({
                    "endpoint": mock.endpoint.as_str(),
                    "bucket": "documents",
                    "region": REGION,
                    "access_key_id": ACCESS_KEY,
                    "secret_access_key": SECRET_KEY
                })),
                &mock.client,
            )
            .await
            .expect("configuration and probe");
            let saved = serde_json::to_value(saved).expect("public configuration");
            assert_eq!(saved["configured"], true);
            assert_eq!(saved["bucket"], "documents");
            assert!(!saved.to_string().contains(ACCESS_KEY));
            assert!(!saved.to_string().contains(SECRET_KEY));

            let ciphertexts = async || {
                let row = db
                    .query("SELECT access_key_id, secret_access_key FROM project_document_storages")
                    .select_one()
                    .await
                    .expect("read stored credentials")
                    .expect("stored credentials");
                [0, 1].map(|index| row.try_get::<String>(index).expect("ciphertext"))
            };
            let original = ciphertexts().await;
            assert!(!original[0].contains(ACCESS_KEY));
            assert!(!original[1].contains(SECRET_KEY));

            configure(&db, input(json!({"bucket": "new-bucket"})), &mock.client)
                .await
                .expect("reuse credentials for a new bucket");
            assert_eq!(ciphertexts().await, original);

            mock.state.lock().expect("mock state").refuse_put = true;
            let error = configure(&db, input(json!({"bucket": "failed-bucket"})), &mock.client)
                .await
                .err()
                .expect("provider failure");
            assert_eq!(error.code, "project_documents.storage_unavailable");
            assert!(!error.body().to_string().contains(ACCESS_KEY));
            assert!(!error.body().to_string().contains(SECRET_KEY));
            {
                let mut state = mock.state.lock().expect("mock state");
                let calls = &state.requests;
                let failed_probe = &calls[calls.len() - 2..];
                assert_eq!(failed_probe[0].0, "PUT");
                assert_eq!(failed_probe[1], ("DELETE".to_owned(), failed_probe[0].1.clone()));
                assert!(state.objects.is_empty());
                state.refuse_put = false;
                state.refuse_delete = true;
            }
            let error = configure(&db, input(json!({"bucket": "failed-delete"})), &mock.client)
                .await
                .err()
                .expect("DELETE failure");
            assert_eq!(error.code, "project_documents.storage_unavailable");
            assert_eq!(
                Status::load(&db).await.expect("stored config").bucket.as_deref(),
                Some("new-bucket"),
            );
            assert_eq!(ciphertexts().await, original);

            for statement in [
                "INSERT INTO projects VALUES (1)",
                "INSERT INTO project_document_entries (project_id, kind, name, created_at, updated_at)
                 VALUES (1, 'file', 'file', 't', 't')",
                "INSERT INTO project_document_versions
                 (entry_id, number, media_type, size_bytes, sha256, storage_key, created_at)
                 VALUES (1, 1, 'text/plain', 0, 'digest', 'key', 't')",
            ] {
                db.query(statement).statement().await.expect("file fixture");
            }
            let before = mock.state.lock().expect("mock state").requests.len();
            let error = configure(&db, input(json!({"bucket": "cannot-move"})), &mock.client)
                .await
                .err()
                .expect("destination holds live document data");
            assert_eq!(error.code, "project_documents.storage_in_use");
            assert_eq!(mock.state.lock().expect("mock state").requests.len(), before);
        })
        .await;
    }
}
