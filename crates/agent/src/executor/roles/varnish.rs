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

use super::{Owned, Settings, Step, caddy, render};

const UNIT: &str = include_str!("../../../../../node/systemd/varnish.service");
const VCL: &str = include_str!("../../../../../node/varnish/default.vcl");
/// The unit the distribution's `varnish` package installs and starts.
const STOCK_UNIT: &str = "varnish.service";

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

fn cookie_pattern_to_regex(pattern: &str) -> String {
    let (literal, wildcard) = match pattern.strip_suffix('*') {
        Some(prefix) => (prefix, true),
        None => (pattern, false),
    };
    let mut escaped = String::with_capacity(literal.len() + 8);
    for ch in literal.chars() {
        if ch == '.' {
            escaped.push_str("\\.");
        } else {
            escaped.push(ch);
        }
    }
    if wildcard {
        escaped.push_str("[^=;]*");
    }
    escaped
}

/// Renders the `vcl_recv` cookie handling block for `ignore_cookies`.
///
/// Only configured non-auth tracking/CDN cookies are stripped from a scratch copy; if any other
/// cookie remains, the request returns `pass` with its original `Cookie` header intact.
pub fn render_cookie_handling(ignore_cookies: &[String]) -> String {
    let mut patterns = Vec::new();
    for raw in ignore_cookies {
        if orbit_proto::role_settings::is_varnish_cookie_pattern(raw) {
            let regex = cookie_pattern_to_regex(raw);
            if !patterns.contains(&regex) {
                patterns.push(regex);
            }
        }
    }
    if patterns.is_empty() {
        return concat!(
            "    # Pass any request carrying cookies untouched; never strip app cookies.\n",
            "    if (req.http.Cookie) {\n",
            "        return (pass);\n",
            "    }",
        )
        .to_owned();
    }
    let alternation = patterns.join("|");
    format!(
        "    # Ignore only configured non-auth tracking/CDN cookies when checking for app cookies.\n\
         \x20   # Any remaining cookie triggers pass with the original Cookie header intact.\n\
         \x20   if (req.http.Cookie) {{\n\
         \x20       set req.http.X-Orbit-App-Cookies = \";\" + req.http.Cookie;\n\
         \x20       set req.http.X-Orbit-App-Cookies = regsuball(req.http.X-Orbit-App-Cookies, \";[ \\t]+\", \";\");\n\
         \x20       set req.http.X-Orbit-App-Cookies = regsuball(req.http.X-Orbit-App-Cookies, \";({alternation})=[^;]*\", \"\");\n\
         \x20       set req.http.X-Orbit-App-Cookies = regsuball(req.http.X-Orbit-App-Cookies, \"^[; \\t]+|[; \\t]+$\", \"\");\n\
         \x20       if (req.http.X-Orbit-App-Cookies != \"\") {{\n\
         \x20           unset req.http.X-Orbit-App-Cookies;\n\
         \x20           return (pass);\n\
         \x20       }}\n\
         \x20       unset req.http.X-Orbit-App-Cookies;\n\
         \x20       unset req.http.Cookie;\n\
         \x20   }}"
    )
}

