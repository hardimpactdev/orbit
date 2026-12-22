//! app-dev: ready to serve development Instances. Caddy in front, and the development runtime
//! folder (static PHP with FrankenPHP, Composer) that Instances mount, and Mailpit, where every Instance's mail goes.

use super::{Settings, Step, caddy, instances, mailpit, runtime};

pub fn install(s: &Settings) -> Vec<Step> {
    let mut steps = caddy::install(s);
    steps.extend(runtime::install_dev(s));
    steps.push(super::fetch(
        &super::pins::PHP_DATA_BRIDGE,
        crate::executor::instance::php_bridge::cache(&s.prefix),
    ));
    steps.extend(instances::install(s, runtime::Flavor::Development));
    // After the container host: Mailpit's SMTP listens on the bridge's address.
    steps.extend(mailpit::install(s));
    steps
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::roles::ai_forwarder;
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
        assert!(!install(&s).iter().any(|st| matches!(st,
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
        assert!(!steps.iter().any(|st| matches!(st,
            Step::Service { unit, .. } if unit == "orbit-ai-forwarder.service")));
        assert!(steps.iter().any(|st| matches!(st,
            Step::Service { unit, .. } if unit == "orbit-mailpit.service")));
    }

    #[test]
    fn services_route_host_station_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = settings("orbit");
        s.state = dir.path().to_str().unwrap().into();
        for activation in [
            ai_forwarder::Activation::Disabled,
            ai_forwarder::Activation::Enabled,
        ] {
            ai_forwarder::save(&s, activation).unwrap();
            for step in install(&s) {
                match step {
                    Step::File { owned, content, .. } | Step::DropIn { owned, content } => {
                        assert!(!owned.path.contains("conn-server.service"));
                        assert!(!content.contains("ORBIT_SERVICES_URL="));
                        assert!(!content.contains("ORBIT_MODEL_KEY="));
                    }
                    Step::KeyFile { owned, .. } => {
                        assert_ne!(owned.path, orbit_ai_forwarder::MODEL_ENV)
                    }
                    Step::Service { unit, .. } => assert_ne!(unit, "conn-server.service"),
                    _ => {}
                }
            }
        }
    }

    #[test]
    fn conn_server_station_is_gated_to_app_dev_and_plan_digest_ignores_ephemeral_url() {
        let base = settings("orbit");
        let dev_steps = install(&base);
        let prod_steps = super::super::app_prod::install(&base);

        // Without a StationPin there is no embedded fallback: neither role plans any Station.
        for steps in [&dev_steps, &prod_steps] {
            assert!(
                !steps.iter().any(|st| matches!(
                    st,
                    Step::RuntimeStation { .. } | Step::FetchStation { .. }
                ))
            );
            assert!(!steps.iter().any(|st| matches!(
                st,
                Step::Link { path, .. } if path.contains("conn-server")
            )));
        }
        assert!(
            !prod_steps
                .iter()
                .any(|st| matches!(st, Step::RuntimeStation { .. } | Step::FetchStation { .. }))
        );
        assert!(!prod_steps.iter().any(|st| matches!(
            st,
            Step::Link { path, .. } if path.contains("conn-server")
        )));

        // Dynamic StationPin: rotating presigned URL (or offline None URL) produces identical plan_digest,
        // and the URL never leaks into Debug output.
        let identity = orbit_proto::station::StationIdentity {
            commit: "a".repeat(40),
            sha256: "b".repeat(64),
            bytes: 42_000_000,
        };
        let pin1 = orbit_proto::station::StationPin {
            identity: identity.clone(),
            url: "https://s3.example.test/station.tar.gz?X-Amz-Signature=first-secret".into(),
        };
        let pin2 = orbit_proto::station::StationPin {
            identity: identity.clone(),
            url: "https://s3.example.test/station.tar.gz?X-Amz-Signature=second-secret".into(),
        };
        let s1 = base.with_station_pin(&pin1);
        // A pinned Station installs on app-dev only.
        assert!(install(&s1).iter().any(|st| matches!(
            st,
            Step::RuntimeStation { id, .. } if id == &identity.sha256
        )));
        assert!(
            !super::super::app_prod::install(&s1)
                .iter()
                .any(|st| matches!(st, Step::RuntimeStation { .. } | Step::FetchStation { .. }))
        );
        let s2 = base.with_station_pin(&pin2);
        let mut offline = base.clone();
        offline.station = Some(identity);

        let steps1 = install(&s1);
        let steps2 = install(&s2);
        let steps_offline = install(&offline);

        let d1 = super::super::check::plan_digest(&steps1);
        let d2 = super::super::check::plan_digest(&steps2);
        let d_off = super::super::check::plan_digest(&steps_offline);
        assert_eq!(d1, d2);
        assert_eq!(d1, d_off);

        let dbg = format!("{steps1:?} {s1:?}");
        assert!(!dbg.contains("first-secret"), "{dbg}");
        assert!(!dbg.contains("X-Amz-Signature"), "{dbg}");
    }
}
