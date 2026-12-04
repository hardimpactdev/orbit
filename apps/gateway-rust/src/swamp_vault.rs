//! The native Swamp execution-copy protocol for the key-holding Gateway worker.

use std::{
    fs::File,
    io::{Read, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use rustls::{
    ClientConfig, RootCertStore,
    pki_types::{CertificateDer, ServerName, pem::PemObject},
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    time::timeout,
};
use tokio_rustls::TlsConnector;
use tokio_tungstenite::{
    WebSocketStream, client_async_with_config,
    tungstenite::{
        Message,
        client::IntoClientRequest,
        http::{HeaderValue, header::AUTHORIZATION},
        protocol::WebSocketConfig,
    },
};

const SERVER: &str = "swamp.orbit";
const TOKEN: &str = "ORBIT_SWAMP_RUN_TOKEN";
const MAX_ENV_BYTES: u64 = 1_048_576;
const MAX_MESSAGE_BYTES: usize = 1_048_576;

/// Errors deliberately exclude remote data, credentials, and execution values.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CopyUnavailable {
    Configuration,
    Connect,
    Upgrade,
    Reply,
}

impl std::fmt::Display for CopyUnavailable {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("The Swamp execution copy could not be stored.")
    }
}

impl std::error::Error for CopyUnavailable {}

pub struct VaultTransport {
    address: String,
    ca: PathBuf,
    environment: PathBuf,
}

impl VaultTransport {
    /// Use the Gateway's live shared environment file, which credential renewal publishes by rename.
    pub fn new(address: String, ca: PathBuf, environment: PathBuf) -> Self {
        Self {
            address,
            ca,
            environment,
        }
    }

    /// The caller supplies the same vault and key that its native workflow will read.
    ///
    /// # Errors
    ///
    /// Returns a redacted error if the copy could not be confirmed.
    pub async fn put(&self, vault: &str, key: &str, value: &str) -> Result<(), CopyUnavailable> {
        if !valid_vault(vault) || !valid_key(key) || value.len() > MAX_MESSAGE_BYTES {
            return Err(CopyUnavailable::Configuration);
        }
        let mut connection = timeout(Duration::from_secs(15), self.connect())
            .await
            .map_err(|_| CopyUnavailable::Connect)??;
        timeout(
            Duration::from_secs(30),
            put(&mut connection, vault, key, value),
        )
        .await
        .map_err(|_| CopyUnavailable::Reply)?
    }

    /// Project the current run credential for a single Swamp CLI invocation.
    ///
    /// # Errors
    ///
    /// Returns a redacted error if the credential cannot be read or projected.
    pub fn cli_token_file(&self) -> Result<tempfile::NamedTempFile, CopyUnavailable> {
        let token = read_credential(&self.environment)?;
        let mut file =
            tempfile::NamedTempFile::new().map_err(|_| CopyUnavailable::Configuration)?;
        file.write_all(token.as_bytes())
            .map_err(|_| CopyUnavailable::Configuration)?;
        Ok(file)
    }

    async fn connect(
        &self,
    ) -> Result<WebSocketStream<tokio_rustls::client::TlsStream<TcpStream>>, CopyUnavailable> {
        let token = read_token(&self.environment)?;
        let ca = tokio::fs::read(&self.ca)
            .await
            .map_err(|_| CopyUnavailable::Configuration)?;
        let mut roots = RootCertStore::empty();
        for certificate in CertificateDer::pem_slice_iter(&ca) {
            roots
                .add(certificate.map_err(|_| CopyUnavailable::Configuration)?)
                .map_err(|_| CopyUnavailable::Configuration)?;
        }
        if roots.is_empty() {
            return Err(CopyUnavailable::Configuration);
        }
        let config =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .map_err(|_| CopyUnavailable::Configuration)?
                .with_root_certificates(roots)
                .with_no_client_auth();
        let socket = TcpStream::connect((self.address.as_str(), 443))
            .await
            .map_err(|_| CopyUnavailable::Connect)?;
        let stream = TlsConnector::from(Arc::new(config))
            .connect(
                ServerName::try_from(SERVER).map_err(|_| CopyUnavailable::Configuration)?,
                socket,
            )
            .await
            .map_err(|_| CopyUnavailable::Connect)?;
        let mut request = "wss://swamp.orbit/"
            .into_client_request()
            .map_err(|_| CopyUnavailable::Configuration)?;
        request.headers_mut().insert(AUTHORIZATION, token);
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE_BYTES))
            .max_frame_size(Some(MAX_MESSAGE_BYTES));
        let (websocket, _) = client_async_with_config(request, stream, Some(config))
            .await
            .map_err(|_| CopyUnavailable::Upgrade)?;
        Ok(websocket)
    }
}

fn read_token(path: &Path) -> Result<HeaderValue, CopyUnavailable> {
    let credential = read_credential(path)?;
    let mut header = HeaderValue::from_str(&format!("Bearer {}", credential.as_str()))
        .map_err(|_| CopyUnavailable::Configuration)?;
    header.set_sensitive(true);
    Ok(header)
}

