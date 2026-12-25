//! Mutual peer authentication on the host socket.
//!
//! Each side identifies the other through the kernel, never through anything the peer sends:
//!
//! 1. `getpeereid` gives the peer's effective user id, which must be this process's.
//! 2. `LOCAL_PEERTOKEN` gives the peer's `audit_token_t`. It is read once, here, and kept with the
//!    connection: the kernel stops answering as soon as the peer closes its end.
//!    `SecCodeCopyGuestWithAttributes` resolves the token to the peer's code object (a token, not
//!    a pid, so a recycled pid cannot stand in for the peer).
//! 3. The code object is checked against the [`PeerRequirement`]:
//!    - Release builds pin the exact signing identifier, a Developer ID chain for Team
//!      [`TEAM_ID`], and the hardened runtime. Never the Team ID alone: `conn-cef-renderer`
//!      shares the Team, runs with `allow-jit`, and Chromium starts it without a sandbox.
//!    - Development builds (no `CONN_WEB_OFFICIAL_RELEASE=1`) accept a same-user peer, optionally
//!      with a valid ad-hoc signature of an exact identifier. They use their own socket namespace
//!      ([`super::default_socket_dir`]), so they never meet a release host.
//! 4. `SecCodeCheckValidity` compares the running peer with its executable on disk, so it refuses
//!    an older Commander still running after `/Applications/Conn.app` was replaced. When it
//!    refuses a peer, the same requirement is checked once more against what the kernel says the
//!    peer runs (`csops_audittoken`: status flags, validation category, Team ID, identifier and
//!    code directory hash; [`evaluate_csops_facts`]). Anything missing or different fails closed
//!    with the framework's refusal. Every user of this module gets the same check: Commander,
//!    the CEF host and `conn-panel-service`.

use super::sys::{self, CfOwned};
use std::fmt;
use std::os::fd::{AsRawFd, BorrowedFd};
use thiserror::Error;

/// Apple Developer Team that signs Commander and the CEF host.
pub const TEAM_ID: &str = crate::official::TRUSTED_TEAM_ID;
/// Signing identifier of Commander (`Conn.app`).
pub const COMMANDER_SIGNING_ID: &str = crate::official::OFFICIAL_BUNDLE_ID;
/// Signing identifier of the persistent CEF host executable.
pub const CEF_HOST_SIGNING_ID: &str = "dev.hardimpact.conn.cef-host";
/// Signing identifier of the persistent web-panel service executable (`conn-panel-service`).
pub const PANEL_SERVICE_SIGNING_ID: &str = "dev.hardimpact.conn.panel-service";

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

    /// This requirement without its code directory hash pin: a
    /// [`PeerRequirement::DeveloperIdPinned`] becomes the [`PeerRequirement::DeveloperId`] of the
    /// same identifier and team; every other requirement is returned unchanged.
    #[must_use]
    pub fn without_cdhash_pin(&self) -> Self {
        match self {
            Self::DeveloperIdPinned {
                identifier,
                team_id,
                ..
            } => Self::DeveloperId {
                identifier: identifier.clone(),
                team_id: team_id.clone(),
            },
            other => other.clone(),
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
    /// [`super::Connection::peer_running_code`] asks the kernel instead.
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

/// Authenticates the peer of a connected socket against `requirement`, and hands back the audit
/// token it was identified by.
pub(crate) fn authenticate(
    socket: BorrowedFd<'_>,
    requirement: &PeerRequirement,
) -> Result<(PeerIdentity, AuditToken), PeerRejection> {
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
            match check_ad_hoc_identifier(&token, identifier) {
                Ok(found) => found,
                Err(refused) => running_code_fallback(&token, requirement, refused)?,
            }
        }
        PeerRequirement::DeveloperId { identifier, .. }
        | PeerRequirement::DeveloperIdPinned { identifier, .. } => {
            match check_developer_id(&token, requirement, identifier) {
                Ok(found) => found,
                Err(refused) => running_code_fallback(&token, requirement, refused)?,
            }
        }
    };
    let peer = PeerIdentity {
        pid: token.pid(),
        uid,
        signing_identifier,
        cdhash,
    };
    Ok((peer, token))
}

/// A signing identifier and code directory hash, as a check found them.
type Found = (Option<String>, Option<Vec<u8>>);

/// The development ad-hoc check through the Security framework: a valid signature (ad hoc
/// allowed) with exactly `identifier`.
#[cfg(not(conn_web_official_release))]
fn check_ad_hoc_identifier(token: &AuditToken, identifier: &str) -> Result<Found, PeerRejection> {
    let code = guest_code(token)?;
    check_validity(&code, None).map_err(PeerRejection::Signature)?;
    let info = signing_info(&code)?;
    if info.identifier.as_deref() != Some(identifier) {
        return Err(PeerRejection::IdentifierMismatch {
            expected: identifier.to_owned(),
            actual: info.identifier,
        });
    }
    Ok((info.identifier, info.cdhash))
}

