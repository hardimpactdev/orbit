//! The private Extension List read on the release-qualified Gateway SQLite file.

use std::{
    ffi::CStr,
    fs, io,
    net::SocketAddr,
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, PermissionsExt},
    },
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

use laravel::{
    axum::{
        Json,
        extract::{ConnectInfo, Extension, Query, rejection::QueryRejection},
        http::{HeaderMap, StatusCode},
        response::{IntoResponse, Response},
    },
    db::sqlx::{self, Row, Sqlite, TypeInfo, ValueRef, pool::PoolConnection},
};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::firewall_ingress::PhpIngress;

const PROVIDERS: [&str; 5] = ["tasks", "ai-router", "documents", "vault", "conn"];
static TRACED_SELECTS: AtomicU64 = AtomicU64::new(0);
const SELECT: &str = "SELECT key, value, is_secret FROM settings
    WHERE scope_type = ? AND scope_id = ? AND key IN (?, ?, ?, ?, ?)";

#[derive(Clone, Copy, PartialEq, Eq)]
struct StoreIdentity {
    device: u64,
    inode: u64,
}

impl StoreIdentity {
    fn from_metadata(metadata: &fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }

    fn from_query(query: &ListQuery) -> Option<Self> {
        fn decimal(value: &Option<String>) -> Option<u64> {
            let value = value.as_deref()?;
            if !value.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            value.parse().ok()
        }

        let inode = decimal(&query.inode)?;
        if inode == 0 {
            return None;
        }
        Some(Self {
            device: decimal(&query.device)?,
            inode,
        })
    }
}

pub struct Reader {
    store: StoreIdentity,
    connection: Mutex<PoolConnection<Sqlite>>,
    trace: bool,
}

impl Reader {
    pub async fn open(path: &Path, socket: &Path) -> laravel::Result<Self> {
        let parent = socket.parent().ok_or_else(unqualified)?;
        if fs::metadata(parent)?.permissions().mode() & 0o777 != 0o700 {
            return Err(unqualified().into());
        }

        let configured = fs::metadata(path)?;
        if !path.is_absolute() || !configured.is_file() || fs::canonicalize(path)? != path {
            return Err(unqualified().into());
        }

        let store = StoreIdentity::from_metadata(&configured);
        let mut connection = laravel::db::connection_for::<Sqlite>("gateway")?
            .acquire()
            .await?;
        if !matches_open_main(&mut connection, path).await? || !has_open_descriptor(path, store)? {
            return Err(unqualified().into());
        }
        if StoreIdentity::from_metadata(&fs::metadata(path)?) != store {
            return Err(unqualified().into());
        }

        let trace = trace_enabled();
        if trace {
            install_select_trace(&mut connection).await?;
            eprintln!("extension-reader-ready {} {}", store.device, store.inode);
        }
        Ok(Self {
            store,
            connection: Mutex::new(connection),
            trace,
        })
    }

    async fn read(&self, query: ListQuery, request_id: &str) -> Answer {
        if StoreIdentity::from_query(&query) != Some(self.store) {
            return Answer::StoreIdentityMismatch;
        }
        let Ok(catalog) = serde_json::from_str::<[String; PROVIDERS.len()]>(&query.catalog) else {
            return Answer::InvalidRequest;
        };
        if !PROVIDERS
            .iter()
            .all(|slug| catalog.iter().any(|entry| entry.as_str() == *slug))
        {
            return Answer::InvalidRequest;
        }

        let keys = catalog
            .each_ref()
            .map(|slug| format!("extension.{slug}.enabled"));
        let mut connection = self.connection.lock().await;
        let mut select = sqlx::query(SELECT).bind("gateway").bind(0_i64);
        for key in &keys {
            select = select.bind(key);
        }
        let before = self.trace.then(|| TRACED_SELECTS.load(Ordering::Relaxed));
        let rows = select.fetch_all(&mut **connection).await;
        if let Some(before) = before {
            let count = TRACED_SELECTS.load(Ordering::Relaxed) - before;
            eprintln!("extension-settings-select {request_id} {count}");
        }
        let Ok(rows) = rows else {
            return Answer::ReadFailed;
        };

        let mut states = [None; PROVIDERS.len()];
        let mut protected = false;
        for row in rows {
            let Ok(key) = row.try_get::<String, _>("key") else {
                return Answer::ReadFailed;
            };
            let Some(index) = keys.iter().position(|candidate| candidate == &key) else {
                return Answer::ReadFailed;
            };
            if states[index].is_some() {
                return Answer::ReadFailed;
            }
            let Ok(value) = row.try_get_raw("value") else {
                return Answer::ReadFailed;
            };
            if value.is_null() {
                states[index] = Some(false);
                continue;
            }

            match row.try_get::<i64, _>("is_secret") {
                Ok(1) => {
                    states[index] = Some(false);
                    protected = true;
                }
                Ok(0) if value.type_info().name() == "TEXT" => {
                    let Ok(text) = row.try_get::<String, _>("value") else {
                        return Answer::ReadFailed;
                    };
                    states[index] = Some(text == "1");
                }
                _ => return Answer::ReadFailed,
            }
        }

        if protected {
            return Answer::Protected;
        }
        Answer::Switches {
            switches: catalog
                .into_iter()
                .zip(states.map(|state| state.unwrap_or(false)))
                .collect(),
        }
    }
}

