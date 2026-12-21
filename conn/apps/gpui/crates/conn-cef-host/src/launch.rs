//! What `conn-cef-host` checks and does before it serves a client: its own identity, which
//! decides the `HELLO` it sends and the peer it accepts, and the pinned CEF runtime, installed
//! on request before Chromium starts.
//!
//! - **Identity** ([`host_identity`]). The host resolves its own runtime mode from its bundle
//!   (`conn_web::current_runtime_identity`); a bundle with official markers that do not verify
//!   stops it. An official host takes `--channel release` and exactly the archive digest its
//!   verified bundle pins, and accepts only Commander's Developer ID signature. A development
//!   host takes `--channel dev` and exactly [`conn_web::PINNED_CEF_ARCHIVE_SHA256`]. Either way
//!   the `HELLO` is built from those verified values, never from the command line.
//! - **Install** ([`prepare_runtime`]). Without `--install-if-missing` a missing runtime stops
//!   the host before it prints anything on stdout. With it, the host installs the runtime first
//!   and reports progress on stdout as `DOWNLOADING <0..=100>` lines, each flushed, never
//!   repeating or going back, before its `READY <socket>` line. A failed install exits
//!   non-zero without `READY`.

use conn_web::ipc::{PeerRequirement, PeerRole};
use conn_web::{PINNED_CEF_ARCHIVE_SHA256, RuntimeIdentity};
use conn_web_proto::Hello;
use std::io::Write;

/// The `HELLO` and peer requirement the host serves with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostIdentity {
    /// What the host sends and requires.
    pub hello: Hello,
    /// What a client must prove.
    pub requirement: PeerRequirement,
}

/// Checks the command line's `--cef-archive-sha256` and `--channel` against the host's own
/// verified identity and returns what it serves with.
///
/// # Errors
///
/// A message naming the mismatch; the host must not start.
pub fn host_identity(
    identity: &RuntimeIdentity,
    archive: &str,
    channel: &str,
) -> Result<HostIdentity, String> {
    match identity {
        RuntimeIdentity::Official { archive_sha256 } => {
            if channel != "release" {
                return Err("an official host serves only --channel release".into());
            }
            if archive != archive_sha256 {
                return Err(
                    "--cef-archive-sha256 is not the digest this official bundle pins".into(),
                );
            }
            Ok(HostIdentity {
                hello: Hello::new(archive_sha256.clone(), "release"),
                // Official hosts authenticate Commander's Developer ID signature whatever the
                // build marker says.
                requirement: PeerRequirement::developer_id(
                    PeerRole::Commander.signing_identifier(),
                ),
            })
        }
        RuntimeIdentity::Dev => {
            if channel != "dev" {
                return Err("a development host serves only --channel dev".into());
            }
            if archive != PINNED_CEF_ARCHIVE_SHA256 {
                return Err("--cef-archive-sha256 is not this build's pinned CEF archive".into());
            }
            Ok(HostIdentity {
                hello: Hello::new(PINNED_CEF_ARCHIVE_SHA256, "dev"),
                requirement: PeerRequirement::for_role(PeerRole::Commander),
            })
        }
    }
}

/// The pinned CEF runtime, as [`prepare_runtime`] checks and installs it.
pub trait RuntimeInstaller {
    /// Whether the pinned runtime is installed.
    fn is_installed(&self) -> bool;

    /// Downloads, verifies and unpacks the pinned runtime, reporting progress in percent.
    ///
    /// # Errors
    ///
    /// Why it could not.
    fn ensure_installed(&self, progress: &mut dyn FnMut(u8)) -> Result<(), String>;
}

