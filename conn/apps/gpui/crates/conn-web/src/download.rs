//! Blocking HTTP download of the pinned CEF archive over rustls.
//!
//! - Dev mode downloads the upstream minimal `.tar.bz2` from Spotify CDN into
//!   the dev cache layout.
//! - Official release mode downloads the signed CEF runtime ZIP from the fixed
//!   GitHub Releases URL derived from the pinned CEF version and architecture,
//!   under a cross-process lock inside private `0700` staging, with HTTPS-only
//!   enforcement, exact byte/SHA-256 verification, and nested Developer ID
//!   signature verification before atomic cache publication.

use crate::WebError;
use crate::archive::{self, Archive, Layout};
#[cfg(target_os = "macos")]
use crate::official::{
    self, CrossProcessInstallLock, OfficialCacheLayout, OfficialPolicy, OfficialRuntimeConfig,
    PrivateStagingDir, ReuseHashMode, SignatureVerifier,
};
#[cfg(any(target_os = "macos", test))]
use sha2::{Digest as _, Sha256};
#[cfg(any(target_os = "macos", test))]
use std::io::{self, Read, Write};
#[cfg(any(target_os = "macos", test))]
use std::path::Path;
use std::sync::atomic::AtomicBool;
#[cfg(any(target_os = "macos", test))]
use std::sync::atomic::Ordering;
use std::time::Duration;

/// Downloads and installs dev `archive` into `layout`, reporting integer progress
/// percentages (`0..=100`) to `progress`.
pub(crate) fn install(
    archive: &Archive,
    layout: &Layout,
    progress: &mut dyn FnMut(u8),
) -> Result<(), WebError> {
    let pin = archive.pin();
    if archive::is_installed(layout, &pin) {
        progress(100);
        return Ok(());
    }

    let part = layout.download_file(archive.file);
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_per_read(Some(Duration::from_secs(60)))
        .user_agent("conn-gpui (web runtime)")
        .build()
        .into();

    let response = agent
        .get(&archive.url())
        .call()
        .map_err(|e| WebError::Download(format!("failed to reach CEF CDN: {e}")))?;

    let mut body = response.into_body().into_reader();
    let total = pin.bytes;
    let cancel = AtomicBool::new(false);
    let mut last_percent: Option<u8> = None;

    progress(0);
    archive::receive(
        &mut body,
        &part,
        &pin,
        &mut |received| {
            let pct = received
                .min(total)
                .saturating_mul(100)
                .checked_div(total)
                .and_then(|v| u8::try_from(v).ok())
                .unwrap_or(0);
            if last_percent != Some(pct) {
                last_percent = Some(pct);
                progress(pct);
            }
        },
        &cancel,
    )?;

    let installed = archive::install_from_file(&part, &pin, layout);
    let _ = std::fs::remove_file(&part);
    if let Some(dir) = part.parent() {
        let _ = std::fs::remove_dir(dir);
    }
    installed
}

/// Ensures the official signed CEF runtime ZIP is installed and verified in `layout`.
///
/// Acquires the cross-process lock, reuses an already verified cache slot offline
/// without network or ZIP work, and otherwise downloads over HTTPS-only into a
/// private `0700` staging directory, verifies exact size and SHA-256, extracts
/// safely, verifies nested Developer ID signatures and notices, and atomically
/// publishes the cache slot while preserving older slots.
#[cfg(target_os = "macos")]
pub(crate) fn install_official(
    config: &OfficialRuntimeConfig,
    layout: &OfficialCacheLayout,
    verifier: &dyn SignatureVerifier,
    progress: &mut dyn FnMut(u8),
) -> Result<(), WebError> {
    let lock = CrossProcessInstallLock::acquire(layout, config)?;

    // Fast path under lock: reuse verified slot offline with zero network or ZIP work.
    if official::verify_cached_official_slot(
        layout,
        config,
        OfficialPolicy::PRODUCTION,
        verifier,
        ReuseHashMode::SignatureBound,
    )
    .is_ok()
    {
        progress(100);
        return Ok(());
    }

    let staging = PrivateStagingDir::create(layout)?;
    let zip_part = staging.path().join("conn-cef-macos-arm64.zip.part");

    let agent: ureq::Agent = ureq::Agent::config_builder()
        .https_only(true)
        .max_redirects(5)
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_per_read(Some(Duration::from_secs(60)))
        .user_agent("conn-gpui (official web runtime)")
        .build()
        .into();

    let response = agent
        .get(&config.release_url)
        .call()
        .map_err(|e| WebError::Download(format!("failed to download official CEF runtime: {e}")))?;

    let mut body = response.into_body().into_reader();
    let total = config.archive_bytes;
    let cancel = AtomicBool::new(false);
    let mut last_percent: Option<u8> = None;

    progress(0);
    receive_official_zip(
        &mut body,
        &zip_part,
        config.archive_bytes,
        &config.archive_sha256,
        &mut |received| {
            let pct = received
                .min(total)
                .saturating_mul(100)
                .checked_div(total)
                .and_then(|v| u8::try_from(v).ok())
                .unwrap_or(0);
            if last_percent != Some(pct) {
                last_percent = Some(pct);
                progress(pct);
            }
        },
        &cancel,
    )?;

    official::install_official_from_zip_locked(
        &lock,
        &zip_part,
        config,
        layout,
        OfficialPolicy::PRODUCTION,
        verifier,
    )?;
    let _ = std::fs::remove_file(&zip_part);
    progress(100);
    Ok(())
}