fn unqualified() -> io::Error {
    io::Error::other("Extension List requires the release-qualified Gateway SQLite file")
}

async fn matches_open_main(
    connection: &mut PoolConnection<Sqlite>,
    path: &Path,
) -> laravel::Result<bool> {
    let mut sqlite = connection.lock_handle().await?;
    let db = sqlite.as_raw_handle().as_ptr();
    let mut moved: std::ffi::c_int = 0;
    // The SQLx handle guard excludes its worker. SQLite owns the returned path until the
    // connection closes. HAS_MOVED checks the Unix VFS's opened file against that path.
    let matched = unsafe {
        let filename = libsqlite3_sys::sqlite3_db_filename(db, c"main".as_ptr());
        !filename.is_null()
            && CStr::from_ptr(filename).to_bytes() == path.as_os_str().as_bytes()
            && libsqlite3_sys::sqlite3_db_readonly(db, c"main".as_ptr()) == 1
            && libsqlite3_sys::sqlite3_file_control(
                db,
                c"main".as_ptr(),
                libsqlite3_sys::SQLITE_FCNTL_HAS_MOVED,
                (&raw mut moved).cast(),
            ) == libsqlite3_sys::SQLITE_OK
            && moved == 0
    };
    Ok(matched)
}

async fn install_select_trace(connection: &mut PoolConnection<Sqlite>) -> laravel::Result<()> {
    let mut sqlite = connection.lock_handle().await?;
    // The callback uses process-lifetime state and SQLite supplies the statement text.
    let result = unsafe {
        libsqlite3_sys::sqlite3_trace_v2(
            sqlite.as_raw_handle().as_ptr(),
            libsqlite3_sys::SQLITE_TRACE_STMT as u32,
            Some(count_select),
            std::ptr::null_mut(),
        )
    };
    if result != libsqlite3_sys::SQLITE_OK {
        return Err(io::Error::other("could not trace Extension List SQLite statements").into());
    }
    Ok(())
}

unsafe extern "C" fn count_select(
    _kind: std::ffi::c_uint,
    _context: *mut std::ffi::c_void,
    _statement: *mut std::ffi::c_void,
    sql: *mut std::ffi::c_void,
) -> std::ffi::c_int {
    if !sql.is_null()
        && unsafe { CStr::from_ptr(sql.cast()) }
            .to_bytes()
            .starts_with(b"SELECT ")
    {
        TRACED_SELECTS.fetch_add(1, Ordering::Relaxed);
    }
    0
}

