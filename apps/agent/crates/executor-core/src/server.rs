//! The executor's own Unix socket and its connection threads.
//!
//! Each connection is checked as a caller first. An allowed caller sends one order; the executor writes an
//! `accepted` line at once and then one result line, and closes the connection.

use std::fs;
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, FileTypeExt as _, PermissionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::json;

use crate::action::Enabled;
use crate::caller::{self, Policy};
use crate::executor::{Executor, Run, StateRefusal};
use crate::ids::NodeId;
use crate::order::{self, Checks, PinnedKeys, MAX_ORDER_BYTES};
use crate::receipt::Line;

/// The socket's path on a Node.
pub const SOCKET_PATH: &str = "/run/orbit-executor.sock";

/// How many connections the executor serves at once: the observer keeps at most 64 orders in flight.
pub const MAX_CONNECTIONS: usize = 64;

/// How long a caller may take to send its whole order.
pub const READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Writes one log line to the executor's journal (its standard error under systemd).
pub type Log = fn(&str);

/// What every connection is checked against.
#[derive(Debug)]
pub struct Settings {
    /// Who may connect.
    pub policy: Policy,
    /// The Gateway's pinned keys.
    pub keys: PinnedKeys,
    /// The families this Node enables.
    pub enabled: Enabled,
    /// This Node's id.
    pub node: NodeId,
}

/// Binds the socket at `path` with mode `0660`, owned by root and the relay group when one is given.
///
/// The socket is never reachable with wider rights: it is bound inside a new directory of mode `0700` beside
/// `path`, given its mode and group there, and only then renamed into place. The rename replaces a stale
/// socket of an earlier run; any other file at `path` is an error.
///
/// # Errors
///
/// Returns the I/O error of the directory, bind, chmod, chown or rename that failed.
pub fn bind(path: &Path, relay_gid: Option<u32>) -> io::Result<UnixListener> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => {}
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "a non-socket file holds the socket path",
            ))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "the socket path has no folder")
    })?;
    let private = parent.join(format!(".orbit-executor-bind.{}", std::process::id()));
    if fs::symlink_metadata(&private).is_ok() {
        fs::remove_dir_all(&private)?;
    }
    fs::DirBuilder::new().mode(0o700).create(&private)?;
    let staged = private.join("socket");
    let bound =
        stage(&staged, relay_gid).and_then(|listener| fs::rename(&staged, path).map(|()| listener));
    // The folder is empty after the rename; after a failure its leftover socket goes with it.
    let removed = fs::remove_dir_all(&private);
    let listener = bound?;
    removed?;
    Ok(listener)
}

fn stage(staged: &Path, relay_gid: Option<u32>) -> io::Result<UnixListener> {
    let listener = UnixListener::bind(staged)?;
    fs::set_permissions(staged, fs::Permissions::from_mode(0o660))?;
    if let Some(gid) = relay_gid {
        // Root keeps ownership; the relay group gets connect rights, and the kernel refuses every other user.
        rustix::fs::chown(staged, None, Some(rustix::fs::Gid::from_raw(gid)))?;
    }
    Ok(listener)
}

/// Reads one order: bytes up to the first newline, at most `MAX_ORDER_BYTES + 1` of them, within `total`
/// for the whole order, however the caller spreads its bytes.
///
/// # Errors
///
/// Returns [`io::ErrorKind::TimedOut`] when `total` passes first, and any read error.
pub fn read_order(mut stream: &UnixStream, total: Duration) -> io::Result<Vec<u8>> {
    let deadline = Instant::now() + total;
    let mut wire = Vec::new();
    let mut chunk = [0_u8; 1024];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the order did not arrive in time",
            ));
        }
        stream.set_read_timeout(Some(left))?;
        let read = match stream.read(&mut chunk) {
            Ok(read) => read,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the order did not arrive in time",
                ))
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let bytes = chunk.get(..read).unwrap_or_default();
        if let Some(end) = bytes.iter().position(|byte| *byte == b'\n') {
            wire.extend_from_slice(bytes.get(..end).unwrap_or_default());
            return Ok(wire);
        }
        wire.extend_from_slice(bytes);
        if read == 0 || wire.len() > MAX_ORDER_BYTES {
            return Ok(wire);
        }
    }
}

