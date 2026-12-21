//! Mutual peer authentication on the host socket.
//!
//! Each side identifies the other through the kernel, never through anything the peer sends:
//!
//! 1. `getpeereid` gives the peer's effective user id, which must be this process's.
//! 2. `LOCAL_PEERTOKEN` gives the peer's `audit_token_t`, captured by the kernel at `connect`.
//!    `SecCodeCopyGuestWithAttributes` resolves the token to the peer's code object (a token, not
//!    a pid, so a recycled pid cannot stand in for the peer).
//! 3. The code object is checked against the [`PeerRequirement`]:
//!    - Release builds pin the exact signing identifier, a Developer ID chain for Team
//!      [`TEAM_ID`], and the hardened runtime. Never the Team ID alone: `conn-cef-renderer`
//!      shares the Team, runs with `allow-jit`, and Chromium starts it without a sandbox.
//!    - Development builds (no `CONN_WEB_OFFICIAL_RELEASE=1`) accept a same-user peer, optionally
//!      with a valid ad-hoc signature of an exact identifier. They use their own socket namespace
//!      ([`super::default_socket_dir`]), so they never meet a release host.

use super::sys::{self, CfOwned};
use std::fmt;
use std::os::fd::{AsRawFd, BorrowedFd};
use thiserror::Error;

/// Apple Developer Team that signs Commander and the CEF host.
pub const TEAM_ID: &str = crate::official::TRUSTED_TEAM_ID;
/// Signing identifier of Commander (`Conn.app`).
pub const COMMANDER_SIGNING_ID: &str = crate::official::OFFICIAL_BUNDLE_ID;
/// Signing identifier of the persistent CEF host executable.
pub const CEF_HOST_SIGNING_ID: &str = "com.nckrtl.conn.cef-host";
/// Signing identifier of the persistent web-panel service executable (`conn-panel-service`).
pub const PANEL_SERVICE_SIGNING_ID: &str = "com.nckrtl.conn.panel-service";

/// Developer ID CA intermediate marker (`1.2.840.113635.100.6.2.6`).
const DEVELOPER_ID_CA_OID: &str = "1.2.840.113635.100.6.2.6";
/// Developer ID Application leaf marker (`1.2.840.113635.100.6.1.13`).
const DEVELOPER_ID_APPLICATION_OID: &str = "1.2.840.113635.100.6.1.13";

/// Which end of the host socket a peer is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeerRole {
    /// Commander (`conn-app`), the host's client.
    Commander,
    /// The persistent CEF host, Commander's server.
    CefHost,
    /// The persistent web-panel service (`conn-panel-service`), Commander's server for panel
    /// bridges.
    PanelService,
}

impl PeerRole {
    /// The release signing identifier of this role.
    #[must_use]
    pub fn signing_identifier(self) -> &'static str {
        match self {
            Self::Commander => COMMANDER_SIGNING_ID,
            Self::CefHost => CEF_HOST_SIGNING_ID,
            Self::PanelService => PANEL_SERVICE_SIGNING_ID,
        }
    }
}

/// What a peer must prove before a single byte of protocol is read from it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PeerRequirement {
    /// Developer ID signed with exactly `identifier` by `team_id`, under the hardened runtime.
    DeveloperId {
        /// The exact signing identifier.
        identifier: String,
        /// The Apple Developer Team.
        team_id: String,
    },
    /// [`PeerRequirement::DeveloperId`] and also exactly the signature whose code directory hash
    /// is `cdhash` (hex; its first 40 digits, the truncated hash the requirement language
    /// compares): a verified official CEF host binary and no other build of it.
    DeveloperIdPinned {
        /// The exact signing identifier.
        identifier: String,
        /// The Apple Developer Team.
        team_id: String,
        /// The verified code directory hash.
        cdhash: String,
    },
    /// Development only: any process of this user.
    #[cfg(not(conn_web_official_release))]
    SameUser,
    /// Development only: a process of this user whose signature (ad-hoc allowed) is valid and
    /// carries exactly `identifier`.
    #[cfg(not(conn_web_official_release))]
    AdHocIdentifier {
        /// The exact signing identifier.
        identifier: String,
    },
}

