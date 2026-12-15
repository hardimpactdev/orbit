//! app-dev: ready to serve development Instances. Caddy in front, and the development runtime
//! folder (static PHP with FrankenPHP, Composer) that Instances mount, and Mailpit, where every Instance's mail goes.

use super::{Settings, Step, ai_forwarder, caddy, instances, mailpit, runtime};

pub fn install(s: &Settings) -> Vec<Step> {
    let mut steps = caddy::install(s);
    steps.extend(runtime::install(s));
    steps.push(super::fetch(
        &super::pins::PHP_DATA_BRIDGE,
        crate::executor::instance::php_bridge::cache(&s.prefix),
    ));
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
    fn only_development_fetches_the_php_data_bridge_outside_the_shared_mount() {
        let s = settings("orbit");
        let bridge = |step: &Step| {
            matches!(step, Step::Fetch { url, dest, .. }
            if url.ends_with("/php-data-bridge.tar.gz") && dest.starts_with("/var/cache/orbit/"))
        };
        assert!(install(&s).iter().any(bridge));
        assert!(!super::super::app_prod::install(&s).iter().any(bridge));
    }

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
        let Some(Step::InstanceHost(host)) =
            steps.iter().find(|st| matches!(st, Step::InstanceHost(_)))
        else {
            panic!("the dev host")
        };
        assert_eq!(host.pkg_cache_volume, "orbit-pkg-cache");
        // Idmapped-capable development node mounts pkg-cache and exports all 4 cache env vars.
        let prof = instances::profile(host, Some("http://10.253.0.1:3128"), true);
        assert!(prof.devices.contains_key(instances::PKG_CACHE_DEVICE));
        for (key, value) in instances::PKG_CACHE_ENV {
            assert_eq!(
                prof.config
                    .get(&format!("environment.{key}"))
                    .map(String::as_str),
                Some(value)
            );
        }
        assert_eq!(
            prof.config
                .get("environment.pnpm_config_store_dir")
                .map(String::as_str),
            Some("/srv/orbit-cache/pnpm")
        );
        // Nested or non-idmapped development node omits pkg-cache and cache env vars.
        let nested_prof = instances::profile(host, Some("http://10.253.0.1:3128"), false);
        assert!(
            !nested_prof
                .devices
                .contains_key(instances::PKG_CACHE_DEVICE)
        );
        for (key, _) in instances::PKG_CACHE_ENV {
            assert!(
                !nested_prof
                    .config
                    .contains_key(&format!("environment.{key}"))
            );
        }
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
