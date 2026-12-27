//! `instance.dev_env`: a development container's `/etc/<prefix>/instance.env`, the one file that names the Instance's
//! domain inside it. Every Process unit of a development container reads it (`EnvironmentFile=-`), so a domain change
//! rewrites one file and restarts the running dev servers; nothing else in the container names the domain. A
//! container that is not running reads the file on its next boot. The same change points `ORBIT_URL` in Conn Server's
//! separate `/etc/orbit/instance` at the new domain, when that file exists.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::super::processes::unit::unit_name;
use super::render::DEV_SERVER_PATH;
use super::{Context, incus, parse};

/// The development container's domain file.
pub fn path(prefix: &str) -> String {
    format!("/etc/{prefix}/instance.env")
}

/// What the file says and which units follow it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DevEnv {
    /// The Instance's primary Route domain; none writes a file without values.
    #[serde(default)]
    pub domain: Option<String>,
    /// The Instance's dev-server Processes (`vite`, `vp-dev`): each one that runs restarts when the file changes.
    #[serde(default)]
    pub dev_servers: Vec<DevServer>,
    /// Application whose .env also needs the canonical APP_URL from this Route change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_url: Option<AppUrl>,
}

/// A Route domain to apply to the application's .env.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppUrl {
    pub application: String,
    pub domain: String,
}

/// A dev-server Process, by the id and name its unit is named from.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevServer {
    pub process_id: u64,
    pub name: String,
}

/// A host name: lowercase letters, digits, dots and hyphens, at most 253 bytes.
fn valid_domain(domain: &str) -> bool {
    (1..=253).contains(&domain.len())
        && domain
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-'))
        && !domain.starts_with(['.', '-'])
}

/// The file for `domain`: `APP_URL` and the dev server's same-origin URL.
pub fn render(domain: Option<&str>) -> Result<String, String> {
    let mut content = String::from("# Managed by Orbit.\n");
    if let Some(domain) = domain {
        if !valid_domain(domain) {
            return Err("params.domain is not a host name".into());
        }
        content.push_str(&format!(
            "APP_URL=https://{domain}\nORBIT_DEV_SERVER_ORIGIN=https://{domain}{DEV_SERVER_PATH}\n"
        ));
    }
    Ok(content)
}

/// What [`apply`] does in a container.
pub trait Target {
    /// Whether the managed domain file already has the desired content and permissions.
    fn instance_env_current(&mut self, path: &str, content: &str) -> Result<bool, String> {
        Ok(self.read(path)?.as_deref() == Some(content))
    }

    /// Writes root-owned `0644` `content` at `path`, answering whether the file changed.
    fn write(&mut self, path: &str, content: &str) -> Result<bool, String>;
    /// Whether the container runs.
    fn running(&mut self) -> Result<bool, String>;
    /// Runs `argv` in the container.
    fn run(&mut self, argv: &[&str]) -> Result<(), String>;
    /// The text of the file at `path`, `None` when there is none.
    fn read(&mut self, path: &str) -> Result<Option<String>, String>;
    /// Asks a running Conn Server to re-read `/etc/orbit/instance`.
    fn reload_conn(&mut self);
}

/// An Incus container.
pub struct Incus<'a> {
    pub project: &'a str,
    pub name: &'a str,
}

impl Target for Incus<'_> {
    fn instance_env_current(&mut self, path: &str, content: &str) -> Result<bool, String> {
        use sha2::{Digest as _, Sha256};
        use std::time::{Duration, Instant};

        // Match ensure_file without buffering a guest-controlled file on the node.
        let file = orbit_incus::FilePath::new(self.project, self.name, path)
            .map_err(incus::incus_error)?;
        let mut digest = Sha256::new();
        let deadline = Instant::now() + Duration::from_secs(30);
        let owner = orbit_incus::Local::default()
            .get_file(file, &mut digest, deadline)
            .map_err(incus::incus_error)?;
        Ok(
            owner.is_some_and(|o| o.uid == 0 && o.gid == 0 && o.mode == 0o644)
                && digest.finalize() == Sha256::digest(content),
        )
    }

    fn write(&mut self, path: &str, content: &str) -> Result<bool, String> {
        incus::push_file_changed(
            self.project,
            self.name,
            path,
            0,
            0,
            "0644",
            content.as_bytes(),
        )
    }

    fn running(&mut self) -> Result<bool, String> {
        Ok(incus::instance(self.project, self.name)?.is_some_and(|c| c.status == "Running"))
    }

    fn run(&mut self, argv: &[&str]) -> Result<(), String> {
        incus::exec(self.project, self.name, 120, argv).map(drop)
    }

    fn read(&mut self, path: &str) -> Result<Option<String>, String> {
        Ok(incus::pull_file(self.project, self.name, path)?
            .map(|(bytes, _)| String::from_utf8_lossy(&bytes).into_owned()))
    }

    fn reload_conn(&mut self) {
        super::conn::signal_reload(self.project, self.name);
    }
}

