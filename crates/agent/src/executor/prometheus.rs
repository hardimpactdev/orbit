//! The configuration of a Prometheus that keeps running: checked, loaded without a restart, and put back when that fails.

use std::{
    collections::BTreeMap,
    net::SocketAddrV4,
    sync::Mutex,
    time::{Duration, Instant},
};

use orbit_docker::{Failure, reconcile};
use orbit_proto::{ActionError, metrics::PrometheusConfigure};
use serde::Deserialize as _;
use serde_json::{Value, json};

use super::{Context, processes::docker};

static CONFIGURE: Mutex<()> = Mutex::new(());
const FILE_LIMIT: usize = 128 * 1024;
const METRICS_LIMIT: usize = 4 * 1024 * 1024;
const DOCKER_TIMEOUT: Duration = Duration::from_secs(20);
const RELOAD_TIMEOUT: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(250);

/// What Prometheus says of its last reload.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Reload {
    successful: bool,
    /// When a configuration was last loaded, in Unix seconds.
    loaded_at: f64,
}

/// A running Prometheus. Tests answer for it.
trait Prometheus {
    fn read(&self, path: &str) -> Result<Option<String>, String>;
    fn write(&self, path: &str, content: &str) -> Result<(), String>;
    fn remove(&self, path: &str) -> Result<(), String>;
    /// Prometheus's own check of a configuration file.
    fn check(&self, path: &str) -> Result<(), String>;
    /// Asks for a reload. The answer comes with [`Self::reload`].
    fn hang_up(&self) -> Result<(), String>;
    fn reload(&self) -> Result<Reload, String>;
}

struct Container {
    name: String,
    address: SocketAddrV4,
}

impl Container {
    fn run<T>(
        action: impl AsyncFnOnce(orbit_docker::Client) -> Result<T, Failure>,
    ) -> Result<T, String> {
        reconcile::within(DOCKER_TIMEOUT, action).map_err(|error| error.to_string())
    }

    fn exec(&self, user: Option<&str>, command: &[&str]) -> Result<(), String> {
        let command: Vec<_> = command.iter().map(ToString::to_string).collect();
        Self::run(async |client| client.exec(&self.name, user, &command, &[]).await)
    }
}

impl Prometheus for Container {
    fn read(&self, path: &str) -> Result<Option<String>, String> {
        Self::run(async |client| client.read_file(&self.name, path, FILE_LIMIT).await)
    }

    fn write(&self, path: &str, content: &str) -> Result<(), String> {
        let files = BTreeMap::from([(path.to_owned(), content.to_owned())]);
        Self::run(async |client| client.write_files(&self.name, &files).await)
    }

    fn remove(&self, path: &str) -> Result<(), String> {
        // The files belong to root, and Prometheus runs as another user.
        self.exec(Some("0"), &["rm", "-f", "--", path])
    }

    fn check(&self, path: &str) -> Result<(), String> {
        self.exec(None, &["promtool", "check", "config", path])
    }

    fn hang_up(&self) -> Result<(), String> {
        Self::run(async |client| client.signal(&self.name, "SIGHUP").await)
    }

    fn reload(&self) -> Result<Reload, String> {
        let second = Duration::from_secs(2);
        orbit_caddy::block_on(async {
            let client = orbit_http::hardened_client(second, second)
                .timeout(second * 2)
                .build()
                .map_err(|_| "the HTTP client could not be made")?;
            let response = client
                .get(format!("http://{}/metrics", self.address))
                .send()
                .await
                .and_then(reqwest::Response::error_for_status)
                .map_err(|_| "Prometheus does not answer")?;
            let body = orbit_http::read_bounded_bytes(response, METRICS_LIMIT)
                .await
                .map_err(|_| "Prometheus does not answer")?;
            last_reload(&String::from_utf8_lossy(&body))
                .ok_or_else(|| "Prometheus does not report its reloads".to_owned())
        })?
    }
}

