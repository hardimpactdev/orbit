//! Varnish, the HTTP edge cache of an ingress node.
//!
//! The ingress role installs the distro `varnish` and `varnish-modules` packages (`xkey`) and runs
//! an isolated `<prefix>-varnish.service` listening on loopback only (`127.0.0.1:<varnish_port>`,
//! default `16081`), never on public interfaces. Its single static VCL forwards cache misses back
//! to `<prefix>-caddy`'s loopback origin server (`127.0.0.1:<varnish_origin_port>`, default
//! `16083`), which handles per-Route upstream selection, Orbit Fleet Root CA verification and SNI.
//!
//! Because every backend is dispatched by Caddy's origin listener and per-Route purge tokens are
//! verified by Caddy before rewriting to internal `PURGE`, Varnish's VCL stays completely static
//! across Route changes.

use super::{Owned, Settings, Step, caddy, render, script};

const UNIT: &str = include_str!("../../../../../node/systemd/varnish.service");
const VCL: &str = include_str!("../../../../../node/varnish/default.vcl");
const DISABLE_STOCK: &str = include_str!("../../../../../node/scripts/varnish-disable-stock.sh");

pub fn user(s: &Settings) -> String {
    format!("{}-varnish", s.prefix)
}

pub fn unit(s: &Settings) -> String {
    format!("{}-varnish.service", s.prefix)
}

pub fn config_dir(s: &Settings) -> String {
    format!("{}/varnish", s.etc())
}

pub fn vcl_path(s: &Settings) -> String {
    format!("{}/default.vcl", config_dir(s))
}

pub fn work_dir(s: &Settings) -> String {
    format!("{}/varnish", s.lib())
}

pub fn install(s: &Settings) -> Vec<Step> {
    let effective = s.effective();
    let s = &effective;
    let user = user(s);
    let unit_name = unit(s);
    let unit_path = format!("/etc/systemd/system/{unit_name}");
    let vcl = vcl_path(s);
    let work = work_dir(s);
    let port = s.varnish_port.to_string();
    let admin_port = s.varnish_admin_port.to_string();
    let origin_port = s.varnish_origin_port.to_string();
    let memory_mb = s.varnish_memory_mb.to_string();
    let caddy_unit = caddy::unit(s);

    let mut steps = vec![Step::Packages(vec![
        "varnish".into(),
        "varnish-modules".into(),
    ])];

    // On primary `orbit` installations, disable Ubuntu's stock varnish.service so apt postinst
    // does not leave an unconfigured daemon listening on 0.0.0.0:6081. Coexistence prefixes leave
    // the host's own services alone.
    if s.prefix == "orbit" {
        steps.push(script("varnish-disable-stock", DISABLE_STOCK, Vec::new()));
    }

    steps.extend([
        Step::User {
            name: user.clone(),
            home: work.clone(),
        },
        Step::Dir(Owned::root(s.etc(), 0o755)),
        Step::Dir(Owned::root(config_dir(s), 0o755)),
        Step::Dir(Owned::root(s.lib(), 0o755)),
        Step::Dir(Owned::new(work.clone(), &user, &user, 0o750)),
        Step::File {
            owned: Owned::new(vcl.clone(), "root", &user, 0o644),
            content: render(VCL, &[("prefix", &s.prefix), ("origin_port", &origin_port)]),
            check: Some(vec![
                "/usr/sbin/varnishd".into(),
                "-j".into(),
                "none".into(),
                "-C".into(),
                "-f".into(),
                "{}".into(),
            ]),
        },
        Step::File {
            owned: Owned::root(unit_path.clone(), 0o644),
            content: render(
                UNIT,
                &[
                    ("prefix", &s.prefix),
                    ("user", &user),
                    ("caddy_unit", &caddy_unit),
                    ("work_dir", &work),
                    ("port", &port),
                    ("admin_port", &admin_port),
                    ("vcl", &vcl),
                    ("memory_mb", &memory_mb),
                ],
            ),
            check: None,
        },
        Step::Service {
            unit: unit_name,
            restart_when: vec![unit_path, vcl],
            reload_when: vec![],
        },
    ]);

    steps
}

pub fn uninstall(s: &Settings) -> Vec<Step> {
    vec![
        Step::RemoveUnit { unit: unit(s) },
        Step::Remove { path: vcl_path(s) },
        Step::Remove {
            path: config_dir(s),
        },
        Step::Remove { path: work_dir(s) },
        Step::RemoveUser { name: user(s) },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::roles::tests::settings;

    #[test]
    fn varnish_install_uses_loopback_ports_and_validates_vcl() {
        let mut s = settings("orbit");
        s.varnish_port = 16081;
        s.varnish_admin_port = 16082;
        s.varnish_origin_port = 16083;
        s.varnish_memory_mb = 256;
        let steps = install(&s);

        assert!(steps.iter().any(|step| matches!(
            step,
            Step::Packages(pkgs) if pkgs == &vec!["varnish".to_owned(), "varnish-modules".to_owned()]
        )));
        assert!(steps.iter().any(|step| matches!(
            step,
            Step::Script { name, .. } if *name == "varnish-disable-stock"
        )));
        assert!(steps.iter().any(|step| matches!(
            step,
            Step::File { owned, content, check }
                if owned.path == "/etc/orbit/varnish/default.vcl"
                    && content.contains(".port = \"16083\";")
                    && check.as_ref().is_some_and(|c| c.contains(&"-C".to_owned()))
        )));
        assert!(steps.iter().any(|step| matches!(
            step,
            Step::File { owned, content, .. }
                if owned.path == "/etc/systemd/system/orbit-varnish.service"
                    && content.contains("-a 127.0.0.1:16081")
                    && content.contains("-T 127.0.0.1:16082")
                    && content.contains("-s malloc,256m")
        )));
    }

    #[test]
    fn coexistence_prefix_does_not_touch_stock_varnish_service() {
        let s = settings("orbit-omega");
        let steps = install(&s);
        assert!(!steps.iter().any(|step| matches!(
            step,
            Step::Script { name, .. } if *name == "varnish-disable-stock"
        )));
        assert!(steps.iter().any(|step| matches!(
            step,
            Step::Service { unit, .. } if unit == "orbit-omega-varnish.service"
        )));
    }
}
