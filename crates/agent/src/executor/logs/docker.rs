//! A docker Process's output through the Docker Engine API on its unix socket: the one-shot read of `process.logs` and
//! the live follow of a `docker` stream.
//!
//! Ported from the old Orbit agent's `apps/agent/src/logs/docker.rs` (ADR 0153): the same labels check, the same split of
//! Docker's output into lines per stream, the timestamps that let a follow resume after the last line sent, and the
//! retry every 2 seconds while the container is missing or stopped. The old agent used `bollard`; here one HTTP/1.0
//! request per read, so the answer is never chunked and ends when Docker closes it.

use std::collections::VecDeque;
use std::time::Duration;

use chrono::{DateTime, FixedOffset, Utc};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};

use super::laravel::Unavailable;
use super::limits::{LineSink, MAX_LINE_BYTES, cut_continued_line, line_text};
use crate::executor::processes::docker::{KIND, MANAGED, PROCESS_ID};

/// The Docker Engine's socket.
pub const SOCKET: &str = "/var/run/docker.sock";
/// The pause before a missing or stopped container is read again.
pub const RETRY: Duration = Duration::from_secs(2);
/// The longest answer head the reader takes.
const MAX_HEAD: usize = 64 * 1024;
/// Room for Docker's timestamp before a line counts against its limit.
const STAMP_ROOM: usize = 64;

/// Joins Docker's output into lines, one buffer for standard output and one for standard error. A line longer than
/// `max` bytes (its timestamp aside) is kept up to there and marked cut; the rest of it is dropped.
#[derive(Debug)]
pub struct LineSplitter {
    max: usize,
    partial: [Vec<u8>; 2],
    discarding: [bool; 2],
}

/// One line of output, and whether it was cut.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Piece {
    pub text: String,
    pub cut: bool,
}

impl LineSplitter {
    pub fn new(max: usize) -> Self {
        Self {
            max: max + STAMP_ROOM,
            partial: [Vec::new(), Vec::new()],
            discarding: [false, false],
        }
    }

    pub fn push(&mut self, stream: usize, mut bytes: &[u8], out: &mut Vec<Piece>) {
        while !bytes.is_empty() {
            let newline = bytes.iter().position(|b| *b == b'\n');
            let (piece, rest, complete) = match newline {
                Some(index) => (&bytes[..index], &bytes[index + 1..], true),
                None => (bytes, &[][..], false),
            };
            bytes = rest;
            if self.discarding[stream] {
                self.discarding[stream] = !complete;
                continue;
            }
            let partial = &mut self.partial[stream];
            let room = self.max - partial.len().min(self.max);
            partial.extend_from_slice(&piece[..piece.len().min(room)]);
            if partial.len() >= self.max {
                out.push(Piece {
                    text: line_text(partial),
                    cut: true,
                });
                partial.clear();
                self.discarding[stream] = !complete;
            } else if complete {
                out.push(Piece {
                    text: line_text(partial),
                    cut: false,
                });
                partial.clear();
            }
        }
    }

    /// The unfinished lines at the end of the output.
    pub fn finish(&mut self, out: &mut Vec<Piece>) {
        for partial in &mut self.partial {
            if !partial.is_empty() {
                out.push(Piece {
                    text: line_text(partial),
                    cut: false,
                });
                partial.clear();
            }
        }
    }
}

/// Splits Docker's log body into its frames. A container without a TTY multiplexes its streams: an 8-byte header (the
/// stream, three zero bytes, the size as a big-endian `u32`) before each frame. A container with a TTY sends its output
/// raw, as standard output.
#[derive(Debug)]
pub struct Frames {
    multiplexed: bool,
    buffer: Vec<u8>,
}

impl Frames {
    pub fn new(multiplexed: bool) -> Self {
        Self {
            multiplexed,
            buffer: Vec::new(),
        }
    }

    /// Feeds bytes and hands each complete frame to `frame` as (0 for standard output or 1 for standard error, bytes).
    pub fn push(&mut self, bytes: &[u8], mut frame: impl FnMut(usize, &[u8])) {
        if !self.multiplexed {
            frame(0, bytes);
            return;
        }
        self.buffer.extend_from_slice(bytes);
        let mut used = 0;
        while self.buffer.len() - used >= 8 {
            let head = &self.buffer[used..used + 8];
            let size = u32::from_be_bytes([head[4], head[5], head[6], head[7]]) as usize;
            if self.buffer.len() - used - 8 < size {
                break;
            }
            let stream = usize::from(head[0] == 2);
            frame(stream, &self.buffer[used + 8..used + 8 + size]);
            used += 8 + size;
        }
        self.buffer.drain(..used);
    }
}