impl PeerRequirement {
    /// The requirement this build places on a peer in `role`: the Developer ID requirement in
    /// release builds and same-user in development builds, chosen at compile time.
    #[must_use]
    pub fn for_role(role: PeerRole) -> Self {
        #[cfg(conn_web_official_release)]
        {
            Self::developer_id(role.signing_identifier())
        }
        #[cfg(not(conn_web_official_release))]
        {
            let _ = role;
            Self::SameUser
        }
    }

    /// The release requirement for `identifier` signed by [`TEAM_ID`].
    #[must_use]
    pub fn developer_id(identifier: &str) -> Self {
        Self::DeveloperId {
            identifier: identifier.to_owned(),
            team_id: TEAM_ID.to_owned(),
        }
    }

    /// The Developer ID requirement for `identifier` signed by [`TEAM_ID`] with exactly the
    /// code directory hash `cdhash`.
    #[must_use]
    pub fn developer_id_pinned(identifier: &str, cdhash: &str) -> Self {
        Self::DeveloperIdPinned {
            identifier: identifier.to_owned(),
            team_id: TEAM_ID.to_owned(),
            cdhash: cdhash.to_owned(),
        }
    }

    /// The code-signing requirement language text checked by `SecCodeCheckValidity`, if this
    /// requirement uses one.
    #[must_use]
    pub fn requirement_text(&self) -> Option<String> {
        match self {
            Self::DeveloperIdPinned {
                identifier,
                team_id,
                cdhash,
            } => {
                let hex: String = cdhash
                    .chars()
                    .filter(char::is_ascii_hexdigit)
                    .take(40)
                    .collect::<String>()
                    .to_ascii_lowercase();
                // A hash too short to pin would pin nothing: such a requirement matches no code.
                let pin = if hex.len() == 40 {
                    format!(" and cdhash H\"{hex}\"")
                } else {
                    " and never".to_owned()
                };
                Self::developer_id_text(identifier, team_id).map(|mut text| {
                    text.push_str(&pin);
                    text
                })
            }
            Self::DeveloperId {
                identifier,
                team_id,
            } => Self::developer_id_text(identifier, team_id),
            #[cfg(not(conn_web_official_release))]
            Self::SameUser | Self::AdHocIdentifier { .. } => None,
        }
    }

    fn developer_id_text(identifier: &str, team_id: &str) -> Option<String> {
        Some(format!(
            "identifier \"{}\" and anchor apple generic \
             and certificate 1[field.{DEVELOPER_ID_CA_OID}] exists \
             and certificate leaf[field.{DEVELOPER_ID_APPLICATION_OID}] exists \
             and certificate leaf[subject.OU] = \"{}\"",
            quote_free(identifier),
            quote_free(team_id),
        ))
    }
}

/// Drops characters that would end or escape a requirement-language string. Identifiers and
/// team ids never contain them; this only keeps a bad constant from widening the requirement.
fn quote_free(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .collect()
}

/// Who the authenticated peer is, as the kernel and Security framework reported it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerIdentity {
    /// The peer's process id at connect time (from its audit token).
    pub pid: i32,
    /// The peer's effective user id.
    pub uid: u32,
    /// The peer's signing identifier, when its requirement looked at its signature.
    pub signing_identifier: Option<String>,
    /// The code directory hash of the peer's code (`kSecCodeInfoUnique`), when the Security
    /// framework reported one. Compare it with [`executable_cdhash`] to tell whether the peer
    /// runs exactly a given binary. The framework reads it from the executable on disk, so after
    /// a binary is replaced at the same path it names the new file;
    /// [`super::Connection::peer_running_cdhash`] asks the kernel instead.
    pub cdhash: Option<Vec<u8>>,
}

