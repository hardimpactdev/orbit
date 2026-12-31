//! Host Conn Server self-registration with Hub.
//!
//! A Node's own Conn Server ([`super::host`]) is reachable through Orbit only once Hub holds an admin session of it.
//! The Orbit Agent registers it itself: it finds the host Conn Server from the host's service descriptors
//! ([`ConnServerSource`]), reads the Conn Server's environment document at the address Hub will dial (the Node's WireGuard
//! address, or on a Mac the one other address the Conn Server listens on), issues a fresh admin session labeled [`ADMIN_LABEL`] through the Conn Server's CLI, and posts
//! `{environment_id, label, url, admin_session}` to Hub's `POST /api/v1/conn/environments`.
//!
//! Hub names the caller from its WireGuard peer, so the request leaves from the Node's WireGuard address and trusts
//! the Fleet Root CA. Only a definitive refusal (4xx) revokes the new session again: after a timeout or a 5xx Hub may
//! already hold it, and a revoked session there would cut the Node off. Hub revokes its earlier sessions,
//! also those under its former label, on every successful registration, so a kept one does not outlive the next
//! success.
//!
//! Only host service descriptors are read, so an Instance's Conn Server is never registered here. Hub keeps the
//! primary-agent choice as it stands, because the request never names it. A small state file records the last
//! successful registration, never its session, so a restart or a tick registers again only when the Conn Server changed
//! or its session nears its end. No token enters a command line, a log, an error or the state file.

use std::net::{IpAddr, Ipv4Addr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use orbit_proto::conn_server::HostConnServerProblem;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::host::{ConnServerCli, HostConnServer, HostSystem};
use super::{Cli, Environment, issue};

/// The client label of the admin session Hub holds, which Hub also uses to find and revoke its earlier ones.
pub const ADMIN_LABEL: &str = "Orbit Hub";
/// Hub's address on the fleet.
pub const HUB_URL: &str = "https://hub.orbit";
/// Hub's registration endpoint.
pub const REGISTER_PATH: &str = "/api/v1/conn/environments";
/// How long one request to Hub may take.
pub const HUB_TIMEOUT: Duration = Duration::from_secs(15);
/// The state file, in the Orbit Agent's state folder, naming the last successful registration.
pub const STATE_FILE: &str = "host-conn-registration.json";
/// How long between checks once registered, absent or current.
pub const CHECK_INTERVAL: Duration = Duration::from_secs(15 * 60);
/// The first retry delay after a failed attempt; each further failure doubles it up to [`MAX_RETRY_DELAY`].
pub const FIRST_RETRY_DELAY: Duration = Duration::from_secs(60);
/// The longest delay between failed attempts.
pub const MAX_RETRY_DELAY: Duration = Duration::from_secs(5 * 60);
/// A session is renewed at the latest this long before it ends.
const RENEW_BEFORE: TimeDelta = TimeDelta::hours(24);
/// A registration whose session names no end is renewed after this long.
const RENEW_UNKNOWN_EXPIRY: TimeDelta = TimeDelta::days(7);
/// The folder the Linux Orbit Agent installs the Fleet Root CA into (`executor::node_setup::fleet_root_ca`).
const FLEET_ROOT_CA_DIR: &str = "/usr/local/share/ca-certificates";
/// The longest Hub answer read.
const HUB_ANSWER_LIMIT: usize = 64 * 1024;

/// The Fleet Root CA certificate the Linux Orbit Agent installs for the Orbit name `prefix`.
#[must_use]
pub fn linux_fleet_root_ca(prefix: &str) -> PathBuf {
    Path::new(FLEET_ROOT_CA_DIR).join(format!("{prefix}-fleet-root.crt"))
}

/// The state file in the Orbit Agent's state folder `state_dir`.
#[must_use]
pub fn state_path(state_dir: &Path) -> PathBuf {
    state_dir.join(STATE_FILE)
}

/// The last successful registration, as the state file records it. It holds no session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Registration {
    pub environment_id: String,
    pub label: String,
    pub url: String,
    /// A new host release can support deliveries that the previous server refused.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_version: Option<String>,
    /// When the admin session Hub holds ends, as Hub reported it.
    pub admin_session_expires_at: Option<DateTime<Utc>>,
    /// When Hub accepted it.
    pub registered_at: DateTime<Utc>,
}