fn last_reload(metrics: &str) -> Option<Reload> {
    let value = |name: &str| {
        metrics
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(' '))
            .and_then(|value| value.trim().parse::<f64>().ok())
    };
    Some(Reload {
        successful: value("prometheus_config_last_reload_successful")? > 0.5,
        loaded_at: value("prometheus_config_last_reload_success_timestamp_seconds")?,
    })
}

pub(super) fn configure(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let invalid = |error: String| ActionError::coded("metrics.input_invalid", error);
    let input = PrometheusConfigure::deserialize(params).map_err(|e| invalid(e.to_string()))?;
    if !input.address.ip().is_loopback()
        || input.address.port() == 0
        || !orbit_proto::docker::path_ok(&input.path)
        || input.content.is_empty()
        || input.content.len() > FILE_LIMIT
    {
        return Err(invalid(
            "provide a loopback address, a file path and its content".into(),
        ));
    }
    let _guard = CONFIGURE.lock().expect("Prometheus configuration lock");
    let prefix = &ctx.roles.prefix;
    if docker::runtime_state(prefix, input.process_id, &input.name)?.as_deref() != Some("running") {
        return Err(ActionError::coded(
            "metrics.prometheus_not_running",
            "Prometheus does not run, so its configuration cannot be checked; start it, or stop its Process and run metrics:enable",
        ));
    }
    let container = Container {
        name: docker::owned_container(&docker::Docker, prefix, input.process_id, &input.name)?,
        address: input.address,
    };
    let changed = apply(&container, &input.path, &input.content, RELOAD_TIMEOUT)?;
    Ok(json!({"outcome": if changed { "applied" } else { "unchanged" }}))
}

/// Gets Prometheus to run with `content`, and answers whether that took a reload. The candidate file stays beside the
/// configuration until the reload is confirmed, so an agent that stopped in between does it again.
fn apply(
    prometheus: &dyn Prometheus,
    path: &str,
    content: &str,
    patience: Duration,
) -> Result<bool, ActionError> {
    let failed = |step: &str, why: String| {
        ActionError::coded(
            "metrics.prometheus_reload_failed",
            format!("{step}: {why}; the earlier configuration stays"),
        )
    };
    let candidate = format!("{path}.candidate");
    let before = prometheus
        .read(path)
        .map_err(|why| failed("read the configuration", why))?;
    let unfinished = prometheus
        .read(&candidate)
        .map_err(|why| failed("read the candidate", why))?
        .is_some();
    if before.as_deref() == Some(content) && !unfinished {
        return Ok(false);
    }
    let last = prometheus
        .reload()
        .map_err(|why| failed("read the last reload", why))?;
    prometheus
        .write(&candidate, content)
        .map_err(|why| failed("write the candidate", why))?;
    if let Err(why) = prometheus.check(&candidate) {
        drop_candidate(prometheus, &candidate);
        return Err(ActionError::coded(
            "metrics.prometheus_config_invalid",
            format!("Prometheus refuses the configuration: {why}; the earlier one stays"),
        ));
    }
    let loaded = prometheus
        .write(path, content)
        .and_then(|()| load(prometheus, last, patience));
    let Err(why) = loaded else {
        // A candidate that stays only costs another reload.
        drop_candidate(prometheus, &candidate);
        return Ok(true);
    };
    let restored = match &before {
        Some(before) => prometheus.write(path, before).and_then(|()| {
            let last = prometheus.reload()?;
            load(prometheus, last, patience)
        }),
        None => Err("there was no earlier configuration".into()),
    };
    match restored {
        Ok(()) => {
            drop_candidate(prometheus, &candidate);
            Err(failed("reload", why))
        }
        // The candidate stays, so the next order loads whatever it brings.
        Err(undo) => Err(ActionError::coded(
            "metrics.prometheus_reload_failed",
            format!("reload: {why}; the earlier configuration did not load again: {undo}"),
        )),
    }
}

fn drop_candidate(prometheus: &dyn Prometheus, candidate: &str) {
    if let Err(why) = prometheus.remove(candidate) {
        tracing::warn!(why, "the Prometheus candidate configuration stays");
    }
}

