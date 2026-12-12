//! A docker Process's output through the Docker Engine API on its unix socket: the one-shot read of `process.logs` and
//! the live follow of a `docker` stream.
//!
use std::collections::VecDeque;
use std::time::Duration;

use chrono::{DateTime, FixedOffset, Utc};
use futures::TryStreamExt as _;
use orbit_docker::{Client, ContainerMeta, Logs, SOCKET};

use super::laravel::Unavailable;
use super::limits::{LineSink, MAX_LINE_BYTES, cut_continued_line, line_text};
use crate::executor::processes::docker::process_owner;

/// The pause before a missing or stopped container is read again.
pub const RETRY: Duration = Duration::from_secs(2);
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

/// Splits `2026-09-25T10:15:02.123456789Z message` into its time and message.
pub fn split_timestamp(line: &str) -> (Option<DateTime<FixedOffset>>, &str) {
    let (stamp, message) = line.split_once(' ').unwrap_or((line, ""));
    match DateTime::parse_from_rfc3339(stamp) {
        Ok(at) => (Some(at), message),
        Err(_) => (None, line),
    }
}

/// Why a read ended without its body.
#[derive(Debug, PartialEq, Eq)]
pub enum Failed {
    Refused,
    Again,
}

fn classify(failure: orbit_docker::Failure) -> Failed {
    match failure.status {
        Some(501 | 400..=403 | 405..=499) => Failed::Refused,
        _ => Failed::Again,
    }
}

