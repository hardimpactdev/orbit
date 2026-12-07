//! `process.*`: a Process's systemd unit on this node.
//!
//! Each action is whole: `process.create` renders the unit, writes its environment file,
//! stages and verifies a candidate, publishes it and sets the desired state. Every call acts
//! only on a unit that carries the Process's marker (see [`unit`]).

pub mod journal;
pub mod render;
pub mod unit;

use std::{collections::BTreeMap, fs, io, os::unix::fs::DirBuilderExt, path::Path};

use serde::Deserialize;
use serde_json::{Value, json};

use super::Context;
use render::{DEFAULT_RESTART_POLICY, Spec};
use unit::{
    Change, Control, Desired, Node, Output, ProcessError, Programs, System, converge_failed,
    invalid, logs_failed, unit_name,
};

/// Where systemd reads units the agent writes.
const UNITS: &str = "/etc/systemd/system";

/// The most lines and bytes one `process.logs` read returns.
pub const MAX_LOG_LINES: u32 = 1000;
pub const MAX_LOG_BYTES: usize = 1024 * 1024;

fn system(ctx: &Context) -> Node<System> {
    Node {
        prefix: ctx.roles.prefix.clone(),
        units: UNITS.into(),
        candidates: format!("{}/systemd-candidates", ctx.roles.etc()).into(),
        programs: System,
    }
}

/// `/etc/<prefix>/processes`: one root-only environment file per Process.
fn environment_dir(ctx: &Context) -> String {
    format!("{}/processes", ctx.roles.etc())
}

fn parse<T: serde::de::DeserializeOwned>(params: &Value) -> Result<T, String> {
    T::deserialize(params).map_err(|e| format!("process.invalid: invalid params: {e}"))
}

/// Names the Process: its id and name make its unit name.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub process_id: u64,
    pub name: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateInput {
    pub process_id: u64,
    pub name: String,
    /// The account the unit runs as; the agent user when absent.
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub working_directory: Option<String>,
    pub command: Vec<String>,
    #[serde(default)]
    pub environment: BTreeMap<String, String>,
    #[serde(default)]
    pub required_mount_paths: Vec<String>,
    #[serde(default)]
    pub restart_policy: Option<String>,
    /// Start (and enable) the unit; otherwise it is installed stopped and disabled.
    pub start: bool,
}

/// Params [`CreateInput`]. Installs the unit and sets its desired state; a repeat with the
/// same content changes nothing but the state.
pub fn create_action(ctx: &Context, params: &Value) -> Result<Value, String> {
    let input: CreateInput = parse(params)?;
    let user = input
        .user
        .clone()
        .unwrap_or_else(|| ctx.roles.user().to_owned());
    if render::valid_user(&user) && !account_exists(&user) {
        return Err(invalid(&format!("no account {user} on the node")).to_string());
    }
    create(&mut system(ctx), &environment_dir(ctx), user, input).map_err(|e| e.to_string())
}

fn create<P: Programs>(
    node: &mut Node<P>,
    environment_dir: &str,
    user: String,
    input: CreateInput,
) -> Result<Value, ProcessError> {
    let spec = Spec {
        id: input.process_id,
        name: input.name,
        user,
        working_directory: input.working_directory,
        command: input.command,
        environment: input.environment,
        required_mount_paths: input.required_mount_paths,
        restart_policy: input
            .restart_policy
            .unwrap_or_else(|| DEFAULT_RESTART_POLICY.into()),
    };
    let files = render::render(&spec, &node.prefix, environment_dir)?;
    let env_path = format!("{environment_dir}/{}.env", spec.id);
    let io_fail = |step: &str, error: io::Error| converge_failed(step.into(), Output::io(&error));
    match &files.environment {
        Some((path, content)) => {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(environment_dir)
                .map_err(|e| io_fail("prepare-environment", e))?;
            unit::write_root_file(Path::new(path), content, 0o600)
                .map_err(|e| io_fail("write-environment", e))?;
        }
        None => remove_if_present(&env_path).map_err(|e| io_fail("remove-environment", e))?,
    }
    let staged = unit::stage(node, spec.id, &files.unit, &files.content)?;
    let desired = if input.start {
        Desired::Running
    } else {
        Desired::Stopped
    };
    let activated = unit::activate(node, &files.unit, Change::after(&staged), desired)?;
    let state = unit::status(node, spec.id, &files.unit)?;
    Ok(json!({
        "unit": files.unit,
        "changed": staged.staged,
        "state": state,
        "backup_left": activated.backup_left,
    }))
}

/// Params [`Target`]. Starts and enables the unit.
pub fn start_action(ctx: &Context, params: &Value) -> Result<Value, String> {
    control_action(ctx, params, Control::Start)
}