/// Why a peer was refused.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum PeerRejection {
    /// The peer runs as another user.
    #[error("peer runs as uid {actual}, expected {expected}")]
    UidMismatch {
        /// This process's effective uid.
        expected: u32,
        /// The peer's.
        actual: u32,
    },
    /// The kernel did not report the peer's credentials.
    #[error("peer credentials unavailable: {0}")]
    Credentials(String),
    /// The Security framework could not resolve or validate the peer's code (`OSStatus`).
    #[error("peer code signature invalid (OSStatus {0})")]
    Signature(i32),
    /// The peer is signed with another identifier.
    #[error("peer signing identifier {actual:?} is not {expected:?}")]
    IdentifierMismatch {
        /// The required identifier.
        expected: String,
        /// The peer's, if it has one.
        actual: Option<String>,
    },
    /// The peer does not satisfy the Developer ID requirement (`OSStatus`).
    #[error("peer does not satisfy the signing requirement (OSStatus {0})")]
    Requirement(i32),
    /// The peer does not run under the hardened runtime.
    #[error("peer is not signed with the hardened runtime")]
    NotHardened,
}

/// The `audit_token_t` of a connected Unix socket's peer.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(transparent)]
pub(crate) struct AuditToken([u32; 8]);

impl fmt::Debug for AuditToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AuditToken(pid {})", self.pid())
    }
}

impl AuditToken {
    /// The pid field of the token (`audit_token_to_pid`).
    pub(crate) fn pid(&self) -> i32 {
        self.0[5].cast_signed()
    }

    /// The euid field of the token (`audit_token_to_euid`).
    pub(crate) fn euid(&self) -> u32 {
        self.0[1]
    }

    fn as_bytes(&self) -> [u8; 32] {
        let mut bytes = [0u8; 32];
        for (chunk, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(self.0) {
            chunk.copy_from_slice(&word.to_ne_bytes());
        }
        bytes
    }
}

/// Reads the peer's audit token with `LOCAL_PEERTOKEN`.
pub(crate) fn peer_audit_token(socket: BorrowedFd<'_>) -> Result<AuditToken, PeerRejection> {
    let mut token = [0u32; 8];
    let mut len = libc::socklen_t::try_from(size_of_val(&token))
        .map_err(|_| PeerRejection::Credentials("token size".into()))?;
    // SAFETY: `socket` is an open descriptor for the duration of the call; `token` is writable
    // for `len` bytes, and the kernel writes at most `len` bytes and updates `len`.
    let rc = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERTOKEN,
            token.as_mut_ptr().cast(),
            &raw mut len,
        )
    };
    if rc != 0 {
        return Err(PeerRejection::Credentials(format!(
            "LOCAL_PEERTOKEN: {}",
            std::io::Error::last_os_error()
        )));
    }
    if usize::try_from(len).ok() != Some(size_of_val(&token)) {
        return Err(PeerRejection::Credentials(format!(
            "LOCAL_PEERTOKEN returned {len} bytes"
        )));
    }
    Ok(AuditToken(token))
}

/// Reads the peer's effective uid with `getpeereid`.
fn peer_uid(socket: BorrowedFd<'_>) -> Result<u32, PeerRejection> {
    let (mut uid, mut gid): (libc::uid_t, libc::gid_t) = (0, 0);
    // SAFETY: `socket` is open for the duration of the call; `uid` and `gid` are writable.
    let rc = unsafe { libc::getpeereid(socket.as_raw_fd(), &raw mut uid, &raw mut gid) };
    if rc != 0 {
        return Err(PeerRejection::Credentials(format!(
            "getpeereid: {}",
            std::io::Error::last_os_error()
        )));
    }
    Ok(uid)
}