/// The current time in Unix milliseconds.
///
/// # Panics
///
/// Panics when the clock is before 1970 or past the year 584 million, which no Node runs.
pub fn now_ms() -> u64 {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after 1970");
    u64::try_from(since.as_millis()).expect("milliseconds since 1970 fit u64")
}

/// Serves connections for the life of the process, one thread per connection, at most 64 at once.
///
/// # Panics
///
/// A connection thread panics when a lock of the executor's state is poisoned; the binary aborts on any panic.
pub fn serve<R: Run + 'static>(
    listener: &UnixListener,
    settings: &Arc<Settings>,
    executor: &Arc<Executor<R>>,
    log: Log,
) {
    let active = Arc::new(AtomicUsize::new(0));
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(stream) => stream,
            Err(error) => {
                log(&format!("accept failed: {error}"));
                continue;
            }
        };
        if active.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
            active.fetch_sub(1, Ordering::SeqCst);
            log("refused connection: more than 64 at once");
            continue;
        }
        let (settings, executor, slot) = (
            Arc::clone(settings),
            Arc::clone(executor),
            Arc::clone(&active),
        );
        let spawned = thread::Builder::new()
            .name("order".to_owned())
            .spawn(move || {
                connection(&stream, &settings, &executor, log);
                slot.fetch_sub(1, Ordering::SeqCst);
            });
        if let Err(error) = spawned {
            active.fetch_sub(1, Ordering::SeqCst);
            log(&format!("connection thread failed to start: {error}"));
        }
    }
}

/// Handles one connection: the caller check, the order checks, the action and the reply.
///
/// # Panics
///
/// Panics when a lock of the executor's state is poisoned, which is fatal.
pub fn connection<R: Run>(
    stream: &UnixStream,
    settings: &Settings,
    executor: &Executor<R>,
    log: Log,
) {
    let peer = match caller::identify(stream) {
        Ok(peer) => peer,
        Err(refusal) => {
            log(&format!("refused caller: {}: {refusal}", refusal.code()));
            return;
        }
    };
    let caller = match settings.policy.admit(&peer) {
        Ok(caller) => caller,
        Err(refusal) => {
            log(&format!(
                "refused caller uid={} pid={} cgroup={:?}: {}",
                peer.uid,
                peer.pid,
                peer.cgroup,
                refusal.code()
            ));
            return;
        }
    };
    if let Err(error) = answer(stream, settings, executor, log, caller) {
        log(&format!(
            "connection from {caller:?} pid={} failed: {error}",
            peer.pid
        ));
    }
}

fn answer<R: Run>(
    stream: &UnixStream,
    settings: &Settings,
    executor: &Executor<R>,
    log: Log,
    caller: caller::Caller,
) -> io::Result<()> {
    let wire = read_order(stream, READ_TIMEOUT)?;
    let mut out = stream;
    writeln!(out, "{}", json!({ "status": "accepted" }))?;
    let now = now_ms();
    let from = format!("{caller:?}");
    let line = match verify(&wire, settings, executor, now, log, &from) {
        Err(refused) => *refused,
        Ok(verified) => run_line(executor, &verified, now, log, &from),
    };
    let text = serde_json::to_string(&line)
        .or_else(|error| {
            log(&format!("result line not encoded: {error}"));
            serde_json::to_string(&line.unencodable(now))
        })
        .map_err(io::Error::other)?;
    writeln!(out, "{text}")
}

