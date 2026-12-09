//! Run lifecycle steps as the workspace owner with private input and output.

use std::time::{Duration, Instant};

use orbit_incus::{Local, LocalCommand};

use super::{dev_env, phases::StepFailure};

pub(super) struct StepCommand<'a> {
    pub id: u64,
    pub instance_name: Option<&'a str>,
    pub application: &'a str,
    /// The prefix of the development environment file, when the step exports it.
    pub dev_env: Option<&'a str>,
}

// Read the entire script before starting it so its commands see EOF on stdin.
const LAUNCH: &str = r#"
exec >/dev/null 2>&1
IFS= read -r -d '' script || :
if [ "$#" -gt 0 ] && [ -r "$1" ]; then
    set -a
    . "$1"
    set +a
fi
exec /bin/bash -eu /dev/fd/3 3< <(printf '%s' "$script")
"#;

impl StepCommand<'_> {
    fn argv(&self, seconds: u64) -> Vec<String> {
        let mut argv = vec![
            "/usr/sbin/runuser".into(),
            "-u".into(),
            "agent".into(),
            "--".into(),
            "/usr/bin/env".into(),
            format!("ORBIT_INSTANCE_ID={}", self.id),
        ];
        if let Some(name) = self.instance_name {
            argv.push(format!("ORBIT_INSTANCE_NAME={name}"));
        }
        argv.extend([
            "/usr/bin/timeout".into(),
            "--kill-after=10".into(),
            seconds.to_string(),
            "/bin/bash".into(),
            "-eu".into(),
            "-c".into(),
            LAUNCH.into(),
            "orbit-step".into(),
        ]);
        if let Some(prefix) = self.dev_env {
            argv.push(dev_env::path(prefix));
        }
        argv
    }

    fn command<'a>(&'a self, argv: &'a [String], script: &'a str) -> LocalCommand<'a> {
        LocalCommand {
            argv,
            uid: 0,
            gid: 0,
            cwd: self.application,
            stdin: Some(script.as_bytes()),
            max_output: 4096,
        }
    }

    /// The script travels over Incus's stdin websocket. Output may also contain secrets.
    pub(super) fn run(
        &self,
        project: &str,
        container: &str,
        seconds: u64,
        script: &str,
    ) -> Result<(), StepFailure> {
        let argv = self.argv(seconds);
        let command = self.command(&argv, script);
        let deadline = Instant::now() + Duration::from_secs(seconds + 30);
        let done = Local::default()
            .exec(project, container, &command, deadline)
            .map_err(|error| StepFailure::Execution(error.code.into()))?;
        StepFailure::check_status(done.code)
    }
}

#[cfg(test)]
mod tests {
    use super::StepCommand;

    #[test]
    fn step_shell_runs_multiline_input_in_the_app_folder_with_stdin_closed() {
        use std::{
            io::Write,
            process::{Command, Stdio},
        };

        let checkout = tempfile::tempdir().unwrap();
        let cwd = checkout.path().join("apps/web");
        std::fs::create_dir_all(&cwd).unwrap();
        let step = StepCommand {
            id: 12,
            instance_name: None,
            application: cwd.to_str().unwrap(),
            dev_env: None,
        };
        let argv = step.argv(30);
        let bash = argv.iter().position(|arg| arg == "/bin/bash").unwrap();
        let mut child = Command::new(&argv[bash])
            .args(&argv[bash + 1..])
            .current_dir(step.application)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(
            b"if read unexpected; then exit 6; fi\nprintf '%s:%s' \"$PWD\" \"$#\" > where\necho private-output >&2\nexit 17\n",
        ).unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(17));
        assert!(output.stdout.is_empty() && output.stderr.is_empty());
        assert_eq!(
            std::fs::read_to_string(cwd.join("where")).unwrap(),
            format!("{}:0", cwd.display())
        );
    }

    #[test]
    fn step_command_uses_the_app_cwd_and_sends_the_script_only_on_stdin() {
        let step = StepCommand {
            id: 12,
            instance_name: Some("default"),
            application: "/srv/workspace/apps/web",
            dev_env: Some("orbit"),
        };
        let script = "printf '%s' test-only-secret";
        let argv = step.argv(30);
        let command = step.command(&argv, script);
        assert_eq!(command.cwd, "/srv/workspace/apps/web");
        assert_eq!(command.stdin, Some(script.as_bytes()));
        assert!(
            command
                .argv
                .iter()
                .all(|arg| !arg.contains("test-only-secret"))
        );
        assert!(
            command
                .argv
                .iter()
                .any(|arg| arg == "ORBIT_INSTANCE_NAME=default")
        );
        assert_eq!(command.argv.last().unwrap(), "/etc/orbit/instance.env");
    }
}
