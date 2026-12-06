//! The Gateway's administrator login check against Grafana, used by metrics.enable before it publishes the site. The
//! credential reset itself runs on the Metrics Node's executor (`grafana.admin_password.rotate`).

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Login {
    Admin,
    Unauthorized,
    Indeterminate,
}

pub(super) trait Grafana {
    // A redirect, a transport error, or a successful response for another user is indeterminate.
    async fn pending_login(&mut self) -> Login;
}

/// Transport for a verified Gateway-to-Metrics placement.
pub(super) struct GatewayGrafana<'a> {
    pub target: std::net::SocketAddr,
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
        client::request(method, format!("http://{}{path}", self.target))
            .basic_auth("admin", password)
            .timeout(2.seconds())
            .configure_transport(move |transport| {
                transport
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_login_check_needs_the_admin_and_leaves_redirects_indeterminate() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        for (status, headers, body, expected) in [
            (
                "302 Found",
                "Location: /wrong\r\n",
                "",
                Login::Indeterminate,
            ),
            ("401 Unauthorized", "", "", Login::Unauthorized),
            (
                "200 OK",
                "",
                r#"{"login":"viewer","isGrafanaAdmin":true}"#,
                Login::Indeterminate,
            ),
            (
                "200 OK",
                "",
                r#"{"login":"admin","isGrafanaAdmin":true}"#,
                Login::Admin,
            ),
        ] {
            let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let target = server.local_addr().unwrap();
            let fixture = tokio::spawn(async move {
                let (mut socket, _) = server.accept().await.unwrap();
                let mut raw = Vec::new();
                loop {
                    assert_ne!(socket.read_buf(&mut raw).await.unwrap(), 0);
                    let text = std::str::from_utf8(&raw).unwrap();
                    let Some((head, _)) = text.split_once("\r\n\r\n") else {
                        continue;
                    };
                    assert!(head.starts_with("GET /api/user "));
                    // admin:new in basic auth.
                    assert!(head.lines().any(|line| {
                        line.split_once(": ").is_some_and(|(key, value)| {
                            key.eq_ignore_ascii_case("authorization")
                                && value == "Basic YWRtaW46bmV3"
                        })
                    }));
                    break;
                }
                let wire = format!(
                    "HTTP/1.1 {status}\r\nConnection: close\r\n{headers}Content-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(wire.as_bytes()).await.unwrap();
            });
            let mut grafana = GatewayGrafana {
                target,
                pending: "new",
            };
            let app = laravel::Application::configure()
                .replace_env(laravel::config::Env::default())
                .create();
            assert_eq!(
                app.scope(async || grafana.pending_login().await).await,
                expected
            );
            tokio::time::timeout(std::time::Duration::from_secs(2), fixture)
                .await
                .unwrap()
                .unwrap();
        }
    }
}
