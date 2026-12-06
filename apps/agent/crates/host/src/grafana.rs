//! Rotate one Grafana admin password on this machine. Both generations arrive sealed to the machine's recipient key, and
//! every request stays on the loopback interface, so neither password leaves the machine or reaches argv, a log or a reply.

use std::{
    net::{IpAddr, SocketAddr},
    path::Path,
    time::Duration,
};

use orbit_executor_core::order::VerifiedOrder;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::{database_run, invalid, Failure};

/// The whole exchange: at most one check, one change and one confirmation, each bounded by [`REQUEST`].
const BUDGET: Duration = Duration::from_secs(30);
const REQUEST: Duration = Duration::from_secs(8);
/// The largest `/api/user` answer read before it counts as indeterminate.
const MAX_BODY: usize = 16_384;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    /// The address Grafana serves on. It must be one of this machine's own addresses: the requests never leave loopback.
    address: IpAddr,
    port: u16,
    /// The administrator's login name.
    user: String,
    /// The SHA-256 of the pending password, so the sealed pair is the one the Gateway admitted.
    pending_sha256: String,
    #[serde(rename = "sealed")]
    _sealed: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Secret {
    active: String,
    pending: String,
}

/// Which password generation a login uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Generation {
    Active,
    Pending,
}

/// What one login showed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Login {
    /// The password logs in as the named administrator.
    Admin,
    /// Grafana refused the password outright (HTTP 401).
    Unauthorized,
    /// Anything else: a redirect, a transport error, another status, or a success for another user.
    Indeterminate,
}

pub(crate) trait Grafana {
    async fn login(&mut self, generation: Generation) -> Login;
    /// Change the password with the active one as both the credential and Grafana's old-password guard. Its answer is never
    /// trusted: the following login settles even a lost response, and the change is never sent twice.
    async fn change_password(&mut self);
}

/// The change runs only after the active password is seen to log in as the administrator, and only an observed
/// administrator login with the pending one verifies the rotation. The normal path makes no failed login: Grafana locks a
/// user after a few failed logins in a short time, which would lock the administrator out. Only when the active password is
/// refused does it try the pending one, which settles a change an earlier reset made without confirming it.
pub(crate) async fn rotate(grafana: &mut impl Grafana) -> bool {
    match grafana.login(Generation::Active).await {
        Login::Admin => grafana.change_password().await,
        Login::Unauthorized => (),
        Login::Indeterminate => return false,
    }
    grafana.login(Generation::Pending).await == Login::Admin
}

/// Rotate the Grafana administrator's password from the sealed active generation to the sealed pending one.
///
/// Answers `{"verified": true}` once the pending password logs in as the administrator, and `{"verified": false}` when that
/// could not be observed. Neither password is in the answer.
///
/// # Errors
///
/// Invalid input, an address that is not this machine's, an unreadable recipient key, or a sealed pair that does not
/// open for this order or does not match `pending_sha256`.
pub fn grafana_admin_password_rotate(order: &VerifiedOrder, key: &Path) -> Result<Value, Failure> {
    let input: Input = database_run::input(order).map_err(|_| invalid("invalid Grafana rotation input"))?;
    validate(&input)?;
    if !local_address(input.address) {
        return Err(invalid("the Grafana address is not one of this machine's"));
    }
    let secret: Secret = database_run::secret(order, key).map_err(|failure| match failure.code {
        "database.recipient_unavailable" => {
            Failure::new("grafana.recipient_unavailable", "the local recipient key is unavailable")
        }
        "database.credential_invalid" => {
            Failure::new("grafana.credential_invalid", "the sealed Grafana credentials could not be authenticated")
        }
        _ => failure,
    })?;
    let active = Zeroizing::new(secret.active);
    let pending = Zeroizing::new(secret.pending);
    if !usable(&active) || !usable(&pending) || *active == *pending || hex(&pending) != input.pending_sha256 {
        return Err(Failure::new("grafana.credential_invalid", "the sealed Grafana credentials do not match the order"));
    }
    let verified = exchange(SocketAddr::new(input.address, input.port), &input.user, &active, &pending)?;
    Ok(json!({ "verified": verified }))
}