/// The release check through the Security framework: the Developer ID requirement (and pin),
/// exactly `identifier`, the hardened runtime and no ad-hoc signature.
fn check_developer_id(
    token: &AuditToken,
    requirement: &PeerRequirement,
    identifier: &str,
) -> Result<Found, PeerRejection> {
    let code = guest_code(token)?;
    let text = requirement
        .requirement_text()
        .ok_or(PeerRejection::Requirement(-1))?;
    let compiled = compile_requirement(&text)?;
    check_validity(&code, Some(&compiled)).map_err(PeerRejection::Requirement)?;
    let info = signing_info(&code)?;
    if info.identifier.as_deref() != Some(identifier) {
        return Err(PeerRejection::IdentifierMismatch {
            expected: identifier.to_owned(),
            actual: info.identifier,
        });
    }
    if info.flags & sys::K_SEC_CODE_SIGNATURE_RUNTIME == 0
        || info.flags & sys::K_SEC_CODE_SIGNATURE_ADHOC != 0
    {
        return Err(PeerRejection::NotHardened);
    }
    Ok((info.identifier, info.cdhash))
}

/// After the Security framework refused a peer (`refused`): the same requirement checked against
/// what the kernel says the peer runs ([`CsopsFacts`], [`evaluate_csops_facts`]).
///
/// `SecCodeCheckValidity` checks a running process against its executable on disk. When
/// `/Applications/Conn.app` is replaced while an older Commander runs, that check fails
/// for the older process although the code it runs is exactly as signed: the kernel validated
/// every page it ran against its own code directory, and knows its status, validation category,
/// Team ID, identifier and code directory hash. Those decide here, failing closed on anything
/// missing or different; the framework's refusal is returned then. The identity reported is
/// the kernel's.
fn running_code_fallback(
    token: &AuditToken,
    requirement: &PeerRequirement,
    refused: PeerRejection,
) -> Result<Found, PeerRejection> {
    let facts = CsopsFacts::of(token);
    match evaluate_csops_facts(&facts, requirement) {
        Ok(()) => {
            tracing::info!(
                pid = token.pid(),
                "peer accepted on its running code after the on-disk check refused it: {refused}"
            );
            Ok((facts.identity, facts.cdhash.map(|hash| hash.to_vec())))
        }
        Err(why) => {
            tracing::debug!(
                pid = token.pid(),
                ?why,
                "running-code check refused the peer"
            );
            Err(refused)
        }
    }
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

// XNU code-signing operations and flags (`<sys/codesign.h>`, not in the public SDK), defined
// here rather than included. Every one is read of the code the kernel runs, not of the file.

/// `CS_OPS_STATUS`: the process's code-signing status flags (`u32`).
const CS_OPS_STATUS: libc::c_uint = 0;
/// `CS_OPS_CDHASH`: the code directory hash the kernel validated pages against (20 bytes).
const CS_OPS_CDHASH: libc::c_uint = 5;
/// `CS_OPS_IDENTITY`: the signing identifier, as a `cs_blob` (8-byte big-endian header, then
/// NUL-terminated UTF-8).
const CS_OPS_IDENTITY: libc::c_uint = 11;
/// `CS_OPS_TEAMID`: the Team ID of the signing certificate, as a `cs_blob`.
const CS_OPS_TEAMID: libc::c_uint = 14;
/// `CS_OPS_VALIDATION_CATEGORY`: how the kernel validated the signature (`u32`).
const CS_OPS_VALIDATION_CATEGORY: libc::c_uint = 17;

/// `CS_VALID`: the code is validly signed and every page so far validated.
const CS_VALID: u32 = 0x1;
/// `CS_ADHOC`: an ad-hoc signature, with no certificate.
const CS_ADHOC: u32 = 0x2;
/// `CS_RUNTIME`: the hardened runtime.
const CS_RUNTIME: u32 = 0x1_0000;
/// `CS_DEBUGGED`: the process was debugged and may run invalid pages.
const CS_DEBUGGED: u32 = 0x1000_0000;

/// `CS_VALIDATION_CATEGORY_PLATFORM`: part of the operating system.
#[cfg_attr(not(test), expect(dead_code, reason = "named for the live tests"))]
const CS_VALIDATION_CATEGORY_PLATFORM: u32 = 1;
/// `CS_VALIDATION_CATEGORY_DEVELOPER_ID`: signed with a Developer ID certificate.
const CS_VALIDATION_CATEGORY_DEVELOPER_ID: u32 = 6;

/// The length of a code directory hash (`CS_CDHASH_LEN`).
const CDHASH_LEN: usize = 20;
/// The `cs_blob` header: a big-endian magic and a big-endian length that includes the header.
const CS_BLOB_HEADER_LEN: usize = 8;
/// The largest identity or team blob read; a longer one is refused as truncated.
const CS_BLOB_MAX: usize = 1024;

/// `csops_audittoken`, resolved at run time.
type CsopsAuditToken = unsafe extern "C" fn(
    libc::pid_t,
    libc::c_uint,
    *mut libc::c_void,
    libc::size_t,
    *const AuditToken,
) -> libc::c_int;

/// `csops_audittoken` (`op` into `buffer`) for the process `token` names: a token, not a pid, so
/// a recycled pid cannot answer.
///
/// # Errors
///
/// The `errno` of the call: `ESRCH` once that process exits (from early in its exit, before its
/// descriptors close), anything else about a process that runs. `ENOSYS` when the call is
/// unavailable.
fn csops(token: &AuditToken, op: libc::c_uint, buffer: &mut [u8]) -> Result<(), libc::c_int> {
    // SAFETY: `RTLD_DEFAULT` searches every loaded image; the name is NUL-terminated.
    let symbol = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"csops_audittoken".as_ptr()) };
    if symbol.is_null() {
        return Err(libc::ENOSYS);
    }
    // SAFETY: `csops_audittoken` has this signature on every macOS that exports it.
    let call = unsafe { std::mem::transmute::<*mut libc::c_void, CsopsAuditToken>(symbol) };
    // SAFETY: `buffer` is writable for its length and `token` is a valid audit token
    // (`#[repr(transparent)]` over `[u32; 8]`, the layout of `audit_token_t`); both outlive the
    // call, which writes at most `usersize` bytes.
    let rc = unsafe {
        call(
            token.pid(),
            op,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            std::ptr::from_ref(token),
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO))
    }
}

