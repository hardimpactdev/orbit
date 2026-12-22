use super::{Settings, Step};

/// The Gateway's desired state for the forwarder and its container configuration.
#[derive(Clone, Copy)]
pub(crate) enum Activation {
    Disabled,
    Enabled,
}

fn unit(s: &Settings) -> String {
    format!("{}-ai-forwarder.service", s.prefix)
}

pub(super) fn uninstall(s: &Settings) -> [Step; 1] {
    [Step::RemoveUnit { unit: unit(s) }]
}

fn marker(s: &Settings) -> String {
    format!("{}/model-forwarding", s.state)
}

pub(crate) fn enabled(s: &Settings) -> bool {
    std::path::Path::new(&marker(s)).is_file()
}

pub(super) fn save(s: &Settings, activation: Activation) -> Result<(), String> {
    let path = marker(s);
    match activation {
        Activation::Enabled => super::write_private(&s.state, &path, b"enabled\n"),
        Activation::Disabled => match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("remove {path}: {error}")),
        },
    }
}

/// Applies the current Gateway configuration to the node and its existing development Instances.
pub(crate) fn reconcile(ctx: &super::super::Context, activation: Activation) -> Result<(), String> {
    use super::super::{firewall, instance, role};
    use super::{access, runtime::Flavor};

    {
        let _lock = role::lock(&ctx.roles)?;
        let s = &ctx.roles.effective();
        if !role::installed_roles(&s.role_marks())
            .iter()
            .any(|role| role == "app-dev")
        {
            save(s, Activation::Disabled)?;
            return Ok(());
        }
        save(s, activation)?;
        firewall::sync(s, None)?;

        let Some(gateway) = access::bridge_gateway(s)? else {
            return Ok(());
        };
        access::guard_ensure(
            &access::guard_acl(s),
            &access::bridge_ports(s, Flavor::Development),
            gateway,
        )?;
    }
    instance::sync_model_forwarding(ctx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconcile_ignores_and_clears_marker_without_app_dev_role() {
        let ctx = crate::executor::tests::ctx();
        let s = ctx.roles.effective();
        std::fs::create_dir_all(s.role_marks()).unwrap();
        std::fs::write(format!("{}/app-prod", s.role_marks()), "digest\n").unwrap();

        reconcile(&ctx, Activation::Enabled).unwrap();
        assert!(!enabled(&s));

        // Even if a stale marker somehow existed on a non-app-dev node, reconcile removes it.
        save(&s, Activation::Enabled).unwrap();
        assert!(enabled(&s));
        reconcile(&ctx, Activation::Enabled).unwrap();
        assert!(!enabled(&s));

        let _ = std::fs::remove_dir_all(&s.state);
    }
}