/// Streams an official signed ZIP to `part` (`0600`, `O_NOFOLLOW`), enforcing exact
/// byte length and SHA-256 digest before returning.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn receive_official_zip(
    body: &mut dyn Read,
    part: &Path,
    expected_bytes: u64,
    expected_sha256: &str,
    progress: &mut dyn FnMut(u64),
    cancel: &AtomicBool,
) -> Result<(), WebError> {
    let result = (|| {
        let mut file = create_private_download_file(part)?;
        let mut sha256 = Sha256::new();
        let mut buffer = vec![0u8; 256 * 1024];
        let mut received: u64 = 0;

        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(WebError::Download("download cancelled".into()));
            }
            let n = match body.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(WebError::Download(format!("download stream failed: {e}"))),
            };
            received = received.saturating_add(n as u64);
            if received > expected_bytes {
                return Err(WebError::Integrity(
                    "downloaded official CEF ZIP exceeded OrbitCefArchiveBytes".into(),
                ));
            }
            sha256.update(&buffer[..n]);
            file.write_all(&buffer[..n])?;
            progress(received);
        }

        if received != expected_bytes {
            return Err(WebError::Download(format!(
                "official CEF ZIP download truncated ({received} of {expected_bytes} bytes)"
            )));
        }
        file.sync_all()?;

        let digest = hex(&sha256.finalize());
        if digest != expected_sha256 {
            return Err(WebError::Integrity(
                "downloaded official CEF ZIP SHA-256 did not match OrbitCefArchiveSha256".into(),
            ));
        }
        Ok(())
    })();

    if result.is_err() {
        let _ = std::fs::remove_file(part);
    }
    result
}

#[cfg(all(unix, any(target_os = "macos", test)))]
fn create_private_download_file(path: &Path) -> io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

#[cfg(all(not(unix), any(target_os = "macos", test)))]
fn create_private_download_file(path: &Path) -> io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

#[cfg(any(target_os = "macos", test))]
fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[expect(clippy::panic_in_result_fn, reason = "test assertions")]
    fn receive_official_zip_enforces_exact_bytes_and_sha256() -> Result<(), WebError> {
        let tmp = tempfile::tempdir()?;
        let payload = b"signed-cef-zip-payload";
        let sha = hex(&Sha256::digest(payload));
        let cancel = AtomicBool::new(false);

        let ok_part = tmp.path().join("ok.zip.part");
        let mut last = 0u64;
        receive_official_zip(
            &mut payload.as_slice(),
            &ok_part,
            payload.len() as u64,
            &sha,
            &mut |n| last = n,
            &cancel,
        )?;
        assert_eq!(
            last,
            payload.len() as u64,
            "progress must reach full byte length"
        );
        assert!(ok_part.is_file(), "verified zip part must exist");

        // Oversized stream rejected and part cleaned up.
        let big_part = tmp.path().join("big.zip.part");
        let err = receive_official_zip(
            &mut payload.as_slice(),
            &big_part,
            (payload.len() - 1) as u64,
            &sha,
            &mut |_| {},
            &cancel,
        );
        assert!(
            matches!(err, Err(WebError::Integrity(_))),
            "oversized payload must fail integrity"
        );
        assert!(!big_part.exists(), "failed part file must be removed");

        // Wrong digest rejected and part cleaned up.
        let bad_part = tmp.path().join("bad.zip.part");
        let err = receive_official_zip(
            &mut payload.as_slice(),
            &bad_part,
            payload.len() as u64,
            &"0".repeat(64),
            &mut |_| {},
            &cancel,
        );
        assert!(
            matches!(err, Err(WebError::Integrity(_))),
            "wrong digest must fail integrity"
        );
        assert!(!bad_part.exists(), "failed part file must be removed");
        Ok(())
    }
}