/// Params [`Target`]. Stops and disables the unit.
pub fn stop_action(ctx: &Context, params: &Value) -> Result<Value, String> {
    control_action(ctx, params, Control::Stop)
}

/// Params [`Target`]. Enables and restarts the unit.
pub fn restart_action(ctx: &Context, params: &Value) -> Result<Value, String> {
    control_action(ctx, params, Control::Restart)
}

fn control_action(ctx: &Context, params: &Value, control: Control) -> Result<Value, String> {
    let target: Target = parse(params)?;
    control_on(&mut system(ctx), &target, control).map_err(|e| e.to_string())
}

fn control_on<P: Programs>(
    node: &mut Node<P>,
    target: &Target,
    control: Control,
) -> Result<Value, ProcessError> {
    let unit = unit_name(&node.prefix, target.process_id, &target.name)?;
    unit::control(node, control, target.process_id, &unit)?;
    let state = unit::status(node, target.process_id, &unit)?;
    Ok(json!({"unit": unit, "state": state}))
}

/// Params [`Target`]. Stops, disables and deletes the unit and its environment file.
pub fn destroy_action(ctx: &Context, params: &Value) -> Result<Value, String> {
    let target: Target = parse(params)?;
    destroy(&mut system(ctx), &environment_dir(ctx), &target).map_err(|e| e.to_string())
}

