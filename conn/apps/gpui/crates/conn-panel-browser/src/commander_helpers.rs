//! The helpers a Commander from before the rename may leave running.
//!
//! An update restart lets go of the CEF host and the panel service instead of stopping them, so
//! the next app reattaches. `Conn.app` carries another signing identity: neither helper accepts
//! it, and it accepts neither. Until their own timers end them (20 seconds for the host, 80 for
//! the service) the host keeps the browser profile locked and the service keeps the socket every
//! panel needs. [`retire`] stops both first, each only after it proved its old identity in full.

use std::path::PathBuf;
use std::time::Instant;

use conn_web::AppChannel;
use conn_web::ipc::{self, PeerRequirement, Retired, retire_server};

/// Signing identifiers of the helpers in `Commander.app`.
const CEF_HOST: &str = "com.nckrtl.conn.cef-host";
const PANEL_SERVICE: &str = "com.nckrtl.conn.panel-service";

/// Stops the release helpers a Commander left, together, and returns once they are gone or
/// `deadline` passed. Only a release build shares their sockets and profile, so any other does
/// nothing. `note` gets a line for each helper found.
pub fn retire(deadline: Instant, note: impl Fn(String)) {
    if AppChannel::for_build() != AppChannel::Release {
        return;
    }
    let uid = ipc::own_euid();
    let helpers = [
        // The directory by name, and the short one a long `$TMPDIR` falls back to.
        (CEF_HOST, std::env::temp_dir().join(CEF_HOST)),
        (CEF_HOST, PathBuf::from(format!("/tmp/cch-{uid}"))),
        (PANEL_SERVICE, PathBuf::from(format!("/tmp/cps-{uid}"))),
    ];
    let results = std::thread::scope(|scope| {
        helpers
            .map(|(identifier, dir)| {
                scope.spawn(move || {
                    let requirement = PeerRequirement::developer_id(identifier);
                    (identifier, retire_server(&dir, &requirement, deadline))
                })
            })
            .map(|helper| helper.join().ok())
    });
    for (identifier, result) in results.into_iter().flatten() {
        match result {
            Ok(Retired::Absent) => {}
            Ok(outcome) => note(format!("commander_helper {identifier} {outcome:?}")),
            // Conn's own helper at a shared path, or a stranger: not ours to stop.
            Err(err) => note(format!("commander_helper {identifier} left error={err}")),
        }
    }
}
