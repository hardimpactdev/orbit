//! One Schedule intent renders its script, service and timer.
//!
//! Ported from the old Orbit agent, `apps/agent/src/commands/schedules/spec.rs` (`valid_id`,
//! `ExecutionContext`, `directive`, `render`, `execution`). The service runs the script in a shell with a fixed
//! environment set by `env -i`. The command lives only in the script, which its group can read. The service and
//! timer are world-readable.

use serde::{Deserialize, Serialize};

use super::{Desired, Paths, ScheduleError, failed};

const MARKER: &str = "X-Orbit-Schedule-ID=";
const CONTEXT: &str = "# X-Orbit-Execution-Context=";

/// Who runs a Schedule, and where.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct ExecutionContext {
    pub user: String,
    pub group: String,
    pub home: String,
    pub working_directory: String,
    pub shell: String,
    pub login_shell: bool,
}

/// What `schedule.create` installs.
#[derive(Debug, Clone)]
pub struct Intent {
    pub id: String,
    pub context: ExecutionContext,
    /// The container's `PATH`: the runtime folder's PHP and programs first.
    pub path: String,
    pub desired: Desired,
    pub calendar: String,
    pub command: String,
    pub timeout_seconds: u32,
}

pub struct Artifacts {
    pub script: String,
    pub service: String,
    pub timer: String,
}

/// A Schedule id is a UUID of version 1 to 5, in lower case.
pub fn valid_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(i, byte)| {
            if [8, 13, 18, 23].contains(&i) {
                *byte == b'-'
            } else {
                byte.is_ascii_digit() || (b'a'..=b'f').contains(byte)
            }
        })
        && (b'1'..=b'5').contains(&bytes[14])
        && b"89ab".contains(&bytes[19])
}

/// The marker line of the service and timer.
pub fn unit_marker(id: &str) -> String {
    format!("{MARKER}{id}")
}

/// The marker line of the script.
pub fn script_marker(id: &str) -> String {
    format!("# {MARKER}{id}")
}

fn account(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}

fn absolute(value: &str) -> bool {
    value.starts_with('/') && !value.chars().any(char::is_control)
}

impl ExecutionContext {
    pub fn validate(&self) -> Result<(), ScheduleError> {
        if !account(&self.user)
            || self.user == "root"
            || !account(&self.group)
            || ![&self.home, &self.working_directory, &self.shell]
                .into_iter()
                .all(|s| absolute(s))
        {
            return Err(failed("execution-context"));
        }
        Ok(())
    }
}

/// Quotes one `ExecStart` argument, with systemd's specifier and variable expansion escaped. No
/// shell reads these values.
fn directive(value: &str) -> String {
    format!(
        "\"{}\"",
        value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%")
            .replace('$', "$$")
    )
}

/// Checks the calendar's text: printable ASCII, 1 to 255 bytes. systemd checks its meaning.
pub fn calendar_text(calendar: &str) -> Result<(), ScheduleError> {
    if calendar.is_empty()
        || calendar.len() > 255
        || !calendar.bytes().all(|b| (32..=126).contains(&b))
    {
        return Err(ScheduleError::CalendarInvalid {});
    }
    Ok(())
}

pub fn render(input: &Intent, paths: &Paths) -> Result<Artifacts, ScheduleError> {
    let context = &input.context;
    context.validate()?;
    if !(1..=86400).contains(&input.timeout_seconds)
        || input.command.is_empty()
        || input.command.len() > 4096
        || input.command.contains(['\0', '\r', '\n'])
        || !absolute(&input.path)
        || input.path.contains(['"', '\\'])
    {
        return Err(failed("specification"));
    }
    calendar_text(&input.calendar)?;
    let id = &input.id;
    let script = format!(
        "{}\n{CONTEXT}{}\n{}\n",
        script_marker(id),
        serde_json::to_string(context).map_err(|_| failed("execution-context"))?,
        input.command
    );
    let user = &context.user;
    let exec = [
        "/usr/bin/env".to_owned(),
        "-i".to_owned(),
        directive(&format!("PATH={}", input.path)),
        directive(&format!("HOME={}", context.home)),
        directive(&format!("SHELL={}", context.shell)),
        directive(&format!("USER={user}")),
        directive(&format!("LOGNAME={user}")),
        directive(&context.shell),
    ]
    .join(" ");
    let login = if context.login_shell { " --login" } else { "" };
    let service = format!(
        "[Unit]\nDescription=Orbit Schedule {id}\n{marker}\nAfter=network.target\n\n[Service]\nType=oneshot\nUser={user}\nGroup={group}\nWorkingDirectory={directory}\nExecStart={exec}{login} {script_path}\nTimeoutStartSec={timeout}\n{hooks}",
        marker = unit_marker(id),
        hooks = hooks(paths, id),
        group = context.group,
        directory = context
            .working_directory
            .replace('\\', "\\\\")
            .replace('%', "%%"),
        script_path = paths.script,
        timeout = input.timeout_seconds,
    );
    let timer = format!(
        "[Unit]\nDescription=Orbit Schedule timer {id}\n{marker}\n\n[Timer]\nOnCalendar={calendar}\nPersistent=false\nDeferReactivation=true\nUnit={service}\n\n[Install]\nWantedBy=timers.target\n",
        marker = unit_marker(id),
        calendar = input.calendar.replace('%', "%%"),
        service = paths.service_unit,
    );
    Ok(Artifacts {
        script,
        service,
        timer,
    })
}

