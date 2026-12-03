//! Receipt orders for an admitted development-container Schedule.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use uuid::Uuid;

pub enum Control<'a> {
    Create { command: &'a str, enabled: bool },
    Enable,
    Disable,
    Run,
    Destroy,
}

pub struct Container<'a> {
    pub project: &'a str,
    pub name: &'a str,
    pub directory: &'a str,
    pub environment: &'a str,
    pub path: &'a str,
}

pub struct Schedule<'a> {
    pub id: Uuid,
    pub calendar: &'a str,
    pub timeout_seconds: i64,
}

/// Preserve step order for the receipt plan binder.
pub fn steps(
    schedule: &Schedule<'_>,
    container: &Container<'_>,
    control: Control<'_>,
) -> laravel::Result<Vec<(&'static str, Value)>> {
    if !(1..=255).contains(&schedule.calendar.len())
        || !schedule
            .calendar
            .bytes()
            .all(|b| (b' '..=b'~').contains(&b))
        || !(1..=86_400).contains(&schedule.timeout_seconds)
    {
        return Err(laravel::abort_with(422, "schedule.calendar_invalid"));
    }

    let id = schedule.id;
    let prefix = format!("orbit-schedule-{id}");
    let script = format!("/etc/orbit/schedules/{id}.sh");
    let service = format!("{prefix}.service");
    let timer = format!("{prefix}.timer");
    let manual = format!("{prefix}-manual.timer");
    let path = |unit: &str| format!("/etc/systemd/system/{unit}");
    let at = json!({"instance":{"project":container.project,"name":container.name}});

    let unit = |name: &str, enabled: bool, running: bool| {
        let mut input = json!({
            "at": at, "unit": name, "enabled": enabled,
            "state": if running { "running" } else { "stopped" },
            "strict": true, "budget_ms": 5000,
        });
        if !running {
            input["reset_failed"] = json!(true);
        }
        json!({"action":"systemd.unit.ensure","input":input})
    };
    let put = |path: &str, content: &str, mode: &str, group: u32| {
        json!({"action":"file.ensure","input":{
            "at":at,"path":path,"state":"file","content":{"blob":{"base64":STANDARD.encode(content)}},
            "owner":{"uid":0,"gid":group,"mode":mode},
        }})
    };
    let remove =
        |path: &str| json!({"action":"file.ensure","input":{"at":at,"path":path,"state":"absent"}});

    let directory = directive(container.directory)?;
    let environment = directive(container.environment)?;
    let executable_path = directive(container.path)?;
    let mut steps = vec![(
        "check-container",
        json!({"action":"incus.instance.read",
            "input":{"project":container.project,"name":container.name,"timeout_seconds":5},
            "expect":{"state":"present","status":"Running"},
        }),
    )];
    match control {
        Control::Create { command, enabled } => {
            let timeout = schedule.timeout_seconds;
            let calendar = schedule.calendar.replace('%', "%%");
            let service_bytes = format!(
                "[Unit]\nDescription=Orbit Schedule {id}\nX-Orbit-Schedule-ID={id}\nAfter=network.target\n\n\
                 [Service]\nType=oneshot\nUser=www-data\nGroup=www-data\nUMask=0007\nWorkingDirectory={directory}\n\
                 Environment=HOME=/var/www\nEnvironment=PATH={executable_path}\nEnvironmentFile=-{environment}\n\
                 ExecStart=/bin/bash {script}\nTimeoutStartSec={timeout}\nTimeoutStopSec=5\nSyslogIdentifier={prefix}\n"
            );
            let timer_bytes = format!(
                "[Unit]\nDescription=Orbit Schedule timer {id}\nX-Orbit-Schedule-ID={id}\n\n\
                 [Timer]\nOnCalendar={calendar}\nPersistent=false\nDeferReactivation=true\nAccuracySec=1s\nUnit={service}\n\n\
                 [Install]\nWantedBy=timers.target\n"
            );
            steps.extend([
                (
                    "script-directory",
                    json!({"action":"file.ensure","input":{
                        "at":at,"path":"/etc/orbit/schedules","state":"directory",
                        "owner":{"uid":0,"gid":0,"mode":"0755"},
                    }}),
                ),
                (
                    "install-script",
                    put(&script, &format!("{command}\n"), "0640", 33),
                ),
                (
                    "install-service",
                    put(&path(&service), &service_bytes, "0644", 0),
                ),
                ("install-timer", put(&path(&timer), &timer_bytes, "0644", 0)),
                ("apply-timer", unit(&timer, enabled, enabled)),
            ]);
        }
        Control::Enable => steps.push(("apply-timer", unit(&timer, true, true))),
        Control::Disable => steps.push(("apply-timer", unit(&timer, false, false))),
        Control::Run => {
            let manual_bytes = format!(
                "[Unit]\nDescription=Orbit manual trigger for Schedule {id}\n\n\
                 [Timer]\nOnActiveSec=1s\nPersistent=false\nRemainAfterElapse=true\nAccuracySec=1us\nUnit={service}\n\n\
                 [Install]\nWantedBy=timers.target\n"
            );
            steps.extend([
                (
                    "install-manual-timer",
                    put(&path(&manual), &manual_bytes, "0644", 0),
                ),
                ("reset-manual-timer", unit(&manual, false, false)),
                ("trigger-service", unit(&manual, false, true)),
            ]);
        }
        Control::Destroy => steps.extend([
            ("stop-timer", unit(&timer, false, false)),
            ("remove-timer", remove(&path(&timer))),
            ("stop-manual-timer", unit(&manual, false, false)),
            ("remove-manual-timer", remove(&path(&manual))),
            ("remove-service", remove(&path(&service))),
            ("remove-script", remove(&script)),
        ]),
    }
    Ok(steps)
}

