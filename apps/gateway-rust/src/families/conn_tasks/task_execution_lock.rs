//! Process-owned Task execution lock shared with the PHP Gateway.

use std::{
    fs::{File, OpenOptions},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::PathBuf,
    time::{Duration, Instant},
};

pub(super) async fn acquire(group: i64, wait: bool) -> laravel::Result<Option<File>> {
    let home =
        std::env::var_os("ORBIT_HOME").ok_or_else(|| crate::engine::fail("tasks.home_missing"))?;
    let directory = PathBuf::from(home).join("locks/task-execution");
    std::fs::create_dir_all(&directory)?;
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(directory.join(format!("task-{group}.lock")))?;
    let start = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(std::fs::TryLockError::WouldBlock)
                if wait && start.elapsed() < Duration::from_secs(5) =>
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(error) => return Err(std::io::Error::from(error).into()),
        }
    }
}
