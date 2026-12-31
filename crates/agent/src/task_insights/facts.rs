//! The node's copy of the task facts.
//!
//! The copy is a file of the pages that the Hub sent, one on each line, and what they make when they are applied in order. A
//! page is appended before it counts. Nothing is synced: a crash can only take the newest pages or leave a torn line, and
//! then the copy ends at the page before and the Hub sends the rest again after its [`Cursor`]. So a copy is never ahead of
//! what it holds. The file is written anew once most of it is superseded.

use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::{self, Write as _},
    os::unix::fs::OpenOptionsExt as _,
    path::PathBuf,
    sync::{Mutex, PoisonError},
};

use chrono::{DateTime, Utc};
use orbit_atomic_file::publish_file;
use orbit_proto::task_insights::{
    Change, Changes, Cursor, FORMAT, Facts, FactsCall, Query, Reply, Rolling, RollingQuery,
    RollingReply, Start, horizon,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::report;

const MODE: u32 = 0o600;
/// The file is not worth writing anew below this size.
const SMALL: u64 = 4 * 1024 * 1024;

/// One line of the file.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Line {
    Page(Changes),
    /// Changes up to this revision exist, and the ones before them never came.
    Gap(u64),
}

/// What the lines make.
#[derive(Default)]
struct Copy {
    cursor: Cursor,
    /// The newest revision that the node heard of. It is after the cursor exactly while there is a gap.
    heard: u64,
    /// When the Hub read the newest page.
    at: DateTime<Utc>,
    tasks: BTreeMap<i64, Facts>,
    /// The length of the file, and the length from which on it is written anew.
    length: u64,
    compact: u64,
}

impl Copy {
    /// Whether it has every change of `epoch` up to `revision`.
    fn includes(&self, epoch: Uuid, revision: u64) -> bool {
        let cursor = self.cursor;
        cursor.epoch == Some(epoch) && !cursor.gap && cursor.revision >= revision
    }

    fn apply(&mut self, line: Line) {
        match line {
            Line::Gap(heard) => self.heard = self.heard.max(heard),
            Line::Page(page) => {
                if let Some(start) = page.start {
                    self.tasks.clear();
                    self.heard = 0;
                    self.cursor = Cursor {
                        epoch: Some(page.epoch),
                        copy: Some(page.copy),
                        seed: start.seed,
                        ..Cursor::default()
                    };
                }
                for change in page.tasks {
                    // A page can begin before the cursor, with changes that the copy has already.
                    if change.revision <= self.cursor.revision {
                        continue;
                    }
                    match change.facts {
                        Some(facts) => self.tasks.insert(change.task, facts),
                        None => self.tasks.remove(&change.task),
                    };
                }
                let since = horizon(page.at);
                self.tasks.retain(|_, facts| facts.matter(since));
                self.at = page.at;
                self.cursor.revision = page.upto;
                self.heard = self.heard.max(page.upto);
            }
        }
        self.cursor.gap = self.heard > self.cursor.revision;
    }

    /// The lines that make this copy.
    fn lines(&self) -> io::Result<Vec<u8>> {
        let (Some(epoch), Some(copy)) = (self.cursor.epoch, self.cursor.copy) else {
            return Ok(Vec::new());
        };
        let change = |(task, facts): (&i64, &Facts)| Change {
            task: *task,
            revision: self.cursor.revision,
            facts: Some(facts.clone()),
        };
        let mut lines = encoded(&Line::Page(Changes {
            format: FORMAT,
            epoch,
            copy,
            start: Some(Start {
                replaces: None,
                seed: self.cursor.seed,
            }),
            after: 0,
            upto: self.cursor.revision,
            at: self.at,
            tasks: self.tasks.iter().map(change).collect(),
        }))?;
        if self.cursor.gap {
            lines.extend(encoded(&Line::Gap(self.heard))?);
        }
        Ok(lines)
    }
}

fn encoded(line: &Line) -> io::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(line)?;
    bytes.push(b'\n');
    Ok(bytes)
}

const fn size(bytes: &[u8]) -> u64 {
    bytes.len() as u64
}

/// The copy in one file.
pub struct Store {
    path: PathBuf,
    /// Read from the file at the first call, and again after a failure to write.
    copy: Mutex<Option<Copy>>,
}

impl Store {
    /// The copy in the file at `path`, which need not exist.
    #[must_use]
    pub const fn at(path: PathBuf) -> Self {
        Self {
            path,
            copy: Mutex::new(None),
        }
    }

    /// Does what the Hub says, and answers how far the copy is after that.
    ///
    /// # Errors
    /// `validation.failed` for a page that this agent cannot read as the Hub meant it, and `metrics.task_facts_failed` when the
    /// file cannot be read or written. The copy stays as it was.
    pub fn sync(&self, call: FactsCall) -> Result<Cursor, String> {
        self.with(|copy| {
            match call {
                FactsCall::Ask => {}
                FactsCall::Forget => {
                    match std::fs::remove_file(&self.path) {
                        Err(error) if error.kind() != io::ErrorKind::NotFound => {
                            return Err(failed(&error));
                        }
                        _ => {}
                    }
                    *copy = Copy::default();
                }
                FactsCall::Apply(page) => {
                    check(&page)?;
                    self.take(copy, page).map_err(|error| failed(&error))?;
                }
            }
            Ok(copy.cursor)
        })
    }

