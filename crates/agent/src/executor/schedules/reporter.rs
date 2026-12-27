//! The guest side of Schedule run reports: a path unit and a oneshot service in each Instance container with Schedules.
//!
//! A Schedule's `ExecStopPost` writes how its run ended into the runs folder ([`super::runs::folder`]). The path unit
//! starts the reporter while that folder holds anything (`DirectoryNotEmpty=`), and whenever the agent makes its socket
//! anew (`PathChanged=` on the socket's folder, which every container mounts). The reporter moves the records into the
//! held folder ([`super::runs::held_folder`]), so the runs folder is empty again and a record that lands while the
//! reporter runs starts it once more. It then sends every held record with its timer's state to the agent's socket and
//! deletes each record the agent answers it now holds. A record the agent could not take stays held until the next
//! start; nothing retries on a clock.
//!
//! Neither unit has a start limit. systemd's default allows five starts in ten seconds, and a path unit whose service is
//! over it fails for good: six runs that end shortly after each other would be the last ones ever reported. What bounds
//! a reporter that cannot empty the folder is the path unit's own trigger limit.
//!
//! Nothing here runs on the node: the agent only answers the socket ([`crate::schedule_reports`]).

use super::runs;

/// The node folder that holds the agent's report socket. Every Instance container mounts it read-only at the same
/// path through its project's default profile.
pub fn socket_folder(prefix: &str) -> String {
    format!("/var/lib/{prefix}-schedule-reports")
}

/// The agent's report socket.
pub fn socket(prefix: &str) -> String {
    format!("{}/reports.sock", socket_folder(prefix))
}

/// The reporter's units, by name.
pub fn path_unit(prefix: &str) -> String {
    format!("{prefix}-schedule-reports.path")
}

fn service_unit(prefix: &str) -> String {
    format!("{prefix}-schedule-reports.service")
}

/// The reporter, as root: `$1` runs folder, `$2` held folder, `$3` agent socket, `$4` the Schedule units' prefix.
///
/// A complete record (a Schedule id as its name) moves to the held folder; a newer one replaces an older one of the
/// same Schedule there, so one record per Schedule waits while the agent is away. Anything else older than ten seconds goes: a partial
/// record whose writer died would keep the path unit firing. The answer lines are `<id> <record>`; a held record is
/// deleted only while it still holds what the agent took.
pub const SCRIPT: &str = r#"set -u
umask 077
mkdir -p -- "$2" || exit 0
for f in "$1"/*; do
    n=${f##*/}
    [ -f "$f" ] || continue
    case $n in '' | *[!0-9a-f-]*) continue ;; esac
    mv -f -- "$f" "$2/$n"
done
find "$1" -mindepth 1 -maxdepth 1 ! -newermt '-10 seconds' -exec rm -rf -- {} + 2>/dev/null
report=
for f in "$2"/*; do
    n=${f##*/}
    [ -f "$f" ] || continue
    case $n in '' | *[!0-9a-f-]*) continue ;; esac
    e=$(systemctl is-enabled -- "$4$n.timer" 2>/dev/null)
    a=$(systemctl is-active -- "$4$n.timer" 2>/dev/null)
    report="$report$n $(cat -- "$f") ${e:--} ${a:--}
"
done
[ -n "$report" ] && [ -S "$3" ] || exit 0
held=$(printf '%s' "$report" | curl -q -fsS --noproxy '*' --max-time 15 --unix-socket "$3" --data-binary @- http://localhost/runs) || exit 0
printf '%s\n' "$held" | while read -r n rest; do
    case $n in '' | *[!0-9a-f-]*) continue ;; esac
    [ "$(cat -- "$2/$n" 2>/dev/null)" = "$rest" ] && rm -f -- "$2/$n"
done
exit 0
"#;

/// One file the reporter needs: its path, mode and content.
pub struct File {
    pub path: String,
    pub mode: u32,
    pub content: String,
}

/// The reporter's script, service and path unit for names starting with `prefix`.
pub fn files(prefix: &str) -> [File; 3] {
    let script = format!("/etc/{prefix}/schedule-reports.sh");
    let service = format!(
        "[Unit]\nDescription=Orbit Schedule run reports\nStartLimitIntervalSec=0\n\n[Service]\nType=oneshot\nExecStart=/bin/sh {script} {runs} {held} {socket} {units}\n",
        runs = runs::folder(prefix),
        held = runs::held_folder(prefix),
        socket = socket(prefix),
        units = super::unit_prefix(prefix),
    );
    let path = format!(
        "[Unit]\nDescription=Orbit Schedule run reports\nStartLimitIntervalSec=0\n\n[Path]\nDirectoryNotEmpty={runs}\nPathChanged={socket_folder}\nUnit={service}\n\n[Install]\nWantedBy=paths.target\n",
        runs = runs::folder(prefix),
        socket_folder = socket_folder(prefix),
        service = service_unit(prefix),
    );
    [
        File {
            path: script,
            mode: 0o755,
            content: SCRIPT.to_owned(),
        },
        File {
            path: format!("/etc/systemd/system/{}", service_unit(prefix)),
            mode: 0o644,
            content: service,
        },
        File {
            path: format!("/etc/systemd/system/{}", path_unit(prefix)),
            mode: 0o644,
            content: path,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_units_watch_the_runs_folder_and_the_socket_folder() {
        let [script, service, path] = files("orbit");
        assert_eq!(script.path, "/etc/orbit/schedule-reports.sh");
        assert_eq!(
            service
                .content
                .lines()
                .find(|l| l.starts_with("ExecStart=")),
            Some(
                "ExecStart=/bin/sh /etc/orbit/schedule-reports.sh /var/lib/orbit/schedule-runs \
                 /var/lib/orbit/schedule-runs-held /var/lib/orbit-schedule-reports/reports.sock orbit-schedule-"
            )
        );
        assert!(service.content.contains("Type=oneshot"));
        assert!(
            path.content
                .contains("DirectoryNotEmpty=/var/lib/orbit/schedule-runs\n")
        );
        assert!(
            path.content
                .contains("PathChanged=/var/lib/orbit-schedule-reports\n")
        );
        assert!(path.content.contains("Unit=orbit-schedule-reports.service"));
        // No clock: nothing starts the reporter but a record or a new socket.
        for unit in [&service.content, &path.content] {
            // Runs that end one right after the other must never stop the reports for good.
            assert!(
                unit.contains("\nStartLimitIntervalSec=0\n\n["),
                "a start limit in {unit}"
            );
            for clock in ["OnCalendar", "OnUnitActiveSec", "RestartSec", "Restart="] {
                assert!(!unit.contains(clock), "{clock} in {unit}");
            }
        }
    }
}
