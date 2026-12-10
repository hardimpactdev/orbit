//! app-prod: ready to serve production Instances. Caddy in front, and the runtime folder the
//! release image is built with: release containers carry their own copy and mount nothing.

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
    fn installs_caddy_and_bakes_the_runtime_into_the_release_image() {
        let s = settings("orbit");
        let steps = install(&s);
        assert!(steps.iter().any(|st| matches!(st,
            Step::Service { unit, .. } if unit == "orbit-caddy.service")));
        // The runtime folder builds before the image that copies it.
        let link = steps
            .iter()
            .position(
                |st| matches!(st, Step::Link { path, .. } if path == "/opt/orbit-runtime/current"),
            )
            .expect("the runtime folder");
        let image = steps
            .iter()
            .position(|st| matches!(st, Step::InstanceImage(_)))
            .expect("the release image");
        assert!(link < image);
        let Step::InstanceImage(build) = &steps[image] else {
            unreachable!()
        };
        assert_eq!(
            build.bake,
            Some(instances::Bake {
                root: "/opt/orbit-runtime".into(),
                version: runtime::version(),
                vite_plus_home: runtime::vite_plus_home(&s),
            })
        );
        // No step names a mutable production runtime folder.
        assert!(!format!("{steps:?}").contains("production-runtime"));
        // Release containers mount no runtime folder.
        let Some(Step::InstanceHost(host)) =
            steps.iter().find(|st| matches!(st, Step::InstanceHost(_)))
        else {
            panic!("the release host")
        };
        assert_eq!(host.runtime, None);
        assert_eq!(host.pkg_cache_volume, "orbit-pkg-cache");
        // Live production release containers inherit the default profile: neither the shared
        // package cache device nor its env vars may be in the default profile or release image.
        let prof = instances::profile(host, Some("http://10.253.0.1:3128"));
        assert!(!prof.devices.contains_key(instances::PKG_CACHE_DEVICE));
        for (key, _) in instances::PKG_CACHE_ENV {
            assert!(!prof.config.contains_key(&format!("environment.{key}")));
        }
        let prep_script = build.render_prepare("http://10.253.0.1:3128");
        assert!(!prep_script.contains(instances::PKG_CACHE_MOUNT));
    }
}
