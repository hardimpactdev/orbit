//! One bounded subprocess runner for Unix (Linux and macOS).
//!
//! [`BoundedCommand`] runs one program with an argument list (never a shell) and always:
//!
//! - stops it at a mandatory time limit, or sooner when an optional cancellation flag is set;
//! - starts it in a process group of its own, so a timeout, a cancellation or an output overflow kills the whole tree
//!   (`kill(-pgid, SIGKILL)`) and reaps the child: no zombie and no grandchild survive in the group;
//! - drains standard output and standard error at the same time into buffers with a cap, so a noisy child can neither
//!   exhaust memory nor block on a full pipe;
//! - writes the optional standard input on its own thread while the output drains, then closes it, so a child that writes
//!   while it reads cannot deadlock, and a child that exits before it reads ends with its own status (a broken pipe is
//!   ignored);
//! - gives the child a null standard input when the caller sends none.
//!
//! The runner is synchronous. An async caller runs it in `tokio::task::spawn_blocking`, and sets the cancellation flag
//! when its future is dropped.

#[cfg(test)]
mod tests;

use std::ffi::OsStr;
use std::io::Write as _;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// The default cap on each of standard output and standard error: 4 MiB.
pub const DEFAULT_OUTPUT_LIMIT: usize = 4 * 1024 * 1024;

/// How often a run checks its cancellation flag.
const CANCEL_POLL: Duration = Duration::from_millis(10);

/// How long a run waits for its output pipes to close after it killed the process group. A process that left the group
/// (`setsid`) can hold them open; the run returns without it.
const KILL_GRACE: Duration = Duration::from_millis(250);

/// The size of one read from a pipe.
const CHUNK: usize = 64 * 1024;

/// What a run does with output past its cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum Overflow {
    /// Keep the first bytes up to the cap, drain and drop the rest, and mark the stream truncated.
    Truncate,
    /// Kill the process group and fail with [`Error::OutputLimit`].
    #[default]
    Kill,
}

/// Why a run did not end with an exit status.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The program could not start.
    Spawn(std::io::Error),
    /// Waiting for the child failed.
    Wait(std::io::Error),
    /// The time limit or deadline passed. The process group was killed and the child reaped.
    TimedOut(Partial),
    /// The cancellation flag was set. The process group was killed and the child reaped.
    Cancelled(Partial),
    /// Output passed its cap under [`Overflow::Kill`]. The process group was killed and the child reaped.
    OutputLimit(Partial),
}

impl Error {
    /// The output read before the run was stopped, if it started.
    #[must_use]
    pub fn partial(&self) -> Option<&Partial> {
        match self {
            Self::TimedOut(partial) | Self::Cancelled(partial) | Self::OutputLimit(partial) => {
                Some(partial)
            }
            Self::Spawn(_) | Self::Wait(_) => None,
        }
    }

    /// Whether the run stopped at its time limit or deadline.
    #[must_use]
    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::TimedOut(_))
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(error) => write!(f, "cannot start: {error}"),
            Self::Wait(error) => write!(f, "cannot wait: {error}"),
            Self::TimedOut(_) => f.write_str("timed out"),
            Self::Cancelled(_) => f.write_str("cancelled"),
            Self::OutputLimit(_) => f.write_str("output limit exceeded"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Spawn(error) | Self::Wait(error) => Some(error),
            Self::TimedOut(_) | Self::Cancelled(_) | Self::OutputLimit(_) => None,
        }
    }
}

/// The output a stopped run had read.
#[derive(Default, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Partial {
    /// Standard output, up to its cap.
    pub stdout: Vec<u8>,
    /// Standard error, up to its cap.
    pub stderr: Vec<u8>,
}

impl Partial {
    /// Standard error as text, trimmed.
    #[must_use]
    pub fn stderr_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stderr).trim().to_owned()
    }
}

impl std::fmt::Debug for Partial {
    // Output can hold secrets: only its size is shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Partial")
            .field("stdout_len", &self.stdout.len())
            .field("stderr_len", &self.stderr.len())
            .finish()
    }
}