fn validate(input: &Input) -> Result<(), Failure> {
    let address_ok = !input.address.is_unspecified() && !input.address.is_multicast();
    let user_ok = !input.user.is_empty()
        && input.user.len() <= 64
        && input.user.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"._@-".contains(&byte));
    let digest_ok =
        input.pending_sha256.len() == 64 && input.pending_sha256.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    if input.port == 0 || !address_ok || !user_ok || !digest_ok {
        return Err(invalid("Grafana address, port, user or digest"));
    }
    Ok(())
}

fn usable(password: &str) -> bool {
    !password.is_empty() && password.len() <= 1024 && !password.contains('\0')
}

fn hex(value: &str) -> String {
    use std::fmt::Write as _;
    Sha256::digest(value.as_bytes()).iter().fold(String::with_capacity(64), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

/// Whether `address` is assigned to one of this machine's interfaces (a loopback address always is).
fn local_address(address: IpAddr) -> bool {
    if address.is_loopback() {
        return true;
    }
    // A bind is no proof: `ip_nonlocal_bind` lets it succeed for any address. Read the interfaces' addresses instead.
    interface_addresses().contains(&address)
}

fn interface_addresses() -> Vec<IpAddr> {
    let mut addresses = Vec::new();
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `head` with a list that freeifaddrs releases below; nothing outlives it.
    if unsafe { libc::getifaddrs(&raw mut head) } != 0 {
        return addresses;
    }
    let mut entry = head;
    while !entry.is_null() {
        // SAFETY: `entry` is a node of the list getifaddrs returned, still alive until freeifaddrs.
        let ifaddr = unsafe { &*entry };
        if !ifaddr.ifa_addr.is_null() {
            // SAFETY: a non-null ifa_addr points at a sockaddr whose family says which layout it has.
            let family = i32::from(unsafe { (*ifaddr.ifa_addr).sa_family });
            if family == libc::AF_INET {
                // SAFETY: AF_INET means the sockaddr is a sockaddr_in.
                let raw = unsafe { &*ifaddr.ifa_addr.cast::<libc::sockaddr_in>() };
                addresses.push(IpAddr::from(u32::from_be(raw.sin_addr.s_addr).to_be_bytes()));
            } else if family == libc::AF_INET6 {
                // SAFETY: AF_INET6 means the sockaddr is a sockaddr_in6.
                let raw = unsafe { &*ifaddr.ifa_addr.cast::<libc::sockaddr_in6>() };
                addresses.push(IpAddr::from(raw.sin6_addr.s6_addr));
            }
        }
        entry = ifaddr.ifa_next;
    }
    // SAFETY: `head` came from a successful getifaddrs and is freed once.
    unsafe { libc::freeifaddrs(head) };
    addresses
}

fn exchange(target: SocketAddr, user: &str, active: &str, pending: &str) -> Result<bool, Failure> {
    let failed = || Failure::new("grafana.client_unavailable", "could not prepare the local Grafana client");
    let runtime =
        tokio::runtime::Builder::new_current_thread().enable_io().enable_time().build().map_err(|_| failed())?;
    runtime.block_on(async {
        let mut grafana = LocalGrafana::new(target, user, active, pending).map_err(|()| failed())?;
        Ok(tokio::time::timeout(BUDGET, rotate(&mut grafana)).await.unwrap_or(false))
    })
}

/// Grafana's HTTP API on this machine, over loopback only.
pub(crate) struct LocalGrafana<'a> {
    client: reqwest::Client,
    base: String,
    user: &'a str,
    active: &'a str,
    pending: &'a str,
}

impl<'a> LocalGrafana<'a> {
    pub(crate) fn new(target: SocketAddr, user: &'a str, active: &'a str, pending: &'a str) -> Result<Self, ()> {
        let builder = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(REQUEST);
        // A local destination routes over loopback. Pinning the socket to `lo` with a loopback source keeps the passwords on
        // the machine even if the address goes away between the check and the request: a loopback source cannot leave it.
        // The source must be the loopback address: bound to `lo`, a connection from the Grafana address itself never completes.
        let source = if target.is_ipv4() { IpAddr::from([127, 0, 0, 1]) } else { IpAddr::from([0, 0, 0, 0, 0, 0, 0, 1]) };
        let builder = builder.local_address(source);
        #[cfg(target_os = "linux")]
        let builder = builder.interface("lo");
        let client = builder.build().map_err(|_| ())?;
        Ok(Self { client, base: format!("http://{target}"), user, active, pending })
    }
}

impl Grafana for LocalGrafana<'_> {
    async fn login(&mut self, generation: Generation) -> Login {
        let password = match generation {
            Generation::Active => self.active,
            Generation::Pending => self.pending,
        };
        let Ok(mut response) = self
            .client
            .get(format!("{}/api/user", self.base))
            .basic_auth(self.user, Some(password))
            .send()
            .await
        else {
            return Login::Indeterminate;
        };
        match response.status().as_u16() {
            401 => return Login::Unauthorized,
            200 => {}
            _ => return Login::Indeterminate,
        }
        let mut body = Vec::new();
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) if body.len() + chunk.len() <= MAX_BODY => body.extend_from_slice(&chunk),
                Ok(None) => break,
                _ => return Login::Indeterminate,
            }
        }
        let Ok(user) = serde_json::from_slice::<Value>(&body) else {
            return Login::Indeterminate;
        };
        if user["login"] == self.user && user["isGrafanaAdmin"] == true {
            Login::Admin
        } else {
            Login::Indeterminate
        }
    }

    async fn change_password(&mut self) {
        let body = Zeroizing::new(
            json!({"oldPassword": self.active, "newPassword": self.pending, "confirmNewPassword": self.pending})
                .to_string(),
        );
        let _ = self
            .client
            .put(format!("{}/api/user/password", self.base))
            .basic_auth(self.user, Some(self.active))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.as_bytes().to_vec())
            .send()
            .await;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    struct Fixture {
        observations: VecDeque<(Generation, Login)>,
        changes: usize,
    }

    impl Grafana for Fixture {
        fn login(&mut self, generation: Generation) -> impl std::future::Future<Output = Login> {
            let (expected, login) = self.observations.pop_front().unwrap();
            assert_eq!(generation, expected);
            std::future::ready(login)
        }

        fn change_password(&mut self) -> impl std::future::Future<Output = ()> {
            self.changes += 1;
            std::future::ready(())
        }
    }

    fn block<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(future)
    }

    #[test]
    fn rotation_changes_only_after_the_active_login_and_never_changes_twice() {
        use Generation::{Active, Pending};
        use Login::{Admin, Indeterminate, Unauthorized};
        for (observations, verified, changes) in [
            // The normal path: no failed login.
            (vec![(Active, Admin), (Pending, Admin)], true, 1),
            (vec![(Active, Admin), (Pending, Unauthorized)], false, 1),
            (vec![(Active, Admin), (Pending, Indeterminate)], false, 1),
            // An earlier reset changed it without confirming: settle it, change nothing.
            (vec![(Active, Unauthorized), (Pending, Admin)], true, 0),
            (vec![(Active, Unauthorized), (Pending, Unauthorized)], false, 0),
            // Unclear state: no change, no further login.
            (vec![(Active, Indeterminate)], false, 0),
        ] {
            let mut grafana = Fixture { observations: observations.into(), changes: 0 };
            assert_eq!(block(rotate(&mut grafana)), verified);
            assert_eq!(grafana.changes, changes);
            assert!(grafana.observations.is_empty());
        }
    }

    #[test]
    fn input_rejects_unbounded_or_foreign_values() {
        let good = json!({"address":"127.0.0.1","port":3000,"user":"admin","pending_sha256":"a".repeat(64),"sealed":"x"});
        let parse = |value: &Value| serde_json::from_value::<Input>(value.clone()).ok().map(|input| validate(&input).is_ok());
        assert_eq!(parse(&good), Some(true));
        for (field, value) in [
            ("address", json!("0.0.0.0")),
            ("address", json!("224.0.0.1")),
            ("port", json!(0)),
            ("user", json!("")),
            ("user", json!("ad min")),
            ("pending_sha256", json!("A".repeat(64))),
            ("pending_sha256", json!("a".repeat(63))),
        ] {
            let mut bad = good.clone();
            bad[field] = value;
            assert_eq!(parse(&bad), Some(false), "{field}");
        }
        let mut extra = good.clone();
        extra["password"] = json!("x");
        assert_eq!(parse(&extra), None);
        let mut unsealed = good;
        unsealed.as_object_mut().unwrap().remove("sealed");
        assert_eq!(parse(&unsealed), None);
    }

    #[test]
    fn only_local_addresses_qualify() {
        assert!(local_address("127.0.0.1".parse().unwrap()));
        assert!(!local_address("192.0.2.10".parse().unwrap()));
    }

    #[test]
    fn the_http_exchange_confirms_a_change_and_leaves_redirects_indeterminate() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // admin:new and admin:old in basic auth.
        for redirected in [false, true] {
            block(async {
                let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let target = server.local_addr().unwrap();
                let fixture = tokio::spawn(async move {
                    let script: Vec<(&str, &str, &str, &str, &str)> = if redirected {
                        vec![("GET /api/user ", "Basic YWRtaW46b2xk", "302 Found", "Location: /wrong\r\n", "")]
                    } else {
                        vec![
                            (
                                "GET /api/user ",
                                "Basic YWRtaW46b2xk",
                                "200 OK",
                                "Content-Type: application/json\r\n",
                                r#"{"login":"admin","isGrafanaAdmin":true}"#,
                            ),
                            ("PUT /api/user/password ", "Basic YWRtaW46b2xk", "200 OK", "", ""),
                            (
                                "GET /api/user ",
                                "Basic YWRtaW46bmV3",
                                "200 OK",
                                "Content-Type: application/json\r\n",
                                r#"{"login":"admin","isGrafanaAdmin":true}"#,
                            ),
                        ]
                    };
                    for (request, auth, status, headers, body) in script {
                        let (mut socket, _) = server.accept().await.unwrap();
                        let mut raw = Vec::new();
                        let payload = loop {
                            assert_ne!(socket.read_buf(&mut raw).await.unwrap(), 0);
                            let text = String::from_utf8(raw.clone()).unwrap();
                            let Some((head, payload)) = text.split_once("\r\n\r\n") else { continue };
                            assert!(head.starts_with(request), "{head}");
                            assert!(head.lines().any(|line| line
                                .split_once(": ")
                                .is_some_and(|(key, value)| key.eq_ignore_ascii_case("authorization") && value == auth)));
                            let length = head
                                .lines()
                                .find_map(|line| {
                                    line.split_once(": ").filter(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                                })
                                .map_or(0, |(_, value)| value.parse::<usize>().unwrap());
                            if payload.len() < length {
                                continue;
                            }
                            break payload.to_owned();
                        };
                        if request.starts_with("PUT") {
                            assert_eq!(
                                serde_json::from_str::<Value>(&payload).unwrap(),
                                json!({"oldPassword":"old","newPassword":"new","confirmNewPassword":"new"})
                            );
                        }
                        let wire = format!(
                            "HTTP/1.1 {status}\r\nConnection: close\r\n{headers}Content-Length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        socket.write_all(wire.as_bytes()).await.unwrap();
                    }
                });
                let mut grafana = LocalGrafana::new(target, "admin", "old", "new").unwrap();
                assert_eq!(rotate(&mut grafana).await, !redirected);
                tokio::time::timeout(Duration::from_secs(5), fixture).await.unwrap().unwrap();
            });
        }
    }

    #[test]
    fn another_user_is_not_the_admin() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        block(async {
            let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let target = server.local_addr().unwrap();
            let fixture = tokio::spawn(async move {
                let (mut socket, _) = server.accept().await.unwrap();
                let mut raw = [0; 4096];
                let _ = socket.read(&mut raw).await.unwrap();
                let body = r#"{"login":"viewer","isGrafanaAdmin":true}"#;
                let wire = format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len());
                socket.write_all(wire.as_bytes()).await.unwrap();
            });
            let mut grafana = LocalGrafana::new(target, "admin", "old", "new").unwrap();
            assert_eq!(grafana.login(Generation::Pending).await, Login::Indeterminate);
            fixture.await.unwrap();
        });
    }
}
