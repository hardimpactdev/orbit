//! Stream instance files over the Incus HTTP connection.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::time::Instant;

use serde::Deserialize;

use crate::api::{DeadlineStream, NodeSystem, API_FAILED, TIMEOUT};
use crate::exec::{encoded, names, plain_path};
use crate::{Failure, Local, LocalCommand};

const MAX_SYMLINK_TARGET: u64 = 4096;
const MAX_HEADERS: u64 = 16 * 1024;
const MAX_DIRECTORY_BODY: u64 = 4 * 1024 * 1024;
/// [`Local::publish_file`]'s code for a destination that is a directory or a link.
pub const FILE_NOT_REGULAR: &str = "incus.file_not_regular";

/// The validated location of a file or directory in a local instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FilePath<'a> {
    project: &'a str,
    instance: &'a str,
    path: &'a str,
}

impl<'a> FilePath<'a> {
    /// Constructs a location in an instance from an absolute guest path.
    ///
    /// # Errors
    ///
    /// Returns `incus.input_invalid` for an invalid name or a non-canonical path.
    pub fn new(project: &'a str, instance: &'a str, path: &'a str) -> Result<Self, Failure> {
        names(project, instance)?;
        if !plain_path(path) {
            return Err(Failure::new("incus.input_invalid", "instance file path"));
        }
        Ok(Self {
            project,
            instance,
            path,
        })
    }

    /// The containing directory, or `None` if the entry is directly under the guest root.
    #[must_use]
    pub fn parent(self) -> Option<Self> {
        let (path, _) = self.path.rsplit_once('/')?;
        (!path.is_empty()).then_some(Self { path, ..self })
    }

    fn url(self) -> String {
        format!(
            "/1.0/instances/{}/files?project={}&path={}",
            self.instance,
            encoded(self.project),
            encoded(self.path),
        )
    }
}

/// The numeric ownership and octal permission bits of a guest file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileOwner {
    /// Numeric user ID in the instance.
    pub uid: u32,
    /// Numeric group ID in the instance.
    pub gid: u32,
    /// Unix permission bits.
    pub mode: u32,
}

/// The type of entry reported by Incus for a guest path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FileKind {
    /// A regular file.
    File,
    /// A directory.
    Directory,
    /// A symbolic link.
    Symlink,
}

/// The kind, ownership and permissions of one guest path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileInfo {
    /// The entry's kind without following its final symlink.
    pub kind: FileKind,
    /// The entry's owner and permissions.
    pub owner: FileOwner,
}

impl Local {
    /// Reads the metadata of a guest path without downloading its contents.
    ///
    /// # Errors
    ///
    /// Returns an error when Incus cannot read the path or the deadline expires.
    pub fn stat_file(
        &self,
        path: FilePath<'_>,
        deadline: Instant,
    ) -> Result<Option<FileInfo>, Failure> {
        let server = self.server.until(deadline);
        let url = path.url();
        transfer("HEAD", &url, || {
            let response = request(&server, "HEAD", &url, "", 0, io::empty())?;
            if response.status == 404 {
                return Ok(None);
            }
            response.success()?;
            response.info().map(Some)
        })
    }

    /// Streams a regular file into `destination`, returning its owner or `None` for an absent path.
    ///
    /// # Errors
    ///
    /// Returns an error for a non-regular file, failed transfer or expired deadline. A failed transfer can leave
    /// partial data in `destination`.
    pub fn get_file(
        &self,
        path: FilePath<'_>,
        destination: &mut impl Write,
        deadline: Instant,
    ) -> Result<Option<FileOwner>, Failure> {
        let server = self.server.until(deadline);
        let url = path.url();
        transfer("GET", &url, || {
            let response = request(&server, "GET", &url, "", 0, io::empty())?;
            if response.status == 404 {
                return Ok(None);
            }
            response.success()?;
            let FileInfo { kind, owner } = response.info()?;
            if kind != FileKind::File {
                return Err(io::Error::other("expected an instance regular file"));
            }
            let length = response.content_length()?;
            let mut body = response.body;
            match length {
                Some(length) => {
                    if io::copy(&mut body.take(length), destination)? != length {
                        return Err(io::ErrorKind::UnexpectedEof.into());
                    }
                }
                None => {
                    io::copy(&mut body, destination)?;
                }
            }
            Ok(Some(owner))
        })
    }