impl Registration {
    /// The registration recorded at `path`; `None` when there is none or it cannot be read, so the next tick
    /// registers again.
    #[must_use]
    pub fn load(path: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// Records the registration at `path`, replacing the file in one step.
    ///
    /// # Errors
    /// The file could not be written.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let text = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        orbit_atomic_file::publish_file(path, &text, 0o600)
            .map_err(|e| format!("write {}: {e}", path.display()))
    }

    /// Whether the session nears its end at `now`: within the last quarter of its lifetime or the last 24 hours.
    #[must_use]
    pub fn renewal_due(&self, now: DateTime<Utc>) -> bool {
        let Some(expires) = self.admin_session_expires_at else {
            return now >= self.registered_at + RENEW_UNKNOWN_EXPIRY;
        };
        let quarter = (expires - self.registered_at) / 4;
        now >= expires - quarter.max(RENEW_BEFORE)
    }

    /// Whether this registration names the same Conn Server as `target`.
    fn names(&self, target: &Target) -> bool {
        self.environment_id == target.environment_id
            && self.label == target.label
            && self.url == target.url
            && self.server_version == target.server_version
    }
}

/// The Conn Server a registration names and what Hub is told about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub conn_server: HostConnServer,
    pub server_version: Option<String>,
    pub environment_id: String,
    pub label: String,
    /// `http://<address>:<Conn Server port>`: where Hub reaches the Conn Server ([`ConnServerSource::address`]), never loopback.
    pub url: String,
}

/// Platform discovery for registration.
pub trait ConnServerSource {
    /// # Errors
    /// An installed service or its listening port cannot be resolved.
    fn conn_server(&self, wireguard_ip: Ipv4Addr) -> Result<Option<HostConnServer>, String>;

    /// The address Hub reaches `conn_server` at. Its document is read there too, so a Conn Server that does not answer on it
    /// is never registered.
    ///
    /// # Errors
    /// The Conn Server listens on an address this Node does not hold.
    fn address(
        &self,
        conn_server: &HostConnServer,
        wireguard_ip: Ipv4Addr,
    ) -> Result<SocketAddrV4, String> {
        Ok(SocketAddrV4::new(wireguard_ip, conn_server.port))
    }
}

/// A Mac's host Conn Server. One that listens on a single address of the Mac is registered at that address, which Hub
/// accepts when it is the Node's host or WireGuard address. Any other is dialled at the WireGuard address, since Hub
/// cannot use loopback.
pub struct MacConnServers<H> {
    pub host: H,
    /// Whether an interface of this Mac has the address now.
    pub holds_address: fn(Ipv4Addr) -> Result<bool, String>,
}

impl<H: HostSystem> ConnServerSource for MacConnServers<H> {
    fn conn_server(&self, _: Ipv4Addr) -> Result<Option<HostConnServer>, String> {
        super::host::discover(&self.host)
    }

    fn address(
        &self,
        conn_server: &HostConnServer,
        wireguard_ip: Ipv4Addr,
    ) -> Result<SocketAddrV4, String> {
        let Some(at) = conn_server.address().filter(|at| !at.ip().is_loopback()) else {
            return Ok(SocketAddrV4::new(wireguard_ip, conn_server.port));
        };
        if !(self.holds_address)(*at.ip()).map_err(|e| format!("conn.unready: {e}"))? {
            return Err(format!(
                "conn.unready: the host Conn Server is set to listen on {}, which is not an address of this Mac",
                at.ip()
            ));
        }
        Ok(at)
    }
}

impl<F> ConnServerSource for F
where
    F: Fn(Ipv4Addr) -> Result<Option<HostConnServer>, String>,
{
    fn conn_server(&self, wireguard_ip: Ipv4Addr) -> Result<Option<HostConnServer>, String> {
        self(wireguard_ip)
    }
}

/// What a tick has to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// No host Conn Server is installed.
    Absent,
    /// The last registration still names the Conn Server and its session is not near its end.
    Current,
    /// Register `Target` with Hub.
    Register(Box<Target>),
}

