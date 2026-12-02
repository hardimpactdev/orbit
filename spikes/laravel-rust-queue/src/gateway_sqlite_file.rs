use std::{
    ffi::{CStr, c_int},
    fs, io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::Path,
};

use laravel::db::sqlx::sqlite::SqliteConnection;
use serde::Deserialize;

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoreIdentity {
    pub(crate) device: u64,
    pub(crate) inode: u64,
}

impl StoreIdentity {
    pub(crate) fn from_metadata(metadata: &fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
}

pub(crate) async fn matches_open_main(
    connection: &mut SqliteConnection,
    path: &Path,
    read_only: bool,
) -> laravel::Result<bool> {
    let mut sqlite = connection.lock_handle().await?;
    let db = sqlite.as_raw_handle().as_ptr();
    let mut moved: c_int = 0;
    // The SQLx handle guard excludes its worker. SQLite owns the returned path until the
    // connection closes. HAS_MOVED checks the Unix VFS's opened file against that path.
    let matched = unsafe {
        let filename = libsqlite3_sys::sqlite3_db_filename(db, c"main".as_ptr());
        !filename.is_null()
            && CStr::from_ptr(filename).to_bytes() == path.as_os_str().as_bytes()
            && libsqlite3_sys::sqlite3_db_readonly(db, c"main".as_ptr()) == c_int::from(read_only)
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

pub(crate) fn has_open_descriptor(path: &Path, store: StoreIdentity) -> io::Result<bool> {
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