/// Reloads, and waits until Prometheus says that it loaded a configuration after `last`.
fn load(prometheus: &dyn Prometheus, last: Reload, patience: Duration) -> Result<(), String> {
    prometheus.hang_up()?;
    let deadline = Instant::now() + patience;
    loop {
        let now = prometheus.reload();
        match &now {
            Ok(now) if now.successful && now.loaded_at > last.loaded_at => return Ok(()),
            Ok(now) if !now.successful && last.successful => {
                return Err("Prometheus did not load it".into());
            }
            Ok(_) | Err(_) => {}
        }
        if Instant::now() >= deadline {
            return Err(now
                .err()
                .unwrap_or_else(|| "Prometheus did not confirm it".into()));
        }
        std::thread::sleep(POLL);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;

    const PATH: &str = "/etc/prometheus/prometheus.yml";
    const CANDIDATE: &str = "/etc/prometheus/prometheus.yml.candidate";

    /// A Prometheus that loads its file on a signal, unless the file says `refused`.
    struct Fake {
        files: RefCell<BTreeMap<String, String>>,
        loaded: RefCell<String>,
        last: Cell<Reload>,
        steps: RefCell<Vec<&'static str>>,
        deaf: Cell<bool>,
    }

    impl Fake {
        fn new(config: &str) -> Self {
            Self {
                files: RefCell::new(BTreeMap::from([(PATH.into(), config.into())])),
                loaded: RefCell::new(config.into()),
                last: Cell::new(Reload {
                    successful: true,
                    loaded_at: 1.0,
                }),
                steps: RefCell::default(),
                deaf: Cell::new(false),
            }
        }

        fn apply(&self, content: &str) -> Result<bool, ActionError> {
            self.steps.borrow_mut().clear();
            apply(self, PATH, content, Duration::ZERO)
        }

        /// The file, what is loaded, and whether a candidate is left.
        fn now(&self) -> (String, String, bool) {
            let files = self.files.borrow();
            let loaded = self.loaded.borrow().clone();
            (files[PATH].clone(), loaded, files.contains_key(CANDIDATE))
        }
    }

    impl Prometheus for Fake {
        fn read(&self, path: &str) -> Result<Option<String>, String> {
            Ok(self.files.borrow().get(path).cloned())
        }

        fn write(&self, path: &str, content: &str) -> Result<(), String> {
            self.steps
                .borrow_mut()
                .push(if path == PATH { "write" } else { "candidate" });
            self.files.borrow_mut().insert(path.into(), content.into());
            Ok(())
        }

        fn remove(&self, path: &str) -> Result<(), String> {
            self.files.borrow_mut().remove(path);
            Ok(())
        }

        fn check(&self, path: &str) -> Result<(), String> {
            self.steps.borrow_mut().push("check");
            if self.files.borrow()[path].contains("invalid") {
                Err("docker.exec_failed".into())
            } else {
                Ok(())
            }
        }

        fn hang_up(&self) -> Result<(), String> {
            self.steps.borrow_mut().push("reload");
            if self.deaf.get() {
                return Ok(());
            }
            let config = self.files.borrow()[PATH].clone();
            let mut last = self.last.get();
            last.successful = !config.contains("refused");
            if last.successful {
                last.loaded_at += 1.0;
                *self.loaded.borrow_mut() = config;
            }
            self.last.set(last);
            Ok(())
        }

        fn reload(&self) -> Result<Reload, String> {
            Ok(self.last.get())
        }
    }

    fn both(config: &str) -> (String, String, bool) {
        (config.into(), config.into(), false)
    }

    #[test]
    fn a_prometheus_configuration_is_checked_before_it_is_loaded_and_loaded_once() {
        let prometheus = Fake::new("old");
        assert!(prometheus.apply("new").unwrap());
        assert_eq!(
            *prometheus.steps.borrow(),
            ["candidate", "check", "write", "reload"]
        );
        assert_eq!(prometheus.now(), both("new"));

        assert!(!prometheus.apply("new").unwrap());
        assert!(prometheus.steps.borrow().is_empty());
    }

    #[test]
    fn a_prometheus_configuration_that_fails_leaves_the_earlier_one_loaded() {
        let prometheus = Fake::new("old");
        let error = prometheus.apply("invalid").unwrap_err();
        assert_eq!(error.code(), "metrics.prometheus_config_invalid");
        assert_eq!(*prometheus.steps.borrow(), ["candidate", "check"]);
        assert_eq!(prometheus.now(), both("old"));

        let error = prometheus.apply("refused").unwrap_err();
        assert_eq!(error.code(), "metrics.prometheus_reload_failed");
        assert_eq!(prometheus.now(), both("old"));
        assert!(prometheus.last.get().successful);
    }

    #[test]
    fn an_unconfirmed_prometheus_reload_is_done_again() {
        let prometheus = Fake::new("old");
        prometheus.deaf.set(true);
        let error = prometheus.apply("new").unwrap_err();
        assert_eq!(error.code(), "metrics.prometheus_reload_failed");
        assert_eq!(prometheus.now(), ("old".into(), "old".into(), true));

        // An agent that stopped between the file and the reload left both files.
        prometheus.write(PATH, "new").unwrap();
        prometheus.deaf.set(false);
        assert!(prometheus.apply("new").unwrap());
        assert_eq!(prometheus.now(), both("new"));
    }

    #[test]
    fn the_last_reload_is_read_from_prometheus_metrics() {
        let text = "# HELP prometheus_config_last_reload_successful x\n\
                    prometheus_config_last_reload_success_timestamp_seconds 1.7986423e+09\n\
                    prometheus_config_last_reload_successful 1\n";
        let reload = last_reload(text).unwrap();
        assert!(reload.successful && reload.loaded_at > 1.7e9);
        assert_eq!(last_reload("up 1\n"), None);
    }

    /// A real Prometheus container loads a configuration without a restart, once, and keeps it when the next one is invalid.
    /// `ORBIT_TEST_PROMETHEUS` is `<container>@<address>`, and `ORBIT_TEST_PROMETHEUS_CONFIG` a file it can load.
    #[test]
    #[ignore = "requires ORBIT_TEST_PROMETHEUS and ORBIT_TEST_PROMETHEUS_CONFIG"]
    fn live_prometheus_loads_a_configuration_without_a_restart() {
        let setting = |name| std::env::var(name).unwrap_or_else(|_| panic!("set {name}"));
        let target = setting("ORBIT_TEST_PROMETHEUS");
        let (name, address) = target.split_once('@').expect("<container>@<address>");
        let prometheus = Container {
            name: name.into(),
            address: address.parse().unwrap(),
        };
        let content = std::fs::read_to_string(setting("ORBIT_TEST_PROMETHEUS_CONFIG")).unwrap();
        let started = || {
            let started = Container::run(async |client| Ok(client.inspect(name).await?));
            started.unwrap().unwrap().started_at
        };
        let before = started();
        let apply = |content: &str| apply(&prometheus, PATH, content, RELOAD_TIMEOUT);
        assert!(apply(&content).unwrap());
        assert!(!apply(&content).unwrap());
        for invalid in ["scrape_configs: 1\n", "nonsense\n"] {
            let error = apply(invalid).unwrap_err();
            assert_eq!(error.code(), "metrics.prometheus_config_invalid");
        }
        assert_eq!(prometheus.read(PATH).unwrap().as_ref(), Some(&content));
        assert_eq!(prometheus.read(&format!("{PATH}.candidate")).unwrap(), None);
        assert!(!apply(&content).unwrap());
        assert_eq!(started(), before);
    }

    #[test]
    fn a_prometheus_order_checks_its_input_first() {
        let context = super::super::tests::ctx();
        let order = json!({
            "process_id": 1, "name": "metrics-prometheus-x", "address": "127.0.0.1:19090", "path": PATH, "content": "x",
        });
        for (field, value) in [
            ("address", json!("10.6.0.8:19090")),
            ("path", json!("prometheus.yml")),
            ("content", json!("")),
        ] {
            let mut order = order.clone();
            order[field] = value;
            let error = configure(&context, &order).unwrap_err();
            assert_eq!(error.code(), "metrics.input_invalid", "{field}");
        }
    }
}
