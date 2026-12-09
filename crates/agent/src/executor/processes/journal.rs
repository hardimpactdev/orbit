//! The one-shot read of `process.logs`: a unit's newest journal entries through `journalctl`,
//! each entry cut by one rule, and the whole read stopped after a byte limit.
//!
//! Ported from the old Orbit agent, `apps/agent/src/logs/journalctl.rs` (`read_newest`,
//! `newest_cut`, `next_line`, `EntryCut`). The live follow in `executor/logs/journal.rs` shares
//! [`EntryCut`].

use std::{
    io::BufRead,
    process::Stdio,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// systemd's `journalctl`, present on every supported Ubuntu node.
pub const JOURNALCTL: &str = "/usr/bin/journalctl";
/// How long one `journalctl` read may take before the agent kills it and fails the read.
/// Stays below the Gateway's 30-second `process.logs` order timeout.
pub const READ_TIMEOUT: Duration = Duration::from_secs(25);
/// One text format for bounded journal reads.
pub const TEXT_FORMAT: [&str; 2] = ["--output=short-iso", "--utc"];
/// The most bytes of lines one entry makes, indent included.
pub const MAX_ENTRY_TEXT_BYTES: usize = 256 * 1024;
pub const MESSAGE_CUT: &str = "[orbit] message cut at 256 KiB";
/// The most bytes of one printed line the agent keeps. The rest of a longer line is counted but
/// not kept, so a huge message cannot exhaust memory.
pub const MAX_LINE_READ: usize = 2 * MAX_ENTRY_TEXT_BYTES;
const READ_BUFFER: usize = 64 * 1024;

/// The unit's newest `lines` entries, newest first, each cut by [`EntryCut`], and stopped after
/// `max_bytes` bytes or [`READ_TIMEOUT`]. `command` starts `journalctl` (on the node, or in a
/// container through `incus exec`); this adds the read's own arguments. `journalctl` is stopped at
/// the limit, so the node does bounded work however long an entry is. Its exit status does not
/// count: a read that stopped early killed it.
pub fn read_newest_with(
    command: std::process::Command,
    unit: &str,
    lines: usize,
    max_bytes: usize,
) -> std::io::Result<Vec<u8>> {
    read_newest_within(command, unit, lines, max_bytes, READ_TIMEOUT)
}

/// [`read_newest_with`] with an explicit wall-clock `timeout`. If `journalctl` (or `incus exec`)
/// does not finish within `timeout`, the child is killed and `ErrorKind::TimedOut` is returned.
pub fn read_newest_within(
    mut command: std::process::Command,
    unit: &str,
    lines: usize,
    max_bytes: usize,
    timeout: Duration,
) -> std::io::Result<Vec<u8>> {
    let mut child = command
        .args(newest_args(unit, lines))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("journalctl has no output pipe"))?;
    let child = Arc::new(Mutex::new(Some(child)));
    let done = Arc::new((Mutex::new(false), Condvar::new()));
    let timed_out = Arc::new(AtomicBool::new(false));
    let watchdog = {
        let child = Arc::clone(&child);
        let done = Arc::clone(&done);
        let timed_out = Arc::clone(&timed_out);
        std::thread::spawn(move || {
            let (lock, cv) = &*done;
            let mut finished = lock.lock().expect("journalctl watchdog lock poisoned");
            let deadline = Instant::now() + timeout;
            while !*finished {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                let (guard, wait) = cv
                    .wait_timeout(finished, rem)
                    .expect("journalctl watchdog lock poisoned");
                finished = guard;
                if wait.timed_out() {
                    break;
                }
            }
            if !*finished {
                timed_out.store(true, Ordering::SeqCst);
                if let Some(c) = child
                    .lock()
                    .expect("journalctl child lock poisoned")
                    .as_mut()
                {
                    let _ = c.kill();
                }
            }
        })
    };
    let output = newest_cut(
        std::io::BufReader::with_capacity(READ_BUFFER, stdout),
        max_bytes,
    );
    {
        let (lock, cv) = &*done;
        *lock.lock().expect("journalctl watchdog lock poisoned") = true;
        cv.notify_one();
    }
    let _ = watchdog.join();
    if let Some(mut c) = child.lock().expect("journalctl child lock poisoned").take() {
        let _ = c.kill();
        let _ = c.wait();
    }
    if timed_out.load(Ordering::SeqCst) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("journalctl did not finish within {}s", timeout.as_secs()),
        ));
    }
    output
}