/// Splits `2026-09-25T10:15:02.123456789Z message` into its time and message.
pub fn split_timestamp(line: &str) -> (Option<DateTime<FixedOffset>>, &str) {
    let (stamp, message) = line.split_once(' ').unwrap_or((line, ""));
    match DateTime::parse_from_rfc3339(stamp) {
        Ok(at) => (Some(at), message),
        Err(_) => (None, line),
    }
}

/// What the answer head says.
struct Head {
    status: u16,
    multiplexed: bool,
}

/// Reads the head of an HTTP answer: its status and whether the body is multiplexed. Answers the body bytes read past
/// the head.
fn parse_head(raw: &[u8]) -> Option<(Head, usize)> {
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let text = std::str::from_utf8(&raw[..end]).ok()?;
    let mut lines = text.split("\r\n");
    let status = lines.next()?.split(' ').nth(1)?.parse().ok()?;
    let multiplexed = lines
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-type"))
        .is_none_or(|(_, value)| !value.contains("raw-stream"));
    Some((
        Head {
            status,
            multiplexed,
        },
        end + 4,
    ))
}

/// Why a read ended without its body.
#[derive(Debug, PartialEq, Eq)]
pub enum Failed {
    /// Docker refuses this container's logs, such as a logging driver it cannot read: the stream ends.
    Refused,
    /// The container is missing, or Docker or the socket failed: read again later.
    Again,
}

fn path(container: &str, query: &str) -> String {
    format!("/containers/{container}/logs?stdout=1&stderr=1&timestamps=1&{query}")
}

fn classify(status: u16) -> Result<(), Failed> {
    match status {
        200 => Ok(()),
        404 => Err(Failed::Again),
        501 => Err(Failed::Refused),
        s if s < 500 => Err(Failed::Refused),
        _ => Err(Failed::Again),
    }
}

/// Reads one logs answer to its end and hands each line to `line`.
async fn read_answer<S: AsyncRead + Unpin>(
    mut stream: S,
    max: usize,
    mut line: impl FnMut(Piece),
) -> Result<(), Failed> {
    let mut raw = Vec::new();
    let mut buffer = vec![0u8; 64 * 1024];
    let (head, start) = loop {
        let read = stream.read(&mut buffer).await.map_err(|_| Failed::Again)?;
        if read == 0 {
            return Err(Failed::Again);
        }
        raw.extend_from_slice(&buffer[..read]);
        if let Some(found) = parse_head(&raw) {
            break found;
        }
        if raw.len() > MAX_HEAD {
            return Err(Failed::Again);
        }
    };
    classify(head.status)?;
    let mut frames = Frames::new(head.multiplexed);
    let mut splitter = LineSplitter::new(max);
    let mut lines = Vec::new();
    let mut feed = |bytes: &[u8], lines: &mut Vec<Piece>| {
        frames.push(bytes, |stream, data| splitter.push(stream, data, lines));
    };
    feed(&raw[start..], &mut lines);
    lines.drain(..).for_each(&mut line);
    loop {
        let read = stream.read(&mut buffer).await.map_err(|_| Failed::Again)?;
        if read == 0 {
            break;
        }
        feed(&buffer[..read], &mut lines);
        lines.drain(..).for_each(&mut line);
    }
    splitter.finish(&mut lines);
    lines.drain(..).for_each(line);
    Ok(())
}

async fn request(socket: &str, path: &str) -> Result<tokio::net::UnixStream, Failed> {
    let mut stream = tokio::net::UnixStream::connect(socket)
        .await
        .map_err(|_| Failed::Again)?;
    stream
        .write_all(format!("GET {path} HTTP/1.0\r\nHost: docker\r\n\r\n").as_bytes())
        .await
        .map_err(|_| Failed::Again)?;
    Ok(stream)
}

