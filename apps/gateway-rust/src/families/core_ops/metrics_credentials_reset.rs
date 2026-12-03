//! Grafana rotation decision logic under the caller's durable role and credential fence.

#[derive(Clone, Copy)]
pub(super) enum Login {
    Admin,
    Unauthorized,
    Indeterminate,
}

pub(super) trait Grafana {
    // A redirect, a transport error, or a successful response for another user is indeterminate.
    async fn pending_login(&mut self) -> Login;

    // Use the active password as both authentication and Grafana's old-password guard.
    // The following login observation settles even a lost PUT response.
    async fn change_password(&mut self);
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Rotation {
    Verified,
    Unconfirmed,
}

/// Only a definite unauthorized response permits a write. The caller must persist the pending
/// generation before invoking this and retain it on an unconfirmed outcome for recovery.
pub(super) async fn rotate(grafana: &mut impl Grafana) -> Rotation {
    match grafana.pending_login().await {
        Login::Unauthorized => grafana.change_password().await,
        Login::Admin => (),
        Login::Indeterminate => return Rotation::Unconfirmed,
    }

    match grafana.pending_login().await {
        Login::Admin => Rotation::Verified,
        Login::Unauthorized | Login::Indeterminate => Rotation::Unconfirmed,
    }
}

/// Transport for a verified Gateway-to-Metrics placement. The caller supplies the protected
/// generations from its claim and keeps that claim through the HTTP exchange and projection.
pub(super) struct GatewayGrafana<'a> {
    pub source: std::net::IpAddr,
    pub target: std::net::SocketAddr,
    pub active: &'a str,
    pub pending: &'a str,
}

impl GatewayGrafana<'_> {
    fn request(
        &self,
        method: laravel::http::client::reqwest::Method,
        path: &str,
        password: &str,
    ) -> laravel::http::client::PendingRequest {
        use laravel::{http::client, time::ToSpan};
        let source = self.source;
        client::request(method, format!("http://{}{path}", self.target))
            .basic_auth("admin", password)
            .timeout(2.seconds())
            .configure_transport(move |transport| {
                transport
                    .local_address(source)
                    .no_proxy()
                    .redirect(client::reqwest::redirect::Policy::none())
                    .retry(client::reqwest::retry::never())
            })
    }
}

