//! Raw CoreFoundation and Security framework declarations for peer authentication.
//!
//! Only the handful of calls `auth.rs` needs. Every returned object is owned through [`CfOwned`],
//! which releases it exactly once.

use std::ffi::{c_char, c_void};

pub(super) type CFTypeRef = *const c_void;
pub(super) type CFIndex = isize;
pub(super) type OSStatus = i32;

pub(super) const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
pub(super) const K_CF_NUMBER_SINT64_TYPE: CFIndex = 4;

/// `kSecCSDefaultFlags`.
pub(super) const K_SEC_CS_DEFAULT_FLAGS: u32 = 0;
/// `kSecCSSigningInformation`: include the signature's identifier and flags.
pub(super) const K_SEC_CS_SIGNING_INFORMATION: u32 = 1 << 1;
/// `kSecCodeSignatureAdhoc` (`CS_ADHOC`).
pub(super) const K_SEC_CODE_SIGNATURE_ADHOC: u64 = 0x0002;
/// `kSecCodeSignatureRuntime` (`CS_RUNTIME`): the hardened runtime.
pub(super) const K_SEC_CODE_SIGNATURE_RUNTIME: u64 = 0x0001_0000;

/// `CFDictionaryKeyCallBacks`: six pointer-sized fields. Only its address is used.
#[repr(C)]
pub(super) struct CFDictionaryKeyCallBacks([usize; 6]);
/// `CFDictionaryValueCallBacks`: five pointer-sized fields. Only its address is used.
#[repr(C)]
pub(super) struct CFDictionaryValueCallBacks([usize; 5]);

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    pub(super) static kCFTypeDictionaryKeyCallBacks: CFDictionaryKeyCallBacks;
    pub(super) static kCFTypeDictionaryValueCallBacks: CFDictionaryValueCallBacks;

    pub(super) fn CFRelease(cf: CFTypeRef);
    pub(super) fn CFGetTypeID(cf: CFTypeRef) -> usize;
    pub(super) fn CFStringGetTypeID() -> usize;
    pub(super) fn CFNumberGetTypeID() -> usize;
    pub(super) fn CFDataGetTypeID() -> usize;
    pub(super) fn CFDataGetLength(data: CFTypeRef) -> CFIndex;
    pub(super) fn CFDataGetBytePtr(data: CFTypeRef) -> *const u8;
    pub(super) fn CFURLCreateFromFileSystemRepresentation(
        allocator: CFTypeRef,
        path: *const u8,
        length: CFIndex,
        is_directory: u8,
    ) -> CFTypeRef;
    pub(super) fn CFDataCreate(
        allocator: CFTypeRef,
        bytes: *const u8,
        length: CFIndex,
    ) -> CFTypeRef;
    pub(super) fn CFDictionaryCreate(
        allocator: CFTypeRef,
        keys: *const CFTypeRef,
        values: *const CFTypeRef,
        count: CFIndex,
        key_callbacks: *const CFDictionaryKeyCallBacks,
        value_callbacks: *const CFDictionaryValueCallBacks,
    ) -> CFTypeRef;
    pub(super) fn CFDictionaryGetValue(dict: CFTypeRef, key: CFTypeRef) -> CFTypeRef;
    pub(super) fn CFStringCreateWithBytes(
        allocator: CFTypeRef,
        bytes: *const u8,
        count: CFIndex,
        encoding: u32,
        is_external: u8,
    ) -> CFTypeRef;
    pub(super) fn CFStringGetLength(string: CFTypeRef) -> CFIndex;
    pub(super) fn CFStringGetMaximumSizeForEncoding(length: CFIndex, encoding: u32) -> CFIndex;
    pub(super) fn CFStringGetCString(
        string: CFTypeRef,
        buffer: *mut c_char,
        size: CFIndex,
        encoding: u32,
    ) -> u8;
    pub(super) fn CFNumberGetValue(number: CFTypeRef, kind: CFIndex, value: *mut c_void) -> u8;
}

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    pub(super) static kSecGuestAttributeAudit: CFTypeRef;
    pub(super) static kSecCodeInfoIdentifier: CFTypeRef;
    pub(super) static kSecCodeInfoFlags: CFTypeRef;
    pub(super) static kSecCodeInfoUnique: CFTypeRef;

    pub(super) fn SecStaticCodeCreateWithPath(
        path: CFTypeRef,
        flags: u32,
        code: *mut CFTypeRef,
    ) -> OSStatus;

    pub(super) fn SecCodeCopySelf(flags: u32, code: *mut CFTypeRef) -> OSStatus;
    pub(super) fn SecCodeCopyGuestWithAttributes(
        host: CFTypeRef,
        attributes: CFTypeRef,
        flags: u32,
        guest: *mut CFTypeRef,
    ) -> OSStatus;
    pub(super) fn SecCodeCheckValidity(
        code: CFTypeRef,
        flags: u32,
        requirement: CFTypeRef,
    ) -> OSStatus;
    pub(super) fn SecRequirementCreateWithString(
        text: CFTypeRef,
        flags: u32,
        requirement: *mut CFTypeRef,
    ) -> OSStatus;
    pub(super) fn SecCodeCopySigningInformation(
        code: CFTypeRef,
        flags: u32,
        information: *mut CFTypeRef,
    ) -> OSStatus;
}

