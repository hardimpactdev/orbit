//! Lets a thread whose Antigravity `/goal` waits for delegated work go idle.
//!
//! `agy` runs `/goal` with a stop hook of its own: until the model reports the goal complete,
//! each attempt to end the turn appends a "Stop hook blocked termination" step and calls the
//! model again. That hook knows only `agy`'s own subagents, so a goal that waits for Conn's
//! `delegate_task` children would poll until they end.
//!
//! Conn installs one `PreInvocation` hook in the profile's `config/hooks.json`. `agy` runs it
//! before every model call, with the environment of the `agy` process:
//!
//! 1. [`hook_main`] (`conn-server antigravity-goal-hook`) does nothing unless the last
//!    transcript step is the goal's block.
//! 2. It then asks the session that owns this `agy` process, over a private socket
//!    ([`Listener`]), whether delegated work will wake this conversation.
//! 3. If so it answers `{"terminationBehavior":"terminate"}`: the turn ends with `end_turn` and
//!    no further model call. The goal stays armed in the conversation, across the wake and
//!    `session/resume`.
//!
//! The hook fails open. Whatever goes wrong, it answers `{}` and `agy` continues. It reports
//! nothing about the failure, because its environment holds the account's API key.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use conn_provider::BoxFuture;
use serde_json::{Value, json};

/// The subcommand of this server that `agy` runs as its hook.
pub const GOAL_HOOK_SUBCOMMAND: &str = "antigravity-goal-hook";
/// Names the socket of the session that owns an `agy` process, in that process's environment.
pub(crate) const SOCKET_ENV: &str = "CONN_ANTIGRAVITY_GOAL_SOCKET";
/// Conn's entry in `hooks.json`; every other entry is the user's.
pub(crate) const HOOK_NAME: &str = "conn-goal-yield";
/// How `agy` 1.6.4 begins the step its goal hook appends. A workspace `Stop` hook gets the same
/// first words with its own reason, so the goal's reason is part of the match.
const GOAL_BLOCK: &str =
    "Stop hook blocked termination: You are still working toward the user's goal.";

/// After this `agy` gives up on the hook. Longer than the hook's own waits together.
const HOOK_TIMEOUT_SECONDS: u64 = 10;
/// How long the hook waits for each read or write on the socket.
const ANSWER_WAIT: Duration = Duration::from_secs(4);
/// How long the session gives one question, so an unfinished one cannot hold up the next.
const QUESTION_WAIT: Duration = Duration::from_secs(3);
/// How long an install waits for another process that writes the same `hooks.json`.
const INSTALL_WAIT: Duration = Duration::from_secs(2);
const MAX_INPUT_BYTES: u64 = 8 * 1024 * 1024;
const MAX_CONVERSATION_BYTES: u64 = 256;
/// `sockaddr_un` holds 104 bytes on macOS.
const MAX_SOCKET_PATH: usize = 96;

/// Whether `step`, a transcript line, is the block of `agy`'s goal hook.
pub(crate) fn is_goal_block(step: &Value) -> bool {
    let content = step["content"].as_str().unwrap_or_default();
    let message = content
        .split_once("<SYSTEM_MESSAGE>\n")
        .map_or(content, |(_, message)| message);
    step["type"] == "SYSTEM_MESSAGE" && message.starts_with(GOAL_BLOCK)
}

/// The last step of a transcript, read from its tail.
pub(crate) fn last_transcript_step(path: &Path) -> Option<Value> {
    let mut file = std::fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let len = meta.len();
    for cap in [64 * 1024, 1024 * 1024] {
        let start = len.saturating_sub(cap);
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut bytes = Vec::new();
        (&mut file).take(cap).read_to_end(&mut bytes).ok()?;
        while matches!(bytes.last(), Some(b'\r' | b'\n')) {
            bytes.pop();
        }
        let newline = bytes.iter().rposition(|b| *b == b'\n');
        if start > 0 && newline.is_none() {
            continue;
        }
        return serde_json::from_slice(bytes.get(newline.map_or(0, |i| i + 1)..)?).ok();
    }
    None
}

// ---- the hook process -----------------------------------------------------------------------

/// `conn-server antigravity-goal-hook`: reads `agy`'s hook input on stdin and answers on stdout.
/// Always exits 0.
pub fn hook_main() -> i32 {
    let mut input = Vec::new();
    let read = std::io::stdin()
        .lock()
        .take(MAX_INPUT_BYTES)
        .read_to_end(&mut input);
    let socket = std::env::var_os(SOCKET_ENV).map(PathBuf::from);
    let answer = match read {
        Ok(_) => answer(&input, |conversation| {
            socket.is_some_and(|socket| ask(&socket, conversation))
        }),
        Err(_) => json!({}),
    };
    // `println!` panics when `agy` closed the pipe.
    let _ = std::io::Write::write_all(&mut std::io::stdout().lock(), answer.to_string().as_bytes());
    0
}

/// The hook's answer to `input`. `will_wake` is asked last, and only about a blocked goal.
fn answer(input: &[u8], will_wake: impl FnOnce(&str) -> bool) -> Value {
    let input: Value = serde_json::from_slice(input).unwrap_or_default();
    let field = |name: &str| input[name].as_str().filter(|value| !value.is_empty());
    let ends = input["hookEventName"] == "PreInvocation"
        && match (field("conversationId"), field("transcriptPath")) {
            (Some(conversation), Some(transcript)) => {
                last_transcript_step(Path::new(transcript)).is_some_and(|step| is_goal_block(&step))
                    && will_wake(conversation)
            }
            _ => false,
        };
    if ends {
        json!({"terminationBehavior": "terminate"})
    } else {
        json!({})
    }
}