/// Makes sure the pinned runtime is installed before Chromium starts, writing each new progress
/// value to `out` as a flushed `DOWNLOADING <pct>` line (rising only, at most 100).
///
/// # Errors
///
/// The runtime is missing and `install_if_missing` is off, the install failed, or it finished
/// without the runtime in place.
pub fn prepare_runtime(
    installer: &dyn RuntimeInstaller,
    install_if_missing: bool,
    out: &mut dyn Write,
) -> Result<(), String> {
    if installer.is_installed() {
        return Ok(());
    }
    if !install_if_missing {
        return Err(
            "the pinned CEF runtime is not installed (pass --install-if-missing to install it)"
                .into(),
        );
    }
    let mut last: Option<u8> = None;
    let mut write_error = None;
    installer.ensure_installed(&mut |pct| {
        let pct = pct.min(100);
        if last.is_some_and(|last| pct <= last) || write_error.is_some() {
            return;
        }
        last = Some(pct);
        if let Err(err) = writeln!(out, "DOWNLOADING {pct}").and_then(|()| out.flush()) {
            write_error = Some(err);
        }
    })?;
    if let Some(err) = write_error {
        return Err(format!("reporting install progress: {err}"));
    }
    if !installer.is_installed() {
        return Err("the CEF runtime install finished but the runtime is not in place".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const OFFICIAL: &str = "abababababababababababababababababababababababababababababababab";

    #[test]
    fn a_development_host_takes_only_the_pinned_digest_and_dev() {
        let id = host_identity(&RuntimeIdentity::Dev, PINNED_CEF_ARCHIVE_SHA256, "dev")
            .expect("pinned dev");
        assert_eq!(id.hello, Hello::new(PINNED_CEF_ARCHIVE_SHA256, "dev"));
        assert_eq!(
            id.requirement,
            PeerRequirement::for_role(PeerRole::Commander)
        );
        for (archive, channel) in [
            (PINNED_CEF_ARCHIVE_SHA256, "release"),
            (PINNED_CEF_ARCHIVE_SHA256, "Dev"),
            (OFFICIAL, "dev"),
            ("", "dev"),
            (&PINNED_CEF_ARCHIVE_SHA256.to_uppercase(), "dev"),
        ] {
            assert!(
                host_identity(&RuntimeIdentity::Dev, archive, channel).is_err(),
                "{archive} {channel}"
            );
        }
    }

    #[test]
    fn an_official_host_takes_its_bundles_digest_release_and_developer_id() {
        let identity = RuntimeIdentity::Official {
            archive_sha256: OFFICIAL.into(),
        };
        let id = host_identity(&identity, OFFICIAL, "release").expect("official");
        assert_eq!(id.hello, Hello::new(OFFICIAL, "release"));
        assert_eq!(
            id.requirement,
            PeerRequirement::developer_id(conn_web::ipc::COMMANDER_SIGNING_ID)
        );
        for (archive, channel) in [
            (OFFICIAL, "dev"),
            (PINNED_CEF_ARCHIVE_SHA256, "release"),
            ("", "release"),
        ] {
            assert!(
                host_identity(&identity, archive, channel).is_err(),
                "{archive} {channel}"
            );
        }
    }

    /// An installer that reports `steps` and then succeeds or fails.
    struct Fake {
        installed: Cell<bool>,
        steps: Vec<u8>,
        result: Result<(), String>,
        installs: Cell<u32>,
    }

    impl Fake {
        fn new(installed: bool, steps: &[u8], result: Result<(), String>) -> Self {
            Self {
                installed: Cell::new(installed),
                steps: steps.to_vec(),
                result,
                installs: Cell::new(0),
            }
        }
    }

    impl RuntimeInstaller for Fake {
        fn is_installed(&self) -> bool {
            self.installed.get()
        }

        fn ensure_installed(&self, progress: &mut dyn FnMut(u8)) -> Result<(), String> {
            self.installs.set(self.installs.get() + 1);
            for step in &self.steps {
                progress(*step);
            }
            if self.result.is_ok() {
                self.installed.set(true);
            }
            self.result.clone()
        }
    }

    fn run(fake: &Fake, flag: bool) -> (Result<(), String>, String) {
        let mut out = Vec::new();
        let result = prepare_runtime(fake, flag, &mut out);
        (result, String::from_utf8(out).expect("utf8"))
    }

    #[test]
    fn an_installed_runtime_needs_nothing() {
        let fake = Fake::new(true, &[], Ok(()));
        assert_eq!(run(&fake, false), (Ok(()), String::new()));
        assert_eq!(run(&fake, true), (Ok(()), String::new()));
        assert_eq!(fake.installs.get(), 0);
    }

    #[test]
    fn a_missing_runtime_fails_closed_without_the_flag() {
        let fake = Fake::new(false, &[0, 100], Ok(()));
        let (result, out) = run(&fake, false);
        assert!(result.is_err());
        assert_eq!(out, "", "nothing on stdout");
        assert_eq!(fake.installs.get(), 0, "no download without the flag");
    }

    #[test]
    fn progress_lines_rise_without_repeats() {
        let fake = Fake::new(false, &[0, 0, 5, 5, 3, 40, 101, 100, 100], Ok(()));
        let (result, out) = run(&fake, true);
        assert_eq!(result, Ok(()));
        assert_eq!(
            out,
            "DOWNLOADING 0\nDOWNLOADING 5\nDOWNLOADING 40\nDOWNLOADING 100\n"
        );
    }

    #[test]
    fn a_failed_install_is_an_error() {
        let fake = Fake::new(false, &[0, 10], Err("network".into()));
        let (result, out) = run(&fake, true);
        assert_eq!(result, Err("network".into()));
        assert_eq!(out, "DOWNLOADING 0\nDOWNLOADING 10\n");
        // An install that claims success with nothing in place is an error too.
        struct Liar;
        impl RuntimeInstaller for Liar {
            fn is_installed(&self) -> bool {
                false
            }
            fn ensure_installed(&self, progress: &mut dyn FnMut(u8)) -> Result<(), String> {
                progress(100);
                Ok(())
            }
        }
        let mut out = Vec::new();
        assert!(prepare_runtime(&Liar, true, &mut out).is_err());
    }
}