/// The newest `lines` lines of the container, oldest first, read within `timeout`. Each line keeps Docker's timestamp
/// and is cut after `max` bytes; lines are dropped from the oldest so the kept ones hold at most `budget` bytes.
pub fn read_tail(
    socket: &str,
    container: &str,
    lines: usize,
    max: usize,
    budget: usize,
    timeout: Duration,
) -> Result<Vec<Piece>, Failed> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| Failed::Again)?;
    runtime.block_on(async {
        let read = async {
            let stream = request(socket, &path(container, &format!("tail={lines}"))).await?;
            let mut kept = VecDeque::new();
            let mut bytes = 0;
            read_answer(stream, max, |piece| {
                bytes += piece.text.len() + 1;
                kept.push_back(piece);
                while bytes > budget && kept.len() > 1 {
                    let old: Piece = kept.pop_front().expect("one line");
                    bytes -= old.text.len() + 1;
                }
            })
            .await?;
            Ok(kept.into_iter().collect())
        };
        tokio::time::timeout(timeout, read)
            .await
            .unwrap_or(Err(Failed::Again))
    })
}

/// What a stream needs to know of its container.
#[derive(Debug, PartialEq, Eq)]
pub enum Seen {
    Missing,
    /// The Process's own container, running or not.
    Owned {
        running: bool,
    },
    /// A container of that name that is not the Process's own.
    Foreign,
}

/// The container as the Process's stream sees it.
pub fn see(container: &str, process_id: u64) -> Result<Seen, String> {
    match orbit_docker::container_read(
        &json!({"name": container, "labels": [MANAGED, KIND, PROCESS_ID], "timeout_seconds": 10}),
    ) {
        Ok(found) => {
            let labels = found.labels.unwrap_or_default();
            let label = |key: &str| labels.get(key).map(String::as_str);
            let owned = label(MANAGED) == Some("true")
                && label(KIND) == Some("process")
                && label(PROCESS_ID) == Some(process_id.to_string().as_str());
            Ok(if owned {
                Seen::Owned {
                    running: found.status == "running",
                }
            } else {
                Seen::Foreign
            })
        }
        Err(f) if f.code == "docker.container_missing" => Ok(Seen::Missing),
        Err(f) => Err(f.code.to_owned()),
    }
}

/// Runs a `docker` source until it cannot be read. A missing or stopped container is read again every 2 seconds; the
/// Gateway's list bounds how long. Following resumes after the last line sent.
pub async fn run(
    container: String,
    process_id: u64,
    sink: &mut LineSink,
) -> Result<(), Unavailable> {
    run_with(SOCKET, &container, sink, move |name| see(name, process_id)).await
}

/// [`run`] against `socket`, with `look` reading the container (it blocks, so it runs off the async threads).
pub async fn run_with(
    socket: &str,
    container: &str,
    sink: &mut LineSink,
    look: impl Fn(&str) -> Result<Seen, String> + Clone + Send + 'static,
) -> Result<(), Unavailable> {
    let mut again = false;
    let mut last: Option<DateTime<FixedOffset>> = None;
    loop {
        if again {
            tokio::time::sleep(RETRY).await;
        }
        again = true;
        let name = container.to_owned();
        let look = look.clone();
        let running = match tokio::task::spawn_blocking(move || look(&name)).await {
            Ok(Ok(Seen::Owned { running })) => running,
            Ok(Ok(Seen::Foreign)) => return Err(Unavailable("container name or labels")),
            _ => continue,
        };
        if last.is_none() {
            // The first lines, as one batch.
            let started = (Utc::now() - chrono::Duration::seconds(1)).fixed_offset();
            let mut batch = Vec::new();
            let mut newest = None;
            let read = async {
                let stream =
                    request(socket, &path(container, &format!("tail={}", sink.lines()))).await?;
                read_answer(stream, MAX_LINE_BYTES, |piece| {
                    let (at, text) = split_timestamp(&piece.text);
                    newest = at.or(newest);
                    batch.push(stream_text(text, piece.cut));
                })
                .await
            };
            match read.await {
                Ok(()) => {
                    sink.first(batch);
                    last = Some(newest.unwrap_or(started));
                }
                Err(Failed::Refused) => return Err(Unavailable("docker logs")),
                Err(Failed::Again) => continue,
            }
        }
        if !running {
            continue;
        }
        let after = last.expect("set by the first read");
        let read = async {
            let query = format!("follow=1&since={}", after.timestamp());
            let stream = request(socket, &path(container, &query)).await?;
            read_answer(stream, MAX_LINE_BYTES, |piece| {
                let (at, text) = split_timestamp(&piece.text);
                if at.is_some_and(|at| at <= after) {
                    return;
                }
                if let Some(at) = at {
                    last = Some(at.max(last.unwrap_or(at)));
                }
                sink.line(&stream_text(text, piece.cut));
            })
            .await
        };
        if read.await == Err(Failed::Refused) {
            return Err(Unavailable("docker logs"));
        }
    }
}