/// How a run ended: its exit status and its captured output.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Output {
    /// The child's exit status.
    pub status: ExitStatus,
    /// Standard output, up to its cap.
    pub stdout: Vec<u8>,
    /// Standard error, up to its cap.
    pub stderr: Vec<u8>,
    /// Whether standard output passed its cap and lost its tail.
    pub stdout_truncated: bool,
    /// Whether standard error passed its cap and lost its tail.
    pub stderr_truncated: bool,
}

impl Output {
    /// Whether the child exited with 0.
    #[must_use]
    pub fn success(&self) -> bool {
        self.status.success()
    }

    /// The exit code, `None` when a signal ended the child.
    #[must_use]
    pub fn code(&self) -> Option<i32> {
        self.status.code()
    }

    /// Standard output as text.
    #[must_use]
    pub fn stdout_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    /// Standard error as text, trimmed.
    #[must_use]
    pub fn stderr_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stderr).trim().to_owned()
    }
}

impl std::fmt::Debug for Output {
    // Output can hold secrets: only its size is shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Output")
            .field("status", &self.status)
            .field("stdout_len", &self.stdout.len())
            .field("stderr_len", &self.stderr.len())
            .field("stdout_truncated", &self.stdout_truncated)
            .field("stderr_truncated", &self.stderr_truncated)
            .finish()
    }
}

/// Where one output stream goes.
#[derive(Debug, Clone, Copy)]
enum Sink {
    /// Read into a buffer of at most this many bytes.
    Capture(usize),
    /// `/dev/null`.
    Discard,
}

/// One program run with a time limit, a process group of its own and capped output. See the crate documentation.
pub struct BoundedCommand {
    command: Command,
    timeout: Duration,
    deadline: Option<Instant>,
    terminate_grace: Duration,
    stdin: Option<Vec<u8>>,
    stdout: Sink,
    stderr: Sink,
    overflow: Overflow,
    cancel: Option<Arc<AtomicBool>>,
    sensitive: bool,
}

impl std::fmt::Debug for BoundedCommand {
    // The environment and standard input can hold secrets: only the program is shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoundedCommand")
            .field("program", &self.command.get_program())
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl Drop for BoundedCommand {
    // Input the run never wrote, because the program did not start, is wiped too.
    fn drop(&mut self) {
        if let (true, Some(input)) = (self.sensitive, self.stdin.as_mut()) {
            wipe(input);
        }
    }
}

impl BoundedCommand {
    /// A run of `program` (a path, or a name looked up on `PATH`) that is stopped after `timeout`. The child inherits the
    /// caller's environment and folder until the builder changes them; its output is captured up to
    /// [`DEFAULT_OUTPUT_LIMIT`] each, and output past a cap fails with [`Error::OutputLimit`] by default.
    pub fn new(program: impl AsRef<OsStr>, timeout: Duration) -> Self {
        Self {
            command: Command::new(program),
            timeout,
            deadline: None,
            terminate_grace: Duration::ZERO,
            stdin: None,
            stdout: Sink::Capture(DEFAULT_OUTPUT_LIMIT),
            stderr: Sink::Capture(DEFAULT_OUTPUT_LIMIT),
            overflow: Overflow::Kill,
            cancel: None,
            sensitive: false,
        }
    }

    /// A run of a [`Command`] the caller has built, with its program, arguments, environment, folder and `pre_exec`
    /// hooks. Its standard streams and process group are replaced: the run sets them as for [`BoundedCommand::new`].
    pub fn from_std(command: Command, timeout: Duration) -> Self {
        let mut bounded = Self::new("", timeout);
        bounded.command = command;
        bounded
    }

    /// A run of `argv[0]` with the rest of `argv` as its arguments. `None` for an empty `argv`.
    pub fn from_argv<S: AsRef<OsStr>>(argv: &[S], timeout: Duration) -> Option<Self> {
        let (program, rest) = argv.split_first()?;
        let mut command = Self::new(program, timeout);
        command.args(rest);
        Some(command)
    }

    /// Adds one argument.
    pub fn arg(&mut self, arg: impl AsRef<OsStr>) -> &mut Self {
        self.command.arg(arg);
        self
    }