async fn read(
    client: &Client,
    container: &str,
    mode: Logs,
    max: usize,
    mut line: impl FnMut(Piece),
) -> Result<(), Failed> {
    let frames = client.logs(container, mode);
    futures::pin_mut!(frames);
    let mut splitter = LineSplitter::new(max);
    let mut lines = Vec::new();
    while let Some(frame) = frames.try_next().await.map_err(classify)? {
        splitter.push(usize::from(frame.stderr), &frame.message, &mut lines);
        lines.drain(..).for_each(&mut line);
    }
    splitter.finish(&mut lines);
    lines.into_iter().for_each(line);
    Ok(())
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
            let client = Client::new(socket, timeout).map_err(classify)?;
            let mut kept = VecDeque::new();
            let mut bytes = 0;
            read(&client, container, Logs::Tail(lines), max, |piece| {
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

impl Seen {
    fn from_inspection(found: Option<&ContainerMeta>, process_id: u64) -> Self {
        match found {
            None => Self::Missing,
            Some(found) if process_owner(found) == Some(&process_id.to_string()) => Self::Owned {
                running: found.status == "running",
            },
            Some(_) => Self::Foreign,
        }
    }
}

/// Runs a `docker` source until it cannot be read. A missing or stopped container is read again every 2 seconds; the
/// Gateway's list bounds how long. Following resumes after the last line sent.
pub async fn run(
    container: String,
    process_id: u64,
    sink: &mut LineSink,
) -> Result<(), Unavailable> {
    run_with(SOCKET, &container, process_id, sink, |name| {
        orbit_docker::reconcile::run(Duration::from_secs(10), async |client| {
            client.inspect(name).await
        })
    })
    .await
}

/// [`run`] against `socket`, with a blocking Docker inspection off the async threads.
async fn run_with(
    socket: &str,
    container: &str,
    process_id: u64,
    sink: &mut LineSink,
    inspect: impl Fn(&str) -> Result<Option<ContainerMeta>, orbit_docker::Failure>
    + Clone
    + Send
    + 'static,
) -> Result<(), Unavailable> {
    let client =
        Client::new(socket, Duration::from_secs(30)).map_err(|_| Unavailable("docker logs"))?;
    let mut again = false;
    let mut last: Option<DateTime<FixedOffset>> = None;
    loop {
        if again {
            tokio::time::sleep(RETRY).await;
        }
        again = true;
        let name = container.to_owned();
        let inspect = inspect.clone();
        let seen = tokio::task::spawn_blocking(move || {
            inspect(&name).map(|found| Seen::from_inspection(found.as_ref(), process_id))
        })
        .await;
        let running = match seen {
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
                read(
                    &client,
                    container,
                    Logs::Tail(sink.lines()),
                    MAX_LINE_BYTES,
                    |piece| {
                        let (at, text) = split_timestamp(&piece.text);
                        newest = at.or(newest);
                        batch.push(stream_text(text, piece.cut));
                    },
                )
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
            read(
                &client,
                container,
                Logs::Follow(after.timestamp()),
                MAX_LINE_BYTES,
                |piece| {
                    let (at, text) = split_timestamp(&piece.text);
                    if at.is_some_and(|at| at <= after) {
                        return;
                    }
                    if let Some(at) = at {
                        last = Some(at.max(last.unwrap_or(at)));
                    }
                    sink.line(&stream_text(text, piece.cut));
                },
            )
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

    use crate::executor::processes::docker::{KIND, MANAGED, PROCESS_ID};

    fn inspected(kind: &str, owner: &str) -> ContainerMeta {
        ContainerMeta {
            labels: [(MANAGED, "true"), (KIND, kind), (PROCESS_ID, owner)]
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
                .into(),
            status: "running".into(),
            ..Default::default()
        }
    }

    #[test]
    fn follow_requires_the_managed_process_kind_and_exact_owner() {
        for kind in ["process", "process-confined"] {
            let mut found = inspected(kind, "7");
            assert_eq!(
                Seen::from_inspection(Some(&found), 7),
                Seen::Owned { running: true }
            );
            assert_eq!(Seen::from_inspection(Some(&found), 8), Seen::Foreign);
            found.status = "exited".into();
            assert_eq!(
                Seen::from_inspection(Some(&found), 7),
                Seen::Owned { running: false }
            );
        }
        let mut foreign = inspected("database", "7");
        assert_eq!(Seen::from_inspection(Some(&foreign), 7), Seen::Foreign);
        foreign = inspected("process-confined", "7");
        foreign.labels.insert(MANAGED.into(), "false".into());
        assert_eq!(Seen::from_inspection(Some(&foreign), 7), Seen::Foreign);
        for key in [MANAGED, KIND, PROCESS_ID] {
            let mut incomplete = inspected("process-confined", "7");
            incomplete.labels.remove(key);
            assert_eq!(Seen::from_inspection(Some(&incomplete), 7), Seen::Foreign);
        }
        assert_eq!(Seen::from_inspection(None, 7), Seen::Missing);
    }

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
    fn timestamps_are_split_from_the_message() {
        let (at, text) = split_timestamp("2026-09-25T10:15:02.123456789Z hello world");
        assert_eq!(text, "hello world");
        assert_eq!(at.unwrap().timestamp(), 1_790_331_302);
        assert_eq!(split_timestamp("no timestamp").1, "no timestamp");
        assert_eq!(split_timestamp("2026-09-25T10:15:02Z").1, "");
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
            b"HTTP/1.1 200 OK\r\nContent-Type: application/vnd.docker.multiplexed-stream\r\nConnection: close\r\n\r\n"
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
        let request = seen.lock().unwrap()[0].clone();
        assert!(request.contains("/containers/orbit-process-7-redis/logs?"));
        assert!(request.contains("tail=3"));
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
        let (_dir, socket, _) =
            serve(b"HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\n\r\n{}".to_vec());
        assert_eq!(
            read_tail(&socket, "x", 1, 1024, 1024, Duration::from_secs(5)),
            Err(Failed::Again)
        );
        let (_dir, socket, _) =
            serve(b"HTTP/1.1 501 Not Implemented\r\nContent-Length: 2\r\n\r\n{}".to_vec());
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
        let result = run_with(&socket, "orbit-process-7-redis", 7, &mut sink, move |_| {
            // Owned and running once, then another owner's container takes the name.
            let owner = if counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                "7"
            } else {
                "8"
            };
            Ok(Some(inspected("process-confined", owner)))
        })
        .await;
        assert_eq!(result, Err(Unavailable("container name or labels")));
        let requests = seen.lock().unwrap().clone();
        assert!(requests[0].contains("tail=10"), "{requests:?}");
        // The follow starts at the newest line's second, and lines at or before it are not sent again.
        assert!(
            requests[1].contains("follow=true") && requests[1].contains("since=1790331302"),
            "{requests:?}"
        );
        let flush = queue.flush(tokio::time::Instant::now()).unwrap();
        let text = format!("{:?}", flush.frames);
        assert!(!text.contains("hunter2"), "{text}");
        assert_eq!(text.matches("alpha").count(), 1, "{text}");
    }
}