fn read_credential(path: &Path) -> Result<zeroize::Zeroizing<String>, CopyUnavailable> {
    let source = File::open(path).map_err(|_| CopyUnavailable::Configuration)?;
    let metadata = source
        .metadata()
        .map_err(|_| CopyUnavailable::Configuration)?;
    // SAFETY: geteuid has no preconditions or pointer arguments.
    let owner = unsafe { libc::geteuid() };
    if !metadata.is_file()
        || metadata.uid() != owner
        || metadata.mode() & 0o7777 != 0o600
        || metadata.len() > MAX_ENV_BYTES
    {
        return Err(CopyUnavailable::Configuration);
    }
    let mut credential = None;
    for setting in dotenvy::from_read_iter(source.take(MAX_ENV_BYTES + 1)) {
        let (key, value) = setting.map_err(|_| CopyUnavailable::Configuration)?;
        if key == TOKEN && (value.is_empty() || credential.replace(value).is_some()) {
            return Err(CopyUnavailable::Configuration);
        }
    }
    credential
        .map(zeroize::Zeroizing::new)
        .ok_or(CopyUnavailable::Configuration)
}

fn valid_vault(vault: &str) -> bool {
    (1..=128).contains(&vault.len())
        && vault.as_bytes()[0].is_ascii_lowercase()
        && vault
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_-".contains(&c))
}

fn valid_key(key: &str) -> bool {
    (1..=256).contains(&key.len())
        && key.as_bytes()[0].is_ascii_alphanumeric()
        && key
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.:-".contains(&c))
}

async fn put<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut WebSocketStream<S>,
    vault: &str,
    key: &str,
    value: &str,
) -> Result<(), CopyUnavailable> {
    let id = uuid::Uuid::new_v4().simple().to_string();
    stream
        .send(Message::text(
            json!({
                "type":"vault.put",
                "id":id,
                "payload":{"vaultName":vault,"key":key,"value":value,"force":true}
            })
            .to_string(),
        ))
        .await
        .map_err(|_| CopyUnavailable::Reply)?;
    while let Some(frame) = stream.next().await {
        match frame.map_err(|_| CopyUnavailable::Reply)? {
            Message::Text(frame) => {
                let frame: Value =
                    serde_json::from_str(&frame).map_err(|_| CopyUnavailable::Reply)?;
                if frame["id"] != id {
                    continue;
                }
                let data = &frame["payload"]["data"];
                return if frame["type"] == "vault.put"
                    && data["vaultName"] == vault
                    && data["secretKey"] == key
                    && data["vaultType"] == "local_encryption"
                {
                    Ok(())
                } else {
                    Err(CopyUnavailable::Reply)
                };
            }
            Message::Ping(_) => stream.flush().await.map_err(|_| CopyUnavailable::Reply)?,
            Message::Close(_) => break,
            _ => {}
        }
    }
    Err(CopyUnavailable::Reply)
}

#[cfg(test)]
mod tests {
    use std::{io::Write, os::unix::fs::PermissionsExt};

    use tokio_tungstenite::tungstenite::protocol::Role;

    use super::*;

    #[test]
    fn run_credential_is_read_again_after_atomic_rotation() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("gateway.env");
        let project = |contents: &str| {
            let mut next = tempfile::NamedTempFile::new_in(directory.path()).unwrap();
            next.write_all(contents.as_bytes()).unwrap();
            next.persist(&path).unwrap();
        };
        project("ORBIT_SWAMP_READ_TOKEN=reader\nORBIT_SWAMP_RUN_TOKEN=first\n");
        let first = read_token(&path).unwrap();
        assert_eq!(first, "Bearer first");
        assert!(first.is_sensitive());
        project("ORBIT_SWAMP_RUN_TOKEN='second'\n");
        assert_eq!(read_token(&path).unwrap(), "Bearer second");

        project("ORBIT_SWAMP_RUN_TOKEN=second\nORBIT_SWAMP_RUN_TOKEN=unexpected\n");
        assert_eq!(read_token(&path), Err(CopyUnavailable::Configuration));
        project("ORBIT_SWAMP_RUN_TOKEN=second\n");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(read_token(&path), Err(CopyUnavailable::Configuration));
    }

    #[tokio::test]
    async fn private_copy_requires_a_matching_swamp_acknowledgement() {
        for accept in [true, false] {
            let (client, server) = tokio::io::duplex(8192);
            let mut client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
            let mut server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
            let stub = async {
                let request = server.next().await.unwrap().unwrap().into_text().unwrap();
                let request: Value = serde_json::from_str(&request).unwrap();
                assert_eq!(request["type"], "vault.put");
                assert_eq!(
                    request["payload"],
                    json!({
                        "vaultName":"orbit-control-inputs","key":"analytics-fixture",
                        "value":"disposable-secret","force":true
                    })
                );
                server
                    .send(Message::text(
                        json!({
                            "id":"some-other-request","type":"error"
                        })
                        .to_string(),
                    ))
                    .await
                    .unwrap();
                let frame = if accept {
                    json!({"id":request["id"],"type":"vault.put","payload":{"data":{
                        "vaultName":"orbit-control-inputs","secretKey":"analytics-fixture",
                        "vaultType":"local_encryption"
                    }}})
                } else {
                    json!({"id":request["id"],"type":"error","error":{"message":"disposable-secret"}})
                };
                server.send(Message::text(frame.to_string())).await.unwrap();
            };
            let (result, ()) = tokio::join!(
                put(
                    &mut client,
                    "orbit-control-inputs",
                    "analytics-fixture",
                    "disposable-secret"
                ),
                stub
            );
            assert_eq!(
                result,
                if accept {
                    Ok(())
                } else {
                    Err(CopyUnavailable::Reply)
                }
            );
            assert!(!format!("{result:?}").contains("disposable-secret"));
        }
    }
}
