//! One retained writer on the matched Gateway main file.

use std::{
    ffi::{CStr, c_int, c_uint, c_void},
    fs,
    future::Future,
    io,
    os::unix::fs::PermissionsExt,
    path::Path,
    pin::Pin,
    sync::atomic::{AtomicU64, Ordering},
};

use laravel::db::sqlx::{self, Sqlite, pool::PoolConnection, sqlite::SqliteConnection};
use tokio::sync::Mutex;

use crate::gateway_sqlite_file::{StoreIdentity, has_open_descriptor, matches_open_main};

pub(crate) struct Writer {
    store: StoreIdentity,
    connection: Mutex<Option<PoolConnection<Sqlite>>>,
    trace: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum WriteError {
    StoreIdentityMismatch,
    WriteFailed,
}

pub(crate) type WriteFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, sqlx::Error>> + Send + 'a>>;

impl Writer {
    pub(crate) async fn open(path: &Path, socket: &Path) -> laravel::Result<Self> {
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
        connection.close_on_drop();
        if !matches_open_main(&mut connection, path, false).await?
            || !has_open_descriptor(path, store)?
            || StoreIdentity::from_metadata(&fs::metadata(path)?) != store
            || !idle(&mut connection).await?
        {
            return Err(unqualified().into());
        }

        let trace = std::env::var_os("SPIKE_TRACE_EXTENSION_WRITE").is_some();
        if trace {
            install_trace(&mut connection).await?;
            eprintln!("gateway-writer-ready {} {}", store.device, store.inode);
        }
        Ok(Self {
            store,
            connection: Mutex::new(Some(connection)),
            trace,
        })
    }

    /// The caller owns its SQL and settles any transaction before returning. A cancelled
    /// request or unqualified resulting handle retires the writer until its process restarts.
    pub(crate) async fn run<T: Send>(
        &self,
        identity: StoreIdentity,
        request_id: &str,
        operation: impl for<'a> FnOnce(&'a mut SqliteConnection) -> WriteFuture<'a, T> + Send,
    ) -> Result<T, WriteError> {
        if identity != self.store {
            return Err(WriteError::StoreIdentityMismatch);
        }

        let mut retained = self.connection.lock().await;
        let mut connection = retained.take().ok_or(WriteError::WriteFailed)?;
        if !idle(&mut connection).await.unwrap_or(false) {
            return Err(WriteError::WriteFailed);
        }

        let before = self.trace.then(snapshot);
        let result = operation(&mut connection).await;
        if let Some(before) = before {
            let after = snapshot();
            let [select, insert, update, delete, begin, commit, rollback] =
                std::array::from_fn(|i| after[i] - before[i]);
            eprintln!(
                "gateway-writer-sql {request_id} {select} {insert} {update} {delete} {begin} {commit} {rollback}"
            );
        }

        if !idle(&mut connection).await.unwrap_or(false) {
            return Err(WriteError::WriteFailed);
        }
        *retained = Some(connection);
        result.map_err(|_| WriteError::WriteFailed)
    }
}

fn unqualified() -> io::Error {
    io::Error::other("Gateway writer requires the release-qualified writable SQLite file")
}

async fn idle(connection: &mut SqliteConnection) -> Result<bool, sqlx::Error> {
    let mut sqlite = connection.lock_handle().await?;
    let db = sqlite.as_raw_handle().as_ptr();
    // The guard excludes SQLx's worker while inspecting the connection and statement list.
    unsafe {
        if libsqlite3_sys::sqlite3_get_autocommit(db) == 0 {
            return Ok(false);
        }
        let mut statement = libsqlite3_sys::sqlite3_next_stmt(db, std::ptr::null_mut());
        while !statement.is_null() {
            if libsqlite3_sys::sqlite3_stmt_busy(statement) != 0 {
                return Ok(false);
            }
            statement = libsqlite3_sys::sqlite3_next_stmt(db, statement);
        }
    }
    Ok(true)
}

const TRACED: [&[u8]; 7] = [
    b"SELECT",
    b"INSERT",
    b"UPDATE",
    b"DELETE",
    b"BEGIN",
    b"COMMIT",
    b"ROLLBACK",
];
static COUNTS: [AtomicU64; TRACED.len()] = [const { AtomicU64::new(0) }; TRACED.len()];

fn snapshot() -> [u64; TRACED.len()] {
    std::array::from_fn(|i| COUNTS[i].load(Ordering::Relaxed))
}

async fn install_trace(connection: &mut SqliteConnection) -> laravel::Result<()> {
    let mut sqlite = connection.lock_handle().await?;
    // SQLite owns the SQL text. The callback records only statement kinds in process-lifetime counters.
    let result = unsafe {
        libsqlite3_sys::sqlite3_trace_v2(
            sqlite.as_raw_handle().as_ptr(),
            libsqlite3_sys::SQLITE_TRACE_STMT as u32,
            Some(count_statement),
            std::ptr::null_mut(),
        )
    };
    if result != libsqlite3_sys::SQLITE_OK {
        return Err(io::Error::other("could not trace Gateway writer SQLite statements").into());
    }
    Ok(())
}

unsafe extern "C" fn count_statement(
    _kind: c_uint,
    _context: *mut c_void,
    _statement: *mut c_void,
    sql: *mut c_void,
) -> c_int {
    if !sql.is_null() {
        let text = unsafe { CStr::from_ptr(sql.cast()) }.to_bytes();
        let kind = text.split(|byte| byte.is_ascii_whitespace()).next();
        if let Some(index) = TRACED.iter().position(|prefix| kind == Some(*prefix)) {
            COUNTS[index].fetch_add(1, Ordering::Relaxed);
        }
    }
    0
}
