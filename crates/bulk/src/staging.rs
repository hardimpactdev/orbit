//! Artifacts on disk. A [`Shelf`] holds one folder per artifact: `data`, and `manifest.json` once the artifact is whole.
//! A manifest makes it immutable: its bytes are synced, read-only and described by size and SHA-256.
//!
//! While an artifact arrives, `checkpoints` lists the BLAKE3 digest of each block of `data` that was synced. A download
//! that stopped, with its connection or its whole process, resumes after the last block that still matches.
//!
//! An artifact expires [`MAX_AGE`] after it became whole, or after its last byte arrived. From then on it is as good as
//! absent; [`Shelf::sweep`] frees its disk. A file that is open then is read to its end.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::session::{BLOCK, Block, Sink};
use crate::{Error, code, valid_artifact};

const DATA: &str = "data";
const MANIFEST: &str = "manifest.json";
const CHECKPOINTS: &str = "checkpoints";

/// How long an artifact nobody released stays. No ticket lives longer.
pub const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// What a whole artifact is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stored {
    pub sha256: String,
    pub bytes: u64,
}

impl Stored {
    /// Reads `file` to its end and answers what it holds.
    ///
    /// # Errors
    /// [`code::TOO_LARGE`] for an empty file or one past `limit` bytes, or [`Error::Local`].
    pub fn of(file: &mut File, limit: u64) -> Result<Self, Error> {
        let (mut sha256, mut bytes) = (Sha256::new(), 0);
        let mut buffer = vec![0; 1 << 20];
        loop {
            let n = file
                .read(&mut buffer)
                .map_err(|e| Error::Local(format!("read the artifact: {e}")))?;
            if n == 0 {
                break;
            }
            bytes += n as u64;
            if bytes > limit {
                break;
            }
            sha256.update(&buffer[..n]);
        }
        if bytes == 0 || bytes > limit {
            return Err(Error::refused(
                code::TOO_LARGE,
                format_args!("an artifact holds 1 to {limit} bytes"),
            ));
        }
        Ok(Self {
            sha256: hex(&sha256.finalize()),
            bytes,
        })
    }
}

