//! A minimal netlink message writer and reader: just what the `nf_tables` and generic netlink requests of this crate use.
//!
//! It follows the kernel UAPI headers `linux/netlink.h` (`nlmsghdr`, `nlattr`, `NLMSG_*`, `NLM_F_*`, `NLA_F_NESTED`),
//! `linux/netfilter/nfnetlink.h` (`nfgenmsg`) and `linux/genetlink.h` (`genlmsghdr`). Written for Orbit (MIT); no code
//! from any GPL library is copied.
//!
//! Headers and attribute headers are in host byte order and every attribute is padded to 4 bytes. The byte order of an
//! attribute's value is the protocol's choice: `nf_tables` numbers are big-endian, generic netlink numbers are host order.

/// `NLMSG_ERROR`: an error or an acknowledgement.
pub const NLMSG_ERROR: u16 = 2;
/// `NLMSG_DONE`: the end of a dump.
pub const NLMSG_DONE: u16 = 3;
/// `NLM_F_REQUEST`.
pub const F_REQUEST: u16 = 0x1;
/// `NLM_F_ACK`.
pub const F_ACK: u16 = 0x4;
/// `NLM_F_DUMP_INTR`: a dump was interrupted by a concurrent kernel change.
pub const F_DUMP_INTR: u16 = 0x10;
/// `NLM_F_DUMP` (`NLM_F_ROOT | NLM_F_MATCH`).
pub const F_DUMP: u16 = 0x300;
/// `NLM_F_CREATE`.
pub const F_CREATE: u16 = 0x400;
/// `NLM_F_APPEND`.
pub const F_APPEND: u16 = 0x800;
/// `NLA_F_NESTED`.
pub const NLA_F_NESTED: u16 = 0x8000;
/// `NLA_TYPE_MASK`: an attribute's type without its flags.
const NLA_TYPE_MASK: u16 = !(0x8000 | 0x4000);

const HEADER: usize = 16;

/// Rounds up to the netlink alignment of 4 bytes.
#[must_use]
pub const fn align(len: usize) -> usize {
    (len + 3) & !3
}

/// Writes netlink messages into one buffer, for a batch or a single request.
#[derive(Debug, Default)]
pub struct Writer {
    buf: Vec<u8>,
    message: Option<usize>,
    nests: Vec<usize>,
}

impl Writer {
    /// An empty buffer.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts a message: its `nlmsghdr` and a protocol header of `extra` bytes, returned zeroed for the caller to fill.
    ///
    /// # Panics
    ///
    /// When a message is already open or a nest is open: that is a bug in this crate.
    pub fn begin(&mut self, kind: u16, flags: u16, seq: u32, extra: &[u8]) {
        assert!(
            self.message.is_none() && self.nests.is_empty(),
            "a netlink message is still open"
        );
        let start = self.buf.len();
        self.buf.extend_from_slice(&0u32.to_ne_bytes());
        self.buf.extend_from_slice(&kind.to_ne_bytes());
        self.buf.extend_from_slice(&flags.to_ne_bytes());
        self.buf.extend_from_slice(&seq.to_ne_bytes());
        self.buf.extend_from_slice(&0u32.to_ne_bytes());
        self.buf.extend_from_slice(extra);
        self.pad();
        self.message = Some(start);
    }

    /// Ends the open message and writes its length.
    ///
    /// # Panics
    ///
    /// When no message is open or a nest is still open: that is a bug in this crate.
    pub fn end(&mut self) {
        assert!(self.nests.is_empty(), "a netlink nest is still open");
        let start = self.message.take().expect("a netlink message is open");
        let len = u32::try_from(self.buf.len() - start).expect("a netlink message fits u32");
        self.buf[start..start + 4].copy_from_slice(&len.to_ne_bytes());
    }

    /// One attribute with raw bytes.
    ///
    /// # Panics
    ///
    /// When the value is longer than 65531 bytes: no attribute of this crate is.
    pub fn bytes(&mut self, kind: u16, value: &[u8]) {
        let len = u16::try_from(4 + value.len()).expect("a netlink attribute fits u16");
        self.buf.extend_from_slice(&len.to_ne_bytes());
        self.buf.extend_from_slice(&kind.to_ne_bytes());
        self.buf.extend_from_slice(value);
        self.pad();
    }

    /// A NUL-terminated string attribute.
    pub fn string(&mut self, kind: u16, value: &str) {
        let mut bytes = value.as_bytes().to_vec();
        bytes.push(0);
        self.bytes(kind, &bytes);
    }

    /// A big-endian `u32` attribute (`nf_tables` numbers).
    pub fn be32(&mut self, kind: u16, value: u32) {
        self.bytes(kind, &value.to_be_bytes());
    }

