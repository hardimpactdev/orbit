//! Bounded file downloads through the Node's configured HTTP egress relay.

use std::fs::{self, OpenOptions};
use std::io::{self, Read as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::time::Duration;

use reqwest::blocking::Client;
use reqwest::redirect::Policy;
use reqwest::{NoProxy, Proxy, Url};

/// Which URL schemes a download may use.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum Transport {
    /// Require TLS for the initial request and every redirect.
    Https,
    /// Allow HTTP for signed apt keys. A request on HTTPS cannot redirect back to HTTP.
    HttpOrHttps,
}

/// A download's URL, time budget and maximum response size.
#[derive(Clone, Copy)]
pub struct Download<'a> {
    /// The source URL. It can contain a signed query string.
    pub url: &'a str,
    /// The maximum time the request and body may take.
    pub timeout: Duration,
    /// The maximum number of bytes accepted.
    pub max_bytes: u64,
    /// The allowed URL schemes.
    pub transport: Transport,
}

impl std::fmt::Debug for Download<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Download")
            .field("timeout", &self.timeout)
            .field("max_bytes", &self.max_bytes)
            .field("transport", &self.transport)
            .finish_non_exhaustive()
    }
}

fn allowed(url: &Url, transport: Transport) -> bool {
    url.has_host()
        && (url.scheme() == "https"
            || (matches!(transport, Transport::HttpOrHttps)
                && url.scheme() == "http"
                && url.username().is_empty()
                && url.password().is_none()))
}

fn client(
    request: &Download<'_>,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Client, String> {
    #[expect(deprecated, reason = "Orbit uses the workspace's ring TLS provider")]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let setting = |upper, lower| {
        lookup(lower)
            .filter(|value| !value.is_empty())
            .or_else(|| lookup(upper).filter(|value| !value.is_empty()))
    };
    let no_proxy = setting("NO_PROXY", "no_proxy");
    // Match only the plain Orbit relay, without inheriting ALL_PROXY or other system settings.
    #[expect(
        clippy::disallowed_methods,
        reason = "blocking download helper applies explicit no_proxy, timeout, and redirect policy"
    )]
    let mut builder = Client::builder()
        .no_proxy()
        .referer(false)
        .timeout(request.timeout)
        .redirect(Policy::custom(|attempt| {
            let from_http = attempt
                .previous()
                .last()
                .is_some_and(|url| url.scheme() == "http");
            let transport = if from_http {
                Transport::HttpOrHttps
            } else {
                Transport::Https
            };
            if attempt.previous().len() > 5
                || !allowed(attempt.url(), transport)
                || !attempt.url().username().is_empty()
                || attempt.url().password().is_some()
            {
                return attempt.error("download redirect refused");
            }
            attempt.follow()
        }));
    for (setting, https) in [
        (setting("HTTPS_PROXY", "https_proxy"), true),
        (setting("HTTP_PROXY", "http_proxy"), false),
    ] {
        if let Some(value) = setting {
            if !crate::plain_proxy(&value) {
                return Err("invalid HTTP egress relay".into());
            }
            let proxy = if https {
                Proxy::https(&value)
            } else {
                Proxy::http(&value)
            };
            let relay = proxy
                .map_err(|_| "invalid HTTP egress relay")?
                .no_proxy(no_proxy.as_deref().and_then(NoProxy::from_string));
            builder = builder.proxy(relay);
        }
    }
    builder
        .build()
        .map_err(|_| "cannot initialize download client".into())
}

/// Creates a new file at `destination`, removing it if the download fails.
///
/// Call from a blocking executor. Errors omit the URL and proxy settings.
///
/// # Errors
/// Invalid URL or egress settings, request failure, an oversized response, or file I/O failure.
pub fn fetch(request: &Download<'_>, destination: &Path) -> Result<(), String> {
    let client = client(request, |name| std::env::var(name).ok())?;
    fetch_with_client(&client, request, destination)
}

fn fetch_with_client(
    client: &Client,
    request: &Download<'_>,
    destination: &Path,
) -> Result<(), String> {
    let url = Url::parse(request.url).map_err(|_| "invalid download URL")?;
    if !allowed(&url, request.transport) {
        return Err("invalid download URL".into());
    }
    let response = client.get(url).send().map_err(|error| {
        if error.is_timeout() {
            "download timed out"
        } else if error.is_redirect() {
            "download redirect refused"
        } else {
            "download request failed"
        }
    })?;
    if response.status().as_u16() != 200 {
        return Err(format!(
            "unexpected HTTP status {}",
            response.status().as_u16()
        ));
    }
    let limit = request.max_bytes;
    if response
        .content_length()
        .is_some_and(|length| length > limit)
    {
        return Err(format!("response exceeds {limit} byte limit"));
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(destination)
        .map_err(|error| format!("create download file: {error}"))?;
    let result = io::copy(&mut response.take(limit.saturating_add(1)), &mut file)
        .map_err(|_| "could not read or write download body".to_owned())
        .and_then(|written| {
            if written > limit {
                return Err(format!("response exceeds {limit} byte limit"));
            }
            Ok(())
        });
    if result.is_err() {
        let _ = fs::remove_file(destination);
    }
    result
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::mpsc::{self, Receiver};
    use std::thread;

    use super::{client, fetch_with_client, Download, Transport};
    use std::time::Duration;

    fn http_peer(reply: &'static [u8]) -> (String, Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let (sent, received) = mpsc::channel();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&stream);
            let mut request = String::new();
            while !request.ends_with("\r\n\r\n") {
                if reader.read_line(&mut request).unwrap() == 0 {
                    break;
                }
            }
            sent.send(request).unwrap();
            stream.write_all(reply).unwrap();
        });
        (address, received)
    }

    #[test]
    fn https_download_opens_a_connect_tunnel_through_the_configured_proxy() {
        let (proxy, received) = http_peer(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n");
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("release.tar.gz");
        let request = Download {
            url: "https://download.example.invalid/latest?token=private",
            timeout: Duration::from_secs(5),
            max_bytes: 10,
            transport: Transport::Https,
        };
        let client = client(&request, |name| {
            (name == "https_proxy").then(|| proxy.clone())
        })
        .unwrap();
        let failure = fetch_with_client(&client, &request, &dest).unwrap_err();
        assert_eq!(failure, "download request failed");
        let sent = received.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(sent.starts_with("CONNECT download.example.invalid:443 HTTP/1.1\r\n"));
        assert!(!sent.contains("private"), "the URL query stays inside TLS");
        assert!(!dest.exists());
    }

    #[test]
    fn downloads_honor_static_no_proxy_and_discard_an_oversize_stream() {
        let (origin, received) = http_peer(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nbody\r\n0\r\n\r\n",
        );
        let unused_proxy = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy = format!("http://{}", unused_proxy.local_addr().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("key");
        let url = format!("{origin}/key");
        let request = Download {
            url: &url,
            timeout: Duration::from_secs(5),
            max_bytes: 3,
            transport: Transport::HttpOrHttps,
        };
        let client = client(&request, |name| match name {
            "HTTP_PROXY" => Some(proxy.clone()),
            "NO_PROXY" => {
                Some("localhost,127.0.0.1,::1,10.253.2.1,.orbit,.omega,.test,.prod".into())
            }
            _ => None,
        })
        .unwrap();
        assert_eq!(
            fetch_with_client(&client, &request, &dest).unwrap_err(),
            "response exceeds 3 byte limit"
        );
        assert!(received
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .starts_with("GET /key HTTP/1.1"));
        assert!(!dest.exists());
    }
}