fn local(what: &str, path: &Path, error: impl std::fmt::Display) -> Error {
    Error::Local(format!("{what} {}: {error}", path.display()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn missing_ok(result: std::io::Result<()>) -> std::io::Result<()> {
    match result {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Creates `dir` and its missing parents, private to this user, and syncs each new name: a file synced inside survives a
/// power cut only when its folder does.
fn make_private(dir: &Path) -> std::io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    let parent = match dir.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    make_private(parent)?;
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    File::open(parent)?.sync_all()
}

/// Removes an artifact's own files from `dir` and leaves its user's.
fn clear(dir: &Path) -> Result<(), Error> {
    for file in [MANIFEST, DATA, CHECKPOINTS] {
        let path = dir.join(file);
        missing_ok(fs::remove_file(&path)).map_err(|e| local("remove", &path, e))?;
    }
    Ok(())
}

fn read_manifest(dir: &Path) -> Result<Option<Stored>, Error> {
    let path = dir.join(MANIFEST);
    match fs::read(&path) {
        Ok(body) => serde_json::from_slice(&body)
            .map(Some)
            .map_err(|e| local("read", &path, e)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(local("read", &path, e)),
    }
}

/// Syncs a sealed artifact and the names that lead to it: its files in `dir`, and `dir` on its shelf. The run that sealed
/// it may have stopped between the manifest's rename and the sync of its folder.
fn settle(dir: &Path) -> Result<(), Error> {
    let shelf = dir.parent().unwrap_or(Path::new("."));
    for path in [&dir.join(DATA), dir, shelf] {
        File::open(path)
            .and_then(|file| file.sync_all())
            .map_err(|e| local("sync", path, e))?;
    }
    Ok(())
}

fn new_file(path: &Path) -> Result<File, Error> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| local("create", path, e))
}

/// The artifacts under one folder.
#[derive(Debug, Clone)]
pub struct Shelf {
    root: PathBuf,
}

impl Shelf {
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// The folder of artifact `name`.
    ///
    /// # Errors
    /// `name` cannot name a folder.
    pub fn dir(&self, name: &str) -> Result<PathBuf, Error> {
        if valid_artifact(name) {
            Ok(self.root.join(name))
        } else {
            Err(Error::refused(
                code::TICKET_INVALID,
                "the artifact's name is not valid",
            ))
        }
    }

    /// Makes the folder of artifact `name`, private to this user, and answers it.
    ///
    /// # Errors
    /// [`Error::Local`].
    pub fn make_dir(&self, name: &str) -> Result<PathBuf, Error> {
        let dir = self.dir(name)?;
        make_private(&dir).map_err(|e| local("create", &dir, e))?;
        Ok(dir)
    }

    /// Whether artifact `name` is older than [`MAX_AGE`].
    ///
    /// # Errors
    /// `name` cannot name a folder.
    pub fn expired(&self, name: &str) -> Result<bool, Error> {
        let dir = self.dir(name)?;
        let modified = |file: &str| fs::metadata(dir.join(file)).and_then(|m| m.modified()).ok();
        let touched = modified(MANIFEST).or_else(|| {
            [DATA, CHECKPOINTS, ""]
                .into_iter()
                .filter_map(modified)
                .max()
        });
        Ok(touched.is_some_and(|at| at.elapsed().is_ok_and(|age| age > MAX_AGE)))
    }

    /// The whole artifact `name`; none while it is absent or incomplete, or once it expired.
    ///
    /// # Errors
    /// [`Error::Local`].
    pub fn get(&self, name: &str) -> Result<Option<Stored>, Error> {
        if self.expired(name)? {
            return Ok(None);
        }
        read_manifest(&self.dir(name)?)
    }

    /// Makes sure the whole artifact `name` survives a power cut, before someone who hears of it drops their copy.
    ///
    /// # Errors
    /// [`Error::Local`].
    pub fn settle(&self, name: &str) -> Result<(), Error> {
        settle(&self.dir(name)?)
    }

    /// Opens the whole artifact `name` for reading.
    ///
    /// # Errors
    /// [`code::MISSING`] when it is absent or incomplete, or [`Error::Local`].
    pub fn open(&self, name: &str) -> Result<(File, Stored), Error> {
        let stored = self
            .get(name)?
            .ok_or_else(|| Error::refused(code::MISSING, "the artifact is not here"))?;
        let path = self.dir(name)?.join(DATA);
        let file = File::open(&path).map_err(|e| local("open", &path, e))?;
        Ok((file, stored))
    }

    /// Starts a new artifact that this process writes itself. What an earlier, unfinished run left under the name goes.
    ///
    /// # Errors
    /// [`Error::Local`].
    pub fn draft(&self, name: &str) -> Result<Draft, Error> {
        self.remove(name)?;
        Ok(Draft {
            dir: self.make_dir(name)?,
            shelf: self.clone(),
            name: name.to_owned(),
            committed: false,
        })
    }

    /// Continues, or starts, receiving `expected` as artifact `name`.
    ///
    /// # Errors
    /// [`Error::Local`].
    pub fn incoming(&self, name: &str, expected: Stored) -> Result<Incoming, Error> {
        Incoming::open(self.make_dir(name)?, expected)
    }

    /// Makes artifact `name` here the same files as `name` on shelf `from`, without copying its bytes. Both expire
    /// together.
    ///
    /// # Errors
    /// [`code::MISSING`] when `from` does not hold it, or [`Error::Local`].
    pub fn link(&self, from: &Self, name: &str) -> Result<Stored, Error> {
        let (_, stored) = from.open(name)?;
        if self.get(name)?.as_ref() == Some(&stored) {
            return Ok(stored);
        }
        self.remove(name)?;
        let dir = self.make_dir(name)?;
        let origin = from.dir(name)?;
        [DATA, MANIFEST]
            .iter()
            .try_for_each(|file| fs::hard_link(origin.join(file), dir.join(file)))
            .and_then(|()| File::open(&dir)?.sync_all())
            .map_err(|e| local("link", &dir, e))?;
        Ok(stored)
    }

    /// Removes artifact `name`, whole or not. One that is absent is removed already.
    ///
    /// # Errors
    /// [`Error::Local`].
    pub fn remove(&self, name: &str) -> Result<(), Error> {
        let dir = self.dir(name)?;
        // The manifest goes first, so a removal that stops halfway leaves no artifact that looks whole.
        missing_ok(fs::remove_file(dir.join(MANIFEST)))
            .and_then(|()| missing_ok(fs::remove_dir_all(&dir)))
            .map_err(|e| local("remove an artifact of", &self.root, e))
    }

    /// The names of the folders here, whole or not.
    ///
    /// # Errors
    /// [`Error::Local`].
    pub fn names(&self) -> Result<Vec<String>, Error> {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(local("read", &self.root, e)),
        };
        Ok(entries
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| valid_artifact(name))
            .collect())
    }

    /// Removes every expired folder.
    ///
    /// # Errors
    /// [`Error::Local`].
    pub fn sweep(&self) -> Result<(), Error> {
        for name in self.names()? {
            if self.expired(&name)? {
                // The folder does not say what kind it holds, and a signing order's name for it is in no log.
                tracing::info!("removing an expired bulk artifact");
                self.remove(&name)?;
            }
        }
        Ok(())
    }
}

fn write_manifest(dir: &Path, stored: &Stored) -> Result<(), Error> {
    let path = dir.join(MANIFEST);
    let body = serde_json::to_vec(stored).map_err(|e| local("write", &path, e))?;
    orbit_atomic_file::publish_file(&path, &body, 0o600).map_err(|e| local("write", &path, e))
}

/// Seals `data` in `dir`: synced, read-only, then named by its manifest.
fn seal(dir: &Path, data: &File, stored: &Stored) -> Result<(), Error> {
    data.sync_all()
        .and_then(|()| data.set_permissions(fs::Permissions::from_mode(0o400)))
        .map_err(|e| local("sync", dir, e))?;
    write_manifest(dir, stored)
}

/// The file of an artifact this process writes. It refuses the first write past the limit, so an archive that is too
/// large never fills the disk.
#[derive(Debug)]
pub struct Capped {
    file: File,
    at: u64,
    limit: u64,
    passed: bool,
}

impl Write for Capped {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.at.saturating_add(bytes.len() as u64) > self.limit {
            self.passed = true;
            return Err(ErrorKind::FileTooLarge.into());
        }
        let n = self.file.write(bytes)?;
        self.at += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

impl Seek for Capped {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        self.at = self.file.seek(to)?;
        Ok(self.at)
    }
}

/// An artifact this process writes. Dropped before [`Draft::commit`], it leaves nothing.
#[derive(Debug)]
pub struct Draft {
    shelf: Shelf,
    name: String,
    dir: PathBuf,
    committed: bool,
}

impl Draft {
    /// The file to create and write.
    #[must_use]
    pub fn path(&self) -> PathBuf {
        self.dir.join(DATA)
    }

    /// Creates the file and has `write` fill it with at most `limit` bytes.
    ///
    /// # Errors
    /// [`code::TOO_LARGE`] once `write` passed `limit`, `write`'s own error, or [`Error::Local`].
    pub fn fill(
        &self,
        limit: u64,
        write: impl FnOnce(&mut Capped) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut out = Capped {
            file: new_file(&self.path())?,
            at: 0,
            limit,
            passed: false,
        };
        let written = write(&mut out);
        if out.passed {
            return Err(Error::refused(
                code::TOO_LARGE,
                format_args!("an artifact holds 1 to {limit} bytes"),
            ));
        }
        written
    }

    /// Reads the written file once for its digest and makes the artifact whole and immutable.
    ///
    /// # Errors
    /// [`code::TOO_LARGE`] past `limit` bytes or for an empty file, or [`Error::Local`].
    pub fn commit(self, limit: u64) -> Result<Stored, Error> {
        let path = self.path();
        let mut file = File::open(&path).map_err(|e| local("open", &path, e))?;
        let stored = Stored::of(&mut file, limit)?;
        self.seal(&stored)?;
        Ok(stored)
    }

    /// Makes the artifact whole and immutable as `stored`, whose digest the caller took while it wrote the file.
    ///
    /// # Errors
    /// [`Error::Local`].
    pub fn seal(mut self, stored: &Stored) -> Result<(), Error> {
        let path = self.path();
        let file = File::open(&path).map_err(|e| local("open", &path, e))?;
        seal(&self.dir, &file, stored)?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for Draft {
    fn drop(&mut self) {
        if !self.committed
            && let Err(error) = self.shelf.remove(&self.name)
        {
            tracing::warn!(%error, artifact = %self.name, "remove an unfinished bulk artifact");
        }
    }
}

/// An artifact that arrives in blocks. Each accepted block is synced before its checkpoint is written, so a listed
/// checkpoint always describes bytes on disk.
#[derive(Debug)]
pub struct Incoming {
    dir: PathBuf,
    expected: Stored,
    data: File,
    /// None once the artifact is whole: nothing changes it any more.
    checkpoints: Option<File>,
    sha256: Sha256,
    offset: u64,
}

impl Incoming {
    fn open(dir: PathBuf, expected: Stored) -> Result<Self, Error> {
        if let Some(held) = Self::whole(&dir, &expected)? {
            return Ok(held);
        }
        if let Some(resumed) = Self::resume(&dir, &expected)? {
            return Ok(resumed);
        }
        clear(&dir)?;
        let data = new_file(&dir.join(DATA))?;
        let path = dir.join(CHECKPOINTS);
        let mut checkpoints = new_file(&path)?;
        let mut header = serde_json::to_vec(&expected).map_err(|e| local("write", &path, e))?;
        header.push(b'\n');
        checkpoints
            .write_all(&header)
            .map_err(|e| local("write", &path, e))?;
        Ok(Self {
            dir,
            expected,
            data,
            checkpoints: Some(checkpoints),
            sha256: Sha256::new(),
            offset: 0,
        })
    }

    /// The sealed artifact an earlier run received, checked by its length and SHA-256 alone and never changed: its source
    /// may have dropped the only other copy. None when nothing whole and undamaged is here.
    fn whole(dir: &Path, expected: &Stored) -> Result<Option<Self>, Error> {
        if read_manifest(dir)?.as_ref() != Some(expected) {
            return Ok(None);
        }
        let data_path = dir.join(DATA);
        let mut data = match File::open(&data_path) {
            Ok(data) => data,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            // It may be whole all the same: nothing here may touch it.
            Err(e) => return Err(local("open", &data_path, e)),
        };
        // It is in use again: a sweep leaves it alone.
        let path = dir.join(MANIFEST);
        File::open(&path)
            .and_then(|manifest| manifest.set_modified(SystemTime::now()))
            .map_err(|e| local("touch", &path, e))?;
        match Stored::of(&mut data, expected.bytes) {
            Ok(held) if held == *expected => Ok(Some(Self {
                dir: dir.to_owned(),
                expected: held,
                data,
                checkpoints: None,
                sha256: Sha256::new(),
                offset: expected.bytes,
            })),
            Err(error @ Error::Local(_)) => Err(error),
            _ => Ok(None),
        }
    }

    /// The download an earlier run left, cut back to its last good block; none when it was for other content. Each block
    /// is read again: SHA-256 needs the bytes anyway, and a block the disk lost shows here.
    fn resume(dir: &Path, expected: &Stored) -> Result<Option<Self>, Error> {
        let path = dir.join(CHECKPOINTS);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::InvalidData) => {
                return Ok(None);
            }
            Err(e) => return Err(local("read", &path, e)),
        };
        let mut lines = text.split_inclusive('\n');
        let header = lines.next().unwrap_or_default();
        if serde_json::from_str::<Stored>(header).ok().as_ref() != Some(expected) {
            return Ok(None);
        }
        let data_path = dir.join(DATA);
        // Only a sealed artifact the disk damaged is still sealed here ([`Self::whole`]): its good blocks count.
        let manifest = dir.join(MANIFEST);
        missing_ok(fs::remove_file(&manifest))
            .and_then(|()| {
                missing_ok(fs::set_permissions(
                    &data_path,
                    fs::Permissions::from_mode(0o600),
                ))
            })
            .map_err(|e| local("reopen", &data_path, e))?;
        let mut data = match OpenOptions::new().read(true).write(true).open(&data_path) {
            Ok(data) => data,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(local("open", &data_path, e)),
        };
        // It is in use again: a sweep leaves it alone.
        data.set_modified(SystemTime::now())
            .map_err(|e| local("touch", &data_path, e))?;
        let (mut sha256, mut offset, mut listed) = (Sha256::new(), 0, header.len());
        let mut buffer = vec![0; BLOCK];
        for line in lines {
            let block = &mut buffer[..Block::length(offset, expected.bytes)];
            if block.is_empty() {
                break;
            }
            match data.read_exact(block) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(local("read", &data_path, e)),
            }
            if line.strip_suffix('\n') != Some(blake3::hash(block).to_hex().as_str()) {
                break;
            }
            sha256.update(&*block);
            offset += block.len() as u64;
            listed += line.len();
        }
        let mut checkpoints = OpenOptions::new()
            .write(true)
            .open(&path)
            .map_err(|e| local("open", &path, e))?;
        data.seek(SeekFrom::Start(offset))
            .and_then(|_| data.set_len(offset))
            .map_err(|e| local("resume", &data_path, e))?;
        checkpoints
            .set_len(listed as u64)
            .and_then(|()| checkpoints.seek(SeekFrom::End(0)))
            .map_err(|e| local("resume", &path, e))?;
        Ok(Some(Self {
            dir: dir.to_owned(),
            expected: expected.clone(),
            data,
            checkpoints: Some(checkpoints),
            sha256,
            offset,
        }))
    }

    /// The received file. It is whole once [`Sink::finish`] succeeded.
    #[must_use]
    pub fn path(&self) -> PathBuf {
        self.dir.join(DATA)
    }
}

