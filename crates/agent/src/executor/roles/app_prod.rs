//! app-prod: ready to serve production Instances. Caddy in front, and the production runtime
//! folder that release containers mount.

use super::{Settings, Step, caddy, instances, runtime};

pub fn install(s: &Settings) -> Vec<Step> {
    let mut steps = caddy::install(s);
    steps.extend(runtime::install(s, runtime::Flavor::Production));
    steps.extend(instances::install(s, runtime::Flavor::Production));
    steps
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::roles::tests::settings;

    #[test]
    fn installs_caddy_and_the_production_runtime() {
        let s = settings("orbit");
        let steps = install(&s);
        assert!(steps.iter().any(|st| matches!(st,
            Step::Caddy(caddy::Publish::Service { unit, .. }) if unit == "orbit-caddy.service")));
        assert!(steps.iter().any(|st| matches!(st,
            Step::Link { path, .. } if path == "/opt/orbit-production-runtime/current")));
    }
}
