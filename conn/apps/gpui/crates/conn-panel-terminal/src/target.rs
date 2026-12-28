//! Where a thread's terminal runs, and which session belongs to which thread.
//!
//! A terminal belongs to the thread on screen. Its shell runs on the thread's server, through
//! that connection's `terminal.*` RPCs (upstream's terminal protocol), so it outlives this app.
//! That holds for a server on this Mac too, and before Orbit confirms one: the terminal waits for
//! the connection. Only the offline demo fixture, which has no server, gets a local PTY.
//! Sessions are keyed by environment and thread, so one thread's terminal never shows on another.

use conn_contract::TerminalAttachInput;

/// The id upstream gives a thread's first terminal (`DEFAULT_THREAD_TERMINAL_ID`).
pub const DEFAULT_TERMINAL_ID: &str = "term-1";

/// The most characters one `terminal.write` may carry: the contract allows 65 536 UTF-16 units.
const WRITE_CHUNK_CHARS: usize = 16_384;

/// Which terminal session a thread owns: its environment (`None`: the primary one) and the thread
/// (or draft) it belongs to. `thread` is `None` before any thread is open.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct SessionKey {
    pub environment: Option<String>,
    pub thread: Option<String>,
}

/// How the thread on screen is bound to its own folder (`folderPath`), as its record says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TerminalFolder {
    /// No binding: [`TerminalTarget::cwd`] is the worktree, project root, draft or scratch root.
    #[default]
    Unbound,
    /// Bound: [`TerminalTarget::cwd`] is the bound folder's path on the thread's machine. A local
    /// shell checks it on this Mac before each launch and never starts anywhere else; a remote
    /// shell sends it to its server unchanged, which checks it there.
    Bound,
    /// The record's binding is unusable (empty, malformed, or beside a worktree). A local shell
    /// refuses to start; a remote one leaves the refusal to its server.
    Invalid,
}

/// What showing the thread's terminal may do. Restart always starts a shell: the user asked.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TerminalStart {
    /// Join the thread's terminal, or start it.
    #[default]
    Start,
    /// The user or an agent here asked for the terminal. Each request, told by its number, may
    /// start one shell; from then on this is [`Self::Join`].
    Asked(u64),
    /// Nobody here asked for it: join the thread's terminal while it runs, and never start one.
    Join,
    /// Another Mac's tab names no terminal this app can show.
    Never,
}

/// What the terminal should show now: the thread's machine, folder and label.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TerminalTarget {
    pub key: SessionKey,
    /// The thread's folder on its own machine: the bound folder, else its worktree or workspace
    /// root. `None` for an invalid binding.
    pub cwd: Option<String>,
    /// Whether [`Self::cwd`] is a bound folder.
    pub folder: TerminalFolder,
    /// The machine's name, for the header (`Terminal · agent`).
    pub label: Option<String>,
    /// The shell runs on the thread's server through its connection, not on this Mac.
    pub remote: bool,
    /// Whether showing the terminal may start its shell.
    pub start: TerminalStart,
}

/// Whether the thread's shell runs on its server (`terminal.attach`) rather than as a PTY on this
/// Mac. `linked` is a thread on a linked environment; `primary_server` is the primary server's
/// address, `None` before Orbit confirms one; `offline_demo` is the offline demo fixture, which
/// never has a server.
///
/// A server on this Mac (a loopback address) still runs the shell, so it outlives the app. With
/// no server yet the terminal waits for the Hub-confirmed connection and never starts here.
pub fn runs_on_server(linked: bool, primary_server: Option<&str>, offline_demo: bool) -> bool {
    linked || primary_server.is_some() || !offline_demo
}

/// The tab title: `Terminal`, or `Terminal · agent` when the machine is known.
pub fn header_title(base: &str, machine: Option<&str>) -> String {
    match machine.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) => format!("{base} · {name}"),
        None => base.to_owned(),
    }
}

/// The `terminal.attach` payload that joins (or starts) the thread's terminal in `cwd`. Without a
/// `cwd` the server only joins a terminal it has, and refuses otherwise.
pub fn attach_input(
    thread_id: &str,
    cwd: Option<&str>,
    cols: u16,
    rows: u16,
) -> TerminalAttachInput {
    TerminalAttachInput {
        thread_id: thread_id.to_owned(),
        terminal_id: DEFAULT_TERMINAL_ID.to_owned(),
        cwd: cwd.map(str::to_owned),
        worktree_path: None,
        cols: Some(i64::from(cols)),
        rows: Some(i64::from(rows)),
        env: None,
        provider_instance_id: None,
        stop_on_settle: None,
        restart_if_not_running: None,
        resume: None,
        max_history_bytes: None,
    }
}

/// `bytes` as `terminal.write` payloads, none longer than the contract allows and none empty.
pub fn write_chunks(bytes: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(bytes);
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut count = 0;
    for ch in text.chars() {
        if count == WRITE_CHUNK_CHARS {
            chunks.push(std::mem::take(&mut current));
            count = 0;
        }
        current.push(ch);
        count += 1;
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_server_runs_the_shell_even_on_this_mac() {
        for url in [
            "http://127.0.0.1:3891/",
            "http://localhost:3780",
            "http://[::1]:3780",
            "http://10.44.0.18:3773",
            "https://agent.example.com",
        ] {
            assert!(runs_on_server(false, Some(url), false), "{url}");
            assert!(runs_on_server(false, Some(url), true), "{url}");
        }
    }

    #[test]
    fn no_server_yet_waits_and_only_the_offline_demo_runs_locally() {
        assert!(
            runs_on_server(false, None, false),
            "before Orbit confirms a server the terminal waits for it"
        );
        assert!(
            !runs_on_server(false, None, true),
            "the offline demo fixture has no server to ask"
        );
        assert!(
            runs_on_server(true, None, true),
            "a linked thread never runs here"
        );
    }

    #[test]
    fn the_title_names_the_machine() {
        assert_eq!(header_title("Terminal", Some("agent")), "Terminal · agent");
        assert_eq!(header_title("Terminal", Some("  ")), "Terminal");
        assert_eq!(header_title("Terminal", None), "Terminal");
    }

    #[test]
    fn attach_carries_the_thread_folder_and_size() {
        let input = attach_input("thread-1", Some("/srv/work"), 100, 30);
        let json = serde_json::to_value(&input).expect("serialises");
        assert_eq!(json["threadId"], "thread-1");
        assert_eq!(json["terminalId"], DEFAULT_TERMINAL_ID);
        assert_eq!(json["cwd"], "/srv/work");
        assert_eq!(json["cols"], 100);
        assert_eq!(json["rows"], 30);
    }

    #[test]
    fn long_writes_split_on_character_boundaries() {
        assert!(write_chunks(b"").is_empty());
        assert_eq!(write_chunks(b"ls\r"), vec!["ls\r".to_owned()]);
        let long = "é".repeat(WRITE_CHUNK_CHARS * 2 + 5);
        let chunks = write_chunks(long.as_bytes());
        assert_eq!(chunks.len(), 3);
        assert!(
            chunks
                .iter()
                .all(|c| c.chars().count() <= WRITE_CHUNK_CHARS)
        );
        assert_eq!(chunks.concat(), long);
    }
}
