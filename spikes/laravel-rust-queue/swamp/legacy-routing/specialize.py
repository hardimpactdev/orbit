"""Specialize the existing private worker fixture with real sshd, a host-only executor and separate Swamp serve."""
from pathlib import Path
import sys
base, release = Path(sys.argv[1]), sys.argv[2]
def replace(name, before, after):
    p=base/name
    data=p.read_text()
    assert data.count(before)==1, (name,before)
    p.write_text(data.replace(before,after))
# Create throwaway SSH worker and host keys before the target boots.
replace('fixture/fx', '    sudo -n setsid systemd-run', '''    mkdir -m700 "$E/identity"
    ssh-keygen -q -t ed25519 -N '' -f "$E/identity/ssh-identity"
    ssh-keygen -q -t ed25519 -N '' -f "$E/keys/host"
    sudo -n setsid systemd-run''')
replace('fixture/holder.sh', 'ip link set lo up', '''ip link set lo up
mount --make-rprivate /
mount --bind "$E/identity" /etc/orbit/swamp-role-worker
mount -t tmpfs -o mode=1777 tmpfs /tmp
sysctl -qw net.ipv4.ip_unprivileged_port_start=443''')
replace('fixture/target.sh', "printf 'firewall\\nhost\\n'", "printf 'host\\n'")
replace('fixture/target.sh', 'bash "$(dirname "$0")/../manager"', '''# Use a private sshd host key and authorized_keys, and expose its audit log in the proof.
chmod 0755 "$M/run"
mkdir -p "$M/run/sshd"
cp "$E/keys/host" "$M/run/proof-host"
chmod 600 "$M/run/proof-host"
cp "$E/identity/ssh-identity.pub" "$M/run/proof-authorized"
chmod 0644 "$M/run/proof-authorized"
chown root:root "$M/run/proof-host" "$M/run/proof-authorized"
cat > "$M/run/sshd-proof.conf" <<CONF
Port 22
ListenAddress 10.231.0.2
HostKey /run/proof-host
AuthorizedKeysFile /run/proof-authorized
PasswordAuthentication no
KbdInteractiveAuthentication no
UsePAM yes
AllowUsers orbit
PidFile /run/sshd-proof.pid
LogLevel VERBOSE
CONF
chroot "$M" /usr/sbin/sshd -f /run/sshd-proof.conf -D -e >>"$T/sshd.log" 2>&1 &
bash "$(dirname "$0")/../manager"''')
replace('control','ssh-keygen -q -t ed25519 -N \'\' -f "$D/keys/fixture-ssh"','cp "$D/keys/host.pub" "$D/keys/fixture-ssh.pub"')
replace('control','ORBIT_SWAMP_SSH_PUBLIC_KEY=\\$(cat "$D/keys/fixture-ssh.pub")','ORBIT_SWAMP_SSH_PUBLIC_KEY=\\$(cat "$D/identity/ssh-identity.pub")')
replace('control','    "$B/routing/start" "$D" "$B" start', '''    "$B/serve" "$D" "$B"
    cat >> "$D/worker-env" <<ENV
export ORBIT_SWAMP_RUN_TOKEN=\\$(cat "$D/keys/gateway-token") ORBIT_SWAMP_READ_TOKEN=\\$(cat "$D/keys/gateway-token")
export ORBIT_SWAMP_ADDRESS=10.231.0.1 ORBIT_SWAMP_CA_PATH="$D/keys/swamp-cert"
ENV
    "$B/routing/start" "$D" "$B" start''')
if release=='stock':
    replace('routing/start','start|rust) export ORBIT_RUST_FIREWALL_SOCKET="$socket"', 'start|rust) unset ORBIT_RUST_FIREWALL_SOCKET')
    replace('routing/start','["rust_family_sockets"]["firewall"];','["rust_family_sockets"]["firewall"] ?? "";')
    replace('control','\n        worker\n','\n')
    replace('routing/start', '$([[ $action == php ]] && echo php || echo rust)', 'php')
else:
    # Migrate the disposable database before PHP/FPM, the private Rust API or the bus consumer exist.
    replace('control', '    "$B/routing/start" "$D" "$B" start', '''    mkdir -p "$D/migrate/cache" "$D/migrate/logs"
    for migration in 2027_04_02_000000_create_rust_firewall_notices 2027_04_02_000001_create_rust_firewall_starts; do
        APP_ENV=testing APP_KEY="base64:$(openssl rand -base64 32)" LARAVEL_STORAGE_PATH="$D/migrate" \\
        APP_CONFIG_CACHE="$D/migrate/cache/config.php" APP_PACKAGES_CACHE="$D/migrate/cache/packages.php" \\
        APP_SERVICES_CACHE="$D/migrate/cache/services.php" APP_EVENTS_CACHE="$D/migrate/cache/events.php" \\
        DB_CONNECTION=sqlite DB_DATABASE="$D/gateway.sqlite" php artisan migrate --force --path="database/migrations/$migration.php"
    done
    "$B/routing/start" "$D" "$B" start''')