    /// Adds arguments.
    pub fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.command.args(args);
        self
    }

    /// Sets one environment variable.
    pub fn env(&mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> &mut Self {
        self.command.env(key, value);
        self
    }

    /// Sets environment variables.
    pub fn envs<I, K, V>(&mut self, vars: I) -> &mut Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        self.command.envs(vars);
        self
    }

    /// Removes one environment variable.
    pub fn env_remove(&mut self, key: impl AsRef<OsStr>) -> &mut Self {
        self.command.env_remove(key);
        self
    }

    /// Starts the child with an empty environment, plus what [`BoundedCommand::env`] adds.
    pub fn env_clear(&mut self) -> &mut Self {
        self.command.env_clear();
        self
    }

    /// Runs the child in `dir`.
    pub fn current_dir(&mut self, dir: impl AsRef<Path>) -> &mut Self {
        self.command.current_dir(dir);
        self
    }

    /// Writes `bytes` to the child's standard input, then closes it. Without this, standard input is `/dev/null`.
    pub fn stdin(&mut self, bytes: impl Into<Vec<u8>>) -> &mut Self {
        self.stdin = Some(bytes.into());
        self
    }

    /// Caps standard output and standard error at `bytes` each.
    pub fn output_limit(&mut self, bytes: usize) -> &mut Self {
        self.stdout = Sink::Capture(bytes);
        self.stderr = Sink::Capture(bytes);
        self
    }

    /// Caps standard output at `bytes`.
    pub fn stdout_limit(&mut self, bytes: usize) -> &mut Self {
        self.stdout = Sink::Capture(bytes);
        self
    }

    /// Caps standard error at `bytes`.
    pub fn stderr_limit(&mut self, bytes: usize) -> &mut Self {
        self.stderr = Sink::Capture(bytes);
        self
    }

    /// Sends standard output to `/dev/null`.
    pub fn discard_stdout(&mut self) -> &mut Self {
        self.stdout = Sink::Discard;
        self
    }

    /// Sends standard error to `/dev/null`.
    pub fn discard_stderr(&mut self) -> &mut Self {
        self.stderr = Sink::Discard;
        self
    }

    /// What happens to output past a cap. [`Overflow::Kill`] by default.
    pub fn on_overflow(&mut self, overflow: Overflow) -> &mut Self {
        self.overflow = overflow;
        self
    }

    /// Also stops the run at `deadline`, when it comes before the time limit.
    pub fn deadline(&mut self, deadline: Instant) -> &mut Self {
        self.deadline = Some(deadline);
        self
    }

    /// Sends `SIGTERM` to the process group and waits up to `grace` for it to exit before sending `SIGKILL`.
    ///
    /// When `grace` is zero (the default), a stopped run sends `SIGKILL` immediately. Output-limit stops always send
    /// `SIGKILL` immediately.
    pub fn terminate_grace(&mut self, grace: Duration) -> &mut Self {
        self.terminate_grace = grace;
        self
    }

    /// Stops the run, within about 10 ms, once `flag` is set.
    pub fn cancel_on(&mut self, flag: Arc<AtomicBool>) -> &mut Self {
        self.cancel = Some(flag);
        self
    }

    /// Marks standard input and output as secret: the runner overwrites its own copies of them with zeros once they are
    /// spent, including the buffers it outgrows. The caller wipes the [`Output`] it receives.
    pub fn sensitive(&mut self) -> &mut Self {
        self.sensitive = true;
        self
    }

    /// Runs `hook` in the child after `fork` and before `exec`, after the child has joined its own process group.
    ///
    /// # Safety
    ///
    /// The same contract as [`std::os::unix::process::CommandExt::pre_exec`]: the hook runs in a forked copy of a
    /// possibly multi-threaded process and may only call async-signal-safe functions.
    pub unsafe fn pre_exec<F>(&mut self, hook: F) -> &mut Self
    where
        F: FnMut() -> std::io::Result<()> + Send + Sync + 'static,
    {
        // SAFETY: the caller upholds `pre_exec`'s contract, as this function's own contract requires.
        unsafe { self.command.pre_exec(hook) };
        self
    }