    /// Reads the absolute symlink target reported by Incus. An absent path returns `None`.
    ///
    /// Incus resolves relative targets against the directory containing the link.
    ///
    /// # Errors
    ///
    /// Returns an error for a different entry type, invalid target, failed read or expired deadline.
    pub fn read_symlink(
        &self,
        path: FilePath<'_>,
        deadline: Instant,
    ) -> Result<Option<String>, Failure> {
        let server = self.server.until(deadline);
        let url = path.url();
        transfer("GET", &url, || {
            let response = request(&server, "GET", &url, "", 0, io::empty())?;
            if response.status == 404 {
                return Ok(None);
            }
            response.success()?;
            if response.info()?.kind != FileKind::Symlink {
                return Err(io::Error::other("expected an instance symlink"));
            }

            let length = response.content_length()?;
            if length.is_some_and(|length| length > MAX_SYMLINK_TARGET) {
                return Err(io::Error::other("invalid instance symlink target"));
            }
            let mut target = String::new();
            let read = response
                .body
                .take(length.unwrap_or(MAX_SYMLINK_TARGET + 1))
                .read_to_string(&mut target)?;
            let read = u64::try_from(read).map_err(io::Error::other)?;
            if length.is_some_and(|length| length != read) {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            if target.is_empty() || target.contains('\0') || read > MAX_SYMLINK_TARGET {
                return Err(io::Error::other("invalid instance symlink target"));
            }
            Ok(Some(target))
        })
    }

    /// Creates a symlink to `target` in an existing directory.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid target, an existing entry other than the same symlink,
    /// or a failed request.
    pub fn make_symlink(
        &self,
        path: FilePath<'_>,
        target: &str,
        deadline: Instant,
    ) -> Result<(), Failure> {
        let length = u64::try_from(target.len())
            .ok()
            .filter(|length| (1..=MAX_SYMLINK_TARGET).contains(length) && !target.contains('\0'))
            .ok_or_else(|| Failure::new("incus.input_invalid", "instance symlink target"))?;
        let server = self.server.until(deadline);
        let url = path.url();
        transfer("POST", &url, || {
            request(
                &server,
                "POST",
                &url,
                "X-Incus-type: symlink\r\nX-Incus-write: overwrite\r\n",
                length,
                target.as_bytes(),
            )?
            .success()
        })
    }

    /// Publishes `content` as the regular file `path`, owned and moded as `owner`, so no process in the guest ever reads a
    /// partial file or one with other metadata. The content never goes through exec arguments or an Incus output log.
    ///
    /// - A destination that exists and is not a regular file (a directory or a link) is refused.
    /// - In a running instance the file is written into a fresh `0700` root-owned folder beside `path` (Incus applies a
    ///   new file's mode only after it has transferred the contents), its kind, owner and mode are read back, and `mv -f -T`
    ///   renames it over `path` in one step. The folder is removed whatever happens.
    /// - In an instance that does not run, nothing can read the file while it is written and `mv` cannot run: an existing
    ///   file is removed, `path` is written directly, and its kind, owner and mode are read back.
    ///
    /// The parent folder must exist.
    ///
    /// # Errors
    ///
    /// `incus.file_not_regular` for a destination that is not a regular file, `incus.readback_mismatch` for a written file
    /// whose kind, owner or mode differ, `incus.instance_missing` when the instance is gone, and the errors of the file and
    /// exec requests, such as `incus.api_failed` for a refused rename or `incus.operation_timeout` past the deadline.
    pub fn publish_file(
        &self,
        path: FilePath<'_>,
        owner: FileOwner,
        content: &[u8],
        deadline: Instant,
    ) -> Result<(), Failure> {
        let length = u64::try_from(content.len())
            .map_err(|_| Failure::new("incus.input_invalid", "instance file length"))?;
        let existing = self.stat_file(path, deadline)?;
        if existing.is_some_and(|info| info.kind != FileKind::File) {
            return Err(Failure::new(
                FILE_NOT_REGULAR,
                format!("{} is not a regular file", path.path),
            ));
        }
        let wanted = FileInfo {
            kind: FileKind::File,
            owner,
        };
        if !self.running(path, deadline)? {
            if existing.is_some() {
                // Incus applies ownership and permission headers only when it creates a file.
                self.delete_file(path, deadline)?;
            }
            self.put_file(path, owner, length, content, deadline)?;
            return self.expect_info(path, wanted, deadline);
        }

        let directory = format!("{}.orbit-new-{}", path.path, uuid::Uuid::new_v4());
        let scratch = FilePath {
            path: &directory,
            ..path
        };
        let staged = format!("{directory}/content");
        let candidate = FilePath {
            path: &staged,
            ..path
        };
        self.make_dir(
            scratch,
            FileOwner {
                uid: 0,
                gid: 0,
                mode: 0o700,
            },
            deadline,
        )?;
        let result = self
            .put_file(candidate, owner, length, content, deadline)
            .and_then(|()| self.expect_info(candidate, wanted, deadline))
            .and_then(|()| {
                let argv = ["mv", "-f", "-T", "--", &staged, path.path].map(str::to_owned);
                let result = self.exec(
                    path.project,
                    path.instance,
                    &LocalCommand {
                        argv: &argv,
                        uid: 0,
                        gid: 0,
                        cwd: "/",
                        stdin: None,
                        max_output: 4096,
                    },
                    deadline,
                )?;
                if result.code == 0 {
                    Ok(())
                } else {
                    Err(Failure::new(
                        API_FAILED,
                        format!("publish {}: exit {}", path.path, result.code),
                    ))
                }
            });
        if result.is_err() {
            let _ = self.delete_file(candidate, deadline);
        }
        let _ = self.delete_file(scratch, deadline);
        result
    }

    /// Whether the instance of `path` runs, so a command can rename a file in it.
    fn running(&self, path: FilePath<'_>, deadline: Instant) -> Result<bool, Failure> {
        let server = self.server.until(deadline);
        let (state, _) = server
            .get(&format!(
                "/1.0/instances/{}?project={}",
                path.instance,
                encoded(path.project)
            ))?
            .ok_or_else(|| Failure::new("incus.instance_missing", path.instance.to_owned()))?;
        Ok(state["status"].as_str() == Some("Running"))
    }

    /// Fails unless `path` is exactly `wanted`.
    fn expect_info(
        &self,
        path: FilePath<'_>,
        wanted: FileInfo,
        deadline: Instant,
    ) -> Result<(), Failure> {
        match self.stat_file(path, deadline)? {
            Some(info) if info == wanted => Ok(()),
            held => Err(Failure::new(
                "incus.readback_mismatch",
                format!("{}: {held:?}, not {wanted:?}", path.path),
            )),
        }
    }

    /// Streams `length` bytes from `source` into a guest file in one request.
    ///
    /// Incus applies ownership and permissions when it creates the file. An overwrite preserves the existing metadata.
    ///
    /// # Errors
    ///
    /// Returns an error for a short source, failed write or expired deadline.
    pub fn put_file(
        &self,
        path: FilePath<'_>,
        owner: FileOwner,
        length: u64,
        source: impl Read,
        deadline: Instant,
    ) -> Result<(), Failure> {
        self.put(path, owner, "file", length, source, deadline)
    }

    /// Creates a directory whose parent already exists.
    ///
    /// # Errors
    ///
    /// Returns an error if Incus refuses the request or the deadline expires.
    pub fn make_dir(
        &self,
        path: FilePath<'_>,
        owner: FileOwner,
        deadline: Instant,
    ) -> Result<(), Failure> {
        self.put(path, owner, "directory", 0, io::empty(), deadline)
    }

    fn put(
        &self,
        path: FilePath<'_>,
        owner: FileOwner,
        kind: &str,
        length: u64,
        source: impl Read,
        deadline: Instant,
    ) -> Result<(), Failure> {
        let server = self.server.until(deadline);
        let url = path.url();
        let FileOwner { uid, gid, mode } = owner;
        let headers = format!(
            "X-Incus-type: {kind}\r\nX-Incus-uid: {uid}\r\nX-Incus-gid: {gid}\r\nX-Incus-mode: {mode:04o}\r\nX-Incus-write: overwrite\r\n"
        );
        transfer("POST", &url, || {
            request(&server, "POST", &url, &headers, length, source)?.success()
        })
    }

    /// Lists the entries in a guest directory. An absent directory has no entries.
    ///
    /// # Errors
    ///
    /// Returns an error for a non-directory, failed transfer or expired deadline.
    pub fn list_files(
        &self,
        path: FilePath<'_>,
        deadline: Instant,
    ) -> Result<Vec<String>, Failure> {
        #[derive(Deserialize)]
        struct Directory {
            metadata: Vec<String>,
        }

        let server = self.server.until(deadline);
        let url = path.url();
        transfer("GET", &url, || {
            let response = request(&server, "GET", &url, "", 0, io::empty())?;
            if response.status == 404 {
                return Ok(Vec::new());
            }
            response.success()?;
            if response.header("X-Incus-type") != Some("directory") {
                return Err(io::Error::other("expected an instance directory"));
            }
            let directory: Directory =
                serde_json::from_reader(response.body.take(MAX_DIRECTORY_BODY))?;
            Ok(directory.metadata)
        })
    }

    /// Deletes a guest file or an empty directory, returning whether it existed.
    ///
    /// # Errors
    ///
    /// Returns an error if Incus refuses the request or the deadline expires.
    pub fn delete_file(&self, path: FilePath<'_>, deadline: Instant) -> Result<bool, Failure> {
        self.delete(path, "", deadline)
    }

    /// Deletes a guest directory and its contents, returning whether it existed.
    ///
    /// Call this only for an entry identified as a directory. Use [`Self::delete_file`] for a symlink.
    ///
    /// # Errors
    ///
    /// Returns an error if Incus refuses the request or the deadline expires.
    pub fn delete_tree(&self, path: FilePath<'_>, deadline: Instant) -> Result<bool, Failure> {
        self.delete(path, "X-Incus-force: true\r\n", deadline)
    }

    fn delete(
        &self,
        path: FilePath<'_>,
        headers: &str,
        deadline: Instant,
    ) -> Result<bool, Failure> {
        let server = self.server.until(deadline);
        let url = path.url();
        transfer("DELETE", &url, || {
            let response = request(&server, "DELETE", &url, headers, 0, io::empty())?;
            if response.status == 404 {
                return Ok(false);
            }
            response.success()?;
            Ok(true)
        })
    }
}

pub(crate) fn transfer<T>(
    method: &str,
    url: &str,
    run: impl FnOnce() -> io::Result<T>,
) -> Result<T, Failure> {
    run().map_err(|error| {
        let code = match error.kind() {
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => TIMEOUT,
            _ => API_FAILED,
        };
        Failure::new(code, format!("{method} {url}: {error}"))
    })
}

pub(crate) struct Response {
    pub(crate) status: u16,
    headers: Vec<(String, String)>,
    pub(crate) body: BufReader<DeadlineStream>,
}

impl Response {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn content_length(&self) -> io::Result<Option<u64>> {
        self.header("Content-Length")
            .map(str::parse)
            .transpose()
            .map_err(io::Error::other)
    }

