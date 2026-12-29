//! Sealed orders for the node's native exporter and managed Caddy listener.

use std::{path::Path, sync::Mutex, time::Duration};

use orbit_host::{NodeSystem, UnitEnsure, UnitState};
use orbit_proto::{
    ActionError,
    metrics::{CaddyMetricsListener, CaddyMetricsTargets, ExporterConverge, ExporterConverged},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Context, roles};

const PACKAGE: &str = "prometheus-node-exporter";
const UNIT: &str = "prometheus-node-exporter.service";
static EXPORTER: Mutex<()> = Mutex::new(());
/// The first line of the drop-in on a unit that already ran when Orbit took it over: somebody else set it up.
const TAKEN_OVER: &str = "# This unit ran before Orbit took it over.\n";

#[derive(Deserialize)]
struct Remove {
    /// Lets a unit that Orbit took over run as it did before. Otherwise it stops, as one that Orbit set up does.
    #[serde(default)]
    give_back: bool,
}

#[derive(Deserialize)]
struct ConfigureCaddy {
    caddy_metrics: Option<CaddyMetricsListener>,
}

pub(super) fn converge(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let input = ExporterConverge::deserialize(params).map_err(invalid)?;
    if input.port == 0 || input.wireguard_ip.is_unspecified() {
        return Err(invalid(
            "provide a WireGuard IPv4 address and a nonzero port",
        ));
    }
    validate_listener(input.caddy_metrics)?;
    let settings = ctx.roles.effective();
    let iface = settings.wireguard_interface();
    if !(1..=15).contains(&iface.len())
        || !iface
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    {
        return Err(invalid("invalid WireGuard interface"));
    }
    let _guard = EXPORTER.lock().expect("metrics exporter lock");
    let docker_available = docker_available();
    check_docker(&input, docker_available)?;
    let dropin = dropin(&settings);
    let taken_over = match read_dropin(&dropin)? {
        Some(content) => content.starts_with(TAKEN_OVER),
        None => unit_runs()?,
    };
    // Write the binding first so the Debian package's post-install start also uses it.
    let steps = [
        roles::Step::Dir(roles::Owned::root(
            format!("/etc/systemd/system/{UNIT}.d"),
            0o755,
        )),
        roles::Step::File {
            owned: roles::Owned::root(dropin.clone(), 0o644),
            content: dropin_content(&input, iface, taken_over),
            check: None,
        },
        roles::Step::Packages(vec![PACKAGE.into()]),
        roles::Step::Service {
            unit: UNIT.into(),
            restart_when: vec![dropin],
            reload_when: vec![],
        },
    ];
    let caddy_metrics_configured = with_listener(
        caddy_listener(&settings)?,
        input.caddy_metrics,
        |listener| set_caddy(&settings, listener),
        || roles::run(&steps).map(drop).map_err(ActionError::from),
    )?;
    Ok(json!(ExporterConverged {
        docker_available,
        caddy_metrics_configured,
    }))
}

/// Gives Caddy the `wanted` listener before `install` changes the unit, which an exporter at another port can already use: when
/// Caddy does not take the change, that one serves on. When `install` fails, Caddy gets its `previous` listener back.
fn with_listener(
    previous: Option<CaddyMetricsListener>,
    wanted: Option<CaddyMetricsListener>,
    mut set: impl FnMut(Option<CaddyMetricsListener>) -> Result<bool, String>,
    install: impl FnOnce() -> Result<(), ActionError>,
) -> Result<bool, ActionError> {
    let configured = set(wanted)?;
    let Err(error) = install() else {
        return Ok(configured);
    };
    if previous != wanted
        && let Err(why) = set(previous)
    {
        return Err(error.map_message(|text| {
            format!("{text}; the Caddy metrics listener did not go back: {why}")
        }));
    }
    Err(error)
}

/// Refuses an order for a node without Docker when Docker answers: the Hub has cAdvisor to prepare first.
fn check_docker(input: &ExporterConverge, answers: bool) -> Result<(), ActionError> {
    if input.without_docker && answers {
        return Err(ActionError::coded(
            "metrics.docker_answers",
            "Docker did not answer the Hub before and does now; nothing changed, try again",
        ));
    }
    Ok(())
}

/// Whether Docker answers on the node.
pub(super) fn docker_available() -> bool {
    orbit_docker::Client::new(orbit_docker::SOCKET, Duration::from_secs(3))
        .ok()
        .and_then(|client| orbit_caddy::block_on(async { client.reachable().await }).ok())
        .unwrap_or(false)
}

/// The drop-in of Orbit; none on a unit that Orbit does not run.
fn read_dropin(path: &str) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("read the exporter's drop-in: {error}")),
    }
}

/// Whether the exporter's unit runs, whoever set it up.
fn unit_runs() -> Result<bool, String> {
    let state = roles::runner::command(&[
        "systemctl",
        "show",
        "--property=ActiveState",
        "--value",
        "--",
        UNIT,
    ])?;
    Ok(matches!(
        state.trim(),
        "active" | "reloading" | "activating"
    ))
}

