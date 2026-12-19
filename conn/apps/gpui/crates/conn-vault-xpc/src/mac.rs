//! FFI to the Swift shim (`swift/Shim.swift`). This is the crate's only `unsafe` code.
//!
//! Ownership across the boundary:
//!
//! - `start` boxes a [`oneshot::Sender`] and passes it as the call's context. The shim runs
//!   [`settle`] exactly once for every call it starts (with the reply, an error, or `cancelled`),
//!   and `settle` takes the box back. Nothing else touches the context.
//! - The shim returns a retained handle. [`Exchange`]'s `Drop` cancels the call (a no-op once it
//!   has settled) and then releases the handle, so the call always settles and frees its
//!   sessions, however the future ends.

use std::ffi::c_void;
use std::future::Future;
use std::pin::Pin;
use std::ptr::{self, NonNull};
use std::task::{Context, Poll};

use tokio::sync::oneshot;

use crate::{Error, PeerPin, Target};

type Reply = Result<Vec<u8>, Error>;
type Callback = unsafe extern "C" fn(*mut c_void, i32, *const u8, usize);

const STATUS_OK: i32 = 0;
const STATUS_UNAVAILABLE: i32 = 1;
const STATUS_REFUSED: i32 = 2;

unsafe extern "C" {
    fn conn_vault_xpc_start(
        payload: *const u8,
        length: usize,
        fixture: *const c_void,
        discovery_pin: i32,
        endpoint_pin: i32,
        context: *mut c_void,
        callback: Callback,
    ) -> *mut c_void;
    fn conn_vault_xpc_cancel(handle: *mut c_void);
    fn conn_vault_xpc_release(handle: *mut c_void);
    fn conn_vault_xpc_trusts_development_vault() -> bool;
}

pub(crate) fn trusts_development_vault() -> bool {
    // SAFETY: takes nothing; reads this process's own code signature once.
    unsafe { conn_vault_xpc_trusts_development_vault() }
}

const fn pin_code(pin: PeerPin) -> i32 {
    match pin {
        PeerPin::Vault => 0,
        PeerPin::Current => 1,
    }
}

/// One call into the shim.
#[derive(Debug)]
pub(crate) struct Exchange {
    handle: Option<NonNull<c_void>>,
    reply: oneshot::Receiver<Reply>,
}

// SAFETY: the handle is a retained Swift `VaultCall`. Its state sits behind an unfair lock and its
// sessions run on their own dispatch queue, so `cancel` and `release` may come from any thread.
unsafe impl Send for Exchange {}

pub(crate) fn start(payload: &[u8], target: &Target) -> Exchange {
    let (sender, reply) = oneshot::channel::<Reply>();
    let context = Box::into_raw(Box::new(sender)).cast::<c_void>();
    let (fixture, discovery, endpoint) = match target {
        Target::Service => (ptr::null(), PeerPin::Vault, PeerPin::Vault),
        #[cfg(feature = "fixture")]
        Target::Fixture {
            fixture,
            discovery,
            endpoint,
        } => (fixture.as_ptr(), *discovery, *endpoint),
    };
    // SAFETY: `payload` is valid for `payload.len()` bytes for the duration of the call (the shim
    // copies it before returning). `fixture` is null or a live fixture kept alive by `target`
    // (the shim retains it for the call). `context` is the box above, which only `settle` frees.
    let handle = unsafe {
        conn_vault_xpc_start(
            payload.as_ptr(),
            payload.len(),
            fixture,
            pin_code(discovery),
            pin_code(endpoint),
            context,
            settle,
        )
    };
    Exchange {
        handle: NonNull::new(handle),
        reply,
    }
}

/// The shim's completion callback. Runs exactly once per call, on any thread.
unsafe extern "C" fn settle(context: *mut c_void, status: i32, bytes: *const u8, length: usize) {
    if context.is_null() {
        return;
    }
    // SAFETY: `context` came from `Box::into_raw` in `start`, and the shim calls `settle` once
    // per call, so this is the only place that reclaims it.
    let sender = unsafe { Box::from_raw(context.cast::<oneshot::Sender<Reply>>()) };
    let outcome = match status {
        STATUS_OK if !bytes.is_null() && length > 0 => {
            // SAFETY: the shim passes the reply's bytes, valid for `length` bytes during this
            // callback; they are copied before it returns.
            Ok(unsafe { std::slice::from_raw_parts(bytes, length) }.to_vec())
        }
        STATUS_UNAVAILABLE => Err(Error::Unavailable),
        STATUS_REFUSED => Err(Error::Refused),
        _ => Err(Error::Interrupted),
    };
    // The receiver is gone when the caller dropped the exchange; the outcome is then moot.
    let _ = sender.send(outcome);
}

impl Future for Exchange {
    type Output = Reply;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Reply> {
        Pin::new(&mut self.reply)
            .poll(cx)
            .map(|outcome| outcome.unwrap_or(Err(Error::Interrupted)))
    }
}

impl Drop for Exchange {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            // SAFETY: `handle` is the retained call from `conn_vault_xpc_start`, released only
            // here. Cancelling a settled call does nothing.
            unsafe {
                conn_vault_xpc_cancel(handle.as_ptr());
                conn_vault_xpc_release(handle.as_ptr());
            }
        }
    }
}