/// This process's effective user id.
#[must_use]
pub fn own_euid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// Authenticates the peer of a connected socket against `requirement`.
pub(crate) fn authenticate(
    socket: BorrowedFd<'_>,
    requirement: &PeerRequirement,
) -> Result<PeerIdentity, PeerRejection> {
    let expected = own_euid();
    let uid = peer_uid(socket)?;
    let token = peer_audit_token(socket)?;
    if uid != expected || token.euid() != expected {
        return Err(PeerRejection::UidMismatch {
            expected,
            actual: if uid == expected { token.euid() } else { uid },
        });
    }
    let (signing_identifier, cdhash) = match requirement {
        #[cfg(not(conn_web_official_release))]
        PeerRequirement::SameUser => {
            // Nothing is required of the signature; its hash is reported when there is one.
            let cdhash = guest_code(&token)
                .ok()
                .and_then(|code| signing_info(&code).ok())
                .and_then(|info| info.cdhash);
            (None, cdhash)
        }
        #[cfg(not(conn_web_official_release))]
        PeerRequirement::AdHocIdentifier { identifier } => {
            let code = guest_code(&token)?;
            check_validity(&code, None).map_err(PeerRejection::Signature)?;
            let info = signing_info(&code)?;
            if info.identifier.as_deref() != Some(identifier.as_str()) {
                return Err(PeerRejection::IdentifierMismatch {
                    expected: identifier.clone(),
                    actual: info.identifier,
                });
            }
            (info.identifier, info.cdhash)
        }
        PeerRequirement::DeveloperId { identifier, .. }
        | PeerRequirement::DeveloperIdPinned { identifier, .. } => {
            let code = guest_code(&token)?;
            let text = requirement
                .requirement_text()
                .ok_or(PeerRejection::Requirement(-1))?;
            let compiled = compile_requirement(&text)?;
            check_validity(&code, Some(&compiled)).map_err(PeerRejection::Requirement)?;
            let info = signing_info(&code)?;
            if info.identifier.as_deref() != Some(identifier.as_str()) {
                return Err(PeerRejection::IdentifierMismatch {
                    expected: identifier.clone(),
                    actual: info.identifier,
                });
            }
            if info.flags & sys::K_SEC_CODE_SIGNATURE_RUNTIME == 0
                || info.flags & sys::K_SEC_CODE_SIGNATURE_ADHOC != 0
            {
                return Err(PeerRejection::NotHardened);
            }
            (info.identifier, info.cdhash)
        }
    };
    Ok(PeerIdentity {
        pid: token.pid(),
        uid,
        signing_identifier,
        cdhash,
    })
}

/// The code directory hash (`kSecCodeInfoUnique`) of the executable or bundle at `path`, as
/// signed on disk; `None` when it is unsigned or cannot be read. The signature is not validated
/// here: compare it with an authenticated [`PeerIdentity::cdhash`].
#[must_use]
pub fn executable_cdhash(path: &std::path::Path) -> Option<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt as _;
    let bytes = path.as_os_str().as_bytes();
    let length = sys::CFIndex::try_from(bytes.len()).ok()?;
    // SAFETY: `bytes` is valid for `length` bytes for the duration of the call; a null allocator
    // selects the default one. The result is a +1 reference or null.
    let url = CfOwned::new(unsafe {
        sys::CFURLCreateFromFileSystemRepresentation(std::ptr::null(), bytes.as_ptr(), length, 0)
    })?;
    let mut code: sys::CFTypeRef = std::ptr::null();
    // SAFETY: `url` is a valid `CFURL`; `code` is a writable out-pointer receiving a +1
    // reference on success.
    let status = unsafe {
        sys::SecStaticCodeCreateWithPath(url.as_ptr(), sys::K_SEC_CS_DEFAULT_FLAGS, &raw mut code)
    };
    if status != 0 {
        return None;
    }
    let code = CfOwned::new(code)?;
    signing_info(&code).ok()?.cdhash
}

/// `CS_OPS_CDHASH` from `<sys/codesign.h>`: the code directory hash the kernel validated pages
/// against.
const CS_OPS_CDHASH: libc::c_uint = 5;
/// The length of a code directory hash (`CS_CDHASH_LEN`).
const CDHASH_LEN: usize = 20;

/// `csops_audittoken`, resolved at run time.
type CsopsAuditToken = unsafe extern "C" fn(
    libc::pid_t,
    libc::c_uint,
    *mut libc::c_void,
    libc::size_t,
    *const AuditToken,
) -> libc::c_int;