/// What a tick should do with the host Conn Server: read its environment document at [`ConnServerSource::address`] and
/// compare it with the `last` registration. `fetch` reads the document ([`super::environment`] on a live host).
///
/// # Errors
/// The WireGuard address is not one Hub can reach, the Conn Server cannot be found or read, its document names another
/// environment than its state folder, or names no label.
pub fn plan(
    host: &dyn ConnServerSource,
    fetch: &dyn Fn(SocketAddrV4) -> Result<Environment, String>,
    wireguard_ip: Ipv4Addr,
    last: Option<&Registration>,
    now: DateTime<Utc>,
) -> Result<Plan, String> {
    if wireguard_ip.is_loopback()
        || wireguard_ip.is_unspecified()
        || wireguard_ip.is_broadcast()
        || wireguard_ip.is_multicast()
    {
        return Err(format!(
            "conn.host_url_invalid: {wireguard_ip} is not an address Hub can reach the host Conn Server at"
        ));
    }
    let Some(conn_server) = host.conn_server(wireguard_ip)? else {
        return Ok(Plan::Absent);
    };
    let at = host.address(&conn_server, wireguard_ip)?;
    let document = fetch(at)?;
    if document.id != conn_server.environment_id {
        return Err(format!(
            "conn.environment_mismatch: the server at {at} serves {}, but the host Conn Server's state folder names {}",
            document.id, conn_server.environment_id
        ));
    }
    let label = document
        .label
        .filter(|l| !l.trim().is_empty() && l.trim().len() <= 128)
        .ok_or_else(|| format!("conn.unready: the server at {at} names no label"))?;
    let target = Target {
        environment_id: document.id,
        server_version: document.version,
        label: label.trim().to_owned(),
        url: format!("http://{at}"),
        conn_server,
    };
    if last.is_some_and(|last| last.names(&target) && !last.renewal_due(now)) {
        return Ok(Plan::Current);
    }
    Ok(Plan::Register(Box::new(target)))
}

/// How Hub answered a registration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubAnswer {
    /// Hub stored the session; it ends at `expires_at` when Hub names an end.
    Registered { expires_at: Option<DateTime<Utc>> },
    /// Hub refused it for sure (4xx): it does not hold the session.
    Refused { status: u16, code: Option<String> },
    /// No sure answer (timeout, transport failure, 5xx or another status): Hub may hold the session.
    Unsure { reason: String },
}

/// The HTTPS client for Hub's registration endpoint.
pub struct Hub {
    http: reqwest::Client,
    endpoint: String,
}

impl Hub {
    /// A client for Hub at `base_url` ([`HUB_URL`]) that trusts only `fleet_root_ca` (a PEM certificate) when given,
    /// leaves from `local_address` (the Node's WireGuard address) when given, and gives up after `timeout`.
    ///
    /// # Errors
    /// The certificate is not PEM, or the client cannot be built.
    pub fn new(
        base_url: &str,
        fleet_root_ca: Option<&[u8]>,
        local_address: Option<IpAddr>,
        timeout: Duration,
    ) -> Result<Self, String> {
        let mut hardened = orbit_http::HardenedClient::new(timeout, timeout);
        if let Some(pem) = fleet_root_ca {
            let root = reqwest::Certificate::from_pem(pem).map_err(
                |_| "conn.registration_failed: the Fleet Root CA is not a PEM certificate",
            )?;
            hardened = hardened.root_certificate(root);
        }
        let http = hardened
            .builder()
            .local_address(local_address)
            .timeout(timeout)
            .build()
            .map_err(|e| {
                format!("conn.registration_failed: could not build the Hub client: {e}")
            })?;
        Ok(Self {
            http,
            endpoint: format!("{}{REGISTER_PATH}", base_url.trim_end_matches('/')),
        })
    }