impl Grafana for GatewayGrafana<'_> {
    async fn pending_login(&mut self) -> Login {
        use futures_util::StreamExt as _;
        let Ok(response) = self
            .request(
                laravel::http::client::reqwest::Method::GET,
                "/api/user",
                self.pending,
            )
            .stream()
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
        let mut chunks = response.chunks();
        while let Some(chunk) = chunks.next().await {
            let Ok(chunk) = chunk else {
                return Login::Indeterminate;
            };
            if body.len() + chunk.len() > 16_384 {
                return Login::Indeterminate;
            }
            body.extend_from_slice(&chunk);
        }
        let Ok(user) = serde_json::from_slice::<serde_json::Value>(&body) else {
            return Login::Indeterminate;
        };
        if user["login"] == "admin" && user["isGrafanaAdmin"] == true {
            Login::Admin
        } else {
            Login::Indeterminate
        }
    }

    async fn change_password(&mut self) {
        use laravel::http::client::reqwest::Method;
        // The confirmation GET settles an ambiguous response. Never replay the PUT inside HTTP.
        let _ = self
            .request(Method::PUT, "/api/user/password", self.active)
            .json(serde_json::json!({
                "oldPassword": self.active,
                "newPassword": self.pending,
                "confirmNewPassword": self.pending,
            }))
            .stream()
            .await;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    struct GrafanaFixture {
        observations: VecDeque<Login>,
        changes: usize,
    }

    impl Grafana for GrafanaFixture {
        async fn pending_login(&mut self) -> Login {
            self.observations.pop_front().unwrap()
        }

        async fn change_password(&mut self) {
            self.changes += 1;
        }
    }

    #[tokio::test]
    async fn rotation_requires_observed_admin_and_never_blindly_retries_a_write() {
        use Login::{Admin, Indeterminate, Unauthorized};
        for (observations, outcome, changes) in [
            (vec![Unauthorized, Admin], Rotation::Verified, 1),
            (vec![Admin, Admin], Rotation::Verified, 0),
            (vec![Unauthorized, Unauthorized], Rotation::Unconfirmed, 1),
            (vec![Unauthorized, Indeterminate], Rotation::Unconfirmed, 1),
            (vec![Admin, Unauthorized], Rotation::Unconfirmed, 0),
            (vec![Indeterminate], Rotation::Unconfirmed, 0),
        ] {
            let mut grafana = GrafanaFixture {
                observations: observations.into(),
                changes: 0,
            };
            assert_eq!(rotate(&mut grafana).await, outcome);
            assert_eq!(grafana.changes, changes);
            assert!(grafana.observations.is_empty());
        }
    }

    #[tokio::test]
    async fn gateway_rotation_confirms_a_lost_put_and_leaves_redirects_indeterminate() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        for redirected in [false, true] {
            let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let target = server.local_addr().unwrap();
            let fixture = tokio::spawn(async move {
                let script = if redirected {
                    vec![(
                        "GET /api/user ",
                        "Basic YWRtaW46bmV3",
                        "302 Found",
                        "Location: /wrong\r\n",
                        "",
                    )]
                } else {
                    vec![
                        (
                            "GET /api/user ",
                            "Basic YWRtaW46bmV3",
                            "401 Unauthorized",
                            "",
                            "",
                        ),
                        ("PUT /api/user/password ", "Basic YWRtaW46b2xk", "", "", ""),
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
                    let (mut socket, peer) = server.accept().await.unwrap();
                    assert_eq!(peer.ip().to_string(), "127.0.0.2");
                    let mut raw = Vec::new();
                    loop {
                        assert_ne!(socket.read_buf(&mut raw).await.unwrap(), 0);
                        let text = std::str::from_utf8(&raw).unwrap();
                        let Some((head, payload)) = text.split_once("\r\n\r\n") else {
                            continue;
                        };
                        assert!(head.starts_with(request));
                        assert!(
                            head.lines().any(|line| line
                                .split_once(": ")
                                .is_some_and(|(key, value)| key
                                    .eq_ignore_ascii_case("authorization")
                                    && value == auth))
                        );
                        if status.is_empty() {
                            let len = head
                                .lines()
                                .find_map(|line| {
                                    line.split_once(": ").filter(|(key, _)| {
                                        key.eq_ignore_ascii_case("content-length")
                                    })
                                })
                                .unwrap()
                                .1
                                .parse::<usize>()
                                .unwrap();
                            if payload.len() < len {
                                continue;
                            }
                            let payload: serde_json::Value = serde_json::from_str(payload).unwrap();
                            assert_eq!(
                                payload,
                                serde_json::json!({"oldPassword":"old","newPassword":"new","confirmNewPassword":"new"})
                            );
                            break;
                        }
                        let wire = format!(
                            "HTTP/1.1 {status}\r\nConnection: close\r\n{headers}Content-Length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        socket.write_all(wire.as_bytes()).await.unwrap();
                        break;
                    }
                }
            });
            let mut grafana = GatewayGrafana {
                source: "127.0.0.2".parse().unwrap(),
                target,
                active: "old",
                pending: "new",
            };
            let app = laravel::Application::configure()
                .replace_env(laravel::config::Env::default())
                .create();
            assert_eq!(
                app.scope(async || rotate(&mut grafana).await).await,
                if redirected {
                    Rotation::Unconfirmed
                } else {
                    Rotation::Verified
                }
            );
            tokio::time::timeout(std::time::Duration::from_secs(2), fixture)
                .await
                .unwrap()
                .unwrap();
        }
    }
}