    /// The program this command runs.
    #[must_use]
    pub fn get_program(&self) -> &OsStr {
        self.command.get_program()
    }

    /// Runs the command to its end, its time limit, its deadline or its cancellation.
    ///
    /// # Errors
    ///
    /// [`Error::Spawn`] when the program cannot start; [`Error::TimedOut`], [`Error::Cancelled`] or
    /// [`Error::OutputLimit`] when the run was stopped, after its process group was killed and the child reaped;
    /// [`Error::Wait`] when the child could not be waited for.
    pub fn run(mut self) -> Result<Output, Error> {
        let deadline = match (Instant::now().checked_add(self.timeout), self.deadline) {
            (Some(limit), Some(deadline)) => Some(limit.min(deadline)),
            (Some(limit), None) => Some(limit),
            (None, deadline) => deadline,
        };
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(Error::TimedOut(Partial::default()));
        }
        if self.cancelled() {
            return Err(Error::Cancelled(Partial::default()));
        }
        self.command
            .process_group(0)
            .stdin(if self.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(stdio(self.stdout))
            .stderr(stdio(self.stderr));
        let mut child = self.command.spawn().map_err(Error::Spawn)?;
        let group = libc::pid_t::try_from(child.id()).map_err(|_| {
            // A child we cannot name cannot be stopped: kill it alone and give up.
            let _ = child.kill();
            let _ = child.wait();
            Error::Spawn(std::io::Error::other("child id out of range"))
        })?;

        let (events, inbox) = mpsc::channel();
        let captured = || Captured {
            sensitive: self.sensitive,
            ..Captured::default()
        };
        let stdout = Stream::new(captured());
        let stderr = Stream::new(captured());
        let mut open = 0_usize;
        if let (Some(pipe), Sink::Capture(limit)) = (child.stdout.take(), self.stdout) {
            open += 1;
            drain(
                pipe,
                limit,
                self.overflow,
                Arc::clone(&stdout),
                events.clone(),
            );
        }
        if let (Some(pipe), Sink::Capture(limit)) = (child.stderr.take(), self.stderr) {
            open += 1;
            drain(
                pipe,
                limit,
                self.overflow,
                Arc::clone(&stderr),
                events.clone(),
            );
        }
        if let (Some(mut pipe), Some(mut input)) = (child.stdin.take(), self.stdin.take()) {
            let sensitive = self.sensitive;
            std::thread::spawn(move || {
                // A child that exits before it reads its input is judged by its exit, not by the broken pipe.
                let _ = pipe.write_all(&input);
                drop(pipe);
                if sensitive {
                    wipe(&mut input);
                }
            });
        }
        watch_exit(group, events);

        let mut state = WatchState {
            exited: false,
            open,
        };
        let stop = self.wait_for(&inbox, deadline, &mut state);
        let status = finish(
            &mut child,
            group,
            &inbox,
            stop,
            self.terminate_grace,
            &mut state,
        )?;
        let partial = Partial {
            stdout: stdout.take(),
            stderr: stderr.take(),
        };
        match stop {
            Some(Stop::TimedOut) => Err(Error::TimedOut(partial)),
            Some(Stop::Cancelled) => Err(Error::Cancelled(partial)),
            Some(Stop::Overflow) => Err(Error::OutputLimit(partial)),
            None => Ok(Output {
                status,
                stdout_truncated: stdout.truncated(),
                stderr_truncated: stderr.truncated(),
                stdout: partial.stdout,
                stderr: partial.stderr,
            }),
        }
    }