/// Points `ORBIT_URL` in the container's `/etc/orbit/instance` at `domain`, when the file exists (Conn's create, copy and
/// transfer write it). It stays apart from `instance.env`. A running Conn Server is told to re-read it. Answers whether
/// it changed.
fn apply_orbit_url(
    target: &mut impl Target,
    domain: Option<&str>,
    ready: &mut dyn FnMut() -> Result<(), String>,
) -> Result<bool, String> {
    let path = super::conn::ORBIT_INSTANCE_PATH;
    let Some(file) = target.read(path)? else {
        return Ok(false);
    };
    let url = domain.map(|d| format!("https://{d}"));
    let wanted = super::conn::with_orbit_url(&file, url.as_deref());
    if wanted == file {
        return Ok(false);
    }
    let running = target.running()?;
    if running {
        ready()?;
    }
    let changed = target.write(path, &wanted)?;
    if changed && running {
        target.reload_conn();
    }
    Ok(changed)
}

/// Writes `env`'s file into the container. When the file changed and the container runs, restarts each of
/// `env.dev_servers` that is running (`systemctl try-restart` leaves a stopped unit stopped). Answers whether the file
/// changed and the units it asked to restart.
pub fn apply(prefix: &str, target: &mut impl Target, env: &DevEnv) -> Result<Value, String> {
    apply_with_ready(prefix, target, env, &mut || Ok(()))
}

pub(super) fn apply_with_ready(
    prefix: &str,
    target: &mut impl Target,
    env: &DevEnv,
    ready: &mut dyn FnMut() -> Result<(), String>,
) -> Result<Value, String> {
    let content = render(env.domain.as_deref())?;
    let units = env
        .dev_servers
        .iter()
        .map(|p| unit_name(prefix, p.process_id, &p.name).map_err(|e| e.to_string()))
        .collect::<Result<Vec<_>, _>>()?;
    let path = path(prefix);
    let needs_write = !target.instance_env_current(&path, &content)?;
    let restart = needs_write && !units.is_empty() && target.running()?;
    // A failed wait must leave the old file in place so a retry still restarts the units.
    if restart {
        ready()?;
    }
    let changed = needs_write && target.write(&path, &content)?;
    apply_orbit_url(target, env.domain.as_deref(), ready)?;
    let restarted = if changed && restart {
        let mut argv = vec!["systemctl", "try-restart", "--"];
        argv.extend(units.iter().map(String::as_str));
        target.run(&argv)?;
        units
    } else {
        Vec::new()
    };
    Ok(json!({"changed": changed, "restarted": restarted}))
}

#[derive(Debug, Deserialize)]
struct Params {
    instance_id: u64,
    #[serde(flatten)]
    env: DevEnv,
}