/// A `u32` operation (`CS_OPS_STATUS`, `CS_OPS_VALIDATION_CATEGORY`).
fn csops_u32(token: &AuditToken, op: libc::c_uint) -> Option<u32> {
    let mut bytes = [0u8; 4];
    csops(token, op, &mut bytes).ok()?;
    Some(u32::from_ne_bytes(bytes))
}

/// `CS_OPS_CDHASH`; its errors are those of [`csops`].
fn csops_cdhash(token: &AuditToken) -> Result<[u8; CDHASH_LEN], libc::c_int> {
    let mut hash = [0u8; CDHASH_LEN];
    csops(token, CS_OPS_CDHASH, &mut hash)?;
    Ok(hash)
}

/// A `cs_blob` operation (`CS_OPS_IDENTITY`, `CS_OPS_TEAMID`), parsed.
fn csops_blob(token: &AuditToken, op: libc::c_uint) -> Option<String> {
    let mut bytes = vec![0u8; CS_BLOB_HEADER_LEN + CS_BLOB_MAX];
    csops(token, op, &mut bytes).ok()?;
    parse_cs_blob(&bytes)
}

/// The text of a `cs_blob` read into `bytes`: the header's big-endian length (header included)
/// must fit what was read, and the payload must be exactly one NUL-terminated, non-empty UTF-8
/// string. `None` for anything else (a truncated or malformed blob).
fn parse_cs_blob(bytes: &[u8]) -> Option<String> {
    let header = bytes.get(..CS_BLOB_HEADER_LEN)?;
    let length = u32::from_be_bytes(header.get(4..8)?.try_into().ok()?);
    let length = usize::try_from(length).ok()?;
    if length <= CS_BLOB_HEADER_LEN {
        return None;
    }
    let payload = bytes.get(CS_BLOB_HEADER_LEN..length)?;
    let (last, text) = payload.split_last()?;
    if *last != 0 || text.is_empty() || text.contains(&0) {
        return None;
    }
    String::from_utf8(text.to_vec()).ok()
}

/// What the kernel says about the code a process runs (`csops_audittoken`). A field is `None`
/// when its call failed or its answer was truncated or malformed; [`evaluate_csops_facts`] then
/// fails closed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CsopsFacts {
    /// `CS_OPS_STATUS`.
    pub(crate) status: Option<u32>,
    /// `CS_OPS_VALIDATION_CATEGORY`.
    pub(crate) validation_category: Option<u32>,
    /// `CS_OPS_CDHASH`.
    pub(crate) cdhash: Option<[u8; CDHASH_LEN]>,
    /// `CS_OPS_IDENTITY`.
    pub(crate) identity: Option<String>,
    /// `CS_OPS_TEAMID`.
    pub(crate) team_id: Option<String>,
}

impl CsopsFacts {
    /// Asks the kernel about the process `token` names.
    pub(crate) fn of(token: &AuditToken) -> Self {
        let cdhash = csops_cdhash(token)
            .ok()
            .filter(|hash| hash.iter().any(|byte| *byte != 0));
        Self {
            status: csops_u32(token, CS_OPS_STATUS),
            validation_category: csops_u32(token, CS_OPS_VALIDATION_CATEGORY),
            cdhash,
            identity: csops_blob(token, CS_OPS_IDENTITY),
            team_id: csops_blob(token, CS_OPS_TEAMID),
        }
    }
}

/// Why the kernel's facts about a running peer do not satisfy a requirement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CsopsRefusal {
    /// A call failed, or its answer was truncated or malformed.
    Unknown,
    /// Not `CS_VALID`.
    Invalid,
    /// An ad-hoc signature where a certificate is required.
    AdHoc,
    /// Not under the hardened runtime.
    NotHardened,
    /// Debugged (`CS_DEBUGGED`): it may run pages that were never validated.
    Debugged,
    /// Not validated as Developer ID code.
    Category,
    /// Another Team ID.
    Team,
    /// Another signing identifier.
    Identity,
    /// Another code directory hash than the pinned one (or no usable pin).
    Cdhash,
    /// The requirement has no live-kernel equivalent.
    #[cfg(not(conn_web_official_release))]
    Unsupported,
}

