//! The command line, with the names the upstream binary uses where Orbit, Conn desktop
//! or scripts call them (`apps/server/src/cli/*.ts`; see `DROP-IN.md`). Hand-parsed: a parser
//! crate costs more binary than this whole file.

use std::{
    io::{self, Write},
    net::{SocketAddr, TcpListener, ToSocketAddrs},
    path::{Path, PathBuf},
};

use serde_json::{Value, json};

use conn_support::time::iso_from_ms;

#[path = "cli_thread.rs"]
pub mod thread;
pub use thread::acp_mcp_call;

use crate::{
    auth::{
        self, AuthStore, PAIRING_CODE_TTL_MS, PairingRequest, SESSION_TTL_MS, STANDARD_SCOPES,
        SessionRequest,
    },
    home,
};

pub const USAGE: &str = "\
usage:
  conn-server [serve] [--host <host>] [--port <port>] [--listen <host:port>]
              [--base-dir <dir>] [--state-dir <dir>] [--label <name>]
              [--no-browser]
              [--session-idle-timeout <minutes>] [--sdk-host <path>]
              [--scratch-dir <dir>] [<cwd>]
  conn-server pair [--scopes <list>] [--ttl <ttl>] [--label <label>]
  conn-server auth pairing create [--scopes <list>] [--ttl <ttl>] [--label <label>] [--base-url <url>] [--json]
  conn-server auth pairing list [--json]
  conn-server auth pairing revoke <id>
  conn-server auth session issue [--scope <scope>]... [--scopes <list>] [--ttl <ttl>] [--label <label>] [--subject <s>] [--token-only] [--json]
  conn-server auth session list [--json]
  conn-server auth session revoke <session-id>
  conn-server thread list [--project <id or path>] [--json]
  conn-server thread start <project> <message or -> [--title <t>] [--provider <id> --model <slug>]
              [--worktree <base-ref> [--branch <name>]] [--wait] [--json]
  conn-server thread send <thread> <message or -> [--wait] [--json]
  conn-server thread show <thread> [--messages <n>] [--json]

A repeated --scope, or --scopes <list>, replaces the default scopes. thread --wait exits 1
when the run fails and 2 when it waits for an answer.
Every command takes --base-dir (or $CONN_HOME, default ~/.conn) or --state-dir.
--session-idle-timeout (or $CONN_SESSION_IDLE_TIMEOUT): minutes before an idle provider
session and its process close; 0 keeps them open. Default 2 for native-resumable sessions and 30 for other sessions.
--sdk-host (or $CONN_SDK_HOST): the SDK host that runs Claude's Agent SDK, a single executable or
an .mjs script run with node. Default: conn-sdk-host beside this binary, else
sdk-host/index.mjs beside it (the release tarball), else the checkout's
helpers/sdk-host/index.mjs.
--scratch-dir (or $CONN_SCRATCH_DIR): the folder of threads without a project (No project).
Default <state-dir>/scratch. The No project moves there at start; its existing threads keep
the folder they ran in, and only new threads use the new one. The server refuses to start
when another project already uses that folder.
CONN_SERVER_INERT=1 serves a rehearsal copy of a state folder: it imports and answers, but runs
no agent (no providers, no run recovery, no scheduled tasks, no task followers or PR sweeps).
Systemd socket activation: when LISTEN_PID matches this process and LISTEN_FDS>=1 on Linux, serves
on the inherited TCP listener fd instead of binding a new socket.
Environment: CONN_HOME, CONN_PORT, CONN_HOST, CONN_SERVER_BROWSER_PATH,
CONN_SERVER_INERT, LISTEN_PID, LISTEN_FDS, LISTEN_FDNAMES.";

pub const DEFAULT_PORT: u16 = 3773;

#[derive(Clone, Debug, PartialEq)]
pub struct ServeArgs {
    pub listen: SocketAddr,
    pub state_dir: PathBuf,
    /// The served folder, offered as a project in the bare form (no subcommand)
    /// and with `--auto-bootstrap-project-from-cwd`. A thread binds any other folder.
    pub projects: Vec<PathBuf>,
    pub label: Option<String>,
    pub cwd: PathBuf,
    /// How long an idle provider session stays open; `None` keeps it open.
    pub session_idle: conn_engine::IdleTimeout,
    /// `--sdk-host`: where the SDK host is. `None`: found by the provider.
    pub sdk_host: Option<PathBuf>,
    /// `--scratch-dir`: an absolute folder for No project threads. `None`: `<state-dir>/scratch`.
    pub scratch_dir: Option<PathBuf>,
}

