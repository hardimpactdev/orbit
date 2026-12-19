//! Interim default transport: Vault's `--conn-bridge` stdio relay.
//!
//! Each exchange starts `/Applications/Vault.app/Contents/MacOS/Vault --conn-bridge` over stdio
//! pipes and exchanges one 4-byte little-endian length-prefixed JSON frame. Stdin stays open until
//! Vault sends its reply (the relay treats EOF as caller disconnect). Vault's Connected Apps XPC
//! transport replaces this relay; nothing outside [`super::VaultClient::new`] uses it.

use std::path::PathBuf;
use std::process::Stdio;

use serde::Deserialize;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::Command;

use conn_process::OwnedChild;

use super::transport::{
    ExchangeFuture, MAX_FRAME, TransportError, VaultRequestFrame, VaultTransport,
};

/// Default Vault Mac app binary path.
const VAULT_BINARY: &str = "/Applications/Vault.app/Contents/MacOS/Vault";

/// Only the `id` of a reply frame, to find ours before reading the rest.
#[derive(Deserialize)]
struct ReplyId {
    id: Option<String>,
}

#[derive(Debug, Clone)]
pub(super) struct BridgeProcessTransport {
    binary: PathBuf,
}

impl BridgeProcessTransport {
    pub(super) fn new() -> Self {
        Self {
            binary: PathBuf::from(VAULT_BINARY),
        }
    }
}

impl VaultTransport for BridgeProcessTransport {
    /// Sends one framed request to a fresh `--conn-bridge` process and returns the raw payload of
    /// the reply whose `id` is the request's.
    ///
    /// It never waits for the relay to exit: that wait needs SIGCHLD, which the embedded
    /// Chromium can disable. However the call ends (reply, error, or the future dropped),
    /// [`OwnedChild`] closes the pipes, kills the relay and leaves its exit to the background
    /// reaper. Vault reads the closed pipe as the caller going away, so dropping the future
    /// cancels a ceremony.
    fn exchange(&self, request: VaultRequestFrame) -> ExchangeFuture {
        let binary = self.binary.clone();
        Box::pin(async move {
            if !binary.exists() {
                return Err(TransportError::Unavailable);
            }
            let body = request.payload();
            let body_len = u32::try_from(body.len()).map_err(|_| TransportError::Interrupted)?;
            let mut relay = OwnedChild::new(
                Command::new(&binary)
                    .arg("--conn-bridge")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .kill_on_drop(true)
                    .spawn()
                    .map_err(|_| TransportError::Unavailable)?,
            );
            // Declared after `relay`, so they drop (and close) before it kills the relay.
            let mut stdin = relay
                .child()
                .stdin
                .take()
                .ok_or(TransportError::Unavailable)?;
            let mut stdout = relay
                .child()
                .stdout
                .take()
                .ok_or(TransportError::Unavailable)?;

            let mut frame = Vec::with_capacity(4 + body.len());
            frame.extend_from_slice(&body_len.to_le_bytes());
            frame.extend_from_slice(body);
            if stdin.write_all(&frame).await.is_err() || stdin.flush().await.is_err() {
                return Err(TransportError::Refused);
            }
            loop {
                let mut len_buf = [0u8; 4];
                if let Err(err) = stdout.read_exact(&mut len_buf).await {
                    return Err(if err.kind() == std::io::ErrorKind::UnexpectedEof {
                        TransportError::Refused
                    } else {
                        TransportError::Interrupted
                    });
                }
                let size = u32::from_le_bytes(len_buf) as usize;
                if size == 0 || size > MAX_FRAME {
                    return Err(TransportError::Interrupted);
                }
                let mut payload = vec![0u8; size];
                if stdout.read_exact(&mut payload).await.is_err() {
                    return Err(TransportError::Interrupted);
                }
                let reply: ReplyId =
                    serde_json::from_slice(&payload).map_err(|_| TransportError::Interrupted)?;
                if reply.id.as_deref() == Some(request.id()) {
                    return Ok(payload);
                }
            }
        })
    }
}
