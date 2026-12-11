//! The macOS `utun` device: a kernel control socket that the agent opens itself.
//!
//! Each packet on the socket starts with a 4-byte protocol family in network byte order (`AF_INET` = 2,
//! `AF_INET6` = 30). Closing the socket destroys the `utunN` interface, its addresses and its routes.

use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};

use tokio::io::Interest;
use tokio::io::unix::AsyncFd;

/// The size of the protocol-family header on each `utun` packet.
pub const UTUN_HEADER: usize = 4;

const UTUN_CONTROL_NAME: &[u8] = b"com.apple.net.utun_control";

/// An open `utun` socket and the name the kernel gave its interface.
#[derive(Debug)]
pub struct Utun {
    fd: OwnedFd,
    name: String,
}

impl Utun {
    /// Opens a new `utunN` interface; the kernel picks the unit. Needs root.
    pub fn open() -> io::Result<Self> {
        // SAFETY: `socket` takes plain integer arguments and returns a new descriptor or -1.
        let raw =
            unsafe { libc::socket(libc::PF_SYSTEM, libc::SOCK_DGRAM, libc::SYSPROTO_CONTROL) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a new descriptor that nothing else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };

        // SAFETY: `ctl_info` is a plain C struct of integers and a byte array; all zeroes is a valid value.
        let mut info: libc::ctl_info = unsafe { std::mem::zeroed() };
        for (dst, src) in info.ctl_name.iter_mut().zip(UTUN_CONTROL_NAME) {
            *dst = libc::c_char::from_ne_bytes([*src]);
        }
        // SAFETY: `CTLIOCGINFO` reads and writes one `ctl_info`, which `info` is.
        if unsafe { libc::ioctl(fd.as_raw_fd(), libc::CTLIOCGINFO, &raw mut info) } < 0 {
            return Err(io::Error::last_os_error());
        }

        let addr = libc::sockaddr_ctl {
            sc_len: u8::try_from(size_of::<libc::sockaddr_ctl>())
                .expect("sockaddr_ctl is 32 bytes"),
            sc_family: u8::try_from(libc::AF_SYSTEM).expect("AF_SYSTEM fits in a byte"),
            ss_sysaddr: u16::try_from(libc::AF_SYS_CONTROL).expect("AF_SYS_CONTROL fits in u16"),
            sc_id: info.ctl_id,
            // Unit 0 lets the kernel pick the next free `utunN`.
            sc_unit: 0,
            sc_reserved: [0; 5],
        };
        let addr_len =
            libc::socklen_t::try_from(size_of::<libc::sockaddr_ctl>()).expect("small struct");
        // SAFETY: `addr` is a valid `sockaddr_ctl` of `addr_len` bytes for the duration of the call.
        let rc = unsafe { libc::connect(fd.as_raw_fd(), (&raw const addr).cast(), addr_len) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }

        let mut name = [0u8; libc::IFNAMSIZ];
        let mut len = libc::socklen_t::try_from(name.len()).expect("IFNAMSIZ is 16");
        // SAFETY: the kernel writes at most `len` bytes into `name` and stores the length it wrote in `len`.
        let rc = unsafe {
            libc::getsockopt(
                fd.as_raw_fd(),
                libc::SYSPROTO_CONTROL,
                libc::UTUN_OPT_IFNAME,
                name.as_mut_ptr().cast(),
                &raw mut len,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        let written = usize::try_from(len).unwrap_or(0).min(name.len());
        let end = name[..written]
            .iter()
            .position(|b| *b == 0)
            .unwrap_or(written);
        let name = String::from_utf8_lossy(&name[..end]).into_owned();
        if !valid_utun_name(&name) {
            return Err(io::Error::other(format!(
                "kernel named the interface {name:?}"
            )));
        }

        set_flags(fd.as_raw_fd())?;
        Ok(Self { fd, name })
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

/// Close-on-exec, so no child command inherits the tunnel, and non-blocking for the reactor.
fn set_flags(fd: RawFd) -> io::Result<()> {
    // SAFETY: `fcntl` with `F_GETFD`/`F_SETFD`/`F_GETFL`/`F_SETFL` only reads and sets descriptor flags.
    let fd_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if fd_flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: see above.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: see above.
    let fl = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if fl < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: see above.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// `utun` followed by a unit number: the only names the agent hands to `ifconfig` and `route`.
pub fn valid_utun_name(name: &str) -> bool {
    name.strip_prefix("utun").is_some_and(|unit| {
        !unit.is_empty() && unit.len() <= 5 && unit.chars().all(|c| c.is_ascii_digit())
    })
}

/// The `utun` header for an IP packet, from its version nibble.
pub fn utun_header(packet: &[u8]) -> Option<[u8; UTUN_HEADER]> {
    let family = match packet.first()? >> 4 {
        4 => libc::AF_INET,
        6 => libc::AF_INET6,
        _ => return None,
    };
    Some(u32::try_from(family).ok()?.to_be_bytes())
}

/// The packet device the tunnel engine reads from and writes to.
#[derive(Debug)]
pub enum TunDevice {
    Utun(AsyncFd<OwnedFd>),
    /// In-memory packets, for tests that run the engine without root.
    #[cfg(test)]
    Channel(ChannelTun),
}

impl TunDevice {
    /// Registers a `utun` with the current Tokio runtime.
    pub fn from_utun(utun: Utun) -> io::Result<Self> {
        // SAFETY: the `OwnedFd` is an open `utun` socket, and the `AsyncFd` owns it until it drops, so its
        // descriptor stays open and the same for the whole registration.
        let fd = unsafe {
            AsyncFd::register_with_interest(utun.fd, Interest::READABLE | Interest::WRITABLE)
        };
        fd.map(Self::Utun).map_err(io::Error::from)
    }

    /// Reads one IP packet, without the `utun` header, into `buf`.
    pub async fn recv(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Utun(fd) => loop {
                let mut guard = fd.readable().await?;
                let res = guard.try_io(|inner| {
                    // SAFETY: `buf` is valid for writes of `buf.len()` bytes.
                    let n = unsafe {
                        libc::read(inner.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len())
                    };
                    usize::try_from(n).map_err(|_| io::Error::last_os_error())
                });
                match res {
                    Ok(Ok(n)) if n > UTUN_HEADER => {
                        buf.copy_within(UTUN_HEADER..n, 0);
                        return Ok(n - UTUN_HEADER);
                    }
                    // A packet with no payload carries nothing to route.
                    Ok(Ok(_)) => {}
                    Ok(Err(err)) => return Err(err),
                    Err(_would_block) => {}
                }
            },
            #[cfg(test)]
            Self::Channel(ch) => ch.recv(buf).await,
        }
    }

    /// Writes one IP packet, adding the `utun` header.
    pub async fn send(&self, packet: &[u8]) -> io::Result<()> {
        let Some(header) = utun_header(packet) else {
            return Ok(());
        };
        match self {
            Self::Utun(fd) => {
                let mut framed = Vec::with_capacity(UTUN_HEADER + packet.len());
                framed.extend_from_slice(&header);
                framed.extend_from_slice(packet);
                loop {
                    let mut guard = fd.writable().await?;
                    let res = guard.try_io(|inner| {
                        // SAFETY: `framed` is valid for reads of `framed.len()` bytes.
                        let n = unsafe {
                            libc::write(inner.as_raw_fd(), framed.as_ptr().cast(), framed.len())
                        };
                        usize::try_from(n).map_err(|_| io::Error::last_os_error())
                    });
                    match res {
                        Ok(Ok(_)) => return Ok(()),
                        Ok(Err(err)) => return Err(err),
                        Err(_would_block) => {}
                    }
                }
            }
            #[cfg(test)]
            Self::Channel(ch) => ch.send(header, packet).await,
        }
    }
}

/// A test device: packets the test sends come out of `recv`, and packets the engine writes go to the test, framed
/// exactly as `utun` frames them.
#[cfg(test)]
#[derive(Debug)]
pub struct ChannelTun {
    pub inbound: tokio::sync::mpsc::Receiver<Vec<u8>>,
    pub outbound: tokio::sync::mpsc::Sender<Vec<u8>>,
}

#[cfg(test)]
impl ChannelTun {
    async fn recv(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(packet) = self.inbound.recv().await else {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "test device closed",
            ));
        };
        buf[..packet.len()].copy_from_slice(&packet);
        Ok(packet.len())
    }

    async fn send(&self, header: [u8; UTUN_HEADER], packet: &[u8]) -> io::Result<()> {
        let mut framed = header.to_vec();
        framed.extend_from_slice(packet);
        self.outbound
            .send(framed)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "test device closed"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_packets_with_the_bsd_family_header() {
        assert_eq!(utun_header(&[0x45, 0, 0, 20]), Some([0, 0, 0, 2]));
        assert_eq!(utun_header(&[0x60, 0, 0, 0]), Some([0, 0, 0, 30]));
        assert_eq!(utun_header(&[0x10]), None);
        assert_eq!(utun_header(&[]), None);
    }

    #[test]
    fn accepts_only_utun_names() {
        assert!(valid_utun_name("utun0"));
        assert!(valid_utun_name("utun12"));
        for bad in [
            "utun",
            "utunx",
            "en0",
            "utun1;id",
            "utun123456",
            "orbit-home",
        ] {
            assert!(!valid_utun_name(bad), "accepted {bad}");
        }
    }
}
