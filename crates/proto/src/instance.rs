//! Typed bootstrap data for a restricted development seed clone, and the macOS VMPal template contract
//! of `instance.create`.

use serde::{Deserialize, Serialize};

/// The member of a failure's details that says whether `instance.connection_environment` wrote anything into `.env`. Only
/// `false` is sent: any other failure can come after the file changed.
pub const ENVIRONMENT_WRITTEN: &str = "environment_written";

/// Retryable refusal code of `instance.create` when the macOS host is at its own VM limit.
///
/// The host answers it before any VM exists, so there is nothing to destroy. The Hub gives the task's slot
/// back and requeues the start at its original place (`task/start`, `task/slot-release`); it never flags the
/// task as needing attention and runs no retry timer.
pub const INSTANCE_VM_LIMIT_REACHED: &str = "instance.vm_limit_reached";

/// Code of a macOS task VM's `instance.wake` that the node's agent is too old to run
/// ([`crate::action::INSTANCE_WAKE_TASK`]).
///
/// The agent refuses the order before it touches the VM, so the wake leaves the VM as the last order before it did.
pub const INSTANCE_AGENT_UPGRADE_REQUIRED: &str = "instance.agent_upgrade_required";

/// Retryable refusal code of a macOS `instance.create` whose template is not verified for the approved provider CLIs
/// the order names ([`VmTemplate::provider_clis`]).
///
/// The host answers it before it clones, so no VM exists and no agent work starts on other CLI versions. The start
/// waits like one at the VM limit, until a template refresh verified the template.
pub const INSTANCE_VM_TEMPLATE_UNVERIFIED: &str = "instance.vm_template_unverified";

/// Code of a failed macOS `instance.create` whose rollback `instance.destroy` also failed or could not reach the node.
///
/// The VM may still run on the host, so the tasks extension keeps the task's VM slot held until a later
/// `instance.destroy` succeeds (`task/start`, `task/slot-release`).
pub const INSTANCE_ROLLBACK_DESTROY_FAILED: &str = "instance.rollback_destroy_failed";

/// Retryable refusal code of restricted Linux clone admission when every opted-in candidate node is full, offline,
/// missing a ready replica, or lacks a free Conn port.
pub const INSTANCE_TASK_CAPACITY_REACHED: &str = "instance.task_capacity_reached";

/// Non-retryable refusal code of restricted Linux clone admission when no candidate node for the Project's default is
/// opted in to host Linux task Instances.
pub const INSTANCE_NO_ELIGIBLE_TASK_NODE: &str = "instance.no_eligible_task_node";

/// A file installed under the agent user's home before workspace setup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentHomeFile {
    /// A path relative to the agent user's home.
    pub path: String,
    /// The UTF-8 bytes to install.
    pub content: String,
    /// Whether the agent user can run the file.
    pub executable: bool,
}

impl AgentHomeFile {
    /// Whether `path` is a plain relative path under `.orbit/`: at most 200 bytes, no empty, `.` or `..` part, and
    /// only ASCII letters, digits, `-`, `_` and `.` in each part.
    #[must_use]
    pub fn valid_path(path: &str) -> bool {
        path.starts_with(".orbit/")
            && path.len() <= 200
            && path.split('/').all(|part| {
                !matches!(part, "" | "." | "..")
                    && part
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
            })
    }

    /// The file's mode: `0700` for an executable, `0600` otherwise.
    #[must_use]
    pub fn mode(&self) -> &'static str {
        if self.executable { "0700" } else { "0600" }
    }
}

/// The VMPal template a macOS `instance.create` clones, sent as the `vm_template` param.
///
/// It names the template and the provider CLIs it must hold: never a free-form command or path. The Incus `source`
/// (`instance_id`, `snapshot`) is a separate param and stays as it is; a Linux order carries no `vm_template`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmTemplate {
    /// The name of the Project's VMPal template on the macOS node.
    pub name: String,
    /// The digest of the approved provider CLI set ([`crate::provider_cli::ApprovedSet::digest`]) a template refresh
    /// must have verified in the template's disk. Absent in the Operation's record and in a Hub's order from before
    /// this check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_clis: Option<String>,
}

/// The `vm_template` param of an `instance.create` order, read apart from the rest of its params.
///
/// Params without `vm_template`, such as every Linux order, read as `None`; other params are ignored.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmTemplateParam {
    /// The template to clone; absent for a Linux order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm_template: Option<VmTemplate>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn agent_home_paths_stay_plain_and_under_orbit() {
        for good in [".orbit/hooks/pre", ".orbit/a-b_c.d"] {
            assert!(AgentHomeFile::valid_path(good), "{good}");
        }
        let long = format!(".orbit/{}", "a".repeat(200));
        for bad in [
            ".orbit",
            ".orbit/",
            "/home/agent/.orbit/x",
            ".orbit/../x",
            ".orbit/./x",
            ".orbit//x",
            ".ssh/authorized_keys",
            ".orbit/a b",
            ".orbit/x\n",
            long.as_str(),
        ] {
            assert!(!AgentHomeFile::valid_path(bad), "{bad:?}");
        }
        let file = |executable| AgentHomeFile {
            path: ".orbit/x".into(),
            content: String::new(),
            executable,
        };
        assert_eq!(file(true).mode(), "0700");
        assert_eq!(file(false).mode(), "0600");
    }

    #[test]
    fn error_code_is_the_charted_wire_string() {
        assert_eq!(INSTANCE_VM_LIMIT_REACHED, "instance.vm_limit_reached");
        assert_eq!(
            INSTANCE_TASK_CAPACITY_REACHED,
            "instance.task_capacity_reached"
        );
        assert_eq!(
            INSTANCE_NO_ELIGIBLE_TASK_NODE,
            "instance.no_eligible_task_node"
        );
    }

    #[test]
    fn vm_template_round_trips() {
        let template = VmTemplate {
            name: "macos-base".into(),
            provider_clis: None,
        };
        let value = serde_json::to_value(&template).expect("serialize");
        assert_eq!(value, json!({ "name": "macos-base" }));
        let back: VmTemplate = serde_json::from_value(value).expect("deserialize");
        assert_eq!(back, template);
    }

    #[test]
    fn linux_create_params_carry_no_vm_template() {
        let linux = json!({
            "instance_id": 7,
            "application": "app",
            "source": { "instance_id": 3, "snapshot": "seed-abc" },
        });
        let param: VmTemplateParam = serde_json::from_value(linux).expect("deserialize");
        assert_eq!(param.vm_template, None);
    }

    #[test]
    fn macos_create_params_carry_the_template() {
        let template = json!({ "name": "macos-base", "provider_clis": "ab" });
        let macos = json!({ "instance_id": 7, "vm_template": template });
        let param: VmTemplateParam = serde_json::from_value(macos).expect("deserialize");
        assert_eq!(
            param.vm_template,
            Some(VmTemplate {
                name: "macos-base".into(),
                provider_clis: Some("ab".into()),
            })
        );
        let value = serde_json::to_value(&param).expect("serialize");
        assert_eq!(value, json!({ "vm_template": template }));
    }

    #[test]
    fn absent_template_is_not_serialized() {
        let value = serde_json::to_value(VmTemplateParam::default()).expect("serialize");
        assert_eq!(value, json!({}));
    }
}
