//! The agent's order journal (Orbit's ADR 0271): records when an order starts and then stores its result.
//! A resent order with a result is answered from here. A started order without a result must recover if resent.
//! An order whose id names another kind is refused. One file per order, written to a
//! temporary name, synced and renamed, so a crash leaves the old state or the new one. Results may
//! hold secrets, so the folder is root only.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use orbit_proto::{ActionResult, is_order_id};
use serde::{Deserialize, Serialize};

/// How long a result stays: longer than the orders stream keeps an order.
pub const KEEP: Duration = Duration::from_secs(7 * 24 * 3600);

/// One order the agent started or fenced, with its result once it settles.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub kind: String,
    pub result: Option<ActionResult>,
}

#[derive(Debug, Clone)]
pub struct Journal {
    dir: PathBuf,
}

impl Journal {
    /// Opens (and creates, mode 0700) the journal folder.
    pub fn open(dir: &Path) -> std::io::Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        Ok(Self {
            dir: dir.to_owned(),
        })
    }

    fn path(&self, order: &str) -> Option<PathBuf> {
        is_order_id(order).then(|| self.dir.join(format!("{order}.json")))
    }

    /// The stored kind and optional result of `order`.
    pub fn get(&self, order: &str) -> Option<Entry> {
        let text = fs::read(self.path(order)?).ok()?;
        serde_json::from_slice(&text).ok()
    }

    /// Stores the kind and result of `order` durably before the receipt goes out.
    pub fn put(&self, order: &str, kind: &str, result: &ActionResult) -> std::io::Result<()> {
        self.write(order, kind, Some(result.clone()))
    }

    /// Records that an order may have made changes before a restart.
    pub fn start(&self, order: &str, kind: &str) -> std::io::Result<()> {
        self.write(order, kind, None)
    }

    fn write(&self, order: &str, kind: &str, result: Option<ActionResult>) -> std::io::Result<()> {
        let path = self
            .path(order)
            .ok_or_else(|| std::io::Error::other("invalid order id"))?;
        let tmp = path.with_extension("tmp");
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        let entry = Entry {
            kind: kind.to_owned(),
            result,
        };
        file.write_all(&serde_json::to_vec(&entry).map_err(std::io::Error::other)?)?;
        file.sync_all()?;
        fs::rename(&tmp, &path)?;
        fs::File::open(&self.dir)?.sync_all()
    }

    /// Deletes results older than [`KEEP`]. Answers how many went.
    pub fn prune(&self) -> std::io::Result<usize> {
        let now = SystemTime::now();
        let mut removed = 0;
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let old = entry
                .metadata()?
                .modified()
                .ok()
                .and_then(|m| now.duration_since(m).ok())
                .is_some_and(|age| age > KEEP);
            if old {
                fs::remove_file(entry.path())?;
                removed += 1;
            }
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stores_and_reads_results_by_order_and_refuses_bad_ids() {
        let dir = std::env::temp_dir().join(format!("orbit-journal-{}", std::process::id()));
        let journal = Journal::open(&dir).unwrap();
        assert!(journal.get("op.1").is_none());
        let result = ActionResult::success(uuid::Uuid::nil(), json!({"n": 1}));
        journal.put("op.1", "ping", &result).unwrap();
        assert_eq!(
            journal.get("op.1"),
            Some(Entry {
                kind: "ping".into(),
                result: Some(result)
            })
        );
        assert!(
            journal
                .put(
                    "../x",
                    "ping",
                    &ActionResult::failure(uuid::Uuid::nil(), "x")
                )
                .is_err()
        );
        assert!(journal.get("../x").is_none());
        let mode = fs::metadata(&dir).unwrap().permissions();
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
            0o700
        );
        assert_eq!(journal.prune().unwrap(), 0);
        fs::remove_dir_all(&dir).unwrap();
    }
}