impl Sink for Incoming {
    fn offset(&self) -> u64 {
        self.offset
    }

    fn accept(&mut self, block: Block) -> Result<(), Error> {
        let path = self.path();
        let Some(checkpoints) = &mut self.checkpoints else {
            return Err(local("write", &path, "the artifact is whole"));
        };
        self.data
            .write_all(&block.bytes)
            .and_then(|()| self.data.sync_data())
            .map_err(|e| local("write", &path, e))?;
        // Not synced itself: a checkpoint a power cut loses only makes the resume start one block earlier.
        checkpoints
            .write_all(format!("{}\n", block.hash.to_hex()).as_bytes())
            .map_err(|e| local("write", &self.dir.join(CHECKPOINTS), e))?;
        self.sha256.update(&block.bytes);
        self.offset += block.bytes.len() as u64;
        Ok(())
    }

    fn finish(&mut self) -> Result<(), Error> {
        let Some(checkpoints) = &self.checkpoints else {
            return settle(&self.dir);
        };
        let sha256 = hex(&self.sha256.clone().finalize());
        if self.offset != self.expected.bytes || sha256 != self.expected.sha256 {
            // Every block matched what the source sent, so the source's bytes are wrong: none of them is worth keeping.
            clear(&self.dir)?;
            // It stays when its user keeps files there too.
            let _ = fs::remove_dir(&self.dir);
            return Err(Error::refused(
                code::DIGEST_MISMATCH,
                "the received artifact is not the one that was announced",
            ));
        }
        // Whoever hears that this succeeded may drop the only other copy: everything is on disk first.
        checkpoints
            .sync_all()
            .map_err(|e| local("sync", &self.dir.join(CHECKPOINTS), e))?;
        seal(&self.dir, &self.data, &self.expected)?;
        self.checkpoints = None;
        settle(&self.dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn content(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i / 7 % 251) as u8).collect()
    }