pub fn render_vcl(s: &Settings) -> String {
    let origin_port = s.varnish_origin_port.to_string();
    let cookie_handling = render_cookie_handling(&s.varnish_ignore_cookies);
    render(
        VCL,
        &[
            ("prefix", &s.prefix),
            ("origin_port", &origin_port),
            ("cookie_handling", &cookie_handling),
        ],
    )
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
    let memory_mb = s.varnish_memory_mb.to_string();
    let caddy_unit = caddy::unit(s);

    let mut steps = vec![Step::Packages(vec![
        "varnish".into(),
        "varnish-modules".into(),
    ])];

    // On primary `orbit` installations, stop and disable Ubuntu's stock varnish.service so apt's
    // postinst does not leave an unconfigured daemon listening on 0.0.0.0:6081. Coexistence
    // prefixes leave the host's own services alone.
    if s.prefix == "orbit" {
        steps.push(Step::DisableStockUnit {
            unit: STOCK_UNIT.into(),
        });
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
            content: render_vcl(s),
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
        // The stock unit goes off right after the packages that start it, through no script.
        assert_eq!(
            steps[1],
            Step::DisableStockUnit {
                unit: "varnish.service".into()
            }
        );
        assert!(!steps.iter().any(|step| matches!(step, Step::Script { .. })));
        let digest = crate::executor::roles::check::plan_digest(&steps);
        assert_eq!(
            digest,
            crate::executor::roles::check::plan_digest(&install(&s))
        );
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
                    && content.contains("Type=exec")
                    && content.contains("LimitMEMLOCK=85983232")
                    && content.contains("-j unix,user=orbit-varnish,workuser=orbit-varnish")
                    && content.contains("-a 127.0.0.1:16081")
                    && content.contains("-T 127.0.0.1:16082")
                    && content.contains("-s malloc,256m")
        )));
    }

    #[test]
    fn coexistence_prefix_does_not_touch_stock_varnish_service() {
        let s = settings("orbit-alt");
        let steps = install(&s);
        assert!(
            !steps
                .iter()
                .any(|step| matches!(step, Step::DisableStockUnit { .. } | Step::Script { .. }))
        );
        // Removal never touches the stock unit, under either prefix.
        for prefix in ["orbit", "orbit-alt"] {
            let removal = uninstall(&settings(prefix));
            assert!(!removal.iter().any(|step| match step {
                Step::DisableStockUnit { .. } => true,
                Step::RemoveUnit { unit } => unit == "varnish.service",
                _ => false,
            }));
        }
        assert!(steps.iter().any(|step| matches!(
            step,
            Step::Service { unit, .. } if unit == "orbit-alt-varnish.service"
        )));
    }

    #[test]
    fn vcl_uses_fail_safe_cookie_handling_without_hardcoded_paths_or_page_gate() {
        let mut s = settings("orbit");
        let default_vcl = render_vcl(&s);
        assert!(default_vcl.contains("_ga|_ga_[^=;]*|_gid|_gat|_gat_[^=;]*|__utm[^=;]*|__cf_bm"));
        assert!(default_vcl.contains("return (pass);"));
        assert!(!default_vcl.contains("livewire"));
        assert!(!default_vcl.contains("page=[0-9]+"));
        assert!(default_vcl.contains("std.querysort(req.url)"));
        assert!(
            default_vcl
                .contains("beresp.status == 301 || beresp.status == 308 || beresp.status == 404")
        );
        assert!(default_vcl.contains(":path:"));
        assert!(
            default_vcl
                .contains("unset bereq.http.X-Orbit-Cache-Refresh;\n    if (bereq.is_bgfetch)")
        );

        // Custom list escapes dots and translates trailing `*` wildcards.
        s.varnish_ignore_cookies = vec!["cookie.consent".into(), "_pk_*".into()];
        let custom_vcl = render_vcl(&s);
        assert!(custom_vcl.contains(";(cookie\\.consent|_pk_[^=;]*)=[^;]*"));

        // Empty list passes on any Cookie header without stripping.
        s.varnish_ignore_cookies = Vec::new();
        let strict_vcl = render_vcl(&s);
        assert!(strict_vcl.contains("if (req.http.Cookie) {\n        return (pass);\n    }"));
        assert!(!strict_vcl.contains("set req.http.X-Orbit-App-Cookies ="));
    }

    /// Applies the Varnish steps to the real host, as root on a disposable machine, with the role settings it has
    /// stored: `ORBIT_TEST_VARNISH_PREFIX=orbit`. Prints each step and whether it changed.
    #[test]
    #[ignore = "installs packages and starts units; run as root on a disposable machine"]
    fn a_real_varnish_install_converges() {
        let prefix = std::env::var("ORBIT_TEST_VARNISH_PREFIX")
            .expect("ORBIT_TEST_VARNISH_PREFIX names the prefix");
        let report = crate::executor::roles::run(&install(&settings(&prefix)))
            .expect("the Varnish steps apply");
        for step in report {
            println!("ORBIT_VARNISH_STEP {step}");
        }
    }

    #[test]
    fn vcl_synth_purge_response_terminates_json_message_string() {
        let vcl = render_vcl(&settings("orbit"));
        assert!(vcl.contains(
            r#"synthetic({"{"status":"ok","purged":"} + resp.reason + {","soft":true,"message":"Purged "} + resp.reason + {" objects""} + "}");"#
        ));
        assert!(vcl.contains(
            r#"synthetic({"{"status":"ok","purged":"} + resp.reason + {","soft":false,"message":"Purged "} + resp.reason + {" objects""} + "}");"#
        ));
    }
}