fn destroy<P: Programs>(
    node: &mut Node<P>,
    environment_dir: &str,
    target: &Target,
) -> Result<Value, ProcessError> {
    let unit = unit_name(&node.prefix, target.process_id, &target.name)?;
    let removed = unit::remove(node, target.process_id, &unit)?;
    remove_if_present(&format!("{environment_dir}/{}.env", target.process_id))
        .map_err(|e| converge_failed("remove-environment".into(), Output::io(&e)))?;
    Ok(json!({"unit": unit, "removed": removed}))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogsInput {
    pub process_id: u64,
    pub name: String,
    pub lines: u32,
}

/// Params [`LogsInput`]. The unit's newest `lines` journal entries, newest first, at most
/// [`MAX_LOG_BYTES`].
pub fn logs_action(ctx: &Context, params: &Value) -> Result<Value, String> {
    let input: LogsInput = parse(params)?;
    logs(&mut system(ctx), Path::new(journal::JOURNALCTL), &input).map_err(|e| e.to_string())
}

fn logs<P: Programs>(
    node: &mut Node<P>,
    journalctl: &Path,
    input: &LogsInput,
) -> Result<Value, ProcessError> {
    let unit = unit_name(&node.prefix, input.process_id, &input.name)?;
    if !(1..=MAX_LOG_LINES).contains(&input.lines) {
        return Err(invalid("the line count is 1 to 1,000"));
    }
    if !node.owns_unit(input.process_id, &unit, "logs", logs_failed)? {
        return Err(ProcessError::NotFound {
            step: "logs".into(),
        });
    }
    let bytes = journal::read_newest(journalctl, &unit, input.lines as usize, MAX_LOG_BYTES)
        .map_err(|e| logs_failed("logs".into(), Output::io(&e)))?;
    Ok(json!({"unit": unit, "output": String::from_utf8_lossy(&bytes)}))
}

/// The journal unit of Process `process_id` named `name`, when this node has it and it carries the Process's marker:
/// the one unit a live stream of the Process may follow.
pub fn owned_unit(ctx: &Context, process_id: u64, name: &str) -> Result<String, String> {
    let node = system(ctx);
    let unit = unit_name(&node.prefix, process_id, name).map_err(|e| e.to_string())?;
    if !node
        .owns_unit(process_id, &unit, "logs", logs_failed)
        .map_err(|e| e.to_string())?
    {
        return Err(ProcessError::NotFound {
            step: "logs".into(),
        }
        .to_string());
    }
    Ok(unit)
}

fn remove_if_present(path: &str) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Whether the system has an account named `name`.
fn account_exists(name: &str) -> bool {
    let Ok(c) = std::ffi::CString::new(name) else {
        return false;
    };
    // SAFETY: `c` is a valid NUL-terminated string; getpwnam only reads it, and the returned
    // pointer is checked for null and not kept.
    !unsafe { libc::getpwnam(c.as_ptr()) }.is_null()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    #[derive(Default)]
    struct Fake {
        calls: Vec<String>,
    }

    impl Programs for Fake {
        fn run(&mut self, program: &str, arguments: &[&str]) -> Output {
            self.calls
                .push(format!("{program} {}", arguments.join(" ")));
            match (program, arguments) {
                ("systemctl", ["is-active", _]) => Output {
                    exit_code: 0,
                    stdout: "active\n".into(),
                    stderr: String::new(),
                },
                _ => Output::default(),
            }
        }
    }

    struct Sandbox {
        root: PathBuf,
        node: Node<Fake>,
        env: String,
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn sandbox() -> Sandbox {
        let root = std::env::temp_dir().join(format!("orbit-process-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join("units")).unwrap();
        Sandbox {
            node: Node {
                prefix: "orbit".into(),
                units: root.join("units"),
                candidates: root.join("candidates"),
                programs: Fake::default(),
            },
            env: root.join("env").display().to_string(),
            root,
        }
    }

    fn input(params: Value) -> CreateInput {
        serde_json::from_value(params).unwrap()
    }

    #[test]
    fn create_installs_the_unit_and_a_root_only_environment_file() {
        let mut s = sandbox();
        let params = json!({
            "process_id": 3, "name": "web", "command": ["/usr/bin/sleep", "infinity"],
            "environment": {"SECRET": "hunter22"}, "start": true
        });
        let out = create(&mut s.node, &s.env, "orbit".into(), input(params.clone())).unwrap();
        assert_eq!(out["unit"], "orbit-process-3-web.service");
        assert_eq!(out["changed"], true);
        assert_eq!(out["state"], "active");
        let unit = fs::read_to_string(s.node.units.join("orbit-process-3-web.service")).unwrap();
        assert!(unit.contains("X-Orbit-Process-ID=3\n"));
        assert!(!unit.contains("hunter22"));
        let env = format!("{}/3.env", s.env);
        assert!(
            fs::read_to_string(&env)
                .unwrap()
                .contains("SECRET=\"hunter22\"")
        );
        assert_eq!(
            fs::metadata(&env).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(
            s.node
                .programs
                .calls
                .contains(&"systemctl enable orbit-process-3-web.service".to_string())
        );

        // A repeat changes nothing but the state, and the destroy takes both files.
        let out = create(&mut s.node, &s.env, "orbit".into(), input(params)).unwrap();
        assert_eq!(out["changed"], false);
        let target = Target {
            process_id: 3,
            name: "web".into(),
        };
        let out = destroy(&mut s.node, &s.env, &target).unwrap();
        assert_eq!(out["removed"], true);
        assert!(!s.node.units.join("orbit-process-3-web.service").exists());
        assert!(!Path::new(&env).exists());
    }

    #[test]
    fn create_without_start_installs_the_unit_stopped() {
        let mut s = sandbox();
        let params =
            json!({"process_id": 4, "name": "queue", "command": ["/bin/true"], "start": false});
        create(&mut s.node, &s.env, "orbit".into(), input(params)).unwrap();
        assert!(
            s.node
                .programs
                .calls
                .contains(&"systemctl disable --now orbit-process-4-queue.service".to_string())
        );
        assert!(!s.node.programs.calls.iter().any(|c| c.contains("restart")));
    }

    #[test]
    fn params_refuse_unknown_fields_and_bad_targets() {
        let err =
            parse::<Target>(&json!({"process_id": 1, "name": "web", "extra": 1})).unwrap_err();
        assert!(err.starts_with("process.invalid"), "{err}");
        let mut s = sandbox();
        let bad = Target {
            process_id: 0,
            name: "web".into(),
        };
        assert!(matches!(
            control_on(&mut s.node, &bad, Control::Start),
            Err(ProcessError::Invalid { .. })
        ));
        let missing = Target {
            process_id: 9,
            name: "web".into(),
        };
        assert!(matches!(
            control_on(&mut s.node, &missing, Control::Start),
            Err(ProcessError::NotFound { .. })
        ));
    }

    #[test]
    fn logs_check_the_line_count_and_the_unit() {
        let mut s = sandbox();
        let journalctl = Path::new("/bin/false");
        let read = |lines| LogsInput {
            process_id: 5,
            name: "web".into(),
            lines,
        };
        assert!(matches!(
            logs(&mut s.node, journalctl, &read(0)),
            Err(ProcessError::Invalid { .. })
        ));
        assert!(matches!(
            logs(&mut s.node, journalctl, &read(1001)),
            Err(ProcessError::Invalid { .. })
        ));
        assert!(matches!(
            logs(&mut s.node, journalctl, &read(10)),
            Err(ProcessError::NotFound { .. })
        ));
        fs::write(
            s.node.units.join("orbit-process-5-web.service"),
            "X-Orbit-Process-ID=5\n",
        )
        .unwrap();
        let out = logs(&mut s.node, journalctl, &read(10)).unwrap();
        assert_eq!(out["output"], "");
    }

    #[test]
    fn root_and_missing_accounts() {
        assert!(account_exists("root"));
        assert!(!account_exists("orbit-no-such-account"));
    }
}