    fn success(&self) -> io::Result<()> {
        if (200..300).contains(&self.status) {
            Ok(())
        } else {
            Err(io::Error::other(format!("HTTP {}", self.status)))
        }
    }

    fn info(&self) -> io::Result<FileInfo> {
        let kind = match self.header("X-Incus-type") {
            Some("file") => FileKind::File,
            Some("directory") => FileKind::Directory,
            Some("symlink") => FileKind::Symlink,
            _ => return Err(io::Error::other("unknown instance file type")),
        };
        let required = |key| {
            self.header(key)
                .ok_or_else(|| io::Error::other(format!("missing {key}")))
        };
        let owner = FileOwner {
            uid: required("X-Incus-uid")?.parse().map_err(io::Error::other)?,
            gid: required("X-Incus-gid")?.parse().map_err(io::Error::other)?,
            mode: u32::from_str_radix(required("X-Incus-mode")?, 8).map_err(io::Error::other)?,
        };
        Ok(FileInfo { kind, owner })
    }
}

fn request(
    server: &NodeSystem,
    method: &str,
    url: &str,
    headers: &str,
    length: u64,
    source: impl Read,
) -> io::Result<Response> {
    // HTTP/1.0 makes the response close-delimited when Incus omits Content-Length.
    let mut socket = server.timed_stream()?;
    write!(
        socket,
        "{method} {url} HTTP/1.0\r\nHost: incus\r\nContent-Type: application/octet-stream\r\nContent-Length: {length}\r\n{headers}\r\n"
    )?;
    if io::copy(&mut source.take(length), &mut socket)? != length {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }

    read_response(socket)
}

pub(crate) fn read_response(socket: DeadlineStream) -> io::Result<Response> {
    let mut body = BufReader::new(socket);
    let mut head = (&mut body).take(MAX_HEADERS);
    let mut line = String::new();
    head.read_line(&mut line)?;
    let status = line
        .split_ascii_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| io::Error::other("missing HTTP status"))?;
    let mut headers = Vec::new();
    loop {
        line.clear();
        if head.read_line(&mut line)? == 0 {
            return Err(io::Error::other("incomplete HTTP headers"));
        }
        if line == "\r\n" {
            break;
        }
        let (key, value) = line
            .split_once(':')
            .ok_or_else(|| io::Error::other("invalid HTTP header"))?;
        headers.push((key.to_owned(), value.trim().to_owned()));
    }
    Ok(Response {
        status,
        headers,
        body,
    })
}