/// Asks the session behind `socket` whether delegated work will wake `conversation`.
#[cfg(unix)]
fn ask(socket: &Path, conversation: &str) -> bool {
    let ask = || -> std::io::Result<bool> {
        let mut stream = std::os::unix::net::UnixStream::connect(socket)?;
        stream.set_read_timeout(Some(ANSWER_WAIT))?;
        stream.set_write_timeout(Some(ANSWER_WAIT))?;
        std::io::Write::write_all(&mut stream, conversation.as_bytes())?;
        stream.shutdown(std::net::Shutdown::Write)?;
        let mut answer = [0];
        stream.read_exact(&mut answer)?;
        Ok(answer == *b"1")
    };
    ask().unwrap_or(false)
}

#[cfg(not(unix))]
fn ask(_socket: &Path, _conversation: &str) -> bool {
    false
}

// ---- the session's side ---------------------------------------------------------------------

/// Whether delegated work will wake the conversation with this id.
pub(crate) type WillWake = Arc<dyn Fn(String) -> BoxFuture<'static, bool> + Send + Sync>;
/// Set once the session exists: its `agy` process starts first. Until then the answer is no.
pub(crate) type Gate = Arc<OnceLock<WillWake>>;

/// Answers the hooks of one `agy` process until dropped.
pub(crate) struct Listener {
    pub(crate) socket: PathBuf,
    task: tokio::task::JoinHandle<()>,
    /// The socket's own folder, when `run_temp` is too long for a socket address.
    short_dir: Option<PathBuf>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_file(&self.socket);
        if let Some(dir) = &self.short_dir {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

impl Listener {
    /// Listens in `run_temp`, the process's own 0700 folder. Blocking; needs the runtime's
    /// context.
    #[cfg(unix)]
    pub(crate) fn start(run_temp: &Path, gate: Gate) -> std::io::Result<Self> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let runtime = tokio::runtime::Handle::try_current().map_err(std::io::Error::other)?;
        let mut socket = run_temp.join("goal.sock");
        let mut short_dir = None;
        if socket.as_os_str().len() > MAX_SOCKET_PATH {
            let id = conn_support::uuid_v4().replace('-', "");
            let dir =
                std::env::temp_dir().join(format!("conn-goal-{}", id.get(..12).unwrap_or(&id)));
            std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
            socket = dir.join("goal.sock");
            short_dir = Some(dir);
        }
        let bind = || {
            let listener = std::os::unix::net::UnixListener::bind(&socket)?;
            std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
            listener.set_nonblocking(true)?;
            let _context = runtime.enter();
            tokio::net::UnixListener::from_std(listener)
        };
        let listener = match bind() {
            Ok(listener) => listener,
            Err(error) => {
                let _ = std::fs::remove_file(&socket);
                if let Some(dir) = &short_dir {
                    let _ = std::fs::remove_dir(dir);
                }
                return Err(error);
            }
        };
        let task = runtime.spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let _ = tokio::time::timeout(QUESTION_WAIT, reply(stream, &gate)).await;
            }
        });
        Ok(Self {
            socket,
            task,
            short_dir,
        })
    }

    #[cfg(not(unix))]
    pub(crate) fn start(_run_temp: &Path, _gate: Gate) -> std::io::Result<Self> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

#[cfg(unix)]
async fn reply(mut stream: tokio::net::UnixStream, gate: &Gate) -> std::io::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut conversation = String::new();
    (&mut stream)
        .take(MAX_CONVERSATION_BYTES)
        .read_to_string(&mut conversation)
        .await?;
    let ends = match gate.get() {
        Some(will_wake) if !conversation.is_empty() => will_wake(conversation).await,
        _ => false,
    };
    stream.write_all(if ends { b"1" } else { b"0" }).await
}

// ---- hooks.json -----------------------------------------------------------------------------

/// Puts Conn's entry in the profile's `config/hooks.json` and keeps every other entry. Writes
/// only when the entry changes. Sessions that share the profile take turns, and `agy` never
/// reads half a file. Touches nothing else in `config/`: `agy` owns `.migrated`. Blocking.
pub(crate) fn install(profile: &Path, self_command: &str) -> std::io::Result<()> {
    let config = profile.join("config");
    std::fs::create_dir_all(&config)?;
    let lock = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(config.join(".conn-hooks.lock"))?;
    if !crate::antigravity_slot::lock_within(&lock, INSTALL_WAIT)? {
        return Err(std::io::Error::other(
            "another process holds the hooks lock",
        ));
    }
    let result = merge(&config.join("hooks.json"), self_command);
    let _ = lock.unlock();
    result
}

fn merge(path: &Path, self_command: &str) -> std::io::Result<()> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    let mut hooks = if text.trim().is_empty() {
        serde_json::Map::new()
    } else {
        // The parser's message can quote the file.
        serde_json::from_str(&text).map_err(|_| {
            std::io::Error::other("hooks.json is not a JSON object, so it stays as it is")
        })?
    };
    let command = format!(
        "{} {GOAL_HOOK_SUBCOMMAND}",
        crate::antigravity::quote(self_command)
    );
    let entry = json!({"PreInvocation": [
        {"type": "command", "command": command, "timeout": HOOK_TIMEOUT_SECONDS}
    ]});
    if hooks.get(HOOK_NAME) == Some(&entry) {
        return Ok(());
    }
    hooks.insert(HOOK_NAME.to_owned(), entry);
    let text = serde_json::to_string_pretty(&hooks)?;
    conn_support::fs::write_private(path, format!("{text}\n").as_bytes())
}

#[cfg(test)]
#[path = "antigravity_goal_tests.rs"]
mod tests;
