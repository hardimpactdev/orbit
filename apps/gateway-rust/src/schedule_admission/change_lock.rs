use std::{
    fs::{File, OpenOptions, TryLockError},
    io,
    os::unix::{fs::DirBuilderExt, fs::OpenOptionsExt},
    path::PathBuf,
    time::Duration,
};

use uuid::Uuid;

/// Hold the same Schedule lock as PHP until the Swamp acknowledgement and record commit.
pub(crate) async fn acquire(id: Uuid) -> io::Result<File> {
    let home = std::env::var_os("ORBIT_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other("ORBIT_HOME is required for Schedule admission"))?;
    let directory = home.join("locks/schedule-changes");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)?;
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(directory.join(format!("{id}.lock")))?;
    tokio::time::timeout(Duration::from_secs(35), async {
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(TryLockError::WouldBlock) => {
                    tokio::time::sleep(Duration::from_millis(10)).await
                }
                Err(TryLockError::Error(error)) => return Err(error),
            }
        }
    })
    .await
    .map_err(io::Error::other)?
}