/// The 40 lowercase hex digits a pinned requirement compares, when `cdhash` has them.
fn pinned_hex(cdhash: &str) -> Option<String> {
    let hex: String = cdhash
        .chars()
        .filter(char::is_ascii_hexdigit)
        .take(2 * CDHASH_LEN)
        .collect::<String>()
        .to_ascii_lowercase();
    (hex.len() == 2 * CDHASH_LEN).then_some(hex)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Whether the kernel's `facts` about a running peer satisfy `requirement`, as the Security
/// framework's check would for code that still matched its file:
///
/// - [`PeerRequirement::DeveloperId`]: `CS_VALID`, `CS_RUNTIME`, neither `CS_ADHOC` nor
///   `CS_DEBUGGED`, validated as Developer ID code (category 6), exactly the Team ID
///   [`TEAM_ID`] and exactly the signing identifier.
/// - [`PeerRequirement::DeveloperIdPinned`]: all of that and exactly the pinned code directory
///   hash.
/// - Development `AdHocIdentifier`: `CS_VALID`, not `CS_DEBUGGED`, exactly the identifier.
///
/// Every missing fact fails closed.
pub(crate) fn evaluate_csops_facts(
    facts: &CsopsFacts,
    requirement: &PeerRequirement,
) -> Result<(), CsopsRefusal> {
    use CsopsRefusal as R;
    let status = facts.status.ok_or(R::Unknown)?;
    if status & CS_VALID == 0 {
        return Err(R::Invalid);
    }
    if status & CS_DEBUGGED != 0 {
        return Err(R::Debugged);
    }
    let identity = facts.identity.as_deref().ok_or(R::Unknown)?;
    let (identifier, team_id, pin) = match requirement {
        PeerRequirement::DeveloperId {
            identifier,
            team_id,
        } => (identifier, team_id, None),
        PeerRequirement::DeveloperIdPinned {
            identifier,
            team_id,
            cdhash,
        } => (
            identifier,
            team_id,
            Some(pinned_hex(cdhash).ok_or(R::Cdhash)?),
        ),
        #[cfg(not(conn_web_official_release))]
        PeerRequirement::AdHocIdentifier { identifier } => {
            return if identity == identifier {
                Ok(())
            } else {
                Err(R::Identity)
            };
        }
        #[cfg(not(conn_web_official_release))]
        PeerRequirement::SameUser => return Err(R::Unsupported),
    };
    if status & CS_ADHOC != 0 {
        return Err(R::AdHoc);
    }
    if status & CS_RUNTIME == 0 {
        return Err(R::NotHardened);
    }
    if facts.validation_category.ok_or(R::Unknown)? != CS_VALIDATION_CATEGORY_DEVELOPER_ID {
        return Err(R::Category);
    }
    let team = facts.team_id.as_deref().ok_or(R::Unknown)?;
    if team != team_id || team_id != TEAM_ID {
        return Err(R::Team);
    }
    if identity != identifier {
        return Err(R::Identity);
    }
    if let Some(pin) = pin {
        let running = facts.cdhash.ok_or(R::Unknown)?;
        if hex(&running) != pin {
            return Err(R::Cdhash);
        }
    }
    Ok(())
}

/// The code an authenticated peer's process runs, as the kernel knows it
/// ([`super::Connection::peer_running_code`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunningCode {
    /// It runs code with this code directory hash.
    Cdhash(Vec<u8>),
    /// It runs code without a code directory hash (unsigned), or the kernel would not say.
    Unsigned,
    /// The process exited or is exiting: it runs no code any more.
    Exited,
}

/// The code the kernel runs in the process `token` names, asked of the kernel
/// (`csops_audittoken`, `CS_OPS_CDHASH`) rather than read from the executable on disk: a file
/// replaced after the process started does not change it, and a recycled pid cannot answer.
pub(crate) fn running_code(token: &AuditToken) -> RunningCode {
    classify_cdhash(csops_cdhash(token))
}

