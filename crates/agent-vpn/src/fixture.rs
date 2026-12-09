//! A sandbox `/etc/wireguard` with stub tools, after the old agent's `wireguard_tests.rs` and `peer_dns_tests.rs`
//! fixtures. The stub `systemctl` keeps the unit's state in files and loads the interface from the configuration the
//! way wg-quick does (peers, port, address, `PostUp` hooks); the stub `wg` keeps live peers per key; the stub
//! `resolvectl` keeps each setting of the link in a file. Every stub logs its arguments.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

use super::host::Host;

/// The stub `wg genkey` key and the public key the stub `wg pubkey` derives from it.
pub const PRIVATE: &str = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=";
pub const PUBLIC: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
/// A second key pair, for a node whose key file already exists.
pub const OTHER_PRIVATE: &str = "CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC=";
pub const OTHER_PUBLIC: &str = "DDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDD=";

const SYSTEMCTL: &str = r#"log systemctl "$@"
unit=${@: -1}
case "$1" in
    is-active) [ -e "$S/active" ] ;;
    is-enabled) [ -e "$S/enabled" ] ;;
    enable) touch "$S/enabled" ;;
    disable) rm -f "$S/enabled" "$S/active" ;;
    reload)
        [ -e "$S/active" ] || exit 1
        [ ! -e "$S/start-failure" ] || exit 1
        conf="$WG/$IF.conf"
        "$BIN/wg-quick" strip "$conf" > /dev/null || exit 1
        rm -rf "$S/peers"; mkdir -p "$S/peers"
        key=""
        while IFS= read -r line; do
            case "$line" in
                "PublicKey = "*) key=${line#PublicKey = } ;;
                "AllowedIPs = "*) printf '%s\n' "${line#AllowedIPs = }" > "$S/peers/$key" ;;
            esac
        done < "$conf" ;;
    start|restart)
        [ ! -e "$S/start-failure" ] || exit 1
        conf="$WG/$IF.conf"
        "$BIN/wg-quick" strip "$conf" > /dev/null || exit 1
        rm -rf "$S/peers"; mkdir -p "$S/peers"; rm -f "$S/live-key"
        sed -n 's/^ListenPort = //p' "$conf" > "$S/port"
        sed -n 's/^Address = //p' "$conf" > "$S/address"
        key=""
        while IFS= read -r line; do
            case "$line" in
                "PublicKey = "*) key=${line#PublicKey = } ;;
                "AllowedIPs = "*) printf '%s\n' "${line#AllowedIPs = }" > "$S/peers/$key" ;;
            esac
        done < "$conf"
        export WG_QUICK_HOOK=1
        while IFS= read -r hook; do
            eval "${hook//%i/$IF}"
        done < <(sed -n 's/^PostUp = //p' "$conf")
        touch "$S/active" ;;
    stop) rm -f "$S/active" ;;
    *) exit 1 ;;
esac"#;

const WG_QUICK: &str = r#"log wg-quick "$@"
[ "$1" = strip ] || exit 1
! grep -q INVALID "$2""#;

const APPARMOR_PARSER: &str = r#"log apparmor_parser "$@"
[ "$1" = -r ] && [ "$2" = "$AA/wg-quick" ] || exit 1
[ -f "$AA/local/wg-quick" ] && [ ! -e "$S/apparmor-reload-failure" ] || exit 1
touch "$S/apparmor-loaded""#;

const WG: &str = r#"log wg "$@"
pub() { case "$1" in BBBB*) echo AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA= ;; CCCC*) echo DDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDD= ;; *) return 1 ;; esac; }
case "$1" in
    genkey) echo BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB= ;;
    pubkey) pub "$(cat)" ;;
    show)
        [ -e "$S/active" ] || exit 1
        case "$3" in
            public-key) [ -e "$S/live-key" ] && pub "$(cat "$S/live-key")" ;;
            listen-port) cat "$S/port" ;;
            peers) for f in "$S/peers"/*; do [ -e "$f" ] && echo "${f##*/}"; done; true ;;
            allowed-ips) for f in "$S/peers"/*; do [ -e "$f" ] && printf '%s\t%s\n' "${f##*/}" "$(cat "$f")"; done; true ;;
            *) exit 1 ;;
        esac ;;
    set)
        [ ! -e "$S/set-failure" ] || exit 1
        case "$3" in
            private-key) cp "$4" "$S/live-key" ;;
            listen-port) echo "$4" > "$S/port" ;;
            peer)
                if [ "$5" = remove ]; then rm -f "$S/peers/$4"; else echo "$6" > "$S/peers/$4"; fi ;;
            *) exit 1 ;;
        esac ;;
    *) exit 1 ;;
esac"#;

const SYSCTL: &str = r#"log sysctl "$@"
case "$1" in
    -n) cat "$S/forward" 2>/dev/null || echo 0 ;;
    -w) echo 1 > "$S/forward" ;;
    *) exit 1 ;;
esac"#;

const IP: &str = r#"log ip "$@"
if [ "$#" = 4 ]; then
    [ ! -e "$S/other-addresses" ] || cat "$S/other-addresses"
    [ -e "$S/active" ] || exit 0
fi
[ -e "$S/active" ] || exit 1
printf '9: %s    inet %s scope global %s\n' "$IF" "$(cat "$S/address")" "$IF""#;

