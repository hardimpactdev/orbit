//! Names of VMPal templates, task clones and converge clones, validated before any command or path is built from them.

use orbit_proto::ActionError;

/// The prefix of every clone Orbit makes. Reconciliation touches only names of this shape.
pub(crate) const CLONE_PREFIX: &str = "orbit-task-";
/// The prefix of a converge run's work clone, where the base's steps run.
pub(crate) const CONVERGE_WORK_PREFIX: &str = "orbit-converge-work-";
/// The prefix of a converge run's verify clone, which boots the sealed result once before it serves tasks.
pub(crate) const CONVERGE_VERIFY_PREFIX: &str = "orbit-converge-verify-";

/// These VMs have their own durable UUID journal. The startup sweep
/// must never collect one by prefix, including the rollback template.
pub(super) const PROVIDER_PREFIX: &str = "orbit-provider-";

/// The longest template or clone name.
const MAX_NAME_LEN: usize = 64;

/// A template name as the chart admits it: `1..=64` ASCII `[A-Za-z0-9._-]`, not starting with `-`, and neither `.`
/// nor `..`.
///
/// No path separator can pass, so the name stays one plain VM name. A leading `-` is refused so `vmpal` never reads
/// the name as a flag.
pub(crate) fn validate_template_name(name: &str) -> Result<(), ActionError> {
    let valid = !name.is_empty()
        && name.len() <= MAX_NAME_LEN
        && name != "."
        && name != ".."
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if valid {
        Ok(())
    } else {
        Err(ActionError::coded(
            "validation.failed",
            "vm_template.name must be 1-64 ASCII letters, digits, '.', '_' or '-', not start with '-', and not be '.' or '..'",
        ))
    }
}

/// The deterministic clone name of an Instance.
pub(crate) fn clone_name(instance_id: u64) -> String {
    format!("{CLONE_PREFIX}{instance_id}")
}

/// The Instance a clone name belongs to: `orbit-task-<digits>` and nothing else.
///
/// `mac-base`, `mac-vm` and any user VM answer `None`, so the sweep never touches them.
pub(crate) fn orbit_clone_instance(name: &str) -> Option<u64> {
    let digits = name.strip_prefix(CLONE_PREFIX)?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let id: u64 = digits.parse().ok()?;
    // Only the canonical spelling is ours: `orbit-task-007` is not the name `clone_name(7)` makes.
    (clone_name(id) == name).then_some(id)
}

/// Whether `name` is a converge work or verify clone: one of the converge prefixes and a non-empty rest.
///
/// No converge outlives its agent process, so the startup sweep deletes every such clone.
pub(crate) fn is_converge_clone(name: &str) -> bool {
    [CONVERGE_WORK_PREFIX, CONVERGE_VERIFY_PREFIX]
        .iter()
        .any(|prefix| {
            name.strip_prefix(prefix)
                .is_some_and(|rest| !rest.is_empty())
        })
}

/// Whether `name` is one of Orbit's ephemeral clones (a task clone or a converge clone), so never a template.
pub(crate) fn is_ephemeral_clone(name: &str) -> bool {
    name.starts_with(CLONE_PREFIX) || is_converge_clone(name) || name.starts_with(PROVIDER_PREFIX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_names_follow_the_chart_rule() {
        for ok in [
            "mac-base",
            "nick-vm",
            "a",
            "v1.2_x-y",
            "a-",
            "_-",
            &"a".repeat(64),
        ] {
            assert!(validate_template_name(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            ".",
            "..",
            "-foo",
            "--help",
            "-",
            "a/b",
            "../x",
            "a b",
            "a;b",
            "é",
            "a\0b",
            &"a".repeat(65),
        ] {
            let error = validate_template_name(bad).unwrap_err();
            assert_eq!(error.code(), "validation.failed", "{bad:?}");
        }
    }

    #[test]
    fn only_canonical_task_clone_names_belong_to_orbit() {
        assert_eq!(clone_name(42), "orbit-task-42");
        assert_eq!(orbit_clone_instance("orbit-task-42"), Some(42));
        for foreign in [
            "mac-base",
            "mac-vm",
            "orbit-task-",
            "orbit-task-abc",
            "orbit-task-007",
            "orbit-task-4 2",
            "orbit-task-1-x",
            "my-orbit-task-1",
            "orbit-task-99999999999999999999999",
        ] {
            assert_eq!(orbit_clone_instance(foreign), None, "{foreign}");
        }
    }

    #[test]
    fn converge_clones_and_task_clones_are_ephemeral_and_nothing_else_is() {
        for converge in ["orbit-converge-work-1", "orbit-converge-verify-abc123"] {
            assert!(is_converge_clone(converge), "{converge}");
            assert!(is_ephemeral_clone(converge), "{converge}");
        }
        assert!(!is_converge_clone("orbit-task-7"));
        assert!(is_ephemeral_clone("orbit-task-7"));
        assert!(is_ephemeral_clone("orbit-task-007"));
        for template in [
            "orbit-converge-work-",
            "orbit-converge-verify-",
            "orbit-converge-1",
            "my-orbit-converge-work-1",
            "orbit-macos-abc123",
            "nick-vm",
            "mac-base",
        ] {
            assert!(!is_ephemeral_clone(template), "{template}");
        }
    }
}
