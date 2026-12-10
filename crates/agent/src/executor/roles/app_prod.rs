//! app-prod: ready to serve production Instances. Caddy in front, and the runtime folder every
//! release container mounts read-only (`readonly=true`, `shift=false`), so all production
//! FrankenPHP and PHP workers on the node share one copy of each runtime's executable pages and the
//! release image stays small.

use super::{Settings, Step, caddy, instances, runtime};

pub fn install(s: &Settings) -> Vec<Step> {
    let mut steps = caddy::install(s);
    steps.extend(runtime::install(s));
    steps.extend(instances::install(s, runtime::Flavor::Production));
    steps
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::roles::tests::settings;

    #[test]
    fn installs_caddy_and_mounts_the_shared_runtime_read_only_in_release_containers() {
        let s = settings("orbit");
        let steps = install(&s);
        assert!(steps.iter().any(|st| matches!(st,
            Step::Service { unit, .. } if unit == "orbit-caddy.service")));
        // The runtime folder converges before the container host whose containers mount it.
        let link = steps
            .iter()
            .position(
                |st| matches!(st, Step::Link { path, .. } if path == "/opt/orbit-runtime/current"),
            )
            .expect("the runtime folder");
        let host = steps
            .iter()
            .position(|st| matches!(st, Step::InstanceHost(_)))
            .expect("the release host");
        assert!(link < host);
        let image = steps
            .iter()
            .position(|st| matches!(st, Step::InstanceImage(_)))
            .expect("the release image");
        let Step::InstanceImage(build) = &steps[image] else {
            unreachable!()
        };
        // The release image carries no runtime.
        assert!(
            !build
                .render_prepare("http://10.253.0.1:3128", false)
                .contains("tar -C /")
        );
        // No step names a mutable production runtime folder.
        assert!(!format!("{steps:?}").contains("production-runtime"));
        // Release containers mount the runtime folder read-only without an idmap.
        let Some(Step::InstanceHost(host)) =
            steps.iter().find(|st| matches!(st, Step::InstanceHost(_)))
        else {
            panic!("the release host")
        };
        assert_eq!(host.runtime, "/opt/orbit-runtime");
        assert_eq!(host.pkg_cache_volume, "orbit-pkg-cache");
        // Live production release containers inherit only the default profile: neither the shared
        // package cache device nor its env vars may be in the default profile or release image.
        let prof = instances::profile(host, Some("http://10.253.0.1:3128"), false);
        let runtime = &prof.devices[instances::RUNTIME_DEVICE];
        assert_eq!(
            (runtime["source"].as_str(), runtime["path"].as_str()),
            ("/opt/orbit-runtime", "/opt/orbit-runtime")
        );
        assert_eq!(
            (runtime["readonly"].as_str(), runtime["shift"].as_str()),
            ("true", "false")
        );
        assert!(prof.host_sources.contains(&"/opt/orbit-runtime".to_owned()));
        assert!(!prof.devices.contains_key(instances::PKG_CACHE_DEVICE));
        for (key, _) in instances::PKG_CACHE_ENV {
            assert!(!prof.config.contains_key(&format!("environment.{key}")));
        }
        // Only the dedicated `prepare` profile holds the shared package cache disk device.
        let prep_prof = instances::prepare_profile(host);
        assert_eq!(prep_prof.name, instances::PREPARE_PROFILE);
        assert!(prep_prof.config.is_empty());
        assert_eq!(prep_prof.devices.len(), 1);
        assert_eq!(
            prep_prof.devices[instances::PKG_CACHE_DEVICE]["source"],
            "orbit-pkg-cache"
        );
        let prep_script = build.render_prepare("http://10.253.0.1:3128", false);
        assert!(!prep_script.contains(instances::PKG_CACHE_MOUNT));
    }
}