/// Arguments shared by the host and the Incus exec journal readers.
pub fn newest_args(unit: &str, lines: usize) -> [String; 7] {
    [
        "--no-pager".into(),
        "--quiet".into(),
        format!("--unit={unit}"),
        "--reverse".into(),
        format!("--lines={lines}"),
        TEXT_FORMAT[0].into(),
        TEXT_FORMAT[1].into(),
    ]
}

/// Cuts journalctl's printed lines by [`EntryCut`] into newline-ended lines, and stops after
/// `max_bytes` bytes.
pub fn newest_cut<R: BufRead>(mut reader: R, max_bytes: usize) -> std::io::Result<Vec<u8>> {
    let mut cut = EntryCut::default();
    let mut lines = Vec::new();
    let mut output = Vec::new();
    while let Some(line) = next_line(&mut reader)? {
        cut.push(&line, &mut lines);
        for line in lines.drain(..) {
            output.extend_from_slice(line.as_bytes());
            output.push(b'\n');
            if output.len() >= max_bytes {
                output.truncate(max_bytes);
                return Ok(output);
            }
        }
    }
    Ok(output)
}

/// One printed line: at most [`MAX_LINE_READ`] bytes kept, and its full length.
pub struct Line {
    pub kept: Vec<u8>,
    pub len: usize,
}

impl Line {
    /// journalctl indents each further line of a message, so only an entry's first line starts
    /// with something other than a space.
    pub fn continues(&self) -> bool {
        self.kept.first() == Some(&b' ')
    }
}

/// Reads one printed line with a bounded buffer.
fn next_line<R: BufRead>(reader: &mut R) -> std::io::Result<Option<Line>> {
    let mut line = Line {
        kept: Vec::new(),
        len: 0,
    };
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok((line.len > 0).then_some(line));
        }
        let (piece, used, complete) = match available.iter().position(|b| *b == b'\n') {
            Some(end) => (&available[..end], end + 1, true),
            None => (available, available.len(), false),
        };
        let room = MAX_LINE_READ.saturating_sub(line.kept.len());
        line.kept.extend_from_slice(&piece[..piece.len().min(room)]);
        line.len += piece.len();
        reader.consume(used);
        if complete {
            return Ok(Some(line));
        }
    }
}

/// Cuts each entry: it counts bytes, indent included, keeps the first line, and stops at the
/// first further line that would take the entry past 256 KiB. A first line whose message is
/// longer than 256 KiB is cut there, before a character rather than inside one. A cut entry
/// ends with [`MESSAGE_CUT`], indented to the message column.
#[derive(Debug, Default)]
pub struct EntryCut {
    used: usize,
    indent: usize,
    /// The current entry was cut, so it takes no more lines.
    pub cut: bool,
}

impl EntryCut {
    pub fn push(&mut self, line: &Line, out: &mut Vec<String>) {
        if line.continues() {
            if self.cut {
                return;
            }
            if self.used + line.len > MAX_ENTRY_TEXT_BYTES {
                self.mark_cut(out);
                return;
            }
            self.used += line.len;
            out.push(text(&line.kept));
            return;
        }
        let kept = &line.kept;
        // The message starts after the first `: `.
        let message = kept
            .windows(2)
            .position(|pair| pair == b": ")
            .map(|colon| colon + 2);
        // One column for each character of the prefix.
        self.indent = message.map_or(0, |start| {
            kept[..start].iter().filter(|b| **b & 0xc0 != 0x80).count()
        });
        self.used = line.len;
        self.cut = false;
        match message {
            Some(start) if line.len - start > MAX_ENTRY_TEXT_BYTES => {
                let mut keep = MAX_ENTRY_TEXT_BYTES.min(kept.len() - start);
                while keep > 0 && kept.get(start + keep).is_some_and(|b| b & 0xc0 == 0x80) {
                    keep -= 1;
                }
                out.push(text(&kept[..start + keep]));
                self.mark_cut(out);
            }
            _ => out.push(text(kept)),
        }
    }