    /// The report that `query` asks for, or how far the copy is when it does not include all that the report has to.
    ///
    /// # Errors
    /// `metrics.task_facts_failed` when the file cannot be read.
    pub fn answer(&self, query: &Query) -> Result<Reply, String> {
        self.with(|copy| {
            Ok(if copy.includes(query.epoch, query.revision) {
                Reply::Report(Box::new(report::report(&copy.tasks, query)))
            } else {
                Reply::Behind(copy.cursor)
            })
        })
    }

    /// The rolling summary that `query` asks for, or how far the copy is when it does not include all that it has to.
    ///
    /// # Errors
    /// `metrics.task_facts_failed` when the file cannot be read.
    pub fn rolling(&self, query: &RollingQuery) -> Result<RollingReply, String> {
        self.with(|copy| {
            Ok(if copy.includes(query.epoch, query.revision) {
                RollingReply::Summary(Rolling {
                    until: query.until,
                    projects: report::rolling(&copy.tasks, query),
                })
            } else {
                RollingReply::Behind(copy.cursor)
            })
        })
    }

    fn with<T>(&self, run: impl FnOnce(&mut Copy) -> Result<T, String>) -> Result<T, String> {
        // A panic leaves nothing half done that the next read of the file would not settle.
        let mut held = self.copy.lock().unwrap_or_else(|poisoned| {
            self.copy.clear_poison();
            let mut held = PoisonError::into_inner(poisoned);
            *held = None;
            held
        });
        let mut copy = match held.take() {
            Some(copy) => copy,
            None => self.read().map_err(|error| failed(&error))?,
        };
        let done = run(&mut copy);
        // After a failure the file can end in a part of a line, which reading it again cuts off.
        if done.is_ok() {
            *held = Some(copy);
        }
        done
    }

    fn take(&self, copy: &mut Copy, page: Changes) -> io::Result<()> {
        let line = if let Some(start) = page.start {
            // The first page of this copy again, or of one that this one took the place of.
            if start.replaces != copy.cursor.copy {
                return Ok(());
            }
            Line::Page(page)
        } else if copy.cursor.copy != Some(page.copy) || page.upto <= copy.cursor.revision {
            // Another copy's, or one that this copy has: the cursor tells the Hub.
            return Ok(());
        } else if page.after > copy.cursor.revision {
            if copy.heard >= page.upto {
                return Ok(());
            }
            Line::Gap(page.upto)
        } else {
            Line::Page(page)
        };
        let bytes = encoded(&line)?;
        if matches!(&line, Line::Page(page) if page.start.is_some()) {
            publish_file(&self.path, &bytes, MODE)?;
            copy.apply(line);
            copy.length = size(&bytes);
            copy.compact = SMALL.max(copy.length * 4);
            return Ok(());
        }
        let mut file = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(MODE)
            .open(&self.path)?;
        file.write_all(&bytes)?;
        copy.apply(line);
        copy.length += size(&bytes);
        if copy.length > copy.compact {
            self.compact(copy)?;
        }
        Ok(())
    }

    fn compact(&self, copy: &mut Copy) -> io::Result<()> {
        let lines = copy.lines()?;
        publish_file(&self.path, &lines, MODE)?;
        copy.length = size(&lines);
        copy.compact = SMALL.max(copy.length * 4);
        Ok(())
    }

    /// What the file holds up to its first line that cannot be read. The rest is cut off. A copy in another form is none.
    fn read(&self) -> io::Result<Copy> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Copy::default()),
            Err(error) => return Err(error),
        };
        let mut copy = Copy::default();
        for line in bytes.split_inclusive(|byte| *byte == b'\n') {
            let read = line.strip_suffix(b"\n").map(serde_json::from_slice);
            let Some(Ok(read)) = read else { break };
            if matches!(&read, Line::Page(page) if page.format != FORMAT) {
                break;
            }
            copy.apply(read);
            copy.length += size(line);
        }
        if copy.length < size(&bytes) {
            tracing::warn!("the end of the task facts cannot be read; the Hub sends it again");
            File::options()
                .write(true)
                .open(&self.path)?
                .set_len(copy.length)?;
        }
        copy.compact = SMALL.max(copy.length);
        Ok(copy)
    }
}

/// Refuses a page that is not one: another form, or changes outside of what it says it holds.
fn check(page: &Changes) -> Result<(), String> {
    let inside = |change: &Change| page.after < change.revision && change.revision <= page.upto;
    let own = |change: &Change| {
        let facts = change.facts.as_ref();
        facts.is_none_or(|facts| facts.id == change.task)
    };
    if page.format != FORMAT {
        return Err("validation.failed: the task facts have another form than this agent's".into());
    }
    if page.after > page.upto
        || page
            .start
            .is_some_and(|start| page.after != 0 || page.upto > start.seed)
        || !page
            .tasks
            .iter()
            .all(|change| inside(change) && own(change))
    {
        return Err("validation.failed: the page of task facts contradicts itself".into());
    }
    Ok(())
}

fn failed(error: &io::Error) -> String {
    format!("metrics.task_facts_failed: the task facts on this node cannot be used: {error}")
}

#[cfg(test)]
mod tests;