#[derive(Debug, PartialEq)]
pub enum Command {
    Serve(ServeArgs),
    /// `acp-mcp-bridge`: the stdio MCP bridge an ACP agent starts (unlisted, as in upstream).
    AcpMcpBridge,
    Pair {
        state_dir: PathBuf,
        scopes: Vec<String>,
        ttl_ms: u64,
        label: String,
    },
    PairingCreate {
        state_dir: PathBuf,
        scopes: Vec<String>,
        ttl_ms: u64,
        label: Option<String>,
        base_url: Option<String>,
        json: bool,
    },
    PairingList {
        state_dir: PathBuf,
        json: bool,
    },
    PairingRevoke {
        state_dir: PathBuf,
        id: String,
    },
    SessionIssue {
        state_dir: PathBuf,
        request: SessionArgs,
        token_only: bool,
        json: bool,
    },
    SessionList {
        state_dir: PathBuf,
        json: bool,
    },
    SessionRevoke {
        state_dir: PathBuf,
        id: String,
    },
    Thread {
        state_dir: PathBuf,
        command: thread::ThreadCommand,
    },
    Help,
    Version,
}

#[derive(Debug, PartialEq)]
pub struct SessionArgs {
    pub scopes: Vec<String>,
    pub ttl_ms: u64,
    pub label: Option<String>,
    pub subject: Option<String>,
}

/// Flags and positionals, before they mean anything.
struct Args {
    flags: Vec<(String, Option<String>)>,
    positionals: Vec<String>,
}

/// Flags that never take a value.
const SWITCHES: &[&str] = &[
    "--json",
    "--token-only",
    "--wait",
    "--no-browser",
    "--auto-bootstrap-project-from-cwd",
    "--tailscale-serve",
    "--lan",
    "--log-websocket-events",
    "--log-ws-events",
    "--help",
    "-h",
    "--version",
];

/// Directory flags whose values must be non-empty and never `--`.
const DIR_FLAGS: &[&str] = &["--state-dir", "--base-dir", "--home-dir"];

impl Args {
    fn parse(raw: Vec<String>) -> Result<Self, String> {
        let mut flags = Vec::new();
        let mut positionals = Vec::new();
        let mut iter = raw.into_iter();
        while let Some(arg) = iter.next() {
            if arg == "--" {
                positionals.extend(iter);
                break;
            }
            if arg.starts_with('-') && arg.len() > 1 {
                if let Some((name, value)) = arg.split_once('=') {
                    if DIR_FLAGS.contains(&name) && (value.trim().is_empty() || value == "--") {
                        return Err(format!("{name} needs a non-empty value"));
                    }
                    flags.push((name.to_owned(), Some(value.to_owned())));
                } else if SWITCHES.contains(&arg.as_str()) {
                    flags.push((arg, None));
                } else {
                    let value = iter.next().ok_or_else(|| format!("{arg} needs a value"))?;
                    if value == "--" {
                        return Err(format!("{arg} needs a value"));
                    }
                    if DIR_FLAGS.contains(&arg.as_str()) && value.trim().is_empty() {
                        return Err(format!("{arg} needs a non-empty value"));
                    }
                    flags.push((arg, Some(value)));
                }
            } else {
                positionals.push(arg);
            }
        }
        Ok(Self { flags, positionals })
    }

    fn value(&self, name: &str) -> Option<String> {
        self.flags
            .iter()
            .rev()
            .find(|(n, _)| n == name)
            .and_then(|(_, v)| v.clone())
    }

    fn values(&self, name: &str) -> Vec<String> {
        self.flags
            .iter()
            .filter(|(n, _)| n == name)
            .filter_map(|(_, v)| v.clone())
            .collect()
    }

    fn has(&self, name: &str) -> bool {
        self.flags.iter().any(|(n, _)| n == name)
    }

    fn state_dir(&self) -> Result<PathBuf, String> {
        let base_dir = self
            .flags
            .iter()
            .rev()
            .find(|(n, _)| n == "--base-dir" || n == "--home-dir")
            .and_then(|(_, v)| v.clone())
            .map(PathBuf::from);
        home::resolve_state_dir(self.value("--state-dir").map(PathBuf::from), base_dir)
    }

    /// A repeated `--scope` (the upstream CLI's flag) or `--scopes <list>`; both replace the
    /// standard set. Duplicates go; the first place counts.
    fn scopes(&self) -> Result<Vec<String>, String> {
        let repeated = self.values("--scope");
        if !repeated.is_empty() {
            return auth::parse_scopes(&repeated.join(" "));
        }
        match self.value("--scopes") {
            Some(list) => auth::parse_scopes(&list),
            None => Ok(STANDARD_SCOPES.iter().map(|s| s.to_string()).collect()),
        }
    }