    fn mark_cut(&mut self, out: &mut Vec<String>) {
        out.push(format!("{}{MESSAGE_CUT}", " ".repeat(self.indent)));
        self.cut = true;
    }
}

/// journalctl prints valid UTF-8; a line cut at [`MAX_LINE_READ`] may end inside a character.
fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(test)]
mod tests {
    //! Ported from the old agent's `journalctl.rs` tests and fixtures.
    use super::*;

    fn cut_all(input: &[u8]) -> Vec<String> {
        let mut reader = input;
        let mut cut = EntryCut::default();
        let mut out = Vec::new();
        while let Some(line) = next_line(&mut reader).unwrap() {
            assert!(line.kept.len() <= MAX_LINE_READ, "{}", line.kept.len());
            cut.push(&line, &mut out);
        }
        out
    }

    fn fixture(text: &str) -> Vec<String> {
        text.lines().map(str::to_owned).collect()
    }

    /// The fixtures hold the lines the old one-shot read printed for the same input.
    #[test]
    fn cuts_entries_as_the_one_shot_read_does() {
        // A 400 KB message of 400 lines, between two ordinary entries.
        let prefix = "2026-09-25T19:05:31+00:00 beast lvtbig[2773152]: ";
        let indent = " ".repeat(prefix.len());
        let older = "2026-09-25T19:05:30+00:00 beast lvtbig[2773152]: older";
        let newer = "2026-09-25T19:05:32+00:00 beast lvtbig[2773152]: newer";
        let mut input = format!("{older}\n");
        for i in 0..400 {
            let lead = if i == 0 { prefix } else { &indent };
            input.push_str(&format!("{lead}part {i:03} {}\n", "q".repeat(1000)));
        }
        input.push_str(&format!("{newer}\n"));
        let cut = fixture(include_str!("fixtures/journalctl_cut_message.txt"));
        assert_eq!(cut.len(), 248);
        assert_eq!(cut.last().unwrap().trim_start(), MESSAGE_CUT);
        let expected: Vec<String> = [vec![older.to_owned()], cut, vec![newer.to_owned()]].concat();
        assert_eq!(cut_all(input.as_bytes()), expected);

        // A message of one 300 KB line. Its cut falls inside a two-byte character, so the line
        // ends one byte earlier.
        let line = format!(
            "2026-09-25T10:15:02+00:00 beast lvtbig[7]: a{}\n",
            "\u{e9}".repeat(150_000)
        );
        let expected = fixture(include_str!("fixtures/journalctl_cut_line.txt"));
        assert_eq!(cut_all(line.as_bytes()), expected);

        // A 40 KB message of 40 lines, as journalctl printed it, stays whole.
        let whole = include_str!("fixtures/journalctl_large_message.txt");
        assert_eq!(cut_all(whole.as_bytes()), fixture(whole));

        // A further line that would pass 256 KiB is not kept; the marker lines up with the
        // message column, one column per character.
        let prefix = "2026-09-25T10:15:02+00:00 b\u{eb}ast queue[7]: ";
        let input = format!(
            "{prefix}a\n{indent}{long}\n2026-09-25T10:15:03+00:00 b\u{eb}ast queue[7]: next\n",
            indent = " ".repeat(prefix.chars().count()),
            long = "y".repeat(300_000)
        );
        assert_eq!(
            cut_all(input.as_bytes()),
            [
                format!("{prefix}a"),
                format!("{}{MESSAGE_CUT}", " ".repeat(prefix.chars().count())),
                "2026-09-25T10:15:03+00:00 b\u{eb}ast queue[7]: next".to_owned(),
            ]
        );
    }