    /// The live client: [`HUB_URL`], the Fleet Root CA file at `fleet_root_ca` when given, the Node's WireGuard
    /// address and [`HUB_TIMEOUT`].
    ///
    /// # Errors
    /// The certificate cannot be read, or as [`Hub::new`].
    pub fn live(fleet_root_ca: Option<&Path>, wireguard_ip: Ipv4Addr) -> Result<Self, String> {
        let pem = fleet_root_ca
            .map(|path| {
                std::fs::read(path).map_err(|e| {
                    format!(
                        "conn.registration_failed: read the Fleet Root CA {}: {e}",
                        path.display()
                    )
                })
            })
            .transpose()?;
        Self::new(
            HUB_URL,
            pem.as_deref(),
            Some(IpAddr::V4(wireguard_ip)),
            HUB_TIMEOUT,
        )
    }

    /// Posts `target` with `admin_session` to Hub. The session goes only into the request body.
    pub async fn register(&self, target: &Target, admin_session: &str) -> HubAnswer {
        let body = Zeroizing::new(
            json!({
                "environment_id": target.environment_id,
                "label": target.label,
                "url": target.url,
                "admin_session": admin_session,
            })
            .to_string(),
        );
        let sent = self
            .http
            .post(&self.endpoint)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, "application/json")
            .body(body.as_bytes().to_vec())
            .send()
            .await;
        let response = match sent {
            Ok(response) => response,
            Err(e) if e.is_timeout() => {
                return HubAnswer::Unsure {
                    reason: "Hub did not answer in time".into(),
                };
            }
            Err(e) => {
                return HubAnswer::Unsure {
                    reason: format!("Hub could not be reached: {}", e.without_url()),
                };
            }
        };
        let status = response.status();
        let answer: Option<Value> = orbit_http::read_bounded_json(response, HUB_ANSWER_LIMIT)
            .await
            .ok();
        if status.is_success() {
            let expires_at = answer
                .as_ref()
                .and_then(|a| a["data"]["admin_session_expires_at"].as_str())
                .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                .map(|t| t.with_timezone(&Utc));
            return HubAnswer::Registered { expires_at };
        }
        if status.is_client_error() {
            let code = answer
                .as_ref()
                .and_then(|a| a["error"]["code"].as_str().or_else(|| a["code"].as_str()))
                .filter(|c| {
                    (1..=80).contains(&c.len())
                        && c.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                })
                .map(str::to_owned);
            return HubAnswer::Refused {
                status: status.as_u16(),
                code,
            };
        }
        HubAnswer::Unsure {
            reason: format!("Hub answered {}", status.as_u16()),
        }
    }
}

/// What a registration tick did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// No host Conn Server is installed; nothing was done.
    Absent,
    /// The last registration still holds; nothing was done.
    Current,
    /// Hub accepted a fresh admin session.
    Registered(Registration),
}

/// One registration tick: [`plan`], then, when the Conn Server needs registering, issue an admin session through `run`
/// ([`HostConnServer::cli`] on a live host), post it to `hub`, and revoke it again only when Hub refused it for sure.
///
/// # Errors
/// As [`plan`]; the session could not be issued; Hub refused it (the session is revoked) or gave no sure answer (the
/// session is kept). No error names the session's token.
pub async fn register(
    host: &dyn ConnServerSource,
    run: ConnServerCli<'_>,
    fetch: &dyn Fn(SocketAddrV4) -> Result<Environment, String>,
    hub: &Hub,
    wireguard_ip: Ipv4Addr,
    last: Option<&Registration>,
    now: DateTime<Utc>,
) -> Result<Outcome, String> {
    let target = match plan(host, fetch, wireguard_ip, last, now)? {
        Plan::Absent => return Ok(Outcome::Absent),
        Plan::Current => return Ok(Outcome::Current),
        Plan::Register(target) => *target,
    };
    let cli: Cli<'_> = &|args| run(&target.conn_server, args);
    let issued = issue(cli, &["--label", ADMIN_LABEL])?;
    let secret = [issued.token.to_string()];
    let redact = |text: String| orbit_redact::redact_values(&text, &secret);
    match hub.register(&target, &issued.token).await {
        HubAnswer::Registered { expires_at } => Ok(Outcome::Registered(Registration {
            environment_id: target.environment_id,
            server_version: target.server_version,
            label: target.label,
            url: target.url,
            admin_session_expires_at: expires_at,
            registered_at: now,
        })),
        HubAnswer::Refused { status, code } => {
            let refused = format!(
                "conn.registration_refused: Hub answered {status}{} for {} at {}",
                code.map(|c| format!(" ({c})")).unwrap_or_default(),
                target.environment_id,
                target.url
            );
            let revoked = match cli(&["auth", "session", "revoke", &issued.id]) {
                Ok(_) => format!("revoked the new admin session {}", issued.id),
                Err(e) => format!("could not revoke the new admin session {}: {e}", issued.id),
            };
            Err(redact(format!("{refused}; {revoked}")))
        }
        HubAnswer::Unsure { reason } => Err(redact(format!(
            "conn.registration_unsure: {reason} for {} at {}; kept the new admin session {} in case Hub stored it",
            target.environment_id, target.url, issued.id
        ))),
    }
}

