//! The host port each clone's Conn Server forward holds, and where its private route publishes it.
//!
//! `instance.create` pins the forward on the VM (`--forward <host_port>:3773`), and the VM cannot be asked for it
//! again, so the agent records the reservation beside its state: one small file per Instance. The relay reads it to
//! reach the guest at `127.0.0.1:<host_port>`. The file also names the private address the Gateway advertised for the
//! Instance's Conn Server and the environment id the guest answered, so a restarted agent publishes the route again
//! only to the server it checked (see [`super::route`]). A destroy first marks the Instance as tearing down
//! (`<instance>.closing`), so no reconciliation and no restarted agent publishes it again while the destroy is retried,
//! and removes both files with the VM.

use std::io;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::{Path, PathBuf};

/// The lowest port a clone's forward may bind: the host binds it without privilege.
pub(crate) const MIN_PORT: u16 = 1024;

/// One Instance's reservation: the forward's port, the private address its route listens on at that port, and the
/// environment id its server answered when the create checked it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Reservation {
    pub(crate) port: u16,
    pub(crate) listen: Ipv4Addr,
    pub(crate) environment: String,
}

impl Reservation {
    /// The advertised private endpoint.
    pub(crate) fn private(&self) -> SocketAddrV4 {
        SocketAddrV4::new(self.listen, self.port)
    }
}

/// Reservations in a folder of the agent's state.
#[derive(Debug, Clone)]
pub(crate) struct Ports {
    dir: PathBuf,
}

impl Ports {
    pub(crate) fn new(state_dir: &Path) -> Self {
        Self {
            dir: state_dir.join("conn-ports"),
        }
    }

    fn file(&self, instance: u64) -> PathBuf {
        self.dir.join(instance.to_string())
    }

    fn closing(&self, instance: u64) -> PathBuf {
        self.dir.join(format!("{instance}.closing"))
    }

    /// Marks Instance `instance` as tearing down, durably, before its route closes. Only [`Ports::release`] or a new
    /// reservation clears it.
    pub(crate) fn begin_teardown(&self, instance: u64) -> io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        orbit_atomic_file::publish_file(&self.closing(instance), b"1\n", 0o600)
    }

    /// Whether a destroy of Instance `instance` began and has not finished.
    pub(crate) fn tearing_down(&self, instance: u64) -> bool {
        self.closing(instance).exists()
    }

    /// Records the reservation of Instance `instance`, replacing an earlier one.
    pub(crate) fn reserve(&self, instance: u64, reservation: &Reservation) -> io::Result<()> {
        if !environment_id(&reservation.environment) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the environment id cannot be recorded",
            ));
        }
        std::fs::create_dir_all(&self.dir)?;
        let body = format!(
            "{}\n{}\n{}\n",
            reservation.port, reservation.listen, reservation.environment
        );
        orbit_atomic_file::publish_file(&self.file(instance), body.as_bytes(), 0o600)?;
        // A new create starts a new lifecycle.
        remove(&self.closing(instance))
    }

    /// Removes the reservation and its teardown mark. One that is already gone is progress.
    pub(crate) fn release(&self, instance: u64) -> io::Result<()> {
        remove(&self.file(instance))?;
        remove(&self.closing(instance))
    }

    /// The forward port of Instance `instance`, when one is reserved and still valid.
    pub(crate) fn get(&self, instance: u64) -> Option<u16> {
        std::fs::read_to_string(self.file(instance))
            .ok()?
            .lines()
            .next()?
            .trim()
            .parse()
            .ok()
            .filter(|port| *port >= MIN_PORT)
    }

    /// The whole reservation of Instance `instance`. A file that names no private address or environment, such as one
    /// an earlier agent wrote, is none: its route cannot be checked.
    pub(crate) fn reservation(&self, instance: u64) -> Option<Reservation> {
        let text = std::fs::read_to_string(self.file(instance)).ok()?;
        let mut lines = text.lines().map(str::trim);
        let port = lines
            .next()?
            .parse()
            .ok()
            .filter(|port| *port >= MIN_PORT)?;
        let listen = lines.next()?.parse().ok()?;
        let environment = lines.next().filter(|id| environment_id(id))?.to_owned();
        lines.next().is_none().then_some(Reservation {
            port,
            listen,
            environment,
        })
    }
}

fn remove(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// An environment id as the server's document names it: short, one line, no control character.
fn environment_id(id: &str) -> bool {
    (1..=128).contains(&id.len()) && !id.chars().any(|c| c.is_control() || c.is_whitespace())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reservation(port: u16) -> Reservation {
        Reservation {
            port,
            listen: Ipv4Addr::new(10, 44, 0, 6),
            environment: "env-1".into(),
        }
    }

    #[test]
    fn a_reservation_is_kept_replaced_and_released() {
        let dir = tempfile::tempdir().unwrap();
        let ports = Ports::new(dir.path());
        assert_eq!(ports.get(7), None);
        ports.reserve(7, &reservation(41000)).unwrap();
        assert_eq!(ports.get(7), Some(41000));
        assert_eq!(ports.reservation(7), Some(reservation(41000)));
        assert_eq!(
            ports.reservation(7).unwrap().private(),
            "10.44.0.6:41000".parse().unwrap()
        );
        ports.reserve(7, &reservation(41001)).unwrap();
        assert_eq!(ports.get(7), Some(41001));
        assert_eq!(ports.get(8), None);
        ports.release(7).unwrap();
        assert_eq!(ports.get(7), None);
        assert_eq!(ports.reservation(7), None);
        // Releasing again, with nothing left, is progress.
        ports.release(7).unwrap();
    }

    #[test]
    fn a_teardown_mark_lasts_until_release_or_a_new_reservation() {
        let dir = tempfile::tempdir().unwrap();
        let ports = Ports::new(dir.path());
        ports.reserve(7, &reservation(41000)).unwrap();
        ports.begin_teardown(7).unwrap();
        assert!(ports.tearing_down(7));
        assert!(!ports.tearing_down(8));
        // The reservation stays for the destroy's retry, and a new view of the state folder sees the mark.
        assert_eq!(
            Ports::new(dir.path()).reservation(7),
            Some(reservation(41000))
        );
        assert!(Ports::new(dir.path()).tearing_down(7));
        ports.release(7).unwrap();
        assert!(!ports.tearing_down(7));
        ports.begin_teardown(7).unwrap();
        ports.reserve(7, &reservation(41000)).unwrap();
        assert!(!ports.tearing_down(7));
    }

    #[test]
    fn a_damaged_privileged_or_partial_reservation_is_no_route() {
        let dir = tempfile::tempdir().unwrap();
        let ports = Ports::new(dir.path());
        ports.reserve(1, &reservation(80)).unwrap();
        assert_eq!(ports.get(1), None);
        assert_eq!(ports.reservation(1), None);
        std::fs::write(ports.file(2), "not a port").unwrap();
        assert_eq!(ports.get(2), None);
        // A port alone, as an earlier agent recorded it, still reaches the guest but names no route.
        std::fs::write(ports.file(3), "41000\n").unwrap();
        assert_eq!(ports.get(3), Some(41000));
        assert_eq!(ports.reservation(3), None);
        std::fs::write(ports.file(4), "41000\nnot-an-address\nenv-1\n").unwrap();
        assert_eq!(ports.reservation(4), None);
        std::fs::write(ports.file(5), "41000\n10.44.0.6\nenv-1\nextra\n").unwrap();
        assert_eq!(ports.reservation(5), None);
        let mut bad = reservation(41000);
        bad.environment = "two words".into();
        assert!(ports.reserve(6, &bad).is_err());
    }
}
