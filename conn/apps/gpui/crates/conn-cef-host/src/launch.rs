//! What `conn-cef-host` checks and does before it serves a client: its own identity, which
//! decides the `HELLO` it sends and the peer it accepts, and the pinned CEF runtime, installed
//! on request before Chromium starts.
//!
//! - **Identity** ([`host_identity`]). The host resolves its own runtime mode from its bundle
//!   (`conn_web::current_runtime_identity`); a bundle with official markers that do not verify
//!   stops it. An official host takes `--channel release` and exactly the archive digest its
//!   verified bundle pins, and accepts only Conn's Developer ID signature. A development
//!   host takes `--channel dev` and exactly [`conn_web::PINNED_CEF_ARCHIVE_SHA256`]. Either way
//!   the `HELLO` is built from those verified values, never from the command line.
//! - **Install** ([`prepare_runtime`]). The installed runtime is checked as Chromium's start
//!   checks it, so a cached slot that start would refuse counts as not installed. Without
//!   `--install-if-missing` a missing or invalid runtime stops the host before it prints
//!   anything on stdout. With it, the host installs or replaces the runtime first and reports progress on stdout as `DOWNLOADING <0..=100>` lines, each flushed, never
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
                // Official hosts authenticate Conn's Developer ID signature whatever the
                // build marker says.
                requirement: PeerRequirement::developer_id(PeerRole::ConnMac.signing_identifier()),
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
                requirement: PeerRequirement::for_role(PeerRole::ConnMac),
            })
        }
    }
}

/// The pinned CEF runtime, as [`prepare_runtime`] checks and installs it.
pub trait RuntimeInstaller {
    /// Checks the installed runtime exactly as Chromium's start will, without downloading.
    ///
    /// # Errors
    ///
    /// Why Chromium could not start from it: nothing is installed, or it does not verify.
    fn verify_installed(&self) -> Result<(), String>;

    /// Downloads, verifies and unpacks the pinned runtime, replacing an invalid one, reporting progress in percent.
    ///
    /// # Errors
    ///
    /// Why it could not.
    fn ensure_installed(&self, progress: &mut dyn FnMut(u8)) -> Result<(), String>;
}

/// Makes sure Chromium can start from the installed runtime, writing each new progress
/// value to `out` as a flushed `DOWNLOADING <pct>` line (rising only, at most 100).
///
/// # Errors
///
/// The runtime is missing or invalid and `install_if_missing` is off, the install failed, or it
/// finished without a valid runtime in place.
pub fn prepare_runtime(
    installer: &dyn RuntimeInstaller,
    install_if_missing: bool,
    out: &mut dyn Write,
) -> Result<(), String> {
    let Err(why) = installer.verify_installed() else {
        return Ok(());
    };
    if !install_if_missing {
        return Err(format!(
            "the pinned CEF runtime is not usable: {why} (pass --install-if-missing to install it)"
        ));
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
    installer.verify_installed().map_err(|why| {
        format!("the CEF runtime install finished but the runtime is not usable: {why}")
    })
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
        assert_eq!(id.requirement, PeerRequirement::for_role(PeerRole::ConnMac));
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
            PeerRequirement::developer_id(conn_web::ipc::CONN_MAC_SIGNING_ID)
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

    const MISSING: &str = "CEF runtime is not installed";

    /// An installer that reports `steps` and then succeeds or fails.
    struct Fake {
        /// What is wrong with the runtime in place; `None` once it verifies.
        invalid: Cell<Option<&'static str>>,
        steps: Vec<u8>,
        result: Result<(), String>,
        installs: Cell<u32>,
    }

    impl Fake {
        fn new(invalid: Option<&'static str>, steps: &[u8], result: Result<(), String>) -> Self {
            Self {
                invalid: Cell::new(invalid),
                steps: steps.to_vec(),
                result,
                installs: Cell::new(0),
            }
        }
    }

    impl RuntimeInstaller for Fake {
        fn verify_installed(&self) -> Result<(), String> {
            self.invalid.get().map_or(Ok(()), |why| Err(why.into()))
        }

        fn ensure_installed(&self, progress: &mut dyn FnMut(u8)) -> Result<(), String> {
            self.installs.set(self.installs.get() + 1);
            for step in &self.steps {
                progress(*step);
            }
            if self.result.is_ok() {
                self.invalid.set(None);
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
    fn a_valid_runtime_needs_nothing() {
        let fake = Fake::new(None, &[0, 100], Ok(()));
        assert_eq!(run(&fake, false), (Ok(()), String::new()));
        assert_eq!(run(&fake, true), (Ok(()), String::new()));
        assert_eq!(fake.installs.get(), 0);
    }

    #[test]
    fn an_unusable_runtime_fails_closed_without_the_flag() {
        for why in [MISSING, "Info.plist was modified", "file digest mismatch"] {
            let fake = Fake::new(Some(why), &[0, 100], Ok(()));
            let (result, out) = run(&fake, false);
            let err = result.expect_err("refused");
            assert!(err.contains(why), "{err}");
            assert!(err.contains("--install-if-missing"), "{err}");
            assert_eq!(out, "", "nothing on stdout");
            assert_eq!(fake.installs.get(), 0, "no download without the flag");
        }
    }

    #[test]
    fn an_unusable_runtime_is_installed_once_with_the_flag() {
        for why in [MISSING, "Info.plist was modified", "file digest mismatch"] {
            let fake = Fake::new(Some(why), &[0, 100], Ok(()));
            assert_eq!(
                run(&fake, true),
                (Ok(()), "DOWNLOADING 0\nDOWNLOADING 100\n".into()),
                "{why}"
            );
            assert_eq!(fake.installs.get(), 1, "{why}");
            // The next start finds it valid.
            assert_eq!(run(&fake, true), (Ok(()), String::new()), "{why}");
            assert_eq!(fake.installs.get(), 1, "{why}");
        }
    }

    #[test]
    fn progress_lines_rise_without_repeats() {
        let fake = Fake::new(Some(MISSING), &[0, 0, 5, 5, 3, 40, 101, 100, 100], Ok(()));
        let (result, out) = run(&fake, true);
        assert_eq!(result, Ok(()));
        assert_eq!(
            out,
            "DOWNLOADING 0\nDOWNLOADING 5\nDOWNLOADING 40\nDOWNLOADING 100\n"
        );
    }

    #[test]
    fn a_failed_install_is_an_error() {
        let fake = Fake::new(Some(MISSING), &[0, 10], Err("network".into()));
        let (result, out) = run(&fake, true);
        assert_eq!(result, Err("network".into()));
        assert_eq!(out, "DOWNLOADING 0\nDOWNLOADING 10\n");
        // An install that claims success with nothing in place is an error too.
        struct Liar;
        impl RuntimeInstaller for Liar {
            fn verify_installed(&self) -> Result<(), String> {
                Err(MISSING.into())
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