/// The delay before the next tick after `failures` failed ticks in a row: [`CHECK_INTERVAL`] after none, else
/// [`FIRST_RETRY_DELAY`] doubled per further failure, at most [`MAX_RETRY_DELAY`].
#[must_use]
pub fn next_delay(failures: u32) -> Duration {
    if failures == 0 {
        return CHECK_INTERVAL;
    }
    FIRST_RETRY_DELAY
        .saturating_mul(2u32.saturating_pow(failures - 1))
        .min(MAX_RETRY_DELAY)
}

// One host registration loop per agent. Observers read its last result without probing or issuing a session.
static PROBLEM: std::sync::Mutex<Option<HostConnServerProblem>> = std::sync::Mutex::new(None);

/// Last known host registration problem, if any.
#[must_use]
pub fn problem() -> Option<HostConnServerProblem> {
    *PROBLEM
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn registration_problem(
    result: &Result<Outcome, String>,
    state_path: &Path,
) -> Option<HostConnServerProblem> {
    match result {
        Err(error) => Some(super::host::problem(error)),
        Ok(Outcome::Absent) if state_path.exists() => Some(HostConnServerProblem::Missing),
        Ok(_) => None,
    }
}

/// The periodic registration an Orbit Agent runs: one [`register`] per tick, its state file kept current, and failures
/// retried with a bounded back-off.
pub struct Registrar {
    pub state_path: PathBuf,
    pub wireguard_ip: Ipv4Addr,
    pub hub: Hub,
    failures: u32,
    conn_server_unavailable: bool,
}

impl Registrar {
    #[must_use]
    pub fn new(state_path: PathBuf, wireguard_ip: Ipv4Addr, hub: Hub) -> Self {
        Self {
            state_path,
            wireguard_ip,
            hub,
            failures: 0,
            conn_server_unavailable: false,
        }
    }

    /// One tick against `host`; answers what it did and the delay before the next tick. A failure is logged, never
    /// with a token, and counts towards the back-off.
    pub async fn tick(
        &mut self,
        host: &dyn ConnServerSource,
        run: ConnServerCli<'_>,
        fetch: &dyn Fn(SocketAddrV4) -> Result<Environment, String>,
        now: DateTime<Utc>,
    ) -> (Result<Outcome, String>, Duration) {
        // The same Conn Server can come back with its old registration intact after missing a
        // delivery. Its first successful readiness check must reach Hub again.
        let last = if self.conn_server_unavailable {
            None
        } else {
            Registration::load(&self.state_path)
        };
        let mut result = register(
            host,
            run,
            fetch,
            &self.hub,
            self.wireguard_ip,
            last.as_ref(),
            now,
        )
        .await;
        if let Ok(Outcome::Registered(registration)) = &result
            && let Err(e) = registration.save(&self.state_path)
        {
            // Hub holds the session; the next tick registers again and Hub revokes this one.
            result = Err(format!("conn.registration_state: {e}"));
        }
        match &result {
            Ok(Outcome::Absent) => {
                self.conn_server_unavailable = true;
                tracing::debug!("no host Conn Server is installed; nothing to register");
            }
            Ok(Outcome::Current) => {}
            Ok(Outcome::Registered(r)) => {
                self.conn_server_unavailable = false;
                tracing::info!(
                    environment_id = %r.environment_id,
                    label = %r.label,
                    url = %r.url,
                    expires_at = ?r.admin_session_expires_at,
                    "registered the host Conn Server with Hub"
                );
            }
            Err(error) => {
                self.conn_server_unavailable = true;
                tracing::warn!(problem = ?super::host::problem(error), error = %orbit_redact::redact_credentials(error), "host Conn Server registration failed");
            }
        }
        self.failures = if result.is_ok() {
            0
        } else {
            self.failures.saturating_add(1)
        };
        (result, next_delay(self.failures))
    }
}

/// The delay before the next tick while the Node has no WireGuard address yet: no request is made meanwhile.
pub const NO_ADDRESS_DELAY: Duration = FIRST_RETRY_DELAY;

/// Where an Orbit Agent's registration loop ([`run`]) finds what each tick needs.
pub struct Daemon<H> {
    /// The state file ([`state_path`]).
    pub state_path: PathBuf,
    /// The host whose service descriptors name its Conn Server.
    pub host: H,
    /// The Fleet Root CA file Hub's certificate chains to; read on every tick it exists, so a CA installed after
    /// start is used. When it does not exist the platform's trust store is used.
    pub fleet_root_ca: Option<PathBuf>,
    /// The Node's WireGuard address, read on every tick; `None` while the tunnel is down.
    pub wireguard_ip: Box<dyn Fn() -> Option<Ipv4Addr> + Send + Sync>,
}

impl<H: ConnServerSource> Daemon<H> {
    /// One blocking tick: the Conn Server's CLI and document are read synchronously, and the post to Hub runs on
    /// `runtime`. `registrar` keeps the back-off across ticks.
    fn tick(
        &self,
        registrar: &mut Option<Registrar>,
        runtime: &tokio::runtime::Handle,
    ) -> Duration {
        let Some(ip) = (self.wireguard_ip)() else {
            tracing::debug!("no WireGuard address yet; host Conn Server registration waits");
            return NO_ADDRESS_DELAY;
        };
        let ca = self.fleet_root_ca.as_deref().filter(|path| path.exists());
        let hub = match Hub::live(ca, ip) {
            Ok(hub) => hub,
            Err(error) => {
                tracing::warn!(%error, "host Conn Server registration failed");
                return MAX_RETRY_DELAY;
            }
        };
        let registrar = match registrar {
            Some(registrar) => {
                registrar.wireguard_ip = ip;
                registrar.hub = hub;
                registrar
            }
            None => registrar.insert(Registrar::new(self.state_path.clone(), ip, hub)),
        };
        let run = |conn_server: &HostConnServer, args: &[&str]| conn_server.cli(args);
        let fetch = |at: SocketAddrV4| super::environment(at);
        let (result, delay) =
            runtime.block_on(registrar.tick(&self.host, &run, &fetch, Utc::now()));
        let problem = registration_problem(&result, &self.state_path);
        *PROBLEM
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = problem;
        delay
    }
}

/// The Orbit Agent's host Conn Server registration: a tick at start and then after each [`Registrar::tick`] delay
/// ([`CHECK_INTERVAL`] when current or absent, a bounded back-off after failures). Never ends; a failed tick is
/// logged and retried, so it never stops the Orbit Agent.
pub async fn run(daemon: Daemon<impl ConnServerSource + Send + Sync + 'static>) {
    let daemon = std::sync::Arc::new(daemon);
    let runtime = tokio::runtime::Handle::current();
    let mut registrar: Option<Registrar> = None;
    loop {
        let (daemon, runtime, mut held) = (
            std::sync::Arc::clone(&daemon),
            runtime.clone(),
            registrar.take(),
        );
        let joined = tokio::task::spawn_blocking(move || {
            let delay = daemon.tick(&mut held, &runtime);
            (held, delay)
        })
        .await;
        let delay = match joined {
            Ok((held, delay)) => {
                registrar = held;
                delay
            }
            Err(error) => {
                tracing::warn!(%error, "host Conn Server registration tick stopped");
                MAX_RETRY_DELAY
            }
        };
        tokio::time::sleep(delay).await;
    }
}

#[cfg(test)]
mod tests;