/// What the removal does with the exporter's unit.
#[derive(Debug, PartialEq, Eq)]
enum Unit {
    /// Without a drop-in it is not Orbit's.
    Leave,
    /// Runs again without the drop-in, as it did before Orbit took it over.
    GiveBack,
    Stop,
}

fn unit_after(dropin: Option<&str>, give_back: bool) -> Unit {
    match dropin {
        None => Unit::Leave,
        Some(content) if give_back && content.starts_with(TAKEN_OVER) => Unit::GiveBack,
        Some(_) => Unit::Stop,
    }
}

pub(super) fn remove(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let input = Remove::deserialize(params).map_err(invalid)?;
    let settings = ctx.roles.effective();
    let _guard = EXPORTER.lock().expect("metrics exporter lock");
    // First, while the exporter still serves: when Caddy does not take the change, everything stays as it was.
    set_caddy(&settings, None)?;
    let path = dropin(&settings);
    match unit_after(read_dropin(&path)?.as_deref(), input.give_back) {
        Unit::Leave => {}
        Unit::GiveBack => {
            // It keeps running until the restart, so nothing is lost when that does not come.
            roles::run(&[roles::Step::Remove { path }])?;
            roles::runner::command(&["systemctl", "restart", "--", UNIT])?;
        }
        Unit::Stop => {
            orbit_host::unit_ensure(
                &NodeSystem::new(),
                &UnitEnsure {
                    unit: UNIT.into(),
                    enabled: false,
                    state: UnitState::Stopped,
                    budget_ms: 60_000,
                },
            )
            .map_err(|error| error.to_string())?;
            roles::run(&[roles::Step::Remove { path }])?;
        }
    }
    Ok(json!({}))
}

pub(super) fn configure_caddy(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let input = ConfigureCaddy::deserialize(params).map_err(invalid)?;
    validate_listener(input.caddy_metrics)?;
    let _guard = EXPORTER.lock().expect("metrics exporter lock");
    let configured = set_caddy(&ctx.roles.effective(), input.caddy_metrics)?;
    Ok(json!({"caddy_metrics_configured": configured}))
}

fn invalid(error: impl std::fmt::Display) -> ActionError {
    ActionError::coded("metrics.input_invalid", error)
}

fn validate_listener(listener: Option<CaddyMetricsListener>) -> Result<(), ActionError> {
    if listener.is_some_and(|listener| listener.scraper.is_unspecified() || listener.port == 0) {
        return Err(invalid("provide a scraper IPv4 address and a nonzero port"));
    }
    Ok(())
}

fn has_caddy(settings: &roles::Settings) -> Result<bool, String> {
    let unit = format!("/etc/systemd/system/{}", roles::caddy::unit(settings));
    Path::new(&unit)
        .try_exists()
        .map_err(|error| error.to_string())
}

/// The metrics listener that Caddy serves.
fn caddy_listener(settings: &roles::Settings) -> Result<Option<CaddyMetricsListener>, String> {
    if !has_caddy(settings)? {
        return Ok(None);
    }
    let caddy = roles::caddy::node(settings);
    orbit_caddy::block_on(async { Ok(caddy.hold().await?.state().metrics_listener) })?
}

fn set_caddy(
    settings: &roles::Settings,
    listener: Option<CaddyMetricsListener>,
) -> Result<bool, String> {
    if !has_caddy(settings)? {
        return Ok(false);
    }
    let caddy = roles::caddy::node(settings);
    orbit_caddy::block_on(caddy.set_metrics_listener(listener))??;
    Ok(listener.is_some())
}

pub(super) async fn caddy_targets(ctx: &Context) -> Result<Option<CaddyMetricsTargets>, String> {
    let caddy = roles::caddy::node(&ctx.roles);
    let held = caddy.hold().await?;
    let state = held.state();
    Ok(state.metrics_listener.map(|listener| CaddyMetricsTargets {
        listener,
        instances: state.metrics_instances().into_keys().collect(),
    }))
}

fn dropin(settings: &roles::Settings) -> String {
    format!("/etc/systemd/system/{UNIT}.d/{}.conf", settings.prefix)
}