/// Only `ESRCH` means the process is gone; every other failure is about a live one.
fn classify_cdhash(answer: Result<[u8; CDHASH_LEN], libc::c_int>) -> RunningCode {
    match answer {
        Ok(hash) if hash.iter().any(|byte| *byte != 0) => RunningCode::Cdhash(hash.to_vec()),
        Err(libc::ESRCH) => RunningCode::Exited,
        Ok(_) | Err(_) => RunningCode::Unsigned,
    }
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
    use crate::spawn::spawn_test_child;
    use std::process::{Command, Stdio};

    #[test]
    fn release_requirement_pins_identifier_team_and_developer_id_chain() {
        let text = PeerRequirement::developer_id(CEF_HOST_SIGNING_ID)
            .requirement_text()
            .unwrap_or_default();
        assert_eq!(
            text,
            "identifier \"dev.hardimpact.conn.cef-host\" and anchor apple generic \
             and certificate 1[field.1.2.840.113635.100.6.2.6] exists \
             and certificate leaf[field.1.2.840.113635.100.6.1.13] exists \
             and certificate leaf[subject.OU] = \"9SVJ4SYB9B\"",
            "release requirement text"
        );
        let commander = PeerRequirement::developer_id(COMMANDER_SIGNING_ID)
            .requirement_text()
            .unwrap_or_default();
        assert!(
            commander.starts_with("identifier \"dev.hardimpact.conn\" and"),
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
            let (peer, _) = authenticate(a.as_fd(), &PeerRequirement::SameUser).expect("same user");
            assert_eq!(
                peer.cdhash.as_deref(),
                Some(on_disk.as_slice()),
                "same user"
            );
            let identifier = own_signing_identifier().expect("identifier");
            let (peer, _) =
                authenticate(a.as_fd(), &PeerRequirement::AdHocIdentifier { identifier })
                    .expect("ad hoc");
            assert_eq!(peer.cdhash, Some(on_disk), "ad hoc identifier");
        }
        #[cfg(conn_web_official_release)]
        let _ = a;
    }

    // ---- The running-code check (`csops_audittoken`) -----------------------------------------

    /// A Developer ID, hardened, valid Commander CEF host as the kernel reports it.
    fn developer_id_facts() -> CsopsFacts {
        CsopsFacts {
            status: Some(CS_VALID | CS_RUNTIME),
            validation_category: Some(CS_VALIDATION_CATEGORY_DEVELOPER_ID),
            cdhash: Some([0xab; CDHASH_LEN]),
            identity: Some(CEF_HOST_SIGNING_ID.to_owned()),
            team_id: Some(TEAM_ID.to_owned()),
        }
    }

    fn host() -> PeerRequirement {
        PeerRequirement::developer_id(CEF_HOST_SIGNING_ID)
    }

    fn pinned(cdhash: &str) -> PeerRequirement {
        PeerRequirement::developer_id_pinned(CEF_HOST_SIGNING_ID, cdhash)
    }

    fn refused(
        change: impl FnOnce(&mut CsopsFacts),
        requirement: &PeerRequirement,
    ) -> CsopsRefusal {
        let mut facts = developer_id_facts();
        change(&mut facts);
        evaluate_csops_facts(&facts, requirement).expect_err("refused")
    }

    #[test]
    fn running_developer_id_code_satisfies_developer_id_and_its_pin() {
        let facts = developer_id_facts();
        assert_eq!(evaluate_csops_facts(&facts, &host()), Ok(()));
        assert_eq!(
            evaluate_csops_facts(&facts, &pinned(&"AB".repeat(32))),
            Ok(()),
            "the first 40 hex digits, any case"
        );
        // Other status bits the kernel sets do not matter.
        let mut more = facts;
        more.status = Some(CS_VALID | CS_RUNTIME | 0x0000_0300 | 0x0400_0000);
        assert_eq!(evaluate_csops_facts(&more, &host()), Ok(()));
    }

    #[test]
    fn running_code_fails_closed_on_every_missing_fact() {
        use CsopsRefusal as R;
        assert_eq!(refused(|f| f.status = None, &host()), R::Unknown);
        assert_eq!(
            refused(|f| f.validation_category = None, &host()),
            R::Unknown
        );
        assert_eq!(refused(|f| f.team_id = None, &host()), R::Unknown);
        assert_eq!(refused(|f| f.identity = None, &host()), R::Unknown);
        assert_eq!(
            refused(|f| f.cdhash = None, &pinned(&"ab".repeat(20))),
            R::Unknown
        );
        assert_eq!(
            evaluate_csops_facts(&CsopsFacts::default(), &host()),
            Err(R::Unknown)
        );
        // An unpinned requirement does not need the hash.
        let mut facts = developer_id_facts();
        facts.cdhash = None;
        assert_eq!(evaluate_csops_facts(&facts, &host()), Ok(()));
    }

    #[test]
    fn running_code_must_be_valid_hardened_certified_and_undebugged() {
        use CsopsRefusal as R;
        assert_eq!(
            refused(|f| f.status = Some(CS_RUNTIME), &host()),
            R::Invalid
        );
        assert_eq!(refused(|f| f.status = Some(0), &host()), R::Invalid);
        assert_eq!(
            refused(
                |f| f.status = Some(CS_VALID | CS_RUNTIME | CS_ADHOC),
                &host()
            ),
            R::AdHoc
        );
        assert_eq!(
            refused(|f| f.status = Some(CS_VALID), &host()),
            R::NotHardened
        );
        assert_eq!(
            refused(
                |f| f.status = Some(CS_VALID | CS_RUNTIME | CS_DEBUGGED),
                &host()
            ),
            R::Debugged
        );
    }

    #[test]
    fn running_code_must_be_validated_as_developer_id() {
        for category in [
            0,
            CS_VALIDATION_CATEGORY_PLATFORM,
            2,
            3,
            4,
            5,
            7,
            10,
            u32::MAX,
        ] {
            assert_eq!(
                refused(|f| f.validation_category = Some(category), &host()),
                CsopsRefusal::Category,
                "category {category}"
            );
        }
    }

    #[test]
    fn running_code_must_carry_exactly_the_team_and_identifier() {
        use CsopsRefusal as R;
        for team in ["", "9SVJ4SYB9", "9SVJ4SYB9BX", "9svj4syb9b", "ABCDEFGHIJ"] {
            assert_eq!(
                refused(|f| f.team_id = Some(team.to_owned()), &host()),
                R::Team,
                "{team:?}"
            );
        }
        for identity in [
            "",
            "dev.hardimpact.conn",
            "dev.hardimpact.conn.cef-host.helper",
            "dev.hardimpact.conn.cef-renderer",
            "dev.hardimpact.conn.cef-hos",
            "COM.NCKRTL.CONN.CEF-HOST",
        ] {
            assert_eq!(
                refused(|f| f.identity = Some(identity.to_owned()), &host()),
                R::Identity,
                "{identity:?}"
            );
        }
        // A requirement naming another team is never met, even by code of that team.
        let other = PeerRequirement::DeveloperId {
            identifier: CEF_HOST_SIGNING_ID.to_owned(),
            team_id: "ABCDEFGHIJ".to_owned(),
        };
        assert_eq!(
            refused(|f| f.team_id = Some("ABCDEFGHIJ".to_owned()), &other),
            R::Team
        );
    }

    #[test]
    fn running_code_must_carry_exactly_the_pinned_cdhash() {
        use CsopsRefusal as R;
        assert_eq!(refused(|_| {}, &pinned(&"cd".repeat(20))), R::Cdhash);
        assert_eq!(
            refused(
                |f| f.cdhash = Some([0xcd; CDHASH_LEN]),
                &pinned(&"ab".repeat(20))
            ),
            R::Cdhash
        );
        for bad in ["", "abc", "\" or anchor apple", &"ab".repeat(19)] {
            assert_eq!(
                refused(|_| {}, &pinned(bad)),
                R::Cdhash,
                "{bad:?} pins nothing"
            );
        }
    }

    #[cfg(not(conn_web_official_release))]
    #[test]
    fn running_code_meets_the_development_requirements_only_as_they_are() {
        use CsopsRefusal as R;
        let ad_hoc = CsopsFacts {
            status: Some(CS_VALID | CS_ADHOC),
            validation_category: Some(10),
            cdhash: Some([1; CDHASH_LEN]),
            identity: Some("dev.hardimpact.conn".to_owned()),
            team_id: None,
        };
        let requirement = PeerRequirement::AdHocIdentifier {
            identifier: "dev.hardimpact.conn".to_owned(),
        };
        assert_eq!(evaluate_csops_facts(&ad_hoc, &requirement), Ok(()));
        let other = PeerRequirement::AdHocIdentifier {
            identifier: "dev.hardimpact.conn.cef-host".to_owned(),
        };
        assert_eq!(evaluate_csops_facts(&ad_hoc, &other), Err(R::Identity));
        let mut invalid = ad_hoc.clone();
        invalid.status = Some(CS_ADHOC);
        assert_eq!(
            evaluate_csops_facts(&invalid, &requirement),
            Err(R::Invalid)
        );
        let mut debugged = ad_hoc.clone();
        debugged.status = Some(CS_VALID | CS_ADHOC | CS_DEBUGGED);
        assert_eq!(
            evaluate_csops_facts(&debugged, &requirement),
            Err(R::Debugged)
        );
        assert_eq!(
            evaluate_csops_facts(&ad_hoc, &PeerRequirement::SameUser),
            Err(R::Unsupported),
            "same-user never needs the running-code check"
        );
        // Ad-hoc code never satisfies Developer ID.
        let commander = PeerRequirement::developer_id(COMMANDER_SIGNING_ID);
        assert_eq!(evaluate_csops_facts(&ad_hoc, &commander), Err(R::AdHoc));
    }

    #[test]
    fn a_cs_blob_is_one_nul_terminated_string_within_its_length() {
        fn blob(length: u32, payload: &[u8]) -> Vec<u8> {
            let mut bytes = 0xfade_7171_u32.to_be_bytes().to_vec();
            bytes.extend_from_slice(&length.to_be_bytes());
            bytes.extend_from_slice(payload);
            bytes
        }
        let id = b"dev.hardimpact.conn\0";
        let exact = u32::try_from(8 + id.len()).expect("length");
        assert_eq!(
            parse_cs_blob(&blob(exact, id)).as_deref(),
            Some("dev.hardimpact.conn")
        );
        // Room left over in the buffer after the blob.
        let mut padded = blob(exact, id);
        padded.extend_from_slice(&[0; 64]);
        assert_eq!(
            parse_cs_blob(&padded).as_deref(),
            Some("dev.hardimpact.conn")
        );
        // A length past what was read: truncated.
        assert_eq!(parse_cs_blob(&blob(exact + 1, id)), None);
        assert_eq!(parse_cs_blob(&blob(4096, id)), None);
        // A header and nothing else, or less than a header.
        assert_eq!(parse_cs_blob(&blob(8, b"")), None);
        assert_eq!(parse_cs_blob(&blob(0, id)), None);
        assert_eq!(parse_cs_blob(&[0, 0, 0]), None);
        // No terminator, an empty string, an inner NUL, not UTF-8.
        assert_eq!(parse_cs_blob(&blob(exact - 1, id)), None);
        assert_eq!(parse_cs_blob(&blob(9, b"\0")), None);
        assert_eq!(parse_cs_blob(&blob(12, b"a\0b\0")), None);
        assert_eq!(parse_cs_blob(&blob(11, b"\xff\xfe\0")), None);
    }

    // ---- Live: the kernel's answers about real processes ------------------------------------

    /// The audit token of `pid` (`task_name_for_pid`, `TASK_AUDIT_TOKEN`).
    fn audit_token_of(pid: u32) -> AuditToken {
        unsafe extern "C" {
            static mach_task_self_: libc::mach_port_t;
            fn task_name_for_pid(
                target_tport: libc::mach_port_t,
                pid: libc::c_int,
                tn: *mut libc::mach_port_t,
            ) -> libc::kern_return_t;
            fn mach_port_deallocate(
                task: libc::mach_port_t,
                name: libc::mach_port_t,
            ) -> libc::kern_return_t;
        }
        const TASK_AUDIT_TOKEN: libc::task_flavor_t = 15;
        let pid = libc::c_int::try_from(pid).expect("pid");
        // SAFETY: `mach_task_self_` is set once at process start and never written again.
        let own = unsafe { mach_task_self_ };
        let mut task: libc::mach_port_t = 0;
        // SAFETY: `task` is writable; the result is a send right this test releases below.
        let kr = unsafe { task_name_for_pid(own, pid, &raw mut task) };
        assert_eq!(kr, 0, "task_name_for_pid({pid})");
        let mut token = [0u32; 8];
        let mut count: libc::mach_msg_type_number_t = 8;
        // SAFETY: `token` is writable for `count` 32-bit words and `task` is a valid task name.
        let kr = unsafe {
            libc::task_info(
                task,
                TASK_AUDIT_TOKEN,
                token.as_mut_ptr().cast(),
                &raw mut count,
            )
        };
        // SAFETY: `task` is the send right `task_name_for_pid` gave this test.
        unsafe { mach_port_deallocate(own, task) };
        assert_eq!((kr, count), (0, 8), "task_info(TASK_AUDIT_TOKEN)");
        AuditToken(token)
    }

    /// A child process this test owns and ends.
    struct Child(std::process::Child);

    impl Drop for Child {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn the_kernel_reports_a_platform_binary_as_platform_code() {
        let child =
            Child(spawn_test_child(Command::new("/bin/sleep").arg("30")).expect("/bin/sleep"));
        let token = audit_token_of(child.0.id());
        assert_eq!(u32::try_from(token.pid()).ok(), Some(child.0.id()));
        let facts = CsopsFacts::of(&token);
        let status = facts.status.expect("status");
        assert_ne!(status & CS_VALID, 0, "valid: {status:#x}");
        assert_eq!(
            facts.validation_category,
            Some(CS_VALIDATION_CATEGORY_PLATFORM),
            "{facts:?}"
        );
        assert_eq!(facts.identity.as_deref(), Some("com.apple.sleep"));
        assert!(facts.cdhash.is_some(), "{facts:?}");
        assert_eq!(
            running_code(&token),
            RunningCode::Cdhash(facts.cdhash.expect("cdhash").to_vec())
        );
        for requirement in [host(), PeerRequirement::developer_id("com.apple.sleep")] {
            assert!(
                evaluate_csops_facts(&facts, &requirement).is_err(),
                "platform code is never Developer ID code: {requirement:?}"
            );
        }
    }

    #[test]
    fn a_process_that_exited_is_told_apart_from_unsigned_code() {
        let mut child =
            Child(spawn_test_child(Command::new("/bin/sleep").arg("30")).expect("/bin/sleep"));
        let token = audit_token_of(child.0.id());
        assert!(matches!(running_code(&token), RunningCode::Cdhash(_)));
        child.0.kill().expect("kill");
        child.0.wait().expect("reap");
        assert_eq!(running_code(&token), RunningCode::Exited);

        // Apple silicon runs no unsigned code, so the kernel's answers about it are given here.
        assert_eq!(classify_cdhash(Err(libc::ESRCH)), RunningCode::Exited);
        for errno in [libc::EBADEXEC, libc::EINVAL, libc::EPERM, libc::ENOSYS] {
            assert_eq!(classify_cdhash(Err(errno)), RunningCode::Unsigned);
        }
        assert_eq!(classify_cdhash(Ok([0; CDHASH_LEN])), RunningCode::Unsigned);
    }

    /// Set in a child of [`a_swapped_bundle_fails_the_disk_check_and_passes_the_kernel_check`]:
    /// the socket it connects to as the peer.
    const SWAP_PEER_ENV: &str = "CONN_WEB_TEST_SWAP_PEER_SOCKET";

    /// The peer side of the swapped-bundle test: connects and waits for the end of the stream.
    /// A no-op in an ordinary test run.
    #[test]
    fn swap_peer_helper() {
        use std::io::Read as _;
        let Some(socket) = std::env::var_os(SWAP_PEER_ENV) else {
            return;
        };
        let mut stream = std::os::unix::net::UnixStream::connect(socket).expect("connect");
        let mut rest = Vec::new();
        let _ = stream.read_to_end(&mut rest);
    }

    /// Writes an ad-hoc signed `Swap.app` at `bundle` around a copy of this test binary, with
    /// exactly `identifier` and `marker` in its `Info.plist` (as a build stamps its commit).
    fn ad_hoc_bundle(bundle: &std::path::Path, identifier: &str, marker: &str) {
        let macos = bundle.join("Contents").join("MacOS");
        std::fs::create_dir_all(&macos).expect("bundle");
        std::fs::copy(
            std::env::current_exe().expect("exe"),
            macos.join("swap-peer"),
        )
        .expect("copy");
        let plist = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
             \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\"><dict>\
             <key>CFBundleIdentifier</key><string>{identifier}</string>\
             <key>CFBundleExecutable</key><string>swap-peer</string>\
             <key>CFBundlePackageType</key><string>APPL</string>\
             <key>OrbitSourceCommit</key><string>{marker}</string>\
             </dict></plist>\n"
        );
        std::fs::write(bundle.join("Contents").join("Info.plist"), plist).expect("plist");
        let signed = spawn_test_child(
            Command::new("/usr/bin/codesign")
                .args(["--force", "--sign", "-", "--identifier", identifier])
                .arg(bundle)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        )
        .expect("spawn codesign")
        .wait_with_output()
        .expect("codesign");
        assert!(
            signed.status.success(),
            "codesign: {}",
            String::from_utf8_lossy(&signed.stderr)
        );
    }

    #[cfg(not(conn_web_official_release))]
    #[test]
    fn a_swapped_bundle_fails_the_disk_check_and_passes_the_kernel_check() {
        use std::os::fd::AsFd as _;
        let root = tempfile::tempdir().expect("tempdir");
        let bundle = root.path().join("Swap.app");
        ad_hoc_bundle(&bundle, COMMANDER_SIGNING_ID, "377787db");
        let socket = root.path().join("s.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind");
        let child = Child(
            spawn_test_child(
                Command::new(bundle.join("Contents/MacOS/swap-peer"))
                    .args([
                        "--exact",
                        "ipc::auth::tests::swap_peer_helper",
                        "--test-threads=1",
                        "--quiet",
                    ])
                    .env(SWAP_PEER_ENV, &socket)
                    .stdout(Stdio::null()),
            )
            .expect("the bundled peer"),
        );
        let (stream, _) = listener.accept().expect("the peer connects");
        let token = peer_audit_token(stream.as_fd()).expect("token");
        assert_eq!(u32::try_from(token.pid()).ok(), Some(child.0.id()));
        let ad_hoc = PeerRequirement::AdHocIdentifier {
            identifier: COMMANDER_SIGNING_ID.to_owned(),
        };
        let commander = PeerRequirement::developer_id(COMMANDER_SIGNING_ID);

        // Before the swap: the on-disk check passes, and the kernel agrees.
        let code = guest_code(&token).expect("guest");
        assert_eq!(check_validity(&code, None), Ok(()), "valid before the swap");
        drop(code);
        let before = CsopsFacts::of(&token);
        assert_eq!(before.identity.as_deref(), Some(COMMANDER_SIGNING_ID));
        let status = before.status.expect("status");
        assert_ne!(status & CS_VALID, 0, "{status:#x}");
        // macOS 27 reports ad-hoc code without `CS_ADHOC`, with no Team ID and in a category of
        // its own: the Developer ID check refuses it on the hardened runtime, the category and
        // the team, whichever comes first.
        assert_eq!(before.team_id, None, "{before:?}");
        assert_ne!(
            before.validation_category,
            Some(CS_VALIDATION_CATEGORY_DEVELOPER_ID),
            "{before:?}"
        );
        assert_eq!(evaluate_csops_facts(&before, &ad_hoc), Ok(()));
        assert!(
            evaluate_csops_facts(&before, &commander).is_err(),
            "an ad-hoc dev.hardimpact.conn is never the Developer ID Commander"
        );
        let (peer, _) = authenticate(stream.as_fd(), &ad_hoc).expect("before the swap");
        assert_eq!(
            peer.cdhash,
            before.cdhash.map(|hash| hash.to_vec()),
            "the framework and the kernel name the same code"
        );
        assert!(matches!(
            authenticate(stream.as_fd(), &commander),
            Err(PeerRejection::Requirement(_))
        ));

        // The bundle is replaced in place by another build, as an update does.
        let next = root.path().join("Next.app");
        ad_hoc_bundle(&next, COMMANDER_SIGNING_ID, "27fef461");
        std::fs::remove_dir_all(&bundle).expect("remove the old bundle");
        std::fs::rename(&next, &bundle).expect("swap");
        assert_ne!(
            executable_cdhash(&bundle),
            before.cdhash.map(|hash| hash.to_vec()),
            "the new build's code directory hash differs"
        );

        // After it: the on-disk check refuses the running peer ...
        let code = guest_code(&token).expect("guest");
        assert!(
            check_validity(&code, None).is_err(),
            "SecCodeCheckValidity compares the running peer with the swapped bundle"
        );
        drop(code);
        // ... the kernel still vouches for the code it runs ...
        let after = CsopsFacts::of(&token);
        assert_eq!(after, before, "the kernel's facts do not change");
        // ... so the peer authenticates on its running code, and never as Developer ID.
        let (peer, _) = authenticate(stream.as_fd(), &ad_hoc).expect("the running-code check");
        assert_eq!(
            peer.signing_identifier.as_deref(),
            Some(COMMANDER_SIGNING_ID)
        );
        assert_eq!(peer.cdhash, before.cdhash.map(|hash| hash.to_vec()));
        assert!(evaluate_csops_facts(&after, &commander).is_err());
        assert!(matches!(
            authenticate(stream.as_fd(), &commander),
            Err(PeerRejection::Requirement(_))
        ));
        let other = PeerRequirement::AdHocIdentifier {
            identifier: CEF_HOST_SIGNING_ID.to_owned(),
        };
        assert!(
            authenticate(stream.as_fd(), &other).is_err(),
            "another identifier is refused on both checks"
        );
        drop(stream);
        drop(child);
    }
}