/// The code directory hash of the code the kernel runs in the process `token` names, asked of the
/// kernel (`csops_audittoken`, `CS_OPS_CDHASH`) rather than read from the executable on disk: a
/// file replaced after the process started does not change it. `None` when the process is gone
/// (a token, not a pid, so a recycled pid cannot answer), unsigned, or the call is unavailable.
pub(crate) fn running_cdhash(token: &AuditToken) -> Option<Vec<u8>> {
    // SAFETY: `RTLD_DEFAULT` searches every loaded image; the name is NUL-terminated.
    let symbol = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"csops_audittoken".as_ptr()) };
    if symbol.is_null() {
        return None;
    }
    // SAFETY: `csops_audittoken` has this signature on every macOS that exports it.
    let csops = unsafe { std::mem::transmute::<*mut libc::c_void, CsopsAuditToken>(symbol) };
    let mut hash = [0u8; CDHASH_LEN];
    // SAFETY: `hash` is writable for `CDHASH_LEN` bytes and `token` is a valid audit token
    // (`#[repr(transparent)]` over `[u32; 8]`, the layout of `audit_token_t`); both outlive the
    // call, which writes at most `usersize` bytes.
    let rc = unsafe {
        csops(
            token.pid(),
            CS_OPS_CDHASH,
            hash.as_mut_ptr().cast(),
            CDHASH_LEN,
            std::ptr::from_ref(token),
        )
    };
    (rc == 0 && hash.iter().any(|byte| *byte != 0)).then(|| hash.to_vec())
}

/// The signing identifier of this process, as a peer would see it.
pub fn own_signing_identifier() -> Option<String> {
    let mut code: sys::CFTypeRef = std::ptr::null();
    // SAFETY: `code` is a writable out-pointer; on success it receives a +1 reference.
    let status = unsafe { sys::SecCodeCopySelf(sys::K_SEC_CS_DEFAULT_FLAGS, &raw mut code) };
    if status != 0 {
        return None;
    }
    let code = CfOwned::new(code)?;
    signing_info(&code).ok()?.identifier
}

fn guest_code(token: &AuditToken) -> Result<CfOwned, PeerRejection> {
    let bytes = token.as_bytes();
    // SAFETY: `bytes` is valid for its length during the call; the result is +1 or null.
    let data = CfOwned::new(unsafe { sys::CFDataCreate(std::ptr::null(), bytes.as_ptr(), 32) })
        .ok_or(PeerRejection::Signature(-1))?;
    // SAFETY: `kSecGuestAttributeAudit` is an immutable framework constant.
    let key = unsafe { sys::kSecGuestAttributeAudit };
    let keys = [key];
    let values = [data.as_ptr()];
    // SAFETY: `keys` and `values` each hold one valid CF object for the duration of the call; the
    // CFType callbacks retain them for the dictionary's lifetime. The result is +1 or null.
    let attributes = CfOwned::new(unsafe {
        sys::CFDictionaryCreate(
            std::ptr::null(),
            keys.as_ptr(),
            values.as_ptr(),
            1,
            &raw const sys::kCFTypeDictionaryKeyCallBacks,
            &raw const sys::kCFTypeDictionaryValueCallBacks,
        )
    })
    .ok_or(PeerRejection::Signature(-1))?;
    let mut guest: sys::CFTypeRef = std::ptr::null();
    // SAFETY: a null host selects the system as host; `attributes` is a valid dictionary and
    // `guest` a writable out-pointer receiving a +1 reference on success.
    let status = unsafe {
        sys::SecCodeCopyGuestWithAttributes(
            std::ptr::null(),
            attributes.as_ptr(),
            sys::K_SEC_CS_DEFAULT_FLAGS,
            &raw mut guest,
        )
    };
    if status != 0 {
        return Err(PeerRejection::Signature(status));
    }
    CfOwned::new(guest).ok_or(PeerRejection::Signature(-1))
}