const START_HOOK: &str = "ExecStartPre=";
const STOP_HOOK: &str = "ExecStopPost=";

/// The service's lines that record a run, as root. `ExecStartPre` keeps when it started and what started it; it never
/// stops the command from running. `ExecStopPost` adds how it ended and writes `<runs>/<id>` whole, then renames it: one
/// line of `<unix seconds> <SERVICE_RESULT> <EXIT_CODE> <EXIT_STATUS> <start in unix seconds> <timer|manual>`, `-` for
/// what is not known. The container's [`super::reporter`] sends it to the agent ([`super::runs`]); it holds no command and
/// no output. `$$` and `%%` are systemd's escapes.
fn hooks(paths: &Paths, id: &str) -> String {
    let shell = |script: &str| script.replace('$', "$$").replace('%', "%%");
    format!(
        "{START_HOOK}-+/bin/sh -c '{}' sh {starts} {id}\n{STOP_HOOK}+/bin/sh -c '{}' sh {runs} {id} {starts}\n",
        shell(START_PRE),
        shell(STOP_POST),
        starts = paths.starts,
        runs = paths.runs,
    )
}

/// An installed service with the current [`hooks`], and everything else as it is.
pub fn with_current_hooks(service: &str, paths: &Paths, id: &str) -> String {
    let mut text = String::new();
    for line in service.lines() {
        if !line.starts_with(START_HOOK) && !line.starts_with(STOP_HOOK) {
            text.push_str(line);
            text.push('\n');
        }
    }
    text + &hooks(paths, id)
}

/// The `ExecStartPre` shell, before systemd's escapes: `$1` the starts folder, `$2` the Schedule id. systemd names the
/// timer that started a run in `TRIGGER_UNIT` and sets nothing for a run by hand. It is read here, as the run starts, so a
/// timer that fires while a run by hand goes on does not claim that run.
pub(crate) const START_PRE: &str = r#"umask 077; by=${TRIGGER_UNIT:+timer}; mkdir -p -- "$1" && echo "$(date +%s) ${by:-manual}" > "$1/$2""#;

/// The `ExecStopPost` shell, before systemd's escapes: `$1` the runs folder, `$2` the Schedule id, `$3` the starts folder.
pub(crate) const STOP_POST: &str = r#"umask 077; start=$(cat -- "$3/$2" 2>/dev/null); rm -f -- "$3/$2"; mkdir -p -- "$1" && echo "$(date +%s) ${SERVICE_RESULT:--} ${EXIT_CODE:--} ${EXIT_STATUS:--} ${start:-- -}" > "$1/.$2" && mv -f -- "$1/.$2" "$1/$2""#;

/// The context and command of an installed script.
pub fn execution(script: &str, id: &str) -> Result<(ExecutionContext, String), ScheduleError> {
    let mut lines = script.lines();
    if lines.next() != Some(script_marker(id).as_str()) {
        return Err(ScheduleError::ArtifactConflict {});
    }
    let context: ExecutionContext = serde_json::from_str(
        lines
            .next()
            .and_then(|line| line.strip_prefix(CONTEXT))
            .ok_or_else(|| failed("execution-context"))?,
    )
    .map_err(|_| failed("execution-context"))?;
    context.validate()?;
    let command = lines.next().ok_or_else(|| failed("specification"))?;
    if command.is_empty()
        || command.len() > 4096
        || command.contains('\0')
        || lines.next().is_some()
    {
        return Err(failed("specification"));
    }
    Ok((context, command.into()))
}
