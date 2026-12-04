//! The one relay command: `orbit-executor relay`, run as `orbit-executor-relay` by the Gateway's SSH
//! fallback and by Swamp. It copies one signed order from stdin to the socket and the reply to stdout.

use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use crate::order::MAX_ORDER_BYTES;

/// The largest reply the relay copies, in bytes.
pub const MAX_REPLY_BYTES: usize = 64 * 1024;

/// The largest output a primitive may answer, in bytes of the JSON string it encodes to inside the reply. The reply's other
/// fields are identifiers of at most 128 bytes, the action's name, a status, a flag and a clock, so `MAX_ORDER_BYTES` of
/// room keeps the whole reply line under `MAX_REPLY_BYTES`, the relay's and the observer's bound and far under NATS's.
pub const MAX_OUTPUT_BYTES: usize = MAX_REPLY_BYTES - MAX_ORDER_BYTES;

/// Whether `stdout` fits a reply: its JSON string encoding, escapes included, is at most [`MAX_OUTPUT_BYTES`].
pub fn output_fits(stdout: &str) -> bool {
    serde_json::to_string(stdout).is_ok_and(|encoded| encoded.len() <= MAX_OUTPUT_BYTES)
}

/// How long the relay waits for the executor's reply, including capture and a possible clean stop.
pub const REPLY_TIMEOUT: Duration = Duration::from_secs(120);

/// Why the relay could not hand over an order.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RelayError {
    /// The order on stdin is larger than 4 KB.
    #[error("order is larger than {MAX_ORDER_BYTES} bytes")]
    OrderTooLarge,
    /// Reading, connecting, writing or copying failed.
    #[error("relay i/o: {0}")]
    Io(#[from] io::Error),
}

/// Copies one order from `input` to the socket at `socket` and the reply to `output`.
///
/// # Errors
///
/// Returns [`RelayError::OrderTooLarge`] for an order over 4 KB, and [`RelayError::Io`] when the socket
/// refuses the connection or a copy fails.
///
/// # Panics
///
/// Never in practice: it converts the two fixed size bounds to `u64`, which always fits.
pub fn relay(socket: &Path, input: impl Read, mut output: impl Write) -> Result<(), RelayError> {
    let limit = u64::try_from(MAX_ORDER_BYTES + 1).expect("the order bound fits u64");
    let mut order = Vec::new();
    input.take(limit).read_to_end(&mut order)?;
    if order.len() > MAX_ORDER_BYTES {
        return Err(RelayError::OrderTooLarge);
    }
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(REPLY_TIMEOUT))?;
    stream.write_all(order.trim_ascii_end())?;
    stream.write_all(b"\n")?;
    stream.shutdown(Shutdown::Write)?;
    let reply_limit = u64::try_from(MAX_REPLY_BYTES).expect("the reply bound fits u64");
    io::copy(&mut stream.take(reply_limit), &mut output)?;
    output.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_can_wait_for_capture_and_a_clean_stop_in_one_sleep() {
        let reader_drain = Duration::from_secs(10);
        let capture = Duration::from_secs(30);
        let stop_wait = Duration::from_secs(40);
        assert!(REPLY_TIMEOUT > reader_drain + capture + stop_wait);
    }

    #[test]
    fn a_refused_connect_names_its_os_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("missing.sock");
        let error =
            relay(&missing, &b"order"[..], Vec::new()).expect_err("no socket listens there");
        let os = io::Error::from_raw_os_error(2).to_string();
        assert_eq!(error.to_string(), format!("relay i/o: {os}"));
    }

    #[test]
    fn a_denied_connect_reads_as_the_proof_expects() {
        let denied = RelayError::from(io::Error::from_raw_os_error(13));
        let message = denied.to_string();
        assert!(
            message.starts_with("relay i/o: Permission denied"),
            "{message}"
        );
    }
}
