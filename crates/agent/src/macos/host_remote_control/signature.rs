//! Bind the Developer ID requirement to the kernel's connect-time process identity.
use std::{os::fd::AsRawFd, ptr};

use core_foundation::{
    base::{CFType, CFTypeRef, TCFType},
    data::CFData,
    dictionary::CFDictionary,
    number::CFNumber,
    string::CFString,
};
use orbit_proto::macos_signing::ApprovedBundle;
use tokio::net::UnixStream;

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    static kSecGuestAttributeAudit: CFTypeRef;
    static kSecGuestAttributePid: CFTypeRef;
    fn SecCodeCopyGuestWithAttributes(
        host: CFTypeRef,
        attributes: CFTypeRef,
        flags: u32,
        guest: *mut CFTypeRef,
    ) -> i32;
    fn SecRequirementCreateWithString(
        text: CFTypeRef,
        flags: u32,
        requirement: *mut CFTypeRef,
    ) -> i32;
    fn SecCodeCheckValidity(code: CFTypeRef, flags: u32, requirement: CFTypeRef) -> i32;
}

pub(super) fn signed(stream: &UnixStream, team: &str) -> bool {
    let mut token = [0u8; 32]; // Darwin audit_token_t, eight u32 words.
    let mut len = token.len() as libc::socklen_t;
    // SAFETY: the live socket and writable buffer have the supplied length.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERTOKEN,
            token.as_mut_ptr().cast(),
            &raw mut len,
        )
    };
    if result != 0 || len as usize != token.len() {
        return false;
    }
    // SAFETY: Security exports this immutable CFString for the life of the program.
    let key = unsafe { CFType::wrap_under_get_rule(kSecGuestAttributeAudit) };
    meets(
        key,
        CFData::from_buffer(&token).as_CFType(),
        &ApprovedBundle::RemoteControl.designated_requirement(team),
    )
}

/// Whether the running process `pid` has a valid signature that meets `requirement`.
pub(crate) fn process_meets(pid: i32, requirement: &str) -> bool {
    // SAFETY: Security exports this immutable CFString for the life of the program.
    let key = unsafe { CFType::wrap_under_get_rule(kSecGuestAttributePid) };
    meets(key, CFNumber::from(pid).as_CFType(), requirement)
}

/// Whether the process that `key` and `value` select has a valid signature that meets `requirement`.
fn meets(key: CFType, value: CFType, requirement: &str) -> bool {
    let attributes = CFDictionary::from_CFType_pairs(&[(key, value)]);
    let mut code = ptr::null();
    // SAFETY: null selects the system host. The dictionary is live and the output is writable.
    if unsafe {
        SecCodeCopyGuestWithAttributes(ptr::null(), attributes.as_CFTypeRef(), 0, &raw mut code)
    } != 0
        || code.is_null()
    {
        return false;
    }
    // SAFETY: successful Copy returns a retained non-null SecCode.
    let code = unsafe { CFType::wrap_under_create_rule(code) };
    let text = CFString::new(requirement);
    let mut requirement = ptr::null();
    // SAFETY: text is a live CFString and the requirement output is writable.
    if unsafe { SecRequirementCreateWithString(text.as_CFTypeRef(), 0, &raw mut requirement) } != 0
        || requirement.is_null()
    {
        return false;
    }
    // SAFETY: successful Create returns a retained non-null SecRequirement.
    let requirement = unsafe { CFType::wrap_under_create_rule(requirement) };
    // SAFETY: both owned CF objects live through the synchronous validity check.
    unsafe { SecCodeCheckValidity(code.as_CFTypeRef(), 0, requirement.as_CFTypeRef()) == 0 }
}
