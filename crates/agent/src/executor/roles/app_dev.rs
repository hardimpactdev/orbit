//! app-dev: ready to serve development Instances. Caddy in front, and the development runtime
//! folder (static PHP with FrankenPHP, Composer) that Instances mount.

use super::{Settings, Step, caddy, instances, runtime};

pub fn install(s: &Settings) -> Vec<Step> {
    let mut steps = caddy::install(s);
    steps.extend(runtime::install(s, runtime::Flavor::Development));
    steps.extend(instances::install(s, runtime::Flavor::Development));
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
}