    /// A big-endian `u64` attribute (`nf_tables` numbers).
    pub fn be64(&mut self, kind: u16, value: u64) {
        self.bytes(kind, &value.to_be_bytes());
    }

    /// Opens a nested attribute; close it with [`Writer::close`].
    pub fn open(&mut self, kind: u16) {
        self.nests.push(self.buf.len());
        self.buf.extend_from_slice(&0u16.to_ne_bytes());
        self.buf
            .extend_from_slice(&(kind | NLA_F_NESTED).to_ne_bytes());
    }

    /// Closes the innermost nested attribute.
    ///
    /// # Panics
    ///
    /// When no nest is open: that is a bug in this crate.
    pub fn close(&mut self) {
        let start = self.nests.pop().expect("a netlink nest is open");
        let len = u16::try_from(self.buf.len() - start).expect("a netlink nest fits u16");
        self.buf[start..start + 2].copy_from_slice(&len.to_ne_bytes());
    }

    fn pad(&mut self) {
        self.buf.resize(align(self.buf.len()), 0);
    }

    /// The written bytes.
    ///
    /// # Panics
    ///
    /// When a message is still open: that is a bug in this crate.
    #[must_use]
    pub fn finish(self) -> Vec<u8> {
        assert!(self.message.is_none(), "a netlink message is still open");
        self.buf
    }
}

/// One received message: its header fields and its payload after the `nlmsghdr`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message<'a> {
    /// `nlmsg_type`.
    pub kind: u16,
    /// `nlmsg_flags`.
    pub flags: u16,
    /// `nlmsg_seq`.
    pub seq: u32,
    /// Everything after the 16-byte header.
    pub payload: &'a [u8],
}

/// Splits a receive buffer into its messages. A truncated or misaligned message ends the walk with an error.
///
/// # Errors
///
/// A message whose length is shorter than its header or longer than the buffer.
pub fn messages(mut buf: &[u8]) -> Result<Vec<Message<'_>>, &'static str> {
    let mut out = Vec::new();
    while buf.len() >= HEADER {
        let len = usize::try_from(u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]))
            .unwrap_or(usize::MAX);
        if len < HEADER || len > buf.len() {
            return Err("netlink message length out of range");
        }
        out.push(Message {
            kind: u16::from_ne_bytes([buf[4], buf[5]]),
            flags: u16::from_ne_bytes([buf[6], buf[7]]),
            seq: u32::from_ne_bytes([buf[8], buf[9], buf[10], buf[11]]),
            payload: &buf[HEADER..len],
        });
        buf = &buf[align(len).min(buf.len())..];
    }
    Ok(out)
}

/// The errno of an `NLMSG_ERROR` payload (0 for an acknowledgement), and the sequence number of the message it answers.
#[must_use]
pub fn error(payload: &[u8]) -> Option<(i32, u32)> {
    let code = i32::from_ne_bytes(payload.get(0..4)?.try_into().ok()?);
    let seq = u32::from_ne_bytes(payload.get(12..16)?.try_into().ok()?);
    Some((code, seq))
}

/// The errno of an `NLMSG_DONE` payload (`0` when absent or successful; negative on error).
#[must_use]
pub fn done_errno(payload: &[u8]) -> i32 {
    payload
        .get(..4)
        .and_then(|bytes| bytes.try_into().ok())
        .map_or(0, i32::from_ne_bytes)
}

/// The attributes of a payload, as `(type without flags, value)`.
///
/// # Errors
///
/// An attribute whose length runs past the payload.
pub fn attrs(mut buf: &[u8]) -> Result<Vec<(u16, &[u8])>, &'static str> {
    let mut out = Vec::new();
    while buf.len() >= 4 {
        let len = usize::from(u16::from_ne_bytes([buf[0], buf[1]]));
        if len < 4 || len > buf.len() {
            return Err("netlink attribute length out of range");
        }
        out.push((
            u16::from_ne_bytes([buf[2], buf[3]]) & NLA_TYPE_MASK,
            &buf[4..len],
        ));
        buf = &buf[align(len).min(buf.len())..];
    }
    Ok(out)
}

/// The first attribute of one type.
#[must_use]
pub fn find<'a>(attrs: &[(u16, &'a [u8])], kind: u16) -> Option<&'a [u8]> {
    attrs.iter().find(|(k, _)| *k == kind).map(|(_, v)| *v)
}

/// A NUL-terminated string value.
#[must_use]
pub fn string(value: &[u8]) -> Option<String> {
    let text = value.strip_suffix(&[0]).unwrap_or(value);
    std::str::from_utf8(text).ok().map(str::to_owned)
}