/// An owned CoreFoundation object, released on drop.
#[derive(Debug)]
pub(super) struct CfOwned(CFTypeRef);

impl CfOwned {
    /// Takes ownership of `object` (a +1 reference from a `Create`/`Copy` call), or `None` for
    /// null.
    pub(super) fn new(object: CFTypeRef) -> Option<Self> {
        (!object.is_null()).then_some(Self(object))
    }

    pub(super) fn as_ptr(&self) -> CFTypeRef {
        self.0
    }
}

impl Drop for CfOwned {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a non-null +1 reference this value owns; it is released once here.
        unsafe { CFRelease(self.0) };
    }
}

/// A new `CFString` holding `text`.
pub(super) fn cf_string(text: &str) -> Option<CfOwned> {
    let length = CFIndex::try_from(text.len()).ok()?;
    // SAFETY: `text` is valid for `length` bytes of UTF-8 for the duration of the call; a null
    // allocator selects the default allocator. The result is a +1 reference or null.
    CfOwned::new(unsafe {
        CFStringCreateWithBytes(
            std::ptr::null(),
            text.as_ptr(),
            length,
            K_CF_STRING_ENCODING_UTF8,
            0,
        )
    })
}

/// The UTF-8 contents of `string`, when it is a `CFString`.
///
/// # Safety
///
/// `string` must be null or a valid CoreFoundation object for the duration of the call.
pub(super) unsafe fn string_value(string: CFTypeRef) -> Option<String> {
    if string.is_null() {
        return None;
    }
    // SAFETY: the caller guarantees `string` is a valid CF object; type ids are plain queries.
    if unsafe { CFGetTypeID(string) != CFStringGetTypeID() } {
        return None;
    }
    // SAFETY: `string` is a valid `CFString` (checked above).
    let length = unsafe { CFStringGetLength(string) };
    // SAFETY: pure arithmetic query.
    let capacity = unsafe { CFStringGetMaximumSizeForEncoding(length, K_CF_STRING_ENCODING_UTF8) };
    let capacity = usize::try_from(capacity).ok()?.checked_add(1)?;
    let mut buffer = vec![0u8; capacity];
    // SAFETY: `buffer` is writable for `capacity` bytes, the size passed; the call writes a
    // NUL-terminated string no longer than that.
    let ok = unsafe {
        CFStringGetCString(
            string,
            buffer.as_mut_ptr().cast(),
            CFIndex::try_from(capacity).ok()?,
            K_CF_STRING_ENCODING_UTF8,
        )
    };
    if ok == 0 {
        return None;
    }
    let end = buffer.iter().position(|byte| *byte == 0)?;
    buffer.truncate(end);
    String::from_utf8(buffer).ok()
}

/// The value of `number`, when it is a `CFNumber` that fits an `i64`.
///
/// # Safety
///
/// `number` must be null or a valid CoreFoundation object for the duration of the call.
pub(super) unsafe fn number_value(number: CFTypeRef) -> Option<i64> {
    if number.is_null() {
        return None;
    }
    // SAFETY: the caller guarantees `number` is a valid CF object; type ids are plain queries.
    if unsafe { CFGetTypeID(number) != CFNumberGetTypeID() } {
        return None;
    }
    let mut value: i64 = 0;
    // SAFETY: `number` is a valid `CFNumber` (checked above) and `value` is a writable `i64`, the
    // size `kCFNumberSInt64Type` writes.
    let ok = unsafe {
        CFNumberGetValue(
            number,
            K_CF_NUMBER_SINT64_TYPE,
            (&raw mut value).cast::<c_void>(),
        )
    };
    (ok != 0).then_some(value)
}

/// A copy of the bytes of `data`, when it is a `CFData`.
///
/// # Safety
///
/// `data` must be null or a valid CoreFoundation object for the duration of the call.
pub(super) unsafe fn data_value(data: CFTypeRef) -> Option<Vec<u8>> {
    if data.is_null() {
        return None;
    }
    // SAFETY: the caller guarantees `data` is a valid CF object; type ids are plain queries.
    if unsafe { CFGetTypeID(data) != CFDataGetTypeID() } {
        return None;
    }
    // SAFETY: `data` is a valid `CFData` (checked above).
    let length = usize::try_from(unsafe { CFDataGetLength(data) }).ok()?;
    if length == 0 {
        return Some(Vec::new());
    }
    // SAFETY: `data` is a valid `CFData`; its byte pointer is valid for `length` bytes while
    // `data` lives, which spans this copy.
    let bytes = unsafe { std::slice::from_raw_parts(CFDataGetBytePtr(data), length) };
    Some(bytes.to_vec())
}
