//! Match a new or woken clone to one host release across installation, restart and readiness.

use super::super::guest::{GUEST_CONN_USER_BINARY, GuestFile, GuestVm};
use super::{DELIVERY_TIMEOUT, GUEST_CONN_PORT, Host, guest_command};

pub(super) struct Release {
    sha256: String,
    pub(super) copied: bool,
}

// lsof identifies the listener, but its text mappings include other files too. Use the
// Command Line Tools' isolated Python to ask libproc for the PID's actual executable.
pub(super) const HASH: &str = r#"set -eu
home=${HOME:-$(cd ~ && pwd)}
binary="$home/$1"
[ -f "$binary" ] && [ -x "$binary" ] || exit 1
if [ -n "$2" ]; then
    pid=$(/usr/sbin/lsof -nP -t -iTCP:"$2" -sTCP:LISTEN)
    case "$pid" in ''|*[!0-9]*) exit 1 ;; esac
    running=$(/usr/bin/python3 -I -S -c '
import ctypes, os, sys
path = ctypes.create_string_buffer(4096)
libproc = ctypes.CDLL("/usr/lib/libproc.dylib")
if libproc.proc_pidpath(int(sys.argv[1]), path, len(path)) <= 0:
    sys.exit(1)
os.write(1, path.value)
' "$pid")
    [ "$running" = "$binary" ] || exit 1
fi
hash=$(/usr/bin/shasum -a 256 < "$binary")
printf '%s\n' "${hash%% *}"
"#;

// The private staging folder and the target are on the same filesystem. A failed first
// rename leaves the original in place. Never discard the backup if restoring it fails. A woken clone
// outlives a failure, so any other one leaves neither the archive nor the staging folder behind.
pub(super) const INSTALL: &str = r#"set -eu
home=${HOME:-$(cd ~ && pwd)}
archive="$home/$1"
app="$home/Applications/Conn Server.app"
stage=$(/usr/bin/mktemp -d "$home/Applications/.orbit-conn.XXXXXXXX")
trap 'status=$?; /bin/rm -f "$archive"; [ "$status" -eq 22 ] || /bin/rm -rf "$stage"; exit "$status"' EXIT
new="$stage/Conn Server.app"
old="$stage/previous"
/usr/bin/ditto -x -k "$archive" "$stage"
/usr/bin/codesign --verify --deep --strict "$new" || exit 20
/bin/mv "$app" "$old" || exit 21
if ! /bin/mv "$new" "$app"; then
    /bin/mv "$old" "$app" || exit 22
    exit 21
fi
"#;

fn guest_hash(host: &dyn Host, name: &str, port: &str) -> Option<String> {
    let command = guest_command(
        name,
        DELIVERY_TIMEOUT,
        &[
            "/bin/sh",
            "-c",
            HASH,
            "orbit-guest",
            GUEST_CONN_USER_BINARY,
            port,
        ],
    );
    let output = host.run(&command).ok()?;
    let hash = output.stdout.trim();
    (output.success && hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| hash.to_owned())
}

pub(super) fn sync(host: &dyn Host, instance: u64) -> Result<Release, &'static str> {
    let sha256 = host
        .conn_sha256()
        .map_err(|_| "cannot read the host Conn Server")?;
    let name = super::clone_name(instance);
    let installed = guest_hash(host, &name, "").ok_or("cannot read the guest Conn Server")?;
    let copied = installed != sha256;
    if copied {
        let (_dir, path) = host
            .conn_archive()
            .map_err(|_| "cannot archive the host Conn Server")?;
        let archive = GuestFile::new("conn");
        let guest = GuestVm::new(host, instance);
        guest.put(&path, &archive).map_err(|_| {
            guest.discard(&archive);
            "cannot copy Conn Server"
        })?;
        let command = guest_command(
            &name,
            DELIVERY_TIMEOUT,
            &["/bin/sh", "-c", INSTALL, "orbit-guest", archive.name()],
        );
        let output = host
            .run(&command)
            .map_err(|_| "cannot install Conn Server")?;
        if !output.success {
            return Err(match output.code {
                Some(20) => "Conn Server signature verification failed",
                Some(21) => "cannot replace Conn Server",
                Some(22) => "cannot restore Conn Server",
                _ => "cannot install Conn Server",
            });
        }
        if guest_hash(host, &name, "").as_ref() != Some(&sha256) {
            return Err("installed Conn Server does not match the host");
        }
    }
    Ok(Release { sha256, copied })
}

impl Release {
    pub(super) fn verify_running(&self, host: &dyn Host, name: &str) -> Result<(), &'static str> {
        if guest_hash(host, name, &GUEST_CONN_PORT.to_string()).as_ref() != Some(&self.sha256) {
            return Err("running Conn Server does not match the host");
        }
        Ok(())
    }
}

/// Run the actual guest scripts with a synthetic archive and substitutes for Mac tools.
#[cfg(test)]
pub(super) fn fixture(home: &std::path::Path, command: &[String]) -> super::CmdOutput {
    let stubs = r#"
ditto() {
    [ "$1 $2" = "-x -k" ] || exit 1
    mkdir -p "$4/Conn Server.app/Contents/MacOS"
    cp "$3" "$4/Conn Server.app/Contents/MacOS/conn-server"
    chmod +x "$4/Conn Server.app/Contents/MacOS/conn-server"
}
codesign() {
    [ "$1 $2 $3" = "--verify --deep --strict" ] && [ "$4" = "$new" ] || exit 1
    [ ! -f verify-failure ] || return 1
    if [ -f wrong-hash ]; then echo stale > "$new/Contents/MacOS/conn-server"; fi
    touch verified
}
move() {
    [ -f verified ] || exit 1
    if [ -f first-move ] && [ "$1" = "$app" ]; then return 1; fi
    if [ -f second-move ] && [ "$1" = "$new" ]; then return 1; fi
    /bin/mv "$@"
}
lsof() {
    [ "$*" = "-nP -t -iTCP:3773 -sTCP:LISTEN" ] || exit 1
    echo 42
}
python3() {
    [ "$5" = 42 ] || exit 1
    if [ -f other-process ]; then echo /other/conn-server; else echo "$binary"; fi
}
"#;
    let script = command[2]
        .replace("/usr/bin/ditto", "ditto")
        .replace("/usr/bin/codesign", "codesign")
        .replace("/bin/mv", "move")
        .replace("/usr/sbin/lsof", "lsof")
        .replace("/usr/bin/python3", "python3");
    let output = std::process::Command::new("/bin/sh")
        .args(["-c", &format!("{stubs}\n{script}")])
        .args(&command[3..])
        .current_dir(home)
        .env("HOME", home)
        .output()
        .unwrap();
    super::CmdOutput {
        success: output.status.success(),
        code: output.status.code(),
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: format!(
            "/private/guest-secret {}",
            String::from_utf8_lossy(&output.stderr)
        ),
        ..Default::default()
    }
}