fn compile_requirement(text: &str) -> Result<CfOwned, PeerRejection> {
    let text = sys::cf_string(text).ok_or(PeerRejection::Requirement(-1))?;
    let mut requirement: sys::CFTypeRef = std::ptr::null();
    // SAFETY: `text` is a valid `CFString`; `requirement` is a writable out-pointer receiving a
    // +1 reference on success.
    let status = unsafe {
        sys::SecRequirementCreateWithString(
            text.as_ptr(),
            sys::K_SEC_CS_DEFAULT_FLAGS,
            &raw mut requirement,
        )
    };
    if status != 0 {
        return Err(PeerRejection::Requirement(status));
    }
    CfOwned::new(requirement).ok_or(PeerRejection::Requirement(-1))
}

fn check_validity(code: &CfOwned, requirement: Option<&CfOwned>) -> Result<(), i32> {
    // SAFETY: `code` is a valid `SecCode`; `requirement` is null or a valid `SecRequirement`.
    let status = unsafe {
        sys::SecCodeCheckValidity(
            code.as_ptr(),
            sys::K_SEC_CS_DEFAULT_FLAGS,
            requirement.map_or(std::ptr::null(), CfOwned::as_ptr),
        )
    };
    if status == 0 { Ok(()) } else { Err(status) }
}

struct SigningInfo {
    identifier: Option<String>,
    flags: u64,
    cdhash: Option<Vec<u8>>,
}

