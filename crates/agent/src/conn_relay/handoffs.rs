//! The receipt handoff IDs of the prompts this node's relay sent, per task thread, kept in the agent's own state
//! folder so a relay restart still reads the current dispatch's receipt first.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

/// Task threads remembered, at most: the least recently prompted one goes first.
const THREADS: usize = 1024;
/// Handoff IDs remembered per thread, newest first. Each receipt is at most 128 KiB, so these always fit one settle.
pub(super) const PER_THREAD: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Thread {
    instance: u64,
    thread: String,
    /// Newest first.
    handoffs: Vec<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct File {
    /// Least recently prompted first.
    threads: Vec<Thread>,
}

/// The handoff IDs per `(instance, thread)`. Without a path they live only in memory.
pub struct Handoffs {
    path: Option<PathBuf>,
    state: Mutex<State>,
    /// The generation last written to disk. Held while writing, so an older snapshot never replaces a newer one; the
    /// state stays free for readers meanwhile.
    saved: Mutex<u64>,
}

#[derive(Default)]
struct State {
    /// Least recently prompted first.
    threads: Vec<Thread>,
    /// Advances on every change to `threads`.
    generation: u64,
}

impl Handoffs {
    pub(super) fn memory() -> Self {
        Self {
            path: None,
            state: Mutex::default(),
            saved: Mutex::default(),
        }
    }

    /// Reads the IDs kept at `path`. A missing or unreadable file starts empty: the receipts are then read by name.
    pub fn open(path: PathBuf) -> Self {
        let threads = match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<File>(&bytes) {
                Ok(file) => file.threads,
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "Conn handoff IDs unreadable; starting empty");
                    Vec::new()
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "Conn handoff IDs unreadable; starting empty");
                Vec::new()
            }
        };
        Self {
            path: Some(path),
            state: Mutex::new(State {
                threads,
                generation: 0,
            }),
            saved: Mutex::default(),
        }
    }

    /// `handoff` is the newest handoff ID prompted on `thread` of `instance`. Kept on disk before it returns, when it
    /// can be; a failed write is logged, the ID stays in memory, and the next record writes again.
    pub(super) fn record(&self, instance: u64, thread: &str, handoff: &str) {
        let (generation, threads) = {
            let mut state = self.lock_state();
            let threads = &mut state.threads;
            let index = threads
                .iter()
                .position(|t| t.instance == instance && t.thread == thread);
            // The same newest ID on the most recently prompted thread: nothing to change.
            let unchanged = index.is_some_and(|index| {
                index + 1 == threads.len()
                    && threads[index]
                        .handoffs
                        .first()
                        .is_some_and(|newest| newest == handoff)
            });
            if !unchanged {
                let mut entry = match index {
                    Some(index) => threads.remove(index),
                    None => Thread {
                        instance,
                        thread: thread.to_owned(),
                        handoffs: Vec::new(),
                    },
                };
                entry.handoffs.retain(|known| known != handoff);
                entry.handoffs.insert(0, handoff.to_owned());
                entry.handoffs.truncate(PER_THREAD);
                threads.push(entry);
                if threads.len() > THREADS {
                    let excess = threads.len() - THREADS;
                    threads.drain(..excess);
                }
                state.generation += 1;
            }
            (state.generation, state.threads.clone())
        };
        let Some(path) = &self.path else {
            return;
        };
        let mut saved = self
            .saved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Already on disk, by this record or a later one; or a failed write left it to this one.
        if *saved >= generation {
            return;
        }
        match save(path, &threads) {
            Ok(()) => *saved = generation,
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "Conn handoff IDs not saved");
            }
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The handoff IDs prompted on `thread` of `instance`, newest first.
    pub(super) fn of(&self, instance: u64, thread: &str) -> Vec<String> {
        self.lock_state()
            .threads
            .iter()
            .find(|t| t.instance == instance && t.thread == thread)
            .map(|t| t.handoffs.clone())
            .unwrap_or_default()
    }
}

/// Replaces the file at once: a new file in the same folder, flushed, renamed over it.
fn save(path: &Path, threads: &[Thread]) -> std::io::Result<()> {
    let folder = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(folder)?;
    let mut staged = tempfile::Builder::new()
        .prefix(".conn-handoffs-")
        .tempfile_in(folder)?;
    serde_json::to_writer(
        &mut staged,
        &File {
            threads: threads.to_vec(),
        },
    )?;
    staged.flush()?;
    staged.as_file().sync_all()?;
    staged.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoffs_survive_a_restart_newest_first_and_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conn-handoffs.json");
        let handoffs = Handoffs::open(path.clone());
        for n in 0..=PER_THREAD {
            handoffs.record(7, "t1", &format!("h-{n}"));
        }
        handoffs.record(7, "t1", "h-2");
        handoffs.record(8, "t1", "other-instance");
        drop(handoffs);

        let reopened = Handoffs::open(path.clone());
        assert_eq!(reopened.of(7, "t1"), ["h-2", "h-4", "h-3", "h-1"]);
        assert_eq!(reopened.of(8, "t1"), ["other-instance"]);
        assert!(reopened.of(7, "t2").is_empty());
        // Only the file itself is left in the folder: no staged copies.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        for n in 0..THREADS {
            reopened.record(9, &format!("thread-{n}"), "h");
        }
        assert!(reopened.of(7, "t1").is_empty(), "the oldest thread goes");
        assert_eq!(reopened.of(9, "thread-0"), ["h"]);
    }

    #[test]
    fn a_corrupt_file_starts_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conn-handoffs.json");
        std::fs::write(&path, b"{corrupt").unwrap();
        let handoffs = Handoffs::open(path.clone());
        assert!(handoffs.of(7, "t1").is_empty());
        handoffs.record(7, "t1", "h-1");
        assert_eq!(Handoffs::open(path).of(7, "t1"), ["h-1"]);
    }

    /// A write that failed is retried by the next record, also one of the same newest ID.
    #[test]
    fn a_failed_write_is_retried_by_the_next_record() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("state");
        std::fs::write(&blocker, b"not a folder").unwrap();
        let path = blocker.join("conn-handoffs.json");
        let handoffs = Handoffs::open(path.clone());
        handoffs.record(7, "t1", "h-1");
        assert_eq!(handoffs.of(7, "t1"), ["h-1"], "kept in memory");
        assert!(!path.exists());

        std::fs::remove_file(&blocker).unwrap();
        handoffs.record(7, "t1", "h-1");
        assert_eq!(Handoffs::open(path).of(7, "t1"), ["h-1"]);
    }
}