/// Runs every stateless check of one order, the target included. A refusal comes back as its result line, ready to send.
///
/// # Errors
///
/// The refusal's result line: `{"status":"refused","reason":…,"node_clock_ms":…}`.
pub fn verify<R: Run>(
    wire: &[u8],
    settings: &Settings,
    executor: &Executor<R>,
    now: u64,
    log: Log,
    from: &str,
) -> Result<order::VerifiedOrder, Box<Line>> {
    let checks = Checks {
        keys: &settings.keys,
        enabled: &settings.enabled,
        node: &settings.node,
    };
    order::check_with_target(wire, &checks, now, |action, target| {
        executor.target_exists(action, target)
    })
    .map_err(|refusal| {
        log(&format!("refused order from {from}: {}", refusal.code()));
        Box::new(Line::refused(refusal.code(), now))
    })
}

/// Runs one verified order through the executor's state (nonce, done record, target lock) and returns its result line:
/// the result, the stored first result of a repeat, or a state refusal. The socket and the NATS bus send the same line.
pub fn run_line<R: Run>(
    executor: &Executor<R>,
    verified: &order::VerifiedOrder,
    now: u64,
    log: Log,
    from: &str,
) -> Line {
    match executor.handle(verified, now) {
        Ok(reply) => Line::ran(reply, now),
        Err(refusal) => {
            let first = match &refusal {
                StateRefusal::ReplayedNonce { first } => first.as_deref().cloned(),
                _ => None,
            };
            let line = Line::state_refused(refusal.code(), verified.operation(), first, now);
            log(&format!("refused order {} from {from}: {}{}", verified.operation(), refusal.code(), replay_suffix(&refusal, &line)));
            line
        }
    }
}