    fn ttl(&self, default: u64) -> Result<u64, String> {
        match self.value("--ttl") {
            Some(ttl) => auth::parse_ttl_ms(&ttl).ok_or_else(|| format!("invalid --ttl `{ttl}`")),
            None => Ok(default),
        }
    }

    /// Fails on a flag the command does not know.
    fn only(&self, known: &[&str]) -> Result<(), String> {
        const COMMON: &[&str] = &["--base-dir", "--home-dir", "--state-dir"];
        match self
            .flags
            .iter()
            .find(|(n, _)| !known.contains(&n.as_str()) && !COMMON.contains(&n.as_str()))
        {
            Some((name, _)) => Err(format!("unknown flag `{name}`")),
            None => Ok(()),
        }
    }
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// The host, and the port when one is named: the flags, else `CONN_HOST` and `CONN_PORT`.
fn host_and_port(args: &Args, env: impl Fn(&str) -> Option<String>) -> (String, Option<String>) {
    (
        args.value("--host")
            .or_else(|| env("CONN_HOST"))
            .unwrap_or_else(|| "127.0.0.1".into()),
        args.value("--port").or_else(|| env("CONN_PORT")),
    )
}

/// Reads a command line (without the program name).
pub fn parse(raw: Vec<String>) -> Result<Command, String> {
    let args = Args::parse(raw)?;
    if args.has("--help") || args.has("-h") {
        return Ok(Command::Help);
    }
    if args.has("--version") {
        return Ok(Command::Version);
    }
    let words: Vec<&str> = args.positionals.iter().map(String::as_str).collect();
    let state_dir = args.state_dir()?;
    let json = args.has("--json");
    match words.as_slice() {
        ["help", ..] => Ok(Command::Help),
        ["acp-mcp-bridge"] => Ok(Command::AcpMcpBridge),
        ["pair"] => {
            args.only(&["--scopes", "--ttl", "--label"])?;
            Ok(Command::Pair {
                state_dir,
                scopes: args.scopes()?,
                ttl_ms: args.ttl(PAIRING_CODE_TTL_MS)?,
                label: args
                    .value("--label")
                    .unwrap_or_else(|| "conn-server pair".into()),
            })
        }
        ["auth", "pairing", "create"] => {
            args.only(&[
                "--scope",
                "--scopes",
                "--ttl",
                "--label",
                "--base-url",
                "--json",
            ])?;
            Ok(Command::PairingCreate {
                state_dir,
                scopes: args.scopes()?,
                ttl_ms: args.ttl(PAIRING_CODE_TTL_MS)?,
                label: args.value("--label"),
                base_url: args.value("--base-url"),
                json,
            })
        }
        ["auth", "pairing", "list"] => {
            args.only(&["--json"])?;
            Ok(Command::PairingList { state_dir, json })
        }
        ["auth", "pairing", "revoke", id] => {
            args.only(&[])?;
            Ok(Command::PairingRevoke {
                state_dir,
                id: (*id).to_owned(),
            })
        }
        ["auth", "session", "issue"] => {
            args.only(&[
                "--scope",
                "--scopes",
                "--ttl",
                "--label",
                "--subject",
                "--token-only",
                "--json",
            ])?;
            Ok(Command::SessionIssue {
                state_dir,
                request: SessionArgs {
                    scopes: args.scopes()?,
                    ttl_ms: args.ttl(SESSION_TTL_MS)?,
                    label: args.value("--label"),
                    subject: args.value("--subject"),
                },
                token_only: args.has("--token-only"),
                json,
            })
        }
        ["auth", "session", "list"] => {
            args.only(&["--json"])?;
            Ok(Command::SessionList { state_dir, json })
        }
        ["auth", "session", "revoke", id] => {
            args.only(&[])?;
            Ok(Command::SessionRevoke {
                state_dir,
                id: (*id).to_owned(),
            })
        }
        ["thread", ..] => thread_args(&args, &words, state_dir),
        [] | ["serve" | "start"] | ["serve" | "start", _] => serve_args(&args, state_dir),
        // Retired command names require an explicit `serve` to open a folder of that name.
        [cwd]
            if !matches!(
                *cwd,
                "pair" | "auth" | "project" | "thread" | "environment" | "screen"
            ) && Path::new(cwd).is_dir() =>
        {
            serve_args(&args, state_dir)
        }
        _ => Err(format!("unknown command `{}`", words.join(" "))),
    }
}

/// `thread list|start|send|show`, with the flags `apps/server/src/cli/thread.ts` takes.
fn thread_args(args: &Args, words: &[&str], state_dir: PathBuf) -> Result<Command, String> {
    use thread::ThreadCommand;
    let json = args.has("--json");
    let wait = args.has("--wait");
    let command = match words {
        ["thread", "list"] => {
            args.only(&["--project", "--json"])?;
            ThreadCommand::List {
                project: args.value("--project").unwrap_or_else(|| ".".into()),
                json,
            }
        }
        ["thread", "start", project, message] => {
            args.only(&[
                "--title",
                "--provider",
                "--model",
                "--worktree",
                "--branch",
                "--wait",
                "--json",
            ])?;
            ThreadCommand::Start {
                project: (*project).to_owned(),
                message: (*message).to_owned(),
                title: args.value("--title"),
                provider: args.value("--provider"),
                model: args.value("--model"),
                worktree: args.value("--worktree"),
                branch: args.value("--branch"),
                wait,
                json,
            }
        }
        ["thread", "send", thread, message] => {
            args.only(&["--wait", "--json"])?;
            ThreadCommand::Send {
                thread: (*thread).to_owned(),
                message: (*message).to_owned(),
                wait,
                json,
            }
        }
        ["thread", "show", thread] => {
            args.only(&["--messages", "--json"])?;
            let messages = match args.value("--messages") {
                Some(n) => n
                    .parse()
                    .map_err(|_| format!("--messages takes a whole number, not `{n}`"))?,
                None => 10,
            };
            ThreadCommand::Show {
                thread: (*thread).to_owned(),
                messages,
                json,
            }
        }
        _ => return Err(format!("unknown command `{}`", words.join(" "))),
    };
    Ok(Command::Thread { state_dir, command })
}

fn serve_args(args: &Args, state_dir: PathBuf) -> Result<Command, String> {
    args.only(&[
        "--listen",
        "--host",
        "--port",
        "--label",
        "--no-browser",
        "--auto-bootstrap-project-from-cwd",
        "--dev-url",
        "--tailscale-serve",
        "--tailscale-serve-port",
        "--lan",
        "--log-websocket-events",
        "--log-ws-events",
        "--session-idle-timeout",
        "--sdk-host",
        "--scratch-dir",
    ])?;
    let subcommand = args.positionals.first().map(String::as_str);
    let positional_cwd = match subcommand {
        Some("serve" | "start") => args.positionals.get(1),
        _ => args.positionals.first(),
    };
    let cwd = match positional_cwd {
        Some(dir) => PathBuf::from(dir),
        None => std::env::current_dir().map_err(|e| format!("current folder: {e}"))?,
    };
    let cwd = std::fs::canonicalize(&cwd).map_err(|e| format!("{}: {e}", cwd.display()))?;
    let listen = match args.value("--listen") {
        Some(listen) => listen
            .parse()
            .map_err(|_| format!("--listen takes host:port, not `{listen}`"))?,
        None => {
            let (host, port) = host_and_port(args, env);
            let port = match port {
                Some(port) => port.parse().map_err(|_| format!("invalid port `{port}`"))?,
                None => free_port(&host, DEFAULT_PORT),
            };
            resolve(&host, port)?
        }
    };
    let mut projects = Vec::new();
    // The spike's default, kept for the bare form: no subcommand.
    let bare = subcommand.is_none_or(|s| s != "serve" && s != "start");
    if args.has("--auto-bootstrap-project-from-cwd") || bare {
        projects.push(cwd.clone());
    }
    let session_idle = match args
        .value("--session-idle-timeout")
        .or_else(|| env("CONN_SESSION_IDLE_TIMEOUT"))
    {
        None => conn_engine::IdleTimeout::ProviderDefault,
        Some(minutes) => match minutes.parse::<u64>() {
            Ok(0) => conn_engine::IdleTimeout::Disabled,
            Ok(minutes) => conn_engine::IdleTimeout::After(std::time::Duration::from_secs(
                minutes.saturating_mul(60),
            )),
            Err(_) => return Err(format!("invalid --session-idle-timeout `{minutes}`")),
        },
    };
    let scratch_dir = args
        .value("--scratch-dir")
        .or_else(|| env("CONN_SCRATCH_DIR"))
        .map(|dir| home::absolute_dir(&dir, &cwd));
    Ok(Command::Serve(ServeArgs {
        listen,
        state_dir,
        projects,
        label: args.value("--label"),
        cwd,
        session_idle,
        sdk_host: args.value("--sdk-host").map(PathBuf::from),
        scratch_dir,
    }))
}

fn resolve(host: &str, port: u16) -> Result<SocketAddr, String> {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("{host}: {e}"))?
        .next()
        .ok_or_else(|| format!("{host}: no address"))
}