/// Params `{"instance_id", "domain"?, "dev_servers": [{"process_id", "name"}]}`. Answers `{changed, restarted}`, or
/// `{pending: true}` while the Instance sleeps: its next wake writes the file.
pub fn dev_env(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: Params = parse(params)?;
    super::power::dev_env(ctx, p.instance_id, &p.env)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_names_the_domain_and_the_dev_server_origin() {
        assert_eq!(
            render(Some("shop.orbit")).unwrap(),
            "# Managed by Orbit.\nAPP_URL=https://shop.orbit\n\
             ORBIT_DEV_SERVER_ORIGIN=https://shop.orbit/__orbit/vite\n"
        );
        assert_eq!(render(None).unwrap(), "# Managed by Orbit.\n");
        assert_eq!(path("orbit-alt"), "/etc/orbit-alt/instance.env");
    }

    #[test]
    fn a_domain_that_would_break_the_file_is_refused() {
        for bad in [
            "",
            "a.orbit\nPATH=/x",
            "A.orbit",
            "a orbit",
            "-a.orbit",
            "a.orbit/x",
        ] {
            assert!(render(Some(bad)).is_err(), "{bad:?}");
        }
    }

    /// A container whose file holds `file` and that runs when `running`; it records what ran.
    struct Fake {
        file: Option<String>,
        running: bool,
        ran: Vec<Vec<String>>,
    }

    impl Target for Fake {
        fn write(&mut self, path: &str, content: &str) -> Result<bool, String> {
            assert_eq!(path, "/etc/orbit-alt/instance.env");
            let changed = self.file.as_deref() != Some(content);
            self.file = Some(content.to_owned());
            Ok(changed)
        }

        fn running(&mut self) -> Result<bool, String> {
            Ok(self.running)
        }

        fn run(&mut self, argv: &[&str]) -> Result<(), String> {
            self.ran
                .push(argv.iter().map(|a| (*a).to_owned()).collect());
            Ok(())
        }

        fn read(&mut self, path: &str) -> Result<Option<String>, String> {
            if path == "/etc/orbit-alt/instance.env" {
                return Ok(self.file.clone());
            }
            assert_eq!(path, "/etc/orbit/instance");
            Ok(None)
        }

        fn reload_conn(&mut self) {
            panic!("no /etc/orbit/instance, no reload");
        }
    }

    fn env(domain: &str) -> DevEnv {
        DevEnv {
            domain: Some(domain.into()),
            app_url: None,
            dev_servers: vec![DevServer {
                process_id: 9,
                name: "vite".into(),
            }],
        }
    }

    /// A domain change rewrites the file and restarts the running dev server; the same domain again changes nothing.
    #[test]
    fn a_domain_change_rewrites_the_file_and_restarts_the_dev_server() {
        let mut c = Fake {
            file: Some(render(Some("old.orbit")).unwrap()),
            running: true,
            ran: Vec::new(),
        };
        let out = apply("orbit-alt", &mut c, &env("new.orbit")).unwrap();
        assert_eq!(
            c.file.as_deref(),
            Some(render(Some("new.orbit")).unwrap().as_str())
        );
        assert_eq!(out["changed"], true);
        assert_eq!(
            out["restarted"],
            json!(["orbit-alt-process-9-vite.service"])
        );
        assert_eq!(
            c.ran,
            vec![vec![
                "systemctl",
                "try-restart",
                "--",
                "orbit-alt-process-9-vite.service"
            ]]
        );

        let again = apply("orbit-alt", &mut c, &env("new.orbit")).unwrap();
        assert_eq!(again["changed"], false);
        assert_eq!(c.ran.len(), 1);
    }

    #[test]
    fn wake_waits_only_before_a_live_service_change() {
        let mut target = Fake {
            file: Some(render(Some("old.orbit")).unwrap()),
            running: true,
            ran: vec![],
        };
        let mut unavailable = || Err("systemd unavailable".to_owned());
        apply_with_ready(
            "orbit-alt",
            &mut target,
            &env("old.orbit"),
            &mut unavailable,
        )
        .unwrap();
        let mut no_units = env("other.orbit");
        no_units.dev_servers.clear();
        apply_with_ready("orbit-alt", &mut target, &no_units, &mut unavailable).unwrap();
        let error = apply_with_ready(
            "orbit-alt",
            &mut target,
            &env("new.orbit"),
            &mut unavailable,
        )
        .unwrap_err();
        assert_eq!(error, "systemd unavailable");
        assert!(target.ran.is_empty());
        assert_eq!(target.file, Some(render(Some("other.orbit")).unwrap()));
        apply("orbit-alt", &mut target, &env("new.orbit")).unwrap();
        assert_eq!(target.ran.len(), 1);
    }

    /// A container that does not run only gets the file: its units read it when it boots.
    #[test]
    fn a_container_that_does_not_run_reads_the_file_on_boot() {
        let mut c = Fake {
            file: None,
            running: false,
            ran: Vec::new(),
        };
        let out = apply("orbit-alt", &mut c, &env("a.orbit")).unwrap();
        assert_eq!(out["changed"], true);
        assert_eq!(out["restarted"], json!([]));
        assert!(c.ran.is_empty());
        assert!(c.file.unwrap().contains("APP_URL=https://a.orbit\n"));
    }

    #[test]
    fn params_name_the_dev_servers() {
        let p: Params = serde_json::from_value(json!({
            "instance_id": 4, "domain": "a.orbit",
            "dev_servers": [{"process_id": 9, "name": "vite"}],
        }))
        .unwrap();
        assert_eq!(p.env.domain.as_deref(), Some("a.orbit"));
        assert_eq!(p.env.dev_servers[0].process_id, 9);
    }
}
