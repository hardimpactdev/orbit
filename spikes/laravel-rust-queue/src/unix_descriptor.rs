//! Receive a single close-on-exec descriptor from the owner of the private Unix listener.

use std::{
    io::{self, IoSliceMut},
    mem::{size_of, zeroed},
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
};

use tokio::{io::Interest, net::UnixStream};

pub(crate) fn owner() -> u32 {
    // The listener and its clients run under the same effective account.
    unsafe { libc::geteuid() }
}

pub(crate) async fn receive(stream: &UnixStream) -> io::Result<OwnedFd> {
    if stream.peer_cred()?.uid() != owner() {
        return Err(invalid());
    }
    loop {
        stream.readable().await?;
        match stream.try_io(Interest::READABLE, || receive_now(stream.as_raw_fd())) {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
            result => return result,
        }
    }
}

fn receive_now(socket: RawFd) -> io::Result<OwnedFd> {
    let mut tag = [0_u8];
    let mut data = IoSliceMut::new(&mut tag);
    // Native alignment for cmsghdr and room to close extra descriptors on malformed requests.
    let mut ancillary = [0_usize; 8];
    let mut header: libc::msghdr = unsafe { zeroed() };
    let mut iovec = libc::iovec {
        iov_base: data.as_mut_ptr().cast(),
        iov_len: data.len(),
    };
    header.msg_iov = &raw mut iovec;
    header.msg_iovlen = 1;
    header.msg_control = ancillary.as_mut_ptr().cast();
    // The control length fields are size_t on glibc and socklen_t on musl.
    header.msg_controllen = size_of_val(&ancillary) as libc::socklen_t as _;

    // recvmsg populates the aligned ancillary array. All returned rights are owned even on refusal.
    let read = unsafe { libc::recvmsg(socket, &raw mut header, libc::MSG_CMSG_CLOEXEC) };
    if read < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut descriptors = Vec::new();
    let mut unsupported = false;
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&raw const header);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let size = ((*cmsg).cmsg_len as u64 - u64::from(libc::CMSG_LEN(0))) as usize;
                let rights = libc::CMSG_DATA(cmsg).cast::<RawFd>();
                for index in 0..size / size_of::<RawFd>() {
                    descriptors.push(OwnedFd::from_raw_fd(*rights.add(index)));
                }
            } else {
                unsupported = true;
            }
            cmsg = libc::CMSG_NXTHDR(&raw const header, cmsg);
        }
    }
    if read != 1
        || tag != *b"L"
        || unsupported
        || header.msg_flags & libc::MSG_CTRUNC != 0
        || descriptors.len() != 1
    {
        return Err(invalid());
    }
    descriptors.pop().ok_or_else(invalid)
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid private descriptor exchange",
    )
}
