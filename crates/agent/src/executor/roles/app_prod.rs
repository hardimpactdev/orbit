//! app-prod: ready to serve production Instances. Caddy in front, the production runtime
//! folder that release containers mount, and a boot cleanup unit that clears stale asleep
//! markers for auto-started live releases after a node reboot (ADR 0265).

use super::{Owned, Settings, Step, caddy, instances, runtime};

pub const BOOT_CLEANUP_ARG: &str = "--clear-booted-markers";

pub fn install(s: &Settings) -> Vec<Step> {
    let mut steps = caddy::install(s);
    steps.extend(runtime::install(s, runtime::Flavor::Production));
    steps.extend(instances::install(s, runtime::Flavor::Production));
    let unit = format!("{}-release-boot-cleanup.service", s.prefix);
    let unit_path = format!("/etc/systemd/system/{unit}");
    let caddy_unit = caddy::server(s).unit;
    let content = format!(
        "[Unit]\n\
         Description=Clear stale Orbit asleep markers for booted production releases ({prefix})\n\
         After=incus.service\n\
         Before={caddy_unit}\n\n\
         [Service]\n\
         Type=oneshot\n\
         RemainAfterExit=yes\n\
         ExecStart={binary} {BOOT_CLEANUP_ARG} {prefix}\n\n\
         [Install]\n\
         WantedBy=multi-user.target\n",
        prefix = s.prefix,
        binary = s.agent.path,
    );
    steps.push(Step::File {
        owned: Owned::root(&unit_path, 0o644),
        content,
        check: None,
    });
    steps.push(Step::Service {
        unit,
        restart_when: vec![unit_path],
        reload: false,
    });
    steps
}

pub fn uninstall(s: &Settings) -> Vec<Step> {
    vec![Step::RemoveUnit {
        unit: format!("{}-release-boot-cleanup.service", s.prefix),
    }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::roles::tests::settings;

    #[test]
    fn installs_caddy_production_runtime_and_boot_cleanup_unit() {
        let s = settings("orbit");
        let steps = install(&s);
        assert!(steps.iter().any(|st| matches!(st,
            Step::Service { unit, .. } if unit == "orbit-caddy.service")));
        assert!(steps.iter().any(|st| matches!(st,
            Step::Link { path, .. } if path == "/opt/orbit-production-runtime/current")));
        assert!(steps.iter().any(|st| matches!(st,
            Step::Service { unit, .. } if unit == "orbit-release-boot-cleanup.service")));
    }
}