    fn cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    }

    /// Waits until the child has exited and every captured pipe has closed (`None`), or until a reason to stop it.
    fn wait_for(
        &self,
        inbox: &Receiver<Event>,
        deadline: Option<Instant>,
        state: &mut WatchState,
    ) -> Option<Stop> {
        loop {
            if state.exited && state.open == 0 {
                return None;
            }
            if self.cancelled() {
                return Some(Stop::Cancelled);
            }
            let now = Instant::now();
            let mut wait = match deadline {
                Some(deadline) if now >= deadline => return Some(Stop::TimedOut),
                Some(deadline) => deadline - now,
                None => Duration::MAX,
            };
            if self.cancel.is_some() {
                wait = wait.min(CANCEL_POLL);
            }
            match inbox.recv_timeout(wait) {
                Ok(Event::Exited) => state.exited = true,
                Ok(Event::Closed) => state.open = state.open.saturating_sub(1),
                Ok(Event::Overflow) => return Some(Stop::Overflow),
                Err(RecvTimeoutError::Timeout) => {}
                // Every sender is gone: nothing is left to wait for.
                Err(RecvTimeoutError::Disconnected) => {
                    state.exited = true;
                    state.open = 0;
                    return None;
                }
            }
        }
    }
}

/// Progress of the child and its captured pipes across `wait_for` and `finish`.
#[derive(Debug, Clone, Copy)]
struct WatchState {
    exited: bool,
    open: usize,
}

/// Why a run was stopped.
#[derive(Debug, Clone, Copy)]
enum Stop {
    TimedOut,
    Cancelled,
    Overflow,
}

/// What the helper threads report.
#[derive(Debug, Clone, Copy)]
enum Event {
    /// The child has exited; it is not reaped yet, so its process group id stays reserved.
    Exited,
    /// A captured pipe reached its end.
    Closed,
    /// A captured pipe passed its cap under [`Overflow::Kill`].
    Overflow,
}

fn stdio(sink: Sink) -> Stdio {
    match sink {
        Sink::Capture(_) => Stdio::piped(),
        Sink::Discard => Stdio::null(),
    }
}