fn has_open_descriptor(path: &Path, store: StoreIdentity) -> io::Result<bool> {
    for entry in fs::read_dir("/proc/self/fd")? {
        let descriptor = entry?.path();
        if fs::read_link(&descriptor).is_ok_and(|opened| opened == path)
            && fs::metadata(&descriptor)
                .is_ok_and(|metadata| StoreIdentity::from_metadata(&metadata) == store)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListQuery {
    catalog: String,
    device: Option<String>,
    inode: Option<String>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Answer {
    Switches { switches: Vec<(String, bool)> },
    Protected,
    StoreIdentityMismatch,
    InvalidRequest,
    ReadFailed,
}

impl Answer {
    fn status(&self) -> StatusCode {
        match self {
            Self::Switches { .. } | Self::Protected => StatusCode::OK,
            Self::InvalidRequest => StatusCode::BAD_REQUEST,
            Self::StoreIdentityMismatch | Self::ReadFailed => StatusCode::SERVICE_UNAVAILABLE,
        }
    }
}

fn trace_enabled() -> bool {
    std::env::var_os("SPIKE_TRACE_EXTENSION_READ").is_some()
}

pub async fn from_gateway(
    Extension(_ingress): Extension<PhpIngress>,
    ConnectInfo(_peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Response {
    let Some(request_id) = headers
        .get("x-orbit-request-id")
        .and_then(|value| value.to_str().ok())
        .filter(|value| uuid::Uuid::parse_str(value).is_ok())
    else {
        return (StatusCode::BAD_REQUEST, Json(Answer::InvalidRequest)).into_response();
    };
    let answer = match query {
        Ok(Query(query)) => match laravel::resolve::<Reader>().await {
            Ok(reader) => reader.read(query, request_id).await,
            Err(_) => Answer::ReadFailed,
        },
        Err(_) => Answer::InvalidRequest,
    };
    let status = answer.status();
    if trace_enabled() {
        eprintln!(
            "extension-private-response {request_id} {}",
            status.as_u16()
        );
    }
    (status, Json(answer)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use laravel::{
        Application,
        config::{Env, database::ConnectionConfig},
        db::sqlx::{Connection, SqliteConnection, sqlite::SqliteConnectOptions},
    };

    #[tokio::test]
    async fn uses_the_bound_file_and_rejects_identity_before_waiting_for_sql() {
        let directory = tempfile::tempdir().unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let db_path = directory.path().join("gateway.sqlite");
        let socket = directory.path().join("extension.sock");
        let mut writer = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(&db_path)
                .create_if_missing(true),
        )
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE settings (
            scope_type TEXT, scope_id INTEGER, key TEXT, value TEXT, is_secret BOOLEAN)",
        )
        .execute(&mut writer)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO settings VALUES
            ('gateway', 0, 'extension.tasks.enabled', NULL, 1),
            ('gateway', 0, 'extension.ai-router.enabled', '0', 0),
            ('gateway', 0, 'extension.documents.enabled', '1', 0),
            ('gateway', 0, 'extension.conn.enabled', '01', 0),
            ('gateway', 5, 'extension.vault.enabled', '1', 0),
            ('other', 0, 'extension.vault.enabled', '1', 0),
            ('gateway', 0, 'extension.vault.extra.enabled', '1', 0)",
        )
        .execute(&mut writer)
        .await
        .unwrap();

        let configured_path = db_path.clone();
        let app = Application::configure()
            .replace_env(Env::default())
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    ConnectionConfig::sqlite(
                        SqliteConnectOptions::new()
                            .filename(configured_path)
                            .read_only(true),
                    ),
                );
                config
                    .database
                    .add_connection("native", ConnectionConfig::new("sqlite::memory:"));
                config.database.default = "native".into();
            })
            .create();
        let reader = app
            .scope(async || Reader::open(&db_path, &socket).await)
            .await
            .unwrap();
        let catalog = r#"["vault","documents","conn","ai-router","tasks"]"#.to_owned();
        let query = || ListQuery {
            catalog: catalog.clone(),
            device: Some(reader.store.device.to_string()),
            inode: Some(reader.store.inode.to_string()),
        };

        // A wrong identity must settle even while the retained connection cannot be acquired.
        {
            let _locked = reader.connection.lock().await;
            let mut wrong = query();
            wrong.inode = Some((reader.store.inode ^ 1).to_string());
            let error = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                reader.read(wrong, "test"),
            )
            .await
            .unwrap();
            assert!(matches!(error, Answer::StoreIdentityMismatch));
        }

        let Answer::Switches { switches } = reader.read(query(), "test").await else {
            panic!("expected the ordered switch map");
        };
        assert_eq!(
            switches,
            [
                ("vault", false),
                ("documents", true),
                ("conn", false),
                ("ai-router", false),
                ("tasks", false)
            ]
            .map(|(slug, enabled)| (slug.to_owned(), enabled))
        );
        sqlx::query("UPDATE settings SET is_secret = 1 WHERE key = 'extension.documents.enabled'")
            .execute(&mut writer)
            .await
            .unwrap();
        assert!(matches!(
            reader.read(query(), "test").await,
            Answer::Protected
        ));
        sqlx::query("UPDATE settings SET is_secret = 0, value = X'31' WHERE key = 'extension.documents.enabled'")
            .execute(&mut writer)
            .await
            .unwrap();
        assert!(matches!(
            reader.read(query(), "test").await,
            Answer::ReadFailed
        ));
    }
}
