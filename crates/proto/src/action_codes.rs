//! The error codes and step names an agent answers with.
//!
//! A failed action's code is one of the agent's own words, and callers branch on it. Its text is not: it may quote what the order
//! held. So who must not repeat the text needs to know a code when it sees one ([`is_action_code`]).
//!
//! `action_codes.txt` is made from the agent's sources. The agent's test `action_codes` fails while a code is missing there, and
//! writes the file with `ORBIT_WRITE_ACTION_CODES=1`.

/// Every code, one on each line, sorted.
pub const ACTION_CODES: &str = include_str!("action_codes.txt");

/// The steps and phases an agent names as the place of a failure, from its own words. A step of a role or a Project is none of
/// them: its name comes from an order. The agent's test `action_codes` fails while a phase of an Instance is missing here.
pub const ACTION_STEPS: &[&str] = &[
    "access",
    "acl",
    "address",
    "after",
    "after_activation",
    "attach",
    "autostart",
    "awake",
    "bind",
    "build",
    "caddy",
    "checkout",
    "check",
    "cleanup",
    "clone",
    "commit",
    "conn",
    "connect",
    "container",
    "daemon-reload",
    "detach",
    "disable",
    "discard_old",
    "enable",
    "environment",
    "expose",
    "fence",
    "fetch",
    "fleet",
    "github",
    "home",
    "host",
    "inspect-artifacts",
    "install",
    "isolate",
    "logs",
    "mail",
    "materialize_web",
    "mirror",
    "model",
    "model_sync",
    "network",
    "park",
    "park_preparation",
    "php_bridge",
    "php_index",
    "pin",
    "power",
    "power_sleep",
    "presence",
    "probe",
    "processes",
    "public",
    "public_ready",
    "quiesce",
    "ready",
    "reawaken_web",
    "recover",
    "releases",
    "remove",
    "reporter",
    "retire_previous",
    "run-hooks",
    "runtime_env",
    "schedule-group",
    "second_resume",
    "seed",
    "stage_and_push",
    "start",
    "start_units",
    "steps",
    "stop",
    "switch",
    "systemd",
    "volume",
    "wake",
    "write",
    "execution-context",
    "inspect",
    "inspect-service",
    "read",
    "run",
    "specification",
    "verify",
    crate::create_failure::SNAPSHOT_MISSING,
    crate::create_failure::MEMORY_INSUFFICIENT,
    crate::instance_exec::failed_step::NOTHING_RAN,
    crate::instance_exec::failed_step::STOPPED,
    crate::instance_exec::failed_step::STOP_UNCONFIRMED,
];

/// Whether `step` is one of [`ACTION_STEPS`].
#[must_use]
pub fn is_action_step(step: &str) -> bool {
    ACTION_STEPS.contains(&step)
}

/// Whether `code` is one of the agent's. The Hub and its agents are updated together.
#[must_use]
pub fn is_action_code(code: &str) -> bool {
    !code.is_empty() && ACTION_CODES.lines().any(|known| known == code)
}