fn directive(value: &str) -> laravel::Result<String> {
    if value.bytes().any(|b| b.is_ascii_control()) {
        return Err(laravel::abort_with(409, "schedule.target_unavailable"));
    }
    let mut escaped = String::new();
    for character in value.chars() {
        match character {
            '\\' => escaped.push_str(r"\x5c"),
            ' ' => escaped.push_str(r"\x20"),
            '"' => escaped.push_str(r"\x22"),
            '\'' => escaped.push_str(r"\x27"),
            '$' => escaped.push_str(r"\x24"),
            '%' => escaped.push_str("%%"),
            value => escaped.push(value),
        }
    }
    Ok(escaped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_uses_a_one_shot_manual_timer_without_enabling_the_schedule() -> laravel::Result<()> {
        let schedule = Schedule {
            id: Uuid::nil(),
            calendar: "daily",
            timeout_seconds: 30,
        };
        let container = Container {
            project: "orbit",
            name: "fixture",
            directory: "/workspace",
            environment: "/workspace/.env",
            path: "/usr/bin",
        };
        let plan = steps(&schedule, &container, Control::Run)?;
        assert_eq!(
            plan.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
            [
                "check-container",
                "install-manual-timer",
                "reset-manual-timer",
                "trigger-service"
            ]
        );
        assert_eq!(plan[2].1["input"]["reset_failed"], true);
        assert_eq!(plan[3].1["input"]["enabled"], false);
        assert_eq!(plan[3].1["input"]["state"], "running");
        assert_eq!(plan[3].1["input"]["at"]["instance"]["name"], "fixture");
        let install = steps(
            &schedule,
            &container,
            Control::Create {
                command: "echo fixture",
                enabled: false,
            },
        )?;
        let encoded = install[2].1["input"]["content"]["blob"]["base64"]
            .as_str()
            .expect("script content");
        assert_eq!(STANDARD.decode(encoded).unwrap(), b"echo fixture\n");
        assert_eq!(install[2].1["input"]["owner"]["gid"], 33);
        assert_eq!(install[5].1["input"]["state"], "stopped");
        assert_eq!(directive("/srv/a b%")?, r"/srv/a\x20b%%");
        Ok(())
    }
}