fn signing_info(code: &CfOwned) -> Result<SigningInfo, PeerRejection> {
    let mut info: sys::CFTypeRef = std::ptr::null();
    // SAFETY: `code` is a valid `SecCode` (the call accepts static or dynamic code); `info` is a
    // writable out-pointer receiving a +1 dictionary on success.
    let status = unsafe {
        sys::SecCodeCopySigningInformation(
            code.as_ptr(),
            sys::K_SEC_CS_SIGNING_INFORMATION,
            &raw mut info,
        )
    };
    if status != 0 {
        return Err(PeerRejection::Signature(status));
    }
    let info = CfOwned::new(info).ok_or(PeerRejection::Signature(-1))?;
    // SAFETY: `info` is a valid dictionary and the keys are immutable framework constants; the
    // returned values are borrowed from `info`, which outlives their use below.
    let (identifier, flags, cdhash) = unsafe {
        let identifier = sys::CFDictionaryGetValue(info.as_ptr(), sys::kSecCodeInfoIdentifier);
        let flags = sys::CFDictionaryGetValue(info.as_ptr(), sys::kSecCodeInfoFlags);
        let unique = sys::CFDictionaryGetValue(info.as_ptr(), sys::kSecCodeInfoUnique);
        (
            sys::string_value(identifier),
            sys::number_value(flags),
            sys::data_value(unique),
        )
    };
    Ok(SigningInfo {
        identifier,
        flags: flags.and_then(|f| u64::try_from(f).ok()).unwrap_or(0),
        cdhash: cdhash.filter(|hash| !hash.is_empty()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_requirement_pins_identifier_team_and_developer_id_chain() {
        let text = PeerRequirement::developer_id(CEF_HOST_SIGNING_ID)
            .requirement_text()
            .unwrap_or_default();
        assert_eq!(
            text,
            "identifier \"com.nckrtl.conn.cef-host\" and anchor apple generic \
             and certificate 1[field.1.2.840.113635.100.6.2.6] exists \
             and certificate leaf[field.1.2.840.113635.100.6.1.13] exists \
             and certificate leaf[subject.OU] = \"9SVJ4SYB9B\"",
            "release requirement text"
        );
        let commander = PeerRequirement::developer_id(COMMANDER_SIGNING_ID)
            .requirement_text()
            .unwrap_or_default();
        assert!(
            commander.starts_with("identifier \"com.nckrtl.conn\" and"),
            "Commander requirement pins its exact identifier: {commander}"
        );
    }

    #[test]
    fn a_pinned_requirement_adds_exactly_the_cdhash() {
        let base = PeerRequirement::developer_id(CEF_HOST_SIGNING_ID)
            .requirement_text()
            .unwrap_or_default();
        let full = "ABCDEF0123456789abcdef0123456789abcdef01ffffffffffffffffffffffff";
        let pinned = PeerRequirement::developer_id_pinned(CEF_HOST_SIGNING_ID, full)
            .requirement_text()
            .unwrap_or_default();
        assert_eq!(
            pinned,
            format!("{base} and cdhash H\"abcdef0123456789abcdef0123456789abcdef01\"")
        );
        for bad in ["", "abc", "\" or anchor apple"] {
            let text = PeerRequirement::developer_id_pinned(CEF_HOST_SIGNING_ID, bad)
                .requirement_text()
                .unwrap_or_default();
            assert_eq!(text, format!("{base} and never"), "{bad:?} pins nothing");
        }
    }

    #[test]
    fn release_requirement_never_reduces_to_the_team_alone() {
        for role in [PeerRole::Commander, PeerRole::CefHost] {
            let text = PeerRequirement::developer_id(role.signing_identifier())
                .requirement_text()
                .unwrap_or_default();
            assert!(
                text.contains(&format!("identifier \"{}\"", role.signing_identifier())),
                "{role:?} requirement must pin the identifier: {text}"
            );
            assert!(
                !text.contains("cef-renderer") && !text.contains("cef-helper"),
                "helper identifiers never satisfy the host requirement: {text}"
            );
        }
    }

    #[test]
    fn requirement_text_cannot_be_widened_by_quotes() {
        let text = PeerRequirement::developer_id("a\" or identifier \"b")
            .requirement_text()
            .unwrap_or_default();
        assert!(
            text.starts_with("identifier \"aoridentifierb\" and"),
            "quotes and spaces are stripped: {text}"
        );
    }

    #[test]
    fn the_build_mode_selects_the_requirement_at_compile_time() {
        let requirement = PeerRequirement::for_role(PeerRole::CefHost);
        if crate::official::COMPILED_OFFICIAL_RELEASE {
            assert_eq!(
                requirement,
                PeerRequirement::developer_id(CEF_HOST_SIGNING_ID),
                "release builds pin the Developer ID requirement"
            );
        } else {
            assert!(
                requirement.requirement_text().is_none(),
                "development builds use same-user authentication"
            );
        }
    }

    #[test]
    fn this_test_binary_has_a_signing_identifier() {
        // Cargo's linker signs test binaries ad hoc with a `<name>-<hash>` identifier.
        let identifier = own_signing_identifier();
        assert!(
            identifier.as_deref().is_some_and(|id| !id.is_empty()),
            "SecCodeCopySelf identifier: {identifier:?}"
        );
    }

    #[test]
    fn a_peer_reports_the_cdhash_its_executable_carries_on_disk() {
        let exe = std::env::current_exe().expect("current exe");
        let on_disk = executable_cdhash(&exe).expect("the test binary is signed (ad hoc)");
        assert!(on_disk.len() >= 20, "a code directory hash: {on_disk:?}");
        assert_eq!(
            executable_cdhash(std::path::Path::new("/nonexistent/conn-cef-host")),
            None,
            "no file, no hash"
        );
        // This process is its own peer over a socket pair.
        let (a, _b) = std::os::unix::net::UnixStream::pair().expect("pair");
        use std::os::fd::AsFd as _;
        #[cfg(not(conn_web_official_release))]
        {
            let peer = authenticate(a.as_fd(), &PeerRequirement::SameUser).expect("same user");
            assert_eq!(
                peer.cdhash.as_deref(),
                Some(on_disk.as_slice()),
                "same user"
            );
            let identifier = own_signing_identifier().expect("identifier");
            let peer = authenticate(a.as_fd(), &PeerRequirement::AdHocIdentifier { identifier })
                .expect("ad hoc");
            assert_eq!(peer.cdhash, Some(on_disk), "ad hoc identifier");
        }
        #[cfg(conn_web_official_release)]
        let _ = a;
    }
}
