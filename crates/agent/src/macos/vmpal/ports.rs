//! The host port each clone's Conn Server forward holds.
//!
//! `instance.create` pins the forward on the VM (`--forward <host_port>:3773`), and the VM cannot be asked for it
//! again, so the agent records the reservation beside its state: one small file per Instance. The relay reads it to
//! reach the guest at `127.0.0.1:<host_port>`. A destroy removes it with the VM.

use std::io;
use std::path::{Path, PathBuf};

/// The lowest port a clone's forward may bind: the host binds it without privilege.
pub(crate) const MIN_PORT: u16 = 1024;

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

    /// Records the port of Instance `instance`, replacing an earlier one.
    pub(crate) fn reserve(&self, instance: u64, port: u16) -> io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        orbit_atomic_file::publish_file(&self.file(instance), format!("{port}\n").as_bytes(), 0o600)
    }

    /// Removes the reservation. One that is already gone is progress.
    pub(crate) fn release(&self, instance: u64) -> io::Result<()> {
        match std::fs::remove_file(self.file(instance)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// The port of Instance `instance`, when one is reserved and still valid.
    pub(crate) fn get(&self, instance: u64) -> Option<u16> {
        std::fs::read_to_string(self.file(instance))
            .ok()?
            .trim()
            .parse()
            .ok()
            .filter(|port| *port >= MIN_PORT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reservation_is_kept_replaced_and_released() {
        let dir = tempfile::tempdir().unwrap();
        let ports = Ports::new(dir.path());
        assert_eq!(ports.get(7), None);
        ports.reserve(7, 41000).unwrap();
        assert_eq!(ports.get(7), Some(41000));
        ports.reserve(7, 41001).unwrap();
        assert_eq!(ports.get(7), Some(41001));
        assert_eq!(ports.get(8), None);
        ports.release(7).unwrap();
        assert_eq!(ports.get(7), None);
        // Releasing again, with nothing left, is progress.
        ports.release(7).unwrap();
    }

    #[test]
    fn a_damaged_or_privileged_reservation_is_no_reservation() {
        let dir = tempfile::tempdir().unwrap();
        let ports = Ports::new(dir.path());
        ports.reserve(1, 80).unwrap();
        assert_eq!(ports.get(1), None);
        std::fs::write(ports.file(2), "not a port").unwrap();
        assert_eq!(ports.get(2), None);
    }
}