fn dropin_content(input: &ExporterConverge, iface: &str, taken_over: bool) -> String {
    let ExporterConverge {
        wireguard_ip, port, ..
    } = input;
    let origin = if taken_over { TAKEN_OVER } else { "" };
    format!(
        "{origin}[Unit]\nAfter=orbit-vpn@{iface}.service\nWants=orbit-vpn@{iface}.service\nStartLimitIntervalSec=0\n\n\
         [Service]\nRestart=on-failure\nRestartSec=2\nExecStart=\n\
         ExecStart=/usr/bin/{PACKAGE} --web.listen-address={wireguard_ip}:{port}\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbit_proto::{ActionRequest, action};

    #[test]
    fn native_exporter_uses_its_wireguard_address_and_namespaced_dropin() {
        let mut settings = super::super::tests::ctx().roles;
        settings.prefix = "alt".into();
        settings.wireguard_interface = Some("wg-test".into());
        let input = ExporterConverge::deserialize(json!({"wireguard_ip": "10.6.0.8"})).unwrap();
        assert_eq!(
            dropin(&settings),
            "/etc/systemd/system/prometheus-node-exporter.service.d/alt.conf"
        );
        assert_eq!(
            dropin_content(&input, settings.wireguard_interface(), false),
            concat!(
                "[Unit]\nAfter=orbit-vpn@wg-test.service\nWants=orbit-vpn@wg-test.service\nStartLimitIntervalSec=0\n\n",
                "[Service]\nRestart=on-failure\nRestartSec=2\nExecStart=\n",
                "ExecStart=/usr/bin/prometheus-node-exporter --web.listen-address=10.6.0.8:9100\n"
            )
        );
    }

    #[test]
    fn only_a_unit_that_ran_before_is_given_back() {
        let input = ExporterConverge::deserialize(json!({"wireguard_ip": "10.6.0.8"})).unwrap();
        let [own, theirs] = [false, true].map(|taken| dropin_content(&input, "wg-test", taken));
        // systemd reads the same settings in both.
        assert_eq!(theirs.strip_prefix(TAKEN_OVER), Some(own.as_str()));
        assert!(TAKEN_OVER.starts_with('#') && TAKEN_OVER.ends_with('\n'));
        for (dropin, give_back, unit) in [
            (None, true, Unit::Leave),
            (None, false, Unit::Leave),
            (Some(&own), true, Unit::Stop),
            (Some(&own), false, Unit::Stop),
            (Some(&theirs), true, Unit::GiveBack),
            (Some(&theirs), false, Unit::Stop),
        ] {
            assert_eq!(unit_after(dropin.map(String::as_str), give_back), unit);
        }
    }

    /// A package that does not install leaves Caddy as it was, and a Caddy that refuses leaves the unit as it was.
    #[test]
    fn a_failed_install_gives_caddy_its_listener_back() {
        let listener = |last| {
            Some(CaddyMetricsListener {
                scraper: [10, 6, 0, last].into(),
                port: 19101,
            })
        };
        let failed = || Err(ActionError::coded("package.install_failed", "synthetic"));
        for previous in [None, listener(8), listener(9)] {
            let mut served = previous;
            let set = |next| {
                served = next;
                Ok(next.is_some())
            };
            let error = with_listener(previous, listener(9), set, failed).unwrap_err();
            assert_eq!(error.code(), "package.install_failed");
            assert_eq!(served, previous);
        }

        let mut served = None;
        let set = |next: Option<CaddyMetricsListener>| {
            served = next;
            Ok(next.is_some())
        };
        assert!(with_listener(None, listener(9), set, || Ok(())).unwrap());
        assert_eq!(served, listener(9));

        let busy = |_| Err("busy".to_owned());
        let untouched = || -> Result<(), ActionError> { panic!("the unit was changed") };
        assert!(with_listener(None, listener(9), busy, untouched).is_err());

        // Both fail: the error names both, under the code of the first.
        let mut calls = 0;
        let set = |_| {
            calls += 1;
            if calls == 1 {
                Ok(true)
            } else {
                Err("busy".into())
            }
        };
        let error = with_listener(None, listener(9), set, failed).unwrap_err();
        assert_eq!(error.code(), "package.install_failed");
        assert!(
            error.to_string().contains("did not go back: busy"),
            "{error}"
        );
    }

    #[test]
    fn an_order_without_docker_is_refused_when_docker_answers() {
        let order = |more: Value| {
            let mut order = json!({"wireguard_ip": "10.6.0.8"});
            order
                .as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            ExporterConverge::deserialize(order).unwrap()
        };
        let without = order(json!({"without_docker": true}));
        let refused = check_docker(&without, true).unwrap_err();
        assert_eq!(refused.code(), "metrics.docker_answers");
        assert!(check_docker(&without, false).is_ok());
        for answers in [true, false] {
            assert!(check_docker(&order(json!({})), answers).is_ok());
        }
    }

    #[test]
    fn exporter_order_checks_inputs_before_touching_the_host() {
        let context = super::super::tests::ctx();
        for params in [
            json!({"port": 9100}),
            json!({"wireguard_ip": "10.6.0.8", "port": 0}),
            json!({"wireguard_ip": "10.6.0.8", "caddy_metrics": {"scraper": "0.0.0.0", "port": 19101}}),
        ] {
            let result = super::super::dispatch(
                &context,
                &ActionRequest {
                    id: uuid::Uuid::new_v4(),
                    kind: action::METRICS_EXPORTER_CONVERGE.into(),
                    params,
                },
            );
            assert_eq!(result.error_code.as_deref(), Some("metrics.input_invalid"));
        }
    }
}
