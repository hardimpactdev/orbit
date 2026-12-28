//! Pins the Hub's public key that `node.converge` and `role.add` carry ([`HubKey`]).

use std::path::{Path, PathBuf};

use orbit_agent::lane::{HubKey, mismatch};
use orbit_proto::ActionError;
use orbit_proto::bulk::{HUB_KEY_PARAM, HUB_KEY_VAR, parse_hub_key};
use serde_json::Value;

use super::{Context, role::parse_env_file};

/// Pins the Hub's public key an order that configures the node carries, in the agent's environment file and for the
/// running agent. A node that pinned one keeps it and refuses an order with another. An order without one, from a Hub
/// that has none yet, changes nothing.
pub(super) fn pin_hub_key(ctx: &Context, params: &Value) -> Result<(), ActionError> {
    let path = PathBuf::from(format!("{}/agent.env", ctx.roles.etc()));
    pin_in(&path, &ctx.hub_key, params)
}

fn pin_in(path: &Path, pinned: &HubKey, params: &Value) -> Result<(), ActionError> {
    let key = match params.get(HUB_KEY_PARAM) {
        None | Some(Value::Null) => return Ok(()),
        // Another type is as malformed as another text.
        Some(key) => key.as_str().unwrap_or_default(),
    };
    let new = pinned.pin(key, |key| {
        // The file may hold a pin this agent did not start with. It counts too.
        if holds_another(path, key)? {
            return Err(mismatch());
        }
        crate::hub_switch::persist_bootstrap_var(path, HUB_KEY_VAR, key)
            .map_err(|e| ActionError::coded("hub_key.save_failed", format_args!("{e:#}")))
    })?;
    if new {
        tracing::info!("pinned the Hub's public key");
    }
    Ok(())
}

/// Whether the environment file at `path` pins anything but `key`.
fn holds_another(path: &Path, key: &str) -> Result<bool, ActionError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(ActionError::coded(
                "hub_key.save_failed",
                format_args!("read {}: {e}", path.display()),
            ));
        }
    };
    Ok(parse_env_file(&text)
        .get(HUB_KEY_VAR)
        .is_some_and(|held| !held.is_empty() && parse_hub_key(held) != parse_hub_key(key)))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use serde_json::json;

    use super::*;

    const ENV: &str = "ORBIT_NATS_URL=nats://10.6.0.1:4222\nORBIT_NODE=app-1\n";

    fn order(key: &str) -> Value {
        json!({"roles": [], "hub_public_key": key})
    }

    #[test]
    fn the_first_key_lands_in_the_environment_file_and_another_never_replaces_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.env");
        std::fs::write(&path, ENV).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let read = || std::fs::read_to_string(&path).unwrap();
        let (one, two) = ("A".repeat(43), format!("B{}", "A".repeat(42)));
        let pinned = HubKey::default();

        // An earlier Hub sends no key; a malformed one is refused.
        pin_in(&path, &pinned, &json!({"roles": []})).unwrap();
        for bad in [
            json!({"hub_public_key": "short"}),
            json!({"hub_public_key": 7}),
        ] {
            let error = pin_in(&path, &pinned, &bad).unwrap_err();
            assert_eq!(error.code(), "hub_key.invalid");
        }
        assert_eq!((read(), pinned.get()), (ENV.to_owned(), None));

        for _ in 0..2 {
            pin_in(&path, &pinned, &order(&one)).unwrap();
            assert_eq!(read(), format!("{ENV}ORBIT_HUB_PUBLIC_KEY={one}\n"));
        }
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        // The running agent refuses another key, and so does one that started before the file named the pin.
        for pinned in [pinned, HubKey::default()] {
            let error = pin_in(&path, &pinned, &order(&two)).unwrap_err();
            assert_eq!(error.code(), "hub_key.mismatch");
            assert_eq!(read(), format!("{ENV}ORBIT_HUB_PUBLIC_KEY={one}\n"));
        }
    }

    #[test]
    fn converge_and_role_add_refuse_another_key_before_they_change_anything() {
        let mut ctx = crate::executor::tests::ctx();
        ctx.hub_key = HubKey::new(Some([0; 32]));
        let two = format!("B{}", "A".repeat(42));
        for (kind, params) in [
            ("node.converge", order(&two)),
            ("role.add", json!({"role": "hub", "hub_public_key": two})),
        ] {
            let result = crate::executor::dispatch(
                &ctx,
                &orbit_proto::ActionRequest {
                    id: uuid::Uuid::new_v4(),
                    kind: kind.into(),
                    params,
                },
            );
            assert!(!result.ok, "{kind}: {result:?}");
            assert_eq!(
                result.error_code.as_deref(),
                Some("hub_key.mismatch"),
                "{kind}"
            );
        }
        assert_eq!(ctx.hub_key.get(), Some([0; 32]));
        assert!(!Path::new(&ctx.roles.state).exists());
    }
}