/// Kills the process group when the run was stopped, then reaps the child.
///
/// When `terminate_grace` is non-zero and the run stopped due to timeout or cancellation, `SIGTERM` is sent to the
/// process group first and waited on for up to `terminate_grace` before escalating to `SIGKILL`. The child is reaped
/// only after the exit watcher has seen it exit, so the group id names this group until the kill is sent, and no two
/// waits race on the child.
fn finish(
    child: &mut Child,
    group: libc::pid_t,
    inbox: &Receiver<Event>,
    stop: Option<Stop>,
    terminate_grace: Duration,
    state: &mut WatchState,
) -> Result<ExitStatus, Error> {
    if let Some(reason) = stop {
        if !terminate_grace.is_zero()
            && !matches!(reason, Stop::Overflow)
            && (!state.exited || state.open > 0)
        {
            // SAFETY: `kill` takes plain integers. The child is not reaped, so the group id is still its own.
            unsafe { libc::kill(-group, libc::SIGTERM) };
            let term_deadline = Instant::now() + terminate_grace;
            while !state.exited || state.open > 0 {
                let now = Instant::now();
                if now >= term_deadline {
                    break;
                }
                match inbox.recv_timeout(term_deadline - now) {
                    Ok(Event::Exited) => state.exited = true,
                    Ok(Event::Closed) => state.open = state.open.saturating_sub(1),
                    Ok(Event::Overflow) | Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => {
                        state.exited = true;
                        state.open = 0;
                        break;
                    }
                }
            }
        }
        // Always send `SIGKILL` to `-group` before reaping `child` so no grandchild that closed stdio or ignored
        // `SIGTERM` can outlive the run while the group id is still reserved.
        // SAFETY: `kill` takes plain integers. The child is not reaped, so the group id is still its own.
        unsafe { libc::kill(-group, libc::SIGKILL) };
        // Wait for the watcher's exit event if `wait_for` did not already observe it, and give the pipes a moment
        // to close now that the group is gone.
        let mut grace = state.exited.then(|| Instant::now() + KILL_GRACE);
        while !state.exited || state.open > 0 {
            let wait = if let Some(grace) = grace {
                let now = Instant::now();
                if now >= grace {
                    break;
                }
                grace - now
            } else {
                Duration::MAX
            };
            match inbox.recv_timeout(wait) {
                Ok(Event::Exited) => {
                    state.exited = true;
                    grace.get_or_insert_with(|| Instant::now() + KILL_GRACE);
                }
                Ok(Event::Closed) => state.open = state.open.saturating_sub(1),
                Ok(Event::Overflow) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
    }
    child.wait().map_err(Error::Wait)
}

/// Starts a thread that reports when the child exits, without reaping it.
fn watch_exit(pid: libc::pid_t, events: Sender<Event>) {
    std::thread::spawn(move || {
        let Ok(id) = libc::id_t::try_from(pid) else {
            let _ = events.send(Event::Exited);
            return;
        };
        loop {
            // SAFETY: `siginfo_t` is plain old data; all zeros is a valid value.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            // SAFETY: `info` is a valid, writable `siginfo_t`. `WNOWAIT` leaves the child waitable for `Child::wait`.
            let done = unsafe {
                libc::waitid(
                    libc::P_PID,
                    id,
                    &raw mut info,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if done == 0
                || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
            {
                break;
            }
        }
        let _ = events.send(Event::Exited);
    });
}

/// One captured stream, shared by its reader thread and the run.
#[derive(Debug)]
struct Stream {
    state: Mutex<Captured>,
}

#[derive(Debug, Default)]
struct Captured {
    bytes: Vec<u8>,
    truncated: bool,
    sensitive: bool,
}

impl Stream {
    fn new(captured: Captured) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(captured),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Captured> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keeps what fits under `limit`; answers whether bytes were dropped.
    fn push(&self, chunk: &[u8], limit: usize) -> bool {
        let mut state = self.lock();
        let room = limit.saturating_sub(state.bytes.len());
        let kept = chunk.len().min(room);
        if let Some(head) = chunk.get(..kept) {
            state.extend(head);
        }
        if kept < chunk.len() {
            state.truncated = true;
            return true;
        }
        false
    }

    fn take(&self) -> Vec<u8> {
        std::mem::take(&mut self.lock().bytes)
    }

    fn truncated(&self) -> bool {
        self.lock().truncated
    }
}

impl Captured {
    fn extend(&mut self, chunk: &[u8]) {
        let needed = self.bytes.len() + chunk.len();
        if self.sensitive && needed > self.bytes.capacity() {
            // Grow by hand so the outgrown buffer is wiped, not freed with its bytes in it.
            let mut grown = Vec::with_capacity(needed.max(self.bytes.capacity() * 2));
            grown.extend_from_slice(&self.bytes);
            let mut old = std::mem::replace(&mut self.bytes, grown);
            wipe(&mut old);
        }
        self.bytes.extend_from_slice(chunk);
    }
}

/// Starts a thread that reads `pipe` to its end, keeping at most `limit` bytes. Past the cap it keeps draining, so the
/// child never blocks on a full pipe, and under [`Overflow::Kill`] reports the overflow once.
fn drain<R>(
    mut pipe: R,
    limit: usize,
    overflow: Overflow,
    stream: Arc<Stream>,
    events: Sender<Event>,
) where
    R: PipeRead,
{
    std::thread::spawn(move || {
        let sensitive = stream.lock().sensitive;
        let mut buf = vec![0_u8; CHUNK];
        let mut reported = false;
        loop {
            let count = match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(count) => count,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            let dropped = stream.push(buf.get(..count).unwrap_or_default(), limit);
            if dropped && overflow == Overflow::Kill && !reported {
                reported = true;
                let _ = events.send(Event::Overflow);
            }
        }
        if sensitive {
            wipe(&mut buf);
        }
        let _ = events.send(Event::Closed);
    });
}

/// The child's output pipes.
trait PipeRead: std::io::Read + Send + 'static {}
impl PipeRead for ChildStdout {}
impl PipeRead for ChildStderr {}

/// Overwrites `bytes` with zeros in a way the compiler keeps.
fn wipe(bytes: &mut Vec<u8>) {
    bytes.clear();
    for slot in bytes.spare_capacity_mut() {
        // SAFETY: `slot` is a valid, aligned and writable byte of the allocation.
        unsafe { std::ptr::write_volatile(slot.as_mut_ptr(), 0) };
    }
    std::sync::atomic::compiler_fence(Ordering::SeqCst);
}