/// `findAvailablePort`: the first free port from `start` up.
fn free_port(host: &str, start: u16) -> u16 {
    (start..=u16::MAX)
        .find(|port| {
            resolve(host, *port)
                .ok()
                .is_some_and(|addr| TcpListener::bind(addr).is_ok())
        })
        .unwrap_or(0)
}

/// Runs a command other than `serve`. Returns the exit code.
pub fn run(command: Command) -> i32 {
    if let Command::Thread { state_dir, command } = command {
        return thread::run(&state_dir, command);
    }
    if matches!(command, Command::AcpMcpBridge) {
        return crate::acp_mcp_bridge::main();
    }
    match run_inner(command) {
        Ok(()) => 0,
        Err(message) => {
            eprintln!("{message}");
            1
        }
    }
}

fn open_auth(state_dir: &Path) -> Result<std::sync::Arc<AuthStore>, String> {
    AuthStore::open(state_dir.join("auth.json")).map_err(|e| {
        format!(
            "could not read {}: {e}",
            state_dir.join("auth.json").display()
        )
    })
}

fn print(text: String) {
    let mut out = io::stdout().lock();
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

/// What the upstream CLI's `auth` commands print: the formatted text, whose last line already ends
/// in a newline, through `Console.log`, which adds one more.
fn log(text: String) {
    print(format!("{text}\n"));
}

fn pretty(value: &Value) -> String {
    format!("{}\n", serde_json::to_string_pretty(value).expect("json"))
}

fn client_text(client: &conn_contract::AuthClientMetadata) -> String {
    let device = serde_json::to_value(client.device_type)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .filter(|d| d != "unknown");
    let details: Vec<String> = [
        client.label.clone(),
        device,
        client.os.clone(),
        client.browser.clone(),
        client.ip_address.clone(),
    ]
    .into_iter()
    .flatten()
    .filter(|s| !s.is_empty())
    .collect();
    if details.is_empty() {
        "unlabeled client".into()
    } else {
        details.join(" | ")
    }
}

fn run_inner(command: Command) -> Result<(), String> {
    match command {
        Command::Help => print(format!("{USAGE}\n")),
        Command::Version => print(format!(
            "conn-server {} (upstream server {} contract, contract digest {})\n",
            env!("CARGO_PKG_VERSION"),
            crate::environment::CONTRACT_SERVER_VERSION,
            conn_contract::contract_digest()
                .get(..12)
                .unwrap_or_default()
        )),
        Command::Serve(_) => return Err("serve runs from main".into()),
        Command::Thread { .. } | Command::AcpMcpBridge => {
            return Err("thread and acp-mcp-bridge run from run".into());
        }
        Command::Pair {
            state_dir,
            scopes,
            ttl_ms,
            label,
        } => {
            let runtime = home::read_runtime_state(&state_dir).ok_or_else(|| {
                format!("No running Conn Server found for {}.", state_dir.display())
            })?;
            let issued = open_auth(&state_dir)?
                .issue_pairing(PairingRequest {
                    scopes,
                    label: Some(label.clone()),
                    ttl_ms,
                    session_ttl_ms: None,
                })
                .map_err(|e| e.to_string())?;
            let url = format!("{}/pair#token={}", runtime.origin, issued.code);
            print(format!(
                "Pairing with {label} ({origin}).\n\nPairing URL: {url}\nToken: {code}\nExpires: {expires}\n",
                origin = runtime.origin,
                code = issued.code,
                expires = iso_from_ms(issued.expires_at_ms),
            ));
        }
        Command::PairingCreate {
            state_dir,
            scopes,
            ttl_ms,
            label,
            base_url,
            json,
        } => {
            let issued = open_auth(&state_dir)?
                .issue_pairing(PairingRequest {
                    scopes,
                    label,
                    ttl_ms,
                    session_ttl_ms: None,
                })
                .map_err(|e| e.to_string())?;
            let pair_url = base_url
                .map(|base| format!("{}/pair#token={}", base.trim_end_matches('/'), issued.code));
            if json {
                let mut body = json!({ "id": issued.id, "credential": issued.code });
                if let Some(label) = &issued.label {
                    body["label"] = json!(label);
                }
                body["scopes"] = json!(issued.scopes);
                body["expiresAt"] = json!(iso_from_ms(issued.expires_at_ms));
                if let Some(url) = &pair_url {
                    body["pairUrl"] = json!(url);
                }
                log(pretty(&body));
            } else {
                let mut lines = vec![
                    format!("Issued client pairing token {}.", issued.id),
                    format!("Token: {}", issued.code),
                ];
                if let Some(url) = pair_url {
                    lines.push(format!("Pair URL: {url}"));
                }
                lines.push(format!("Expires at: {}", iso_from_ms(issued.expires_at_ms)));
                log(format!("{}\n", lines.join("\n")));
            }
        }
        Command::PairingList { state_dir, json } => {
            let links = open_auth(&state_dir)?.pairing_links();
            let scopes_of = |l: &conn_contract::AuthPairingLink| -> Vec<Value> {
                match &l.permissions {
                    Some(p) => p
                        .iter()
                        .map(|s| {
                            serde_json::to_value(s).expect("a scope literal always serializes")
                        })
                        .collect(),
                    None => l
                        .scopes
                        .iter()
                        .map(|s| {
                            serde_json::to_value(s).expect("a scope literal always serializes")
                        })
                        .collect(),
                }
            };
            if json {
                let rows: Vec<Value> = links
                    .iter()
                    .map(|l| {
                        let mut row = json!({ "id": l.id });
                        if let Some(label) = &l.label {
                            row["label"] = json!(label);
                        }
                        row["scopes"] = json!(scopes_of(l));
                        row["createdAt"] = json!(l.created_at);
                        row["expiresAt"] = json!(l.expires_at);
                        row
                    })
                    .collect();
                log(pretty(&json!(rows)));
            } else if links.is_empty() {
                log("No active pairing credentials.\n".into());
            } else {
                let blocks: Vec<String> = links
                    .iter()
                    .map(|l| {
                        let scopes: Vec<String> = scopes_of(l)
                            .iter()
                            .filter_map(|s| s.as_str().map(str::to_owned))
                            .collect();
                        format!(
                            "{}{}\n  scopes: {}\n  created: {}\n  expires: {}",
                            l.id,
                            l.label
                                .as_ref()
                                .map(|x| format!(" ({x})"))
                                .unwrap_or_default(),
                            scopes.join(" "),
                            l.created_at,
                            l.expires_at
                        )
                    })
                    .collect();
                log(format!("{}\n", blocks.join("\n\n")));
            }
        }
        Command::PairingRevoke { state_dir, id } => {
            let revoked = open_auth(&state_dir)?
                .revoke_pairing_link(&id)
                .map_err(|e| e.to_string())?;
            log(if revoked {
                format!("Revoked pairing credential {id}.\n")
            } else {
                format!("No active pairing credential found for {id}.\n")
            });
        }
        Command::SessionIssue {
            state_dir,
            request,
            token_only,
            json,
        } => {
            let issued = open_auth(&state_dir)?
                .issue_session(SessionRequest {
                    scopes: request.scopes,
                    label: request.label,
                    subject: request.subject,
                    ttl_ms: request.ttl_ms,
                })
                .map_err(|e| e.to_string())?;
            let p = &issued.principal;
            let client = issued.client.to_contract();
            if token_only {
                log(format!("{}\n", issued.token));
            } else if json {
                // `formatIssuedSession`: these keys in this order, the client as stored.
                #[derive(serde::Serialize)]
                #[serde(rename_all = "camelCase")]
                struct Issued<'a> {
                    session_id: &'a str,
                    token: &'a str,
                    method: &'a str,
                    scopes: &'a [String],
                    subject: &'a str,
                    client: &'a conn_contract::AuthClientMetadata,
                    expires_at: String,
                }
                let body = Issued {
                    session_id: &p.session_id,
                    token: &issued.token,
                    method: "bearer-access-token",
                    scopes: &p.scopes,
                    subject: &p.subject,
                    client: &client,
                    expires_at: iso_from_ms(p.expires_at_ms),
                };
                let text = serde_json::to_string_pretty(&body)
                    .map_err(|e| format!("could not print the session: {e}"))?;
                log(format!("{text}\n"));
            } else {
                log(format!(
                    "Issued bearer access token {}.\nScopes: {}\nToken: {}\nSubject: {}\nClient: {}\nExpires at: {}\n",
                    p.session_id,
                    p.scopes.join(" "),
                    issued.token,
                    p.subject,
                    client_text(&client),
                    iso_from_ms(p.expires_at_ms)
                ));
            }
        }
        Command::SessionList { state_dir, json } => {
            let sessions = open_auth(&state_dir)?.client_sessions(None);
            if json {
                let rows: Vec<Value> = sessions
                    .iter()
                    .map(|s| {
                        json!({
                            "sessionId": s.session_id,
                            "method": s.method,
                            "scopes": s.permissions.clone().unwrap_or_default(),
                            "subject": s.subject,
                            "client": s.client,
                            "connected": s.connected,
                            "issuedAt": s.issued_at,
                            "expiresAt": s.expires_at,
                            "lastConnectedAt": s.last_connected_at,
                        })
                    })
                    .collect();
                log(pretty(&json!(rows)));
            } else if sessions.is_empty() {
                log("No active sessions.\n".into());
            } else {
                let blocks: Vec<String> = sessions
                    .iter()
                    .map(|s| {
                        let scopes: Vec<String> = s
                            .permissions
                            .iter()
                            .flatten()
                            .flatten()
                            .filter_map(|x| serde_json::to_value(x).ok()?.as_str().map(str::to_owned))
                            .collect();
                        format!(
                            "{}{}\n  scopes: {}\n  method: bearer-access-token\n  subject: {}\n  client: {}\n  issued: {}\n  last connected: {}\n  expires: {}",
                            s.session_id,
                            if s.connected { " connected" } else { "" },
                            scopes.join(" "),
                            s.subject,
                            client_text(&s.client),
                            s.issued_at,
                            s.last_connected_at.as_deref().unwrap_or("never"),
                            s.expires_at
                        )
                    })
                    .collect();
                log(format!("{}\n", blocks.join("\n\n")));
            }
        }
        Command::SessionRevoke { state_dir, id } => {
            let revoked = open_auth(&state_dir)?
                .revoke_session(None, &id)
                .map_err(|e| e.to_string())?
                .unwrap_or(false);
            log(if revoked {
                format!("Revoked session {id}.\n")
            } else {
                format!("No active session found for {id}.\n")
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    /// Only `CONN_HOST` and `CONN_PORT` place the server, whatever else is set.
    #[test]
    fn no_other_variable_names_the_host_or_port() {
        let args = Args::parse(vec!["serve".into()]).unwrap();
        let retired = |name: &str| (!name.starts_with("CONN_")).then(|| "4100".into());
        assert_eq!(host_and_port(&args, retired), ("127.0.0.1".into(), None));
        let current = |name: &str| match name {
            "CONN_HOST" => Some("192.0.2.4".into()),
            "CONN_PORT" => Some("4200".into()),
            _ => Some("4100".into()),
        };
        assert_eq!(
            host_and_port(&args, current),
            ("192.0.2.4".into(), Some("4200".into()))
        );
    }

    #[test]
    fn session_idle_override_preserves_zero_and_explicit_minutes() {
        for (minutes, policy) in [
            (0, conn_engine::IdleTimeout::Disabled),
            (7, conn_engine::IdleTimeout::After(Duration::from_secs(420))),
        ] {
            let Command::Serve(serve) =
                parse(args(&format!("serve --session-idle-timeout {minutes}"))).unwrap()
            else {
                panic!("expected serve")
            };
            assert_eq!(serve.session_idle, policy);
        }
    }

    #[test]
    fn reads_orbits_start_line() {
        let Command::Serve(serve) = parse(args(
            "serve --host=0.0.0.0 --port=3773 --no-browser --state-dir /tmp/x",
        ))
        .unwrap() else {
            panic!("not serve")
        };
        assert_eq!(serve.listen, "0.0.0.0:3773".parse().unwrap());
        assert_eq!(serve.state_dir, PathBuf::from("/tmp/x"));
        // `serve` offers no project of its own; a thread binds its folder.
        assert!(serve.projects.is_empty());
        assert_eq!(serve.scratch_dir, None);
        let Command::Serve(serve) = parse(args(
            "serve --state-dir /tmp/x --scratch-dir /home/orbit/./work/..",
        ))
        .unwrap() else {
            panic!("not serve")
        };
        assert_eq!(serve.scratch_dir, Some(PathBuf::from("/home/orbit")));
    }

    #[test]
    fn reads_the_auth_commands_orbit_runs() {
        assert_eq!(
            parse(args(
                "auth session issue --label Orbit --token-only --state-dir /s"
            ))
            .unwrap(),
            Command::SessionIssue {
                state_dir: "/s".into(),
                request: SessionArgs {
                    scopes: STANDARD_SCOPES.iter().map(|s| s.to_string()).collect(),
                    ttl_ms: SESSION_TTL_MS,
                    label: Some("Orbit".into()),
                    subject: None,
                },
                token_only: true,
                json: false,
            }
        );
        assert_eq!(
            parse(args("auth session list --json --state-dir /s")).unwrap(),
            Command::SessionList {
                state_dir: "/s".into(),
                json: true
            }
        );
        assert!(parse(args("auth session issue --bogus 1")).is_err());
        assert!(parse(args("auth session issue --scopes root")).is_err());
        assert!(parse(args("frobnicate")).is_err());
    }

    /// `project add` and `serve --project` are gone (7D-8d): a thread binds its folder
    /// without a project row, so both are refused instead of read.
    #[test]
    fn retired_project_registration_is_refused() {
        assert!(parse(args("project add /tmp --title Web --state-dir /s")).is_err());
        assert!(parse(args("serve --project /tmp --state-dir /s")).is_err());
        assert!(parse(args("--project /tmp --state-dir /s")).is_err());
        assert!(!USAGE.contains("project add"));
        assert!(!USAGE.contains("[--project <dir>]"));
    }

    /// Managed mode is gone (plan 227, 2D-3): `--managed-provision` is an unknown flag, in
    /// both spellings and with or without `serve`, and the usage no longer lists it.
    #[test]
    fn removed_managed_provision_flag_is_refused() {
        for line in [
            "--managed-provision /etc/conn/provision.json",
            "serve --managed-provision /etc/conn/provision.json",
            "serve --managed-provision=/etc/conn/provision.json --state-dir /s",
        ] {
            let error = parse(args(line)).expect_err(line);
            assert!(
                error.contains("unknown flag `--managed-provision`"),
                "`{line}` must refuse the flag, got `{error}`"
            );
        }
        assert!(
            !USAGE.contains("managed"),
            "USAGE must not list managed mode"
        );
        assert!(matches!(
            parse(args("serve --state-dir /s")),
            Ok(Command::Serve(_))
        ));
    }

    #[test]
    fn retired_link_orbit_is_an_unknown_command() {
        for line in [
            "environment link-orbit env-1",
            "environment link-orbit env-1 --state-dir /s",
            "environment link-orbit env-1 --access full-access",
            "environment",
        ] {
            let error = parse(args(line)).expect_err(line);
            assert!(
                error.contains("unknown command"),
                "`{line}` must be an unknown command, got `{error}`"
            );
        }
        assert!(
            !USAGE.contains("link-orbit"),
            "USAGE must not list the retired command"
        );
        assert!(
            !USAGE.contains("environment"),
            "USAGE must not list an environment command"
        );
    }

    #[test]
    fn standard_start_with_base_dir_uses_userdata() {
        let Command::Serve(serve) =
            parse(args("--host 127.0.0.1 --port 3773 --base-dir /tmp/conn")).unwrap()
        else {
            panic!("expected serve")
        };
        assert_eq!(serve.listen, "127.0.0.1:3773".parse().unwrap());
        assert_eq!(serve.state_dir, PathBuf::from("/tmp/conn/userdata"));
        assert!(serve.projects.contains(&serve.cwd));
    }

    #[test]
    fn retired_desktop_flags_are_unknown() {
        for (flag, value) in [
            ("--bootstrap-fd", "3"),
            ("--mode", "desktop"),
            ("--gateway-url", "https://hub.example"),
        ] {
            for line in [format!("{flag} {value}"), format!("serve {flag}={value}")] {
                assert_eq!(
                    parse(args(&line)).expect_err(&line),
                    format!("unknown flag `{flag}`")
                );
            }
            assert!(
                !USAGE
                    .split_whitespace()
                    .any(|word| word.trim_matches(['[', ']']) == flag)
            );
        }
    }

    #[test]
    fn serve_parser_rejects_empty_dir_flags_and_separator_as_flag_value() {
        for raw in [
            vec!["serve", "--state-dir="],
            vec!["serve", "--base-dir="],
            vec!["serve", "--home-dir="],
            vec!["serve", "--state-dir", ""],
            vec!["serve", "--base-dir", "   "],
            vec!["serve", "--state-dir", "--"],
            vec!["serve", "--state-dir", "--", "/tmp/other"],
            vec!["serve", "--base-dir", "--"],
            vec!["serve", "--home-dir", "--"],
            vec!["serve", "--state-dir=--"],
            vec!["serve", "--base-dir=--"],
        ] {
            let argv: Vec<String> = raw.iter().map(|s| (*s).to_owned()).collect();
            assert!(
                parse(argv).is_err(),
                "cli::parse must reject malformed directory flag in {raw:?}"
            );
        }
    }

    #[test]
    fn usage_documents_listen_fds_for_socket_activation_probe() {
        assert_eq!(
            parse(vec!["serve".into(), "--help".into()]),
            Ok(Command::Help),
            "conn-server serve --help resolves to Command::Help"
        );
        assert!(
            USAGE.contains("LISTEN_FDS") && USAGE.contains("LISTEN_PID"),
            "USAGE must document LISTEN_FDS and LISTEN_PID so orbit-agent can detect socket activation support"
        );
    }
}