/// A replay's log line names the first result it carries, ` first=<status>`, or ` first=none` before that result exists, so the
/// log alone shows what the refused caller got back. Other refusals add nothing.
fn replay_suffix(refusal: &StateRefusal, line: &Line) -> String {
    match (refusal, line) {
        (StateRefusal::ReplayedNonce { .. }, Line::Refused(refused)) => format!(
            " first={}",
            match &refused.first {
                Some(Some(first)) => Line::Ran((**first).clone()).status(),
                _ => "none",
            }
        ),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_with_the_largest_output_that_fits_stays_under_the_reply_bound() {
        use crate::relay::{output_fits, MAX_OUTPUT_BYTES, MAX_REPLY_BYTES};
        // A quote encodes to two bytes, so this output is the worst case for escaping at the bound.
        let stdout = "\"".repeat((MAX_OUTPUT_BYTES - 2) / 2);
        assert!(output_fits(&stdout) && !output_fits(&format!("{stdout}\"")));
        let id = "a".repeat(128);
        let reply = crate::executor::Reply {
            operation: id.parse().expect("an operation"),
            action: crate::action::Action::IncusInstanceRead,
            target: id.parse().expect("a target"),
            outcome: crate::journal::Outcome::Output { stdout },
            repeat: true,
        };
        let value = Line::ran(reply, u64::MAX).to_value().expect("a reply");
        let line = format!("{value}\n");
        assert!(line.len() <= MAX_REPLY_BYTES, "{} bytes", line.len());
    }

    /// Runs every `ufw.ensure_rule` as applied with one change, and the step `fail` as `firewall.verify_failed`.
    struct Applies;

    impl Run for Applies {
        fn run(&self, order: &order::VerifiedOrder) -> crate::journal::Outcome {
            if order.operation().as_str().ends_with(":fail") {
                crate::journal::Outcome::failed("firewall.verify_failed")
            } else {
                crate::journal::Outcome::Applied { changes: 1 }
            }
        }
    }

    #[test]
    fn a_gateway_signed_order_runs_and_its_receipt_reads_back_as_the_shared_types() {
        use crate::journal::Outcome;
        use crate::receipt::Receipt;
        let key = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
        let settings = Settings {
            policy: Policy::production(None, std::path::PathBuf::from("/usr/local/bin/agent")),
            keys: PinnedKeys::parse(&base64::Engine::encode(&base64::engine::general_purpose::STANDARD, key.verifying_key().as_bytes()))
                .expect("key"),
            enabled: Enabled::parse("firewall\n").expect("families"),
            node: "7".parse().expect("node"),
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let (executor, _) = Executor::start(&dir.path().join("journal"), Applies, now_ms, |_| {}).expect("start");
        let rule = crate::ufw::RuleInput {
            action: "allow".to_owned(),
            port: "443".to_owned(),
            protocol: "tcp".to_owned(),
            source: "192.0.2.1".to_owned(),
            comment: "orbit".to_owned(),
            ensure: "present".to_owned(),
            retain: false,
            route: None,
            interface_in: None,
            interface_out: None,
            destination: None,
        };
        let payload = |step: &str, nonce: u8, expires_ms: u64| order::Payload {
            action: "ufw.ensure_rule".to_owned(),
            node: "7".parse().expect("node"),
            target: "7".parse().expect("target"),
            operation: format!("12:{step}").parse().expect("operation"),
            nonce: crate::ids::Nonce::from_bytes([nonce; 16]),
            expires_ms,
            power_check: order::PowerCheck::Default,
            input: rule.clone(),
        };
        // The NATS boundary: the line the executor publishes in its receipt, and the same type read back.
        let receipt = |line: Line| -> Line {
            let body = serde_json::to_string(&Receipt { node: "7".to_owned(), line: line.clone() }).expect("receipt");
            let back = serde_json::from_str::<Receipt>(&body).expect("reads").line;
            assert_eq!(back, line, "{body}");
            back
        };
        let answer = |wire: &str| match verify(wire.as_bytes(), &settings, &executor, now_ms(), |_| {}, "test") {
            Ok(verified) => run_line(&executor, &verified, now_ms(), |_| {}, "test"),
            Err(refused) => *refused,
        };
        let ran = |line: &Line| match line {
            Line::Ran(ran) => (ran.reply.operation.as_str().to_owned(), ran.reply.outcome.clone(), ran.reply.repeat),
            other => panic!("{other:?}"),
        };
        let reason = |line: &Line| match line {
            Line::Refused(refused) => refused.reason.clone(),
            other => panic!("{other:?}"),
        };

        let signed = payload("ensure-0", 1, now_ms() + 8_000);
        let wire = signed.sign(&key).expect("signs");
        // The Gateway's field order, without the default power check.
        let encoded = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, wire.split('.').next().expect("payload")).expect("b64");
        let text = String::from_utf8(encoded).expect("utf-8");
        assert!(text.starts_with(r#"{"action":"ufw.ensure_rule","node":"7","target":"7","operation":"12:ensure-0","nonce":"01010101010101010101010101010101","expires_ms":"#), "{text}");
        assert!(text.ends_with(r#","input":{"action":"allow","port":"443","protocol":"tcp","source":"192.0.2.1","comment":"orbit","ensure":"present","retain":false}}"#), "{text}");

        let applied = receipt(answer(&wire));
        assert_eq!(ran(&applied), ("12:ensure-0".to_owned(), Outcome::Applied { changes: 1 }, false));
        assert!(matches!(&applied, Line::Ran(ran) if ran.node_clock_ms.is_some()));
        // The same order again: a replay that carries the stored first result.
        let replayed = receipt(answer(&wire));
        let Line::Refused(refused) = &replayed else { panic!("{replayed:?}") };
        let Some(Some(first)) = &refused.first else { panic!("{replayed:?}") };
        assert_eq!((refused.reason.as_str(), &first.reply.outcome, first.node_clock_ms), ("replayed_nonce", &Outcome::Applied { changes: 1 }, None));
        // A new order for the same step answers the stored result as a repeat.
        let repeat = receipt(answer(&payload("ensure-0", 2, now_ms() + 8_000).sign(&key).expect("signs")));
        assert_eq!(ran(&repeat), ("12:ensure-0".to_owned(), Outcome::Applied { changes: 1 }, true));
        // A failure carries its code; an expired order is refused before it runs.
        let failed = receipt(answer(&payload("fail", 3, now_ms() + 8_000).sign(&key).expect("signs")));
        assert_eq!(ran(&failed).1, Outcome::failed("firewall.verify_failed"));
        let expired = receipt(answer(&payload("ensure-1", 4, now_ms() - 1).sign(&key).expect("signs")));
        assert!(matches!(&expired, Line::Refused(refused) if refused.reason == "expired" && refused.first.is_none()), "{expired:?}");
        // An order signed by another key is refused.
        let other = ed25519_dalek::SigningKey::from_bytes(&[8; 32]);
        let forged = receipt(answer(&payload("ensure-2", 5, now_ms() + 8_000).sign(&other).expect("signs")));
        assert_eq!(reason(&forged), "bad_signature");
        let too_far = receipt(answer(&payload("ensure-3", 6, now_ms() + order::MAX_EXPIRY_AHEAD_MS + 1_000).sign(&key).expect("signs")));
        assert_eq!(reason(&too_far), "expiry_too_far");
    }

    #[test]
    fn a_replay_log_line_names_the_first_result() {
        let replay = StateRefusal::ReplayedNonce { first: None };
        let operation: crate::ids::OperationId = "1:a".parse().expect("operation");
        let stored = crate::executor::Reply {
            operation: operation.clone(),
            action: crate::action::Action::ProofNoop,
            target: "7".parse().expect("target"),
            outcome: crate::journal::Outcome::Done,
            repeat: false,
        };
        assert_eq!(replay_suffix(&replay, &Line::state_refused("replayed_nonce", &operation, Some(stored.clone()), 1)), " first=done");
        assert_eq!(replay_suffix(&replay, &Line::state_refused("replayed_nonce", &operation, None, 1)), " first=none");
        assert_eq!(replay_suffix(&StateRefusal::JournalWrite, &Line::state_refused("journal_write_failed", &operation, Some(stored), 1)), "");
    }

    #[test]
    fn the_whole_order_has_one_deadline_however_slowly_it_trickles() {
        let (ours, mut theirs) = UnixStream::pair().expect("socket pair");
        let writer = thread::spawn(move || {
            // One byte every 100 ms: each read alone would finish within any per-read timeout.
            for _ in 0..20 {
                if theirs.write_all(b"a").is_err() {
                    return;
                }
                thread::sleep(Duration::from_millis(100));
            }
        });
        let started = Instant::now();
        let read = read_order(&ours, Duration::from_millis(400));
        assert_eq!(
            read.map_err(|error| error.kind()),
            Err(io::ErrorKind::TimedOut)
        );
        assert!(
            started.elapsed() < Duration::from_millis(900),
            "took {:?}",
            started.elapsed()
        );
        drop(ours);
        writer.join().expect("writer ends");
    }

    #[test]
    fn an_order_ends_at_its_newline_or_the_caller_closing() {
        let (ours, mut theirs) = UnixStream::pair().expect("socket pair");
        theirs.write_all(b"abc\nignored").expect("write");
        assert_eq!(read_order(&ours, READ_TIMEOUT).expect("order"), b"abc");
        let (ours, mut theirs) = UnixStream::pair().expect("socket pair");
        theirs.write_all(b"xyz").expect("write");
        drop(theirs);
        assert_eq!(read_order(&ours, READ_TIMEOUT).expect("order"), b"xyz");
    }

    #[test]
    fn the_socket_appears_only_with_its_final_mode_and_replaces_a_stale_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("executor.sock");
        drop(bind(&path, None).expect("first bind"));
        let listener = bind(&path, None).expect("a stale socket is replaced");
        let mode = fs::metadata(&path).expect("socket").permissions().mode() & 0o7777;
        assert_eq!(mode, 0o660);
        let names: Vec<_> = fs::read_dir(dir.path())
            .expect("dir")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(
            names,
            vec![std::ffi::OsString::from("executor.sock")],
            "the private folder is gone"
        );
        assert!(
            UnixStream::connect(&path).is_ok(),
            "the renamed socket still accepts"
        );
        drop(listener);
    }

    #[test]
    fn a_non_socket_file_at_the_path_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("executor.sock");
        fs::write(&path, "x").expect("file");
        assert_eq!(
            bind(&path, None).map(drop).map_err(|error| error.kind()),
            Err(io::ErrorKind::AlreadyExists)
        );
    }
}
