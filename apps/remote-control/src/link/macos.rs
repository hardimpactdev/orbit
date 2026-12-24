//! macOS guest transport and primary address notifications.

use std::{
    io,
    net::Ipv4Addr,
    os::fd::{AsRawFd, OwnedFd},
};

use core_foundation::{
    array::CFArray,
    base::{CFType, TCFType},
    dictionary::CFDictionary,
    runloop::{CFRunLoop, kCFRunLoopDefaultMode},
    string::CFString,
};
use socket2::{Domain, Socket, Type};
use system_configuration::dynamic_store::{
    SCDynamicStore, SCDynamicStoreBuilder, SCDynamicStoreCallBackContext,
};
use tokio::{
    net::UnixStream,
    sync::{oneshot, watch},
};

use super::Status;

pub(super) async fn connect() -> io::Result<UnixStream> {
    let socket = Socket::new(Domain::from(libc::AF_VSOCK), Type::STREAM, None)?;
    socket.set_nonblocking(true)?;
    let address = libc::sockaddr_vm {
        svm_len: size_of::<libc::sockaddr_vm>() as u8,
        svm_family: libc::AF_VSOCK as _,
        svm_reserved1: 0,
        svm_port: orbit_proto::vm_link::VSOCK_PORT,
        svm_cid: libc::VMADDR_CID_HOST,
    };
    // SAFETY: socket owns a live AF_VSOCK fd and address is the matching Darwin sockaddr.
    let result = unsafe {
        libc::connect(
            socket.as_raw_fd(),
            std::ptr::from_ref(&address).cast(),
            address.svm_len.into(),
        )
    };
    if result < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(error);
        }
    }
    // Only the connect needs a vsock address. Tokio can drive the stream fd with kqueue.
    let stream = UnixStream::from_std(OwnedFd::from(socket).into())?;
    if result < 0 {
        stream.writable().await?;
        if let Some(error) = stream.take_error()? {
            return Err(error);
        }
    }
    Ok(stream)
}

const GLOBAL: &str = "State:/Network/Global/IPv4";

fn property(store: &SCDynamicStore, key: &str, name: &str) -> Option<CFType> {
    let dictionary = store.get(key)?.downcast_into::<CFDictionary>()?;
    let name = CFString::new(name);
    let value = dictionary.find(name.as_CFTypeRef())?;
    // SAFETY: values in this property list are CF objects retained by dictionary until wrapped.
    Some(unsafe { CFType::wrap_under_get_rule(*value) })
}

fn primary_ipv4(store: &SCDynamicStore) -> Option<Ipv4Addr> {
    let interface = property(store, GLOBAL, "PrimaryInterface")?.downcast_into::<CFString>()?;
    let key = format!("State:/Network/Interface/{interface}/IPv4");
    let addresses = property(store, &key, "Addresses")?.downcast_into::<CFArray>()?;
    let first = addresses.get(0)?;
    // SAFETY: the property list array holds this CF object alive while it is retained.
    let address = unsafe { CFType::wrap_under_get_rule(*first) }.downcast_into::<CFString>()?;
    address.to_string().parse().ok()
}

pub(super) struct Network(CFRunLoop);

impl Drop for Network {
    fn drop(&mut self) {
        self.0.stop();
    }
}

/// Subscribe before reading the initial address, on a dedicated Core Foundation run loop.
pub(super) async fn watch_ipv4(tx: watch::Sender<Status>) -> Option<Network> {
    let (started, ready) = oneshot::channel();
    let thread = std::thread::Builder::new()
        .name("primary-ipv4".into())
        .spawn(move || {
            let store = SCDynamicStoreBuilder::new("Orbit Remote Control")
                .callback_context(SCDynamicStoreCallBackContext {
                    info: tx.clone(),
                    callout: |store, _, tx| {
                        let ip = primary_ipv4(&store);
                        tx.send_modify(|s| s.ip = ip);
                    },
                })
                .build();
            let keys = CFArray::from_CFTypes(&[CFString::from(GLOBAL)]);
            let patterns =
                CFArray::from_CFTypes(&[CFString::from("State:/Network/Interface/.*/IPv4")]);
            if !store.set_notification_keys(&keys, &patterns) {
                return;
            }
            let source = store.create_run_loop_source();
            let run_loop = CFRunLoop::get_current();
            // SAFETY: Core Foundation exports this immutable mode for the lifetime of the process.
            run_loop.add_source(&source, unsafe { kCFRunLoopDefaultMode });
            let ip = primary_ipv4(&store);
            tx.send_modify(|s| s.ip = ip);
            if started.send(Network(run_loop)).is_ok() {
                CFRunLoop::run_current();
            }
        });
    if thread.is_ok()
        && let Ok(network) = ready.await
    {
        return Some(network);
    }
    crate::log!("remote-control: cannot watch the primary IPv4 address");
    None
}