const RESOLVECTL: &str = r#"log resolvectl "$@"
R="$S/resolver"; mkdir -p "$R"
case "$1" in
    dns)
        if [ "$#" = 1 ]; then
            printf 'Global:\nLink 2 (eth0): %s\nLink 9 (%s): %s\n' "$(cat "$S/uplink" 2>/dev/null)" "$IF" "$(cat "$R/dns" 2>/dev/null)"
        elif [ "$#" = 2 ]; then printf 'Link 9 (%s): %s\n' "$2" "$(cat "$R/dns" 2>/dev/null)"
        else echo "$3" > "$R/dns"; fi ;;
    domain)
        if [ "$#" = 2 ]; then printf 'Link 9 (%s): %s\n' "$2" "$(cat "$R/domain" 2>/dev/null)"
        else shift 2; echo "$*" > "$R/domain"; fi ;;
    default-route)
        if [ "${WG_QUICK_HOOK:-}" = 1 ] && [ -f "$AA/wg-quick" ]; then
            [ -e "$S/apparmor-loaded" ] || exit 1
        fi
        if [ "$#" = 2 ]; then printf 'Link 9 (%s): %s\n' "$2" "$(cat "$R/default-route" 2>/dev/null || echo yes)"
        else echo "$3" > "$R/default-route"; fi ;;
    revert) rm -f "$R/dns" "$R/domain" "$R/default-route" ;;
    query)
        name=$3
        for d in $(cat "$R/domain" 2>/dev/null); do
            d=${d#\~}
            case "$name" in "$d"|*".$d") printf '%s: 10.6.0.1 -- link: %s\n' "$name" "$IF"; exit 0 ;; esac
        done
        [ -n "$(cat "$S/uplink" 2>/dev/null)" ] || exit 1
        printf '%s: 192.0.2.80 -- link: eth0\n' "$name" ;;
    *) exit 1 ;;
esac"#;

/// Waits until a new stub can run. Another test thread that forks while the stub is open for writing holds the open
/// file until its child execs, and an exec in that window fails with ETXTBSY.
fn runnable(path: &Path) {
    for _ in 0..200 {
        match std::process::Command::new(path)
            .arg("probe")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
        {
            Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => {
                std::thread::sleep(Duration::from_millis(5));
            }
            _ => return,
        }
    }
    panic!("{} stays busy", path.display());
}

pub struct Fixture {
    pub root: PathBuf,
    pub host: Host,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Fixture {
    pub fn new(interface: &str) -> Self {
        let root = std::env::temp_dir().join(format!("orbit-vpn-{}", uuid::Uuid::new_v4()));
        for dir in ["wireguard", "bin", "state", "sysctl", "apparmor.d"] {
            fs::create_dir_all(root.join(dir)).expect("create WireGuard fixture directory");
        }
        let header = format!(
            "#!/bin/bash\nset -eu\nS='{s}'\nWG='{wg}'\nAA='{aa}'\nBIN='{bin}'\nIF='{interface}'\nPATH=\"$BIN:$PATH\"\nlog() {{ printf '%s\\n' \"$*\" >> '{log}'; }}\n",
            s = root.join("state").display(),
            wg = root.join("wireguard").display(),
            aa = root.join("apparmor.d").display(),
            bin = root.join("bin").display(),
            log = root.join("commands.log").display(),
        );
        for (name, body) in [
            ("systemctl", SYSTEMCTL),
            ("wg-quick", WG_QUICK),
            ("apparmor_parser", APPARMOR_PARSER),
            ("wg", WG),
            ("sysctl", SYSCTL),
            ("ip", IP),
            ("resolvectl", RESOLVECTL),
        ] {
            let path = root.join("bin").join(name);
            fs::write(&path, format!("{header}{body}\n")).expect("write WireGuard stub");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
                .expect("make WireGuard stub executable");
            runnable(&path);
        }
        let _ = fs::remove_file(root.join("commands.log"));
        let host = Host {
            wireguard: root.join("wireguard"),
            sysctl: root.join("sysctl"),
            apparmor: root.join("apparmor.d"),
            interface: interface.into(),
            lock: root.join("wireguard.lock"),
            bin: Some(root.join("bin")),
            lock_wait: Duration::from_millis(200),
        };
        let fixture = Self { root, host };
        fixture.write("state/uplink", "192.0.2.53\n");
        fixture
    }

    pub fn write(&self, path: &str, content: &str) {
        fs::write(self.root.join(path), content).expect("write WireGuard fixture state");
    }

    pub fn read(&self, path: &str) -> String {
        fs::read_to_string(self.root.join(path)).unwrap_or_default()
    }

    pub fn flag(&self, name: &str) {
        self.write(&format!("state/{name}"), "");
    }

    pub fn unflag(&self, name: &str) {
        let _ = fs::remove_file(self.root.join("state").join(name));
    }

    pub fn exists(&self, path: &str) -> bool {
        Path::new(&self.root.join(path)).exists()
    }

    /// The live peers: key → allowed addresses.
    pub fn live_peers(&self) -> Vec<(String, String)> {
        let mut peers: Vec<(String, String)> = fs::read_dir(self.root.join("state/peers"))
            .map(|dir| {
                dir.map(|e| {
                    let e = e.expect("read WireGuard fixture directory entry");
                    (
                        e.file_name().to_string_lossy().into_owned(),
                        fs::read_to_string(e.path())
                            .expect("read WireGuard fixture state")
                            .trim()
                            .to_string(),
                    )
                })
                .collect()
            })
            .unwrap_or_default();
        peers.sort();
        peers
    }

    pub fn commands(&self) -> Vec<String> {
        self.read("commands.log")
            .lines()
            .map(|l| l.replace(&self.root.display().to_string(), "ROOT"))
            .collect()
    }

    pub fn clear_log(&self) {
        self.write("commands.log", "");
    }
}
