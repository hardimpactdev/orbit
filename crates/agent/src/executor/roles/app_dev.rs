//! app-dev: ready to serve development Instances. Caddy in front, and the development runtime
//! folder (static PHP with FrankenPHP, Composer) that Instances mount, and Mailpit, where every Instance's mail goes.

use super::{Settings, Step, ai_forwarder, caddy, instances, mailpit, runtime};

pub fn install(s: &Settings) -> Vec<Step> {
    let mut steps = caddy::install(s);
    steps.extend(runtime::install(s));
    steps.extend(instances::install(s, runtime::Flavor::Development));
    // After the container host: Mailpit's SMTP listens on the bridge's address.
    steps.extend(mailpit::install(s));
    steps.extend(ai_forwarder::steps(s));
    steps
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::roles::tests::settings;

    #[test]
    fn installs_caddy_and_the_development_runtime() {
        let s = settings("orbit");
        let steps = install(&s);
        assert!(steps.iter().any(|st| matches!(st,
            Step::Service { unit, .. } if unit == "orbit-caddy.service")));
        assert!(steps.iter().any(|st| matches!(st,
            Step::Link { path, .. } if path == "/opt/orbit-runtime/current")));
        assert!(!steps.iter().any(|st| matches!(st,
            Step::Link { path, .. } if path.contains("production"))));
    }

    #[test]
    fn installs_bridge_services_after_the_container_host() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = settings("orbit");
        s.state = dir.path().to_str().unwrap().into();
        assert!(install(&s).iter().any(|st| matches!(st,
            Step::RemoveUnit { unit } if unit == "orbit-ai-forwarder.service")));
        assert!(!install(&s).iter().any(|st| matches!(st,
            Step::Service { unit, .. } if unit == "orbit-ai-forwarder.service")));
        ai_forwarder::save(&s, ai_forwarder::Activation::Enabled).unwrap();
        let steps = install(&s);
        let host = steps
            .iter()
            .position(|st| matches!(st, Step::InstanceHost(_)))
            .expect("the container host");
        let bind = steps
            .iter()
            .position(|st| matches!(st, Step::MailpitBind(_)))
            .expect("Mailpit");
        assert!(host < bind);
        let forwarder = steps
            .iter()
            .position(|step| {
                matches!(step, Step::Service { unit, .. }
            if unit == "orbit-ai-forwarder.service")
            })
            .expect("model forwarder");
        assert!(host < forwarder);
        assert!(steps.iter().any(|st| matches!(st,
            Step::Service { unit, .. } if unit == "orbit-mailpit.service")));
    }
}