    /// The one-shot read stops after its byte limit, keeps the entry cut, and writes newest
    /// first.
    #[test]
    fn the_one_shot_read_stops_at_its_byte_limit_and_cuts_huge_entries() {
        let newest = "2026-09-25T10:00:03+00:00 host web[7]: newest";
        let older = format!(
            "2026-09-25T10:00:02+00:00 host web[7]: {}\n",
            "0".repeat(100)
        );
        let endless = format!("{newest}\n{}", older.repeat(50_000));
        let limit = 4 * 1024 * 1024;
        let output = newest_cut(endless.as_bytes(), limit).unwrap();
        assert_eq!(output.len(), limit);
        assert!(output.starts_with(format!("{newest}\n{older}").as_bytes()));

        // A message of a million short lines, between two ordinary entries.
        let indent = " ".repeat(39);
        let mut huge = "2026-09-25T10:00:03+00:00 host web[7]: newer\n".to_owned();
        huge.push_str("2026-09-25T10:00:02+00:00 host web[7]: huge 0\n");
        for i in 1..1_000_000 {
            huge.push_str(&format!("{indent}{i}\n"));
        }
        huge.push_str("2026-09-25T10:00:01+00:00 host web[7]: older\n");
        let output = String::from_utf8(newest_cut(huge.as_bytes(), limit).unwrap()).unwrap();
        let lines: Vec<&str> = output.lines().collect();
        assert!(output.len() < 270_000);
        assert_eq!(lines[2], format!("{indent}1"));
        assert_eq!(lines[lines.len() - 2], format!("{indent}{MESSAGE_CUT}"));
        assert_eq!(
            lines[lines.len() - 1],
            "2026-09-25T10:00:01+00:00 host web[7]: older"
        );
    }

    /// A 4 MiB message of a million short lines is cut at 256 KiB with bounded memory.
    #[test]
    fn a_4_mib_message_is_cut_at_256_kib_with_bounded_memory() {
        let prefix = "2026-09-25T10:15:02+00:00 orbit-e2e-app-dev big[7]: ";
        let indent = " ".repeat(prefix.len());
        let after = "2026-09-25T10:15:03+00:00 orbit-e2e-app-dev big[7]: after";
        let mut input = format!("{prefix}0\n");
        for i in 1..1_000_000 {
            input.push_str(&format!("{indent}{i}\n"));
        }
        input.push_str(&format!("{after}\n"));
        let out = cut_all(input.as_bytes());
        assert_eq!(out[0], format!("{prefix}0"));
        assert_eq!(out[1], format!("{indent}1"));
        assert_eq!(out[out.len() - 2], format!("{indent}{MESSAGE_CUT}"));
        assert_eq!(out[out.len() - 1], after);
        let kept: usize = out[..out.len() - 2].iter().map(String::len).sum();
        assert!(kept <= MAX_ENTRY_TEXT_BYTES, "{kept}");
        assert!(kept > MAX_ENTRY_TEXT_BYTES - 100, "{kept}");

        // The same 4 MiB as one line: 512 KiB of it is kept and 256 KiB of the message sent.
        let input = format!("{prefix}{}\n{after}\n", "x".repeat(4 << 20));
        let out = cut_all(input.as_bytes());
        assert_eq!(
            out,
            [
                format!("{prefix}{}", "x".repeat(MAX_ENTRY_TEXT_BYTES)),
                format!("{indent}{MESSAGE_CUT}"),
                after.to_owned(),
            ]
        );
    }

    #[test]
    fn hanging_journalctl_times_out_and_kills_child() {
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", "exec sleep 60", "--"]);
        let started = Instant::now();
        let err = read_newest_within(cmd, "test.service", 10, 4096, Duration::from_millis(150))
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut, "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "hanging journalctl took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn fast_journalctl_returns_output_before_timeout() {
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args([
            "-c",
            "printf '2026-12-08T00:00:00+00:00 host web[1]: ok\\n'",
            "--",
        ]);
        let out =
            read_newest_within(cmd, "test.service", 10, 4096, Duration::from_secs(5)).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "2026-12-08T00:00:00+00:00 host web[1]: ok\n"
        );
    }
}