    fn stored(bytes: &[u8]) -> Stored {
        Stored {
            sha256: hex(&Sha256::digest(bytes)),
            bytes: bytes.len() as u64,
        }
    }

    fn feed(sink: &mut Incoming, bytes: &[u8], blocks: usize) {
        for chunk in bytes[usize::try_from(sink.offset()).unwrap()..]
            .chunks(BLOCK)
            .take(blocks)
        {
            sink.accept(Block::new(chunk.to_vec())).unwrap();
        }
    }

    #[test]
    fn a_draft_is_whole_only_once_committed() {
        let dir = tempfile::tempdir().unwrap();
        let shelf = Shelf::new(dir.path().join("out"));
        let draft = shelf.draft("export-01").unwrap();
        fs::write(draft.path(), b"abc").unwrap();
        assert_eq!(shelf.get("export-01").unwrap(), None);
        assert_eq!(
            shelf.open("export-01").unwrap_err().code(),
            Some(code::MISSING)
        );
        drop(draft);
        assert!(shelf.names().unwrap().is_empty());

        let draft = shelf.draft("export-01").unwrap();
        fs::write(draft.path(), b"abc").unwrap();
        assert_eq!(draft.commit(3).unwrap(), stored(b"abc"));
        let (mut file, found) = shelf.open("export-01").unwrap();
        let mut read = Vec::new();
        file.read_to_end(&mut read).unwrap();
        assert_eq!((read.as_slice(), found), (&b"abc"[..], stored(b"abc")));
        let mode = file.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o400);