/// A big-endian `u64` value.
#[must_use]
pub fn be64(value: &[u8]) -> Option<u64> {
    Some(u64::from_be_bytes(value.try_into().ok()?))
}

/// A big-endian `u32` value.
#[must_use]
pub fn be32(value: &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(value.try_into().ok()?))
}

#[cfg(target_os = "linux")]
pub use socket::Socket;

#[cfg(target_os = "linux")]
mod socket {
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    /// A netlink socket of one protocol, with a receive timeout so a request never hangs.
    #[derive(Debug)]
    pub struct Socket(OwnedFd);

    impl Socket {
        /// Opens a socket of `protocol` (`NETLINK_NETFILTER`, `NETLINK_GENERIC`).
        ///
        /// # Panics
        ///
        /// Never: the option sizes are small constants.
        ///
        /// # Errors
        ///
        /// The `socket(2)` or `setsockopt(2)` error.
        pub fn open(protocol: i32) -> io::Result<Self> {
            // SAFETY: plain socket(2) call; the result is checked before use.
            let fd = unsafe {
                libc::socket(
                    libc::AF_NETLINK,
                    libc::SOCK_RAW | libc::SOCK_CLOEXEC,
                    protocol,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: fd is a fresh descriptor that nothing else owns.
            let owned = unsafe { OwnedFd::from_raw_fd(fd) };
            let timeout = libc::timeval {
                tv_sec: 5,
                tv_usec: 0,
            };
            let size = 1 << 20;
            for (option, value, len) in [
                (
                    libc::SO_RCVTIMEO,
                    std::ptr::from_ref(&timeout).cast::<libc::c_void>(),
                    size_of::<libc::timeval>(),
                ),
                (
                    libc::SO_RCVBUF,
                    std::ptr::from_ref(&size).cast::<libc::c_void>(),
                    size_of::<i32>(),
                ),
            ] {
                // SAFETY: value points to a live local of len bytes.
                let rc = unsafe {
                    libc::setsockopt(
                        owned.as_raw_fd(),
                        libc::SOL_SOCKET,
                        option,
                        value,
                        u32::try_from(len).expect("small"),
                    )
                };
                if rc < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(Self(owned))
        }

        /// Subscribe a route socket to interface attach and state changes (`RTNLGRP_LINK`).
        pub(crate) fn subscribe_links(&self) -> io::Result<()> {
            // SAFETY: sockaddr_nl is plain data with zeroed padding and a kernel-assigned port id.
            let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
            addr.nl_family = u16::try_from(libc::AF_NETLINK).expect("AF_NETLINK fits u16");
            addr.nl_groups = 1; // RTMGRP_LINK
            // SAFETY: addr is initialized and lives through bind.
            let rc = unsafe {
                libc::bind(
                    self.0.as_raw_fd(),
                    std::ptr::from_ref(&addr).cast(),
                    libc::socklen_t::try_from(size_of::<libc::sockaddr_nl>()).expect("small"),
                )
            };
            if rc < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        }

        /// Reserves room for the atomic datagram and for the ACKs the kernel queues during sendto.
        pub(crate) fn reserve_batch(&self, bytes: usize, acknowledgements: u32) -> io::Result<()> {
            // netlink_sendmsg reserves 32 bytes from sk_sndbuf for overhead.
            let send = bytes
                .checked_add(32)
                .and_then(|len| i32::try_from(len).ok())
                .ok_or_else(|| io::Error::other("netlink batch exceeds socket buffer range"))?;
            // Each ACK is a separate skb. Budget for its kernel overhead as well as its payload.
            let receive = i32::try_from(acknowledgements)
                .ok()
                .and_then(|count| count.checked_mul(2048))
                .ok_or_else(|| io::Error::other("netlink ACKs exceed socket buffer range"))?;
            self.reserve_buffer(libc::SO_SNDBUF, libc::SO_SNDBUFFORCE, send)
                .map_err(|err| io::Error::other(format!("reserving netlink send buffer: {err}")))?;
            self.reserve_buffer(libc::SO_RCVBUF, libc::SO_RCVBUFFORCE, receive)
                .map_err(|err| io::Error::other(format!("reserving netlink ACK buffer: {err}")))
        }

        fn reserve_buffer(&self, option: i32, force: i32, needed: i32) -> io::Result<()> {
            let option_len =
                libc::socklen_t::try_from(size_of::<i32>()).map_err(io::Error::other)?;
            let current = || {
                let mut size = 0i32;
                let mut len = option_len;
                // SAFETY: size and len are writable and len is the size of the output buffer.
                let rc = unsafe {
                    libc::getsockopt(
                        self.0.as_raw_fd(),
                        libc::SOL_SOCKET,
                        option,
                        std::ptr::from_mut(&mut size).cast(),
                        &raw mut len,
                    )
                };
                if rc < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(size)
                }
            };
            if current()? >= needed {
                return Ok(());
            }
            // Linux doubles the requested buffer size for bookkeeping.
            let requested = needed.div_euclid(2) + needed.rem_euclid(2);
            let set = |option| {
                // SAFETY: requested is a live i32 of option_len bytes.
                let rc = unsafe {
                    libc::setsockopt(
                        self.0.as_raw_fd(),
                        libc::SOL_SOCKET,
                        option,
                        std::ptr::from_ref(&requested).cast(),
                        option_len,
                    )
                };
                if rc < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            };
            set(option)?;
            if current()? < needed {
                set(force)?;
            }
            Ok(())
        }

        /// Sends one buffer to the kernel.
        ///
        /// # Panics
        ///
        /// Never: the address size is a small constant.
        ///
        /// # Errors
        ///
        /// The `sendto(2)` error, or a short send.
        pub fn send(&self, buf: &[u8]) -> io::Result<()> {
            // SAFETY: sockaddr_nl is plain data; zero is a valid value, then the family is set.
            let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
            addr.nl_family = u16::try_from(libc::AF_NETLINK).expect("AF_NETLINK fits u16");
            // SAFETY: buf and addr are live for the call; lengths are theirs.
            let sent = unsafe {
                libc::sendto(
                    self.0.as_raw_fd(),
                    buf.as_ptr().cast(),
                    buf.len(),
                    0,
                    std::ptr::from_ref(&addr).cast(),
                    u32::try_from(size_of::<libc::sockaddr_nl>()).expect("small"),
                )
            };
            match usize::try_from(sent) {
                Ok(n) if n == buf.len() => Ok(()),
                Ok(_) => Err(io::Error::other("short netlink send")),
                Err(_) => Err(io::Error::last_os_error()),
            }
        }

        /// Receives one datagram into `buf` and returns its length.
        ///
        /// # Errors
        ///
        /// The `recv(2)` error, including the timeout.
        pub fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
            // SAFETY: buf is live and writable for its length.
            let n =
                unsafe { libc::recv(self.0.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
            usize::try_from(n).map_err(|_| io::Error::last_os_error())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_with_a_nested_attribute_has_its_lengths_and_padding() {
        let mut w = Writer::new();
        w.begin(0x0a00, F_REQUEST | F_ACK, 7, &[1, 0, 0, 0]);
        w.string(1, "abc");
        w.open(4);
        w.be32(1, 2);
        w.close();
        w.end();
        let buf = w.finish();
        // 16 header + 4 nfgenmsg + 8 ("abc\0" padded) + 4 nest header + 8 be32.
        assert_eq!(buf.len(), 40);
        let messages = messages(&buf).unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(
            (messages[0].kind, messages[0].flags, messages[0].seq),
            (0x0a00, F_REQUEST | F_ACK, 7)
        );
        let attrs = attrs(&messages[0].payload[4..]).unwrap();
        assert_eq!(attrs[0], (1, &b"abc\0"[..]));
        assert_eq!(attrs[1].0, 4, "the nested flag is masked off");
        assert_eq!(
            super::attrs(attrs[1].1).unwrap(),
            vec![(1, &[0, 0, 0, 2][..])]
        );
    }

    #[test]
    fn truncated_input_is_refused_not_read_past() {
        assert!(messages(&[40, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]).is_err());
        assert!(attrs(&[9, 0, 1, 0, 0]).is_err());
        assert!(attrs(&[2, 0, 1, 0]).is_err());
        assert_eq!(messages(&[]).unwrap(), vec![]);
    }

    #[test]
    fn an_error_payload_gives_its_errno_and_the_answered_sequence() {
        let mut payload = (-17i32).to_ne_bytes().to_vec();
        payload.extend_from_slice(&[0; 8]);
        payload.extend_from_slice(&9u32.to_ne_bytes());
        assert_eq!(error(&payload), Some((-17, 9)));
        assert_eq!(error(&[0; 3]), None);
    }

    #[test]
    fn done_payload_decodes_trailing_errno_and_defaults_short_payloads_to_zero() {
        assert_eq!(done_errno(&[]), 0);
        assert_eq!(done_errno(&[1, 2, 3]), 0);
        assert_eq!(done_errno(&0i32.to_ne_bytes()), 0);
        assert_eq!(done_errno(&(-12i32).to_ne_bytes()), -12);
    }
}