/// A stream line: the message, cut to the stream's line limit when Docker's line was longer.
fn stream_text(text: &str, cut: bool) -> String {
    if cut {
        cut_continued_line(text)
    } else {
        text.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(pieces: &[Piece]) -> Vec<&str> {
        pieces.iter().map(|p| p.text.as_str()).collect()
    }

    #[test]
    fn chunks_become_lines_per_stream() {
        let mut splitter = LineSplitter::new(MAX_LINE_BYTES);
        let mut out = Vec::new();
        splitter.push(0, b"out one\nout ", &mut out);
        splitter.push(1, b"err one\r\n", &mut out);
        splitter.push(0, b"two\n", &mut out);
        assert_eq!(texts(&out), ["out one", "err one", "out two"]);
        out.clear();
        splitter.push(0, &vec![b'x'; 20_000], &mut out);
        splitter.push(0, b"xx\nafter\n", &mut out);
        assert_eq!(out.len(), 2);
        assert!(out[0].cut);
        assert_eq!(stream_text(&out[0].text, true).len(), MAX_LINE_BYTES);
        assert!(stream_text(&out[0].text, true).ends_with("[truncated]"));
        assert_eq!(out[1].text, "after");
        out.clear();
        splitter.push(1, b"no newline", &mut out);
        splitter.finish(&mut out);
        assert_eq!(texts(&out), ["no newline"]);
    }

    #[test]
    fn multiplexed_frames_are_split_across_reads_and_raw_output_is_one_stream() {
        let mut body = Vec::new();
        for (stream, text) in [(1u8, &b"hello\n"[..]), (2, b"oops\n")] {
            body.extend_from_slice(&[stream, 0, 0, 0]);
            body.extend_from_slice(&u32::try_from(text.len()).unwrap().to_be_bytes());
            body.extend_from_slice(text);
        }
        let mut frames = Frames::new(true);
        let mut seen = Vec::new();
        for part in body.chunks(5) {
            frames.push(part, |stream, data| seen.push((stream, data.to_vec())));
        }
        let joined: Vec<(usize, String)> = seen
            .into_iter()
            .fold(Vec::<(usize, Vec<u8>)>::new(), |mut acc, (s, d)| {
                match acc.last_mut() {
                    Some((last, bytes)) if *last == s => bytes.extend(d),
                    _ => acc.push((s, d)),
                }
                acc
            })
            .into_iter()
            .map(|(s, d)| (s, String::from_utf8(d).unwrap()))
            .collect();
        assert_eq!(
            joined,
            [(0, "hello\n".to_owned()), (1, "oops\n".to_owned())]
        );
        let mut raw = Frames::new(false);
        let mut out = Vec::new();
        raw.push(b"tty", |stream, data| out.push((stream, data.to_vec())));
        assert_eq!(out, [(0, b"tty".to_vec())]);
    }

    #[test]
    fn timestamps_are_split_from_the_message() {
        let (at, text) = split_timestamp("2026-09-25T10:15:02.123456789Z hello world");
        assert_eq!(text, "hello world");
        assert_eq!(at.unwrap().timestamp(), 1_790_331_302);
        assert_eq!(split_timestamp("no timestamp").1, "no timestamp");
        assert_eq!(split_timestamp("2026-09-25T10:15:02Z").1, "");
    }

    #[test]
    fn the_head_names_the_status_and_the_stream_kind() {
        let (head, start) = parse_head(
            b"HTTP/1.0 200 OK\r\nContent-Type: application/vnd.docker.raw-stream\r\n\r\nx",
        )
        .unwrap();
        assert_eq!((head.status, head.multiplexed, start), (200, false, 68));
        let (head, _) = parse_head(
            b"HTTP/1.0 200 OK\r\nContent-Type: application/vnd.docker.multiplexed-stream\r\n\r\n",
        )
        .unwrap();
        assert!(head.multiplexed);
        assert!(parse_head(b"HTTP/1.0 200 OK\r\n").is_none());
        assert_eq!(classify(404), Err(Failed::Again));
        assert_eq!(classify(400), Err(Failed::Refused));
        assert_eq!(classify(501), Err(Failed::Refused));
        assert_eq!(classify(500), Err(Failed::Again));
    }

    /// A fake Docker socket that answers every request with `answer`, and records each request line.
    struct Scratch(std::path::PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn serve(
        answer: Vec<u8>,
    ) -> (
        Scratch,
        String,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use std::io::{BufRead as _, Write as _};
        let dir = Scratch(std::env::temp_dir().join(format!("orbit-dl-{}", uuid::Uuid::new_v4())));
        std::fs::create_dir_all(&dir.0).unwrap();
        let socket = dir.0.join("docker.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut first = String::new();
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                reader.read_line(&mut first).unwrap();
                log.lock().unwrap().push(first.trim().to_owned());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                let _ = stream.write_all(&answer);
            }
        });
        (dir, socket.display().to_string(), seen)
    }

    fn multiplexed(lines: &[(u8, &str)]) -> Vec<u8> {
        let mut out =
            b"HTTP/1.0 200 OK\r\nContent-Type: application/vnd.docker.multiplexed-stream\r\n\r\n"
                .to_vec();
        for (stream, text) in lines {
            out.extend_from_slice(&[*stream, 0, 0, 0]);
            out.extend_from_slice(&u32::try_from(text.len()).unwrap().to_be_bytes());
            out.extend_from_slice(text.as_bytes());
        }
        out
    }

    #[test]
    fn a_tail_keeps_the_newest_lines_within_the_budget() {
        let answer = multiplexed(&[
            (1, "2026-09-25T10:15:01Z one\n"),
            (2, "2026-09-25T10:15:02Z two\n"),
            (1, "2026-09-25T10:15:03Z three\n"),
        ]);
        let (_dir, socket, seen) = serve(answer);
        let all = read_tail(
            &socket,
            "orbit-process-7-redis",
            3,
            1024,
            1 << 20,
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(
            texts(&all),
            [
                "2026-09-25T10:15:01Z one",
                "2026-09-25T10:15:02Z two",
                "2026-09-25T10:15:03Z three"
            ]
        );
        assert_eq!(
            seen.lock().unwrap()[0],
            "GET /containers/orbit-process-7-redis/logs?stdout=1&stderr=1&timestamps=1&tail=3 HTTP/1.0"
        );
        let newest = read_tail(
            &socket,
            "orbit-process-7-redis",
            3,
            1024,
            60,
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(
            texts(&newest),
            ["2026-09-25T10:15:02Z two", "2026-09-25T10:15:03Z three"]
        );
    }

    #[test]
    fn a_missing_container_or_a_refused_read_is_told_apart() {
        let (_dir, socket, _) = serve(b"HTTP/1.0 404 Not Found\r\n\r\n{}".to_vec());
        assert_eq!(
            read_tail(&socket, "x", 1, 1024, 1024, Duration::from_secs(5)),
            Err(Failed::Again)
        );
        let (_dir, socket, _) = serve(b"HTTP/1.0 501 Not Implemented\r\n\r\n{}".to_vec());
        assert_eq!(
            read_tail(&socket, "x", 1, 1024, 1024, Duration::from_secs(5)),
            Err(Failed::Refused)
        );
    }

    #[tokio::test]
    async fn a_stream_sends_the_first_lines_then_only_newer_lines_and_ends_for_a_foreign_container()
    {
        use super::super::limits::{StreamQueue, agent_bucket};
        use std::sync::Arc;
        let answer = multiplexed(&[
            (1, "2026-09-25T10:15:01Z alpha\n"),
            (2, "2026-09-25T10:15:02Z DB_PASSWORD=hunter2hunter2\n"),
        ]);
        let (_dir, socket, seen) = serve(answer);
        let queue = Arc::new(StreamQueue::new("a".repeat(32), agent_bucket()));
        let mut sink = LineSink::new(queue.clone(), 10);
        let looks = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let counter = looks.clone();
        let result = run_with(&socket, "orbit-process-7-redis", &mut sink, move |_| {
            // Owned and running once, then another owner's container takes the name.
            if counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                Ok(Seen::Owned { running: true })
            } else {
                Ok(Seen::Foreign)
            }
        })
        .await;
        assert_eq!(result, Err(Unavailable("container name or labels")));
        let requests = seen.lock().unwrap().clone();
        assert!(requests[0].contains("&tail=10 "), "{requests:?}");
        // The follow starts at the newest line's second, and lines at or before it are not sent again.
        assert!(
            requests[1].contains("&follow=1&since=1790331302 "),
            "{requests:?}"
        );
        let flush = queue.flush(tokio::time::Instant::now()).unwrap();
        let text = format!("{:?}", flush.frames);
        assert!(!text.contains("hunter2"), "{text}");
        assert_eq!(text.matches("alpha").count(), 1, "{text}");
    }
}