        shelf.remove("export-01").unwrap();
        shelf.remove("export-01").unwrap();
        assert!(shelf.names().unwrap().is_empty());

        let draft = shelf.draft("export-02").unwrap();
        fs::write(draft.path(), b"abcd").unwrap();
        assert_eq!(draft.commit(3).unwrap_err().code(), Some(code::TOO_LARGE));
        assert!(shelf.names().unwrap().is_empty());
        assert!(shelf.draft("../up").is_err());
    }

    #[test]
    fn a_resume_continues_after_the_last_checkpoint_that_still_matches() {
        let dir = tempfile::tempdir().unwrap();
        let shelf = Shelf::new(dir.path().to_owned());
        let bytes = content(BLOCK * 3 + 11);
        let mut sink = shelf.incoming("a", stored(&bytes)).unwrap();
        feed(&mut sink, &bytes, 2);
        // Bytes that were written but never checkpointed do not count.
        sink.data.write_all(&[9; 100]).unwrap();
        drop(sink);
        let mut sink = shelf.incoming("a", stored(&bytes)).unwrap();
        assert_eq!(sink.offset(), 2 * BLOCK as u64);
        feed(&mut sink, &bytes, 1);
        drop(sink);

        // The third block is damaged on disk: only the first two stay.
        let path = dir.path().join("a").join(DATA);
        let mut damaged = fs::read(&path).unwrap();
        damaged[2 * BLOCK + 5] ^= 1;
        fs::write(&path, damaged).unwrap();
        let mut sink = shelf.incoming("a", stored(&bytes)).unwrap();
        assert_eq!(sink.offset(), 2 * BLOCK as u64);
        feed(&mut sink, &bytes, 9);
        sink.finish().unwrap();
        assert_eq!(fs::read(sink.path()).unwrap(), bytes);
        assert_eq!(shelf.get("a").unwrap(), Some(stored(&bytes)));

        // A process that restarts now has the whole artifact and downloads nothing.
        let mut sink = shelf.incoming("a", stored(&bytes)).unwrap();
        assert_eq!(sink.offset(), bytes.len() as u64);
        sink.finish().unwrap();
        assert_eq!(shelf.get("a").unwrap(), Some(stored(&bytes)));
    }

    /// The source released its copy after the seal: no state of the checkpoints may cost a byte of this one.
    #[test]
    fn a_sealed_artifact_never_needs_its_checkpoints() {
        let dir = tempfile::tempdir().unwrap();
        let shelf = Shelf::new(dir.path().to_owned());
        let bytes = content(BLOCK * 2 + 5);
        let mut sink = shelf.incoming("a", stored(&bytes)).unwrap();
        feed(&mut sink, &bytes, 3);
        sink.finish().unwrap();
        let path = dir.path().join("a").join(CHECKPOINTS);
        let listed = fs::read_to_string(&path).unwrap();
        for checkpoints in [Some(&listed[..listed.len() - 10]), Some(""), None] {
            match checkpoints {
                Some(torn) => fs::write(&path, torn).unwrap(),
                None => fs::remove_file(&path).unwrap(),
            }
            let mut sink = shelf.incoming("a", stored(&bytes)).unwrap();
            assert_eq!(sink.offset(), bytes.len() as u64);
            assert!(sink.accept(Block::new(vec![1])).is_err());
            sink.finish().unwrap();
            assert_eq!(fs::read(sink.path()).unwrap(), bytes);
            assert_eq!(shelf.get("a").unwrap(), Some(stored(&bytes)));
        }
    }

    /// The run that sealed it may have died before its folder was synced, so a recovered artifact is synced again: with
    /// its folder gone, that fails and nobody hears of a success.
    #[test]
    fn a_recovered_sealed_artifact_is_synced_before_it_is_acknowledged() {
        let dir = tempfile::tempdir().unwrap();
        let shelf = Shelf::new(dir.path().join("in"));
        let bytes = content(BLOCK + 5);
        let mut sink = shelf.incoming("a", stored(&bytes)).unwrap();
        feed(&mut sink, &bytes, 2);
        sink.finish().unwrap();

        let mut recovered = shelf.incoming("a", stored(&bytes)).unwrap();
        assert_eq!(recovered.offset(), bytes.len() as u64);
        recovered.finish().unwrap();
        shelf.settle("a").unwrap();
        fs::rename(dir.path().join("in/a"), dir.path().join("lost")).unwrap();
        assert!(matches!(recovered.finish(), Err(Error::Local(_))));
        assert!(matches!(shelf.settle("a"), Err(Error::Local(_))));
    }

    #[test]
    fn a_torn_checkpoint_line_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let shelf = Shelf::new(dir.path().to_owned());
        let bytes = content(BLOCK * 2);
        let mut sink = shelf.incoming("a", stored(&bytes)).unwrap();
        feed(&mut sink, &bytes, 2);
        drop(sink);
        let path = dir.path().join("a").join(CHECKPOINTS);
        let text = fs::read_to_string(&path).unwrap();
        fs::write(&path, &text[..text.len() - 10]).unwrap();
        let mut sink = shelf.incoming("a", stored(&bytes)).unwrap();
        assert_eq!(sink.offset(), BLOCK as u64);
        feed(&mut sink, &bytes, 1);
        sink.finish().unwrap();
    }

    #[test]
    fn other_content_under_the_name_starts_over_and_a_wrong_digest_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let shelf = Shelf::new(dir.path().to_owned());
        let (one, two) = (content(BLOCK + 1), content(BLOCK + 2));
        let mut sink = shelf.incoming("a", stored(&one)).unwrap();
        feed(&mut sink, &one, 1);
        drop(sink);
        let mut sink = shelf.incoming("a", stored(&two)).unwrap();
        assert_eq!(sink.offset(), 0);
        let mut wrong = two.clone();
        wrong[3] ^= 1;
        feed(&mut sink, &wrong, 2);
        assert_eq!(
            sink.finish().unwrap_err().code(),
            Some(code::DIGEST_MISMATCH)
        );
        assert!(shelf.names().unwrap().is_empty());
    }

    #[test]
    fn a_link_shares_the_bytes_and_outlives_its_origin() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (
            Shelf::new(dir.path().join("seed")),
            Shelf::new(dir.path().join("in")),
        );
        let draft = from.draft("seed-01").unwrap();
        fs::write(draft.path(), b"abc").unwrap();
        draft.commit(3).unwrap();
        assert_eq!(to.link(&from, "seed-01").unwrap(), stored(b"abc"));
        assert_eq!(to.link(&from, "seed-01").unwrap(), stored(b"abc"));
        from.remove("seed-01").unwrap();
        assert_eq!(to.open("seed-01").unwrap().1, stored(b"abc"));
        assert_eq!(
            to.link(&from, "seed-01").unwrap_err().code(),
            Some(code::MISSING)
        );
    }

    #[test]
    fn an_expired_artifact_is_absent_before_a_sweep_takes_it() {
        let dir = tempfile::tempdir().unwrap();
        let (shelf, other) = (
            Shelf::new(dir.path().join("a")),
            Shelf::new(dir.path().join("b")),
        );
        for name in ["old-0001", "new-0001"] {
            let draft = shelf.draft(name).unwrap();
            fs::write(draft.path(), b"abc").unwrap();
            draft.commit(3).unwrap();
        }
        other.link(&shelf, "old-0001").unwrap();
        // A download that still gets blocks is not old, however long ago it began.
        let bytes = content(BLOCK + 1);
        let mut active = shelf.incoming("active-01", stored(&bytes)).unwrap();
        feed(&mut active, &bytes, 1);
        let age = |file: PathBuf| {
            let past = SystemTime::now() - MAX_AGE - Duration::from_secs(1);
            File::open(file).unwrap().set_modified(past).unwrap();
        };
        age(dir.path().join("a/old-0001").join(MANIFEST));
        age(dir.path().join("a/active-01"));

        let (mut open, _) = shelf.open("new-0001").unwrap();
        for shelf in [&shelf, &other] {
            assert_eq!(shelf.get("old-0001").unwrap(), None);
            let error = shelf.open("old-0001").unwrap_err();
            assert_eq!(error.code(), Some(code::MISSING));
        }
        let error = other.link(&shelf, "old-0001").unwrap_err();
        assert_eq!(error.code(), Some(code::MISSING));
        age(dir.path().join("a/new-0001").join(MANIFEST));
        shelf.sweep().unwrap();
        assert_eq!(shelf.names().unwrap(), ["active-01"]);
        feed(&mut active, &bytes, 1);
        active.finish().unwrap();
        // The reader that had the file open reads it to its end.
        let mut read = Vec::new();
        open.read_to_end(&mut read).unwrap();
        assert_eq!(read, b"abc");
    }

    #[test]
    fn a_draft_stops_at_the_first_write_past_its_limit() {
        let dir = tempfile::tempdir().unwrap();
        let shelf = Shelf::new(dir.path().to_owned());
        let draft = shelf.draft("export-01").unwrap();
        let path = draft.path();
        let error = draft
            .fill(5, |out| {
                let io = |e: std::io::Error| Error::Local(e.to_string());
                out.write_all(b"abcde").map_err(io)?;
                // Rewriting what is there adds nothing.
                out.seek(SeekFrom::Start(0)).map_err(io)?;
                out.write_all(b"ABCDE").map_err(io)?;
                out.write_all(b"f").map_err(io)
            })
            .unwrap_err();
        assert_eq!(error.code(), Some(code::TOO_LARGE));
        assert_eq!(fs::read(path).unwrap(), b"ABCDE");
        drop(draft);
        assert!(shelf.names().unwrap().is_empty());
    }
}
