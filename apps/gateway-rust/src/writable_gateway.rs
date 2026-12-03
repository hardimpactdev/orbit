use crate::unix_descriptor;
use laravel::db::sqlx::{self, SqliteConnection};
use serde::Deserialize;
use std::{
    ffi::CStr,
    fs::{self, File, Metadata},
    io,
    os::{
        fd::AsRawFd,
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::Path,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Identity {
    pub(crate) device: u64,
    pub(crate) inode: u64,
}

impl From<&Metadata> for Identity {
    fn from(file: &Metadata) -> Self {
        Self {
            device: file.dev(),
            inode: file.ino(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StorePin {
    pub(crate) device: String,
    pub(crate) inode: String,
}

impl StorePin {
    pub(crate) fn identity(&self) -> Option<Identity> {
        fn decimal(value: &str) -> Option<u64> {
            value
                .bytes()
                .all(|byte| byte.is_ascii_digit())
                .then(|| value.parse().ok())
                .flatten()
        }
        let inode = decimal(&self.inode)?;
        (inode != 0).then_some(Identity {
            device: decimal(&self.device)?,
            inode,
        })
    }
}

pub(crate) async fn matches_open_writer(
    connection: &mut SqliteConnection,
    main: &Path,
    identity: Identity,
) -> sqlx::Result<bool> {
    let mut handle = connection.lock_handle().await?;
    let db = handle.as_raw_handle().as_ptr();
    let mut moved = 1;
    // The VFS checks whether this SQLite handle's opened main file still has the configured identity.
    let filename = unsafe {
        let filename = libsqlite3_sys::sqlite3_db_filename(db, c"main".as_ptr());
        if filename.is_null()
            || libsqlite3_sys::sqlite3_db_readonly(db, c"main".as_ptr()) != 0
            || libsqlite3_sys::sqlite3_file_control(
                db,
                c"main".as_ptr(),
                libsqlite3_sys::SQLITE_FCNTL_HAS_MOVED,
                (&raw mut moved).cast(),
            ) != libsqlite3_sys::SQLITE_OK
            || moved != 0
        {
            return Ok(false);
        }
        CStr::from_ptr(filename)
    };
    let same_file = filename.to_bytes() == main.as_os_str().as_bytes()
        && canonical_file(main).is_ok_and(|file| Identity::from(&file) == identity);
    if !same_file {
        return Ok(false);
    }
    Ok(fs::read_dir("/proc/self/fd").is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            let path = entry.path();
            fs::read_link(&path).is_ok_and(|opened| opened == main)
                && fs::metadata(path).is_ok_and(|opened| Identity::from(&opened) == identity)
        })
    }))
}

pub(crate) fn canonical_file(path: &Path) -> io::Result<Metadata> {
    let file = fs::symlink_metadata(path)?;
    if path.is_absolute() && file.is_file() && fs::canonicalize(path)? == path {
        Ok(file)
    } else {
        Err(unqualified())
    }
}

pub(crate) fn unqualified() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "incompatible descriptor or Gateway store",
    )
}

pub(crate) fn verify_lock(file: &File, lock_root: &Path, name: &str) -> io::Result<()> {
    let directory = fs::symlink_metadata(lock_root)?;
    let owner = unix_descriptor::owner();
    if !lock_root.is_absolute()
        || !directory.is_dir()
        || directory.uid() != owner
        || directory.mode() & 0o777 != 0o700
        || fs::canonicalize(lock_root)? != lock_root
    {
        return Err(unqualified());
    }
    let written = file.metadata()?;
    let canonical = canonical_file(&lock_root.join(name))?;
    if !written.is_file()
        || written.uid() != owner
        || written.mode() & 0o777 != 0o600
        || written.nlink() != 1
        || Identity::from(&written) != Identity::from(&canonical)
    {
        return Err(unqualified());
    }
    // fdinfo lists flocks attached to this open file description, including after descriptor transfer.
    // Probing flock with LOCK_EX would also accept a caller's unlocked descriptor by acquiring a new lock.
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))?;
    let locked = info
        .lines()
        .filter_map(|line| line.strip_prefix("lock:"))
        .any(|line| {
            let parts: Vec<_> = line.split_whitespace().collect();
            matches!(
                parts.as_slice(),
                [_, "FLOCK", "ADVISORY", "WRITE", _, _, "0", "EOF"]
            )
        });
    if locked { Ok(()) } else { Err(unqualified()) }
}
