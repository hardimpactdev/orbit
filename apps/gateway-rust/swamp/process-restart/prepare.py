"""Specialize the worker proof namespace mechanics in the Restart fixture only."""
from pathlib import Path
import sys

base = Path(sys.argv[1])


def replace(path, before, after):
    file = base / path
    content = file.read_text()
    if content.count(before) != 1:
        raise ValueError(f"{path}: fixture template changed")
    file.write_text(content.replace(before, after))


holder = base / "fixture/holder.sh"
holder.write_text(holder.read_text().split("# A second source")[0] + """
readlink /proc/$$/ns/net >"$E/netns"
touch "$E/ready"
sleep infinity &
wait
""")
replace("fixture/fx", "sudo -n setsid unshare",
        'sudo -n setsid systemd-run --quiet --scope --unit="orbit-$NAME" -p Delegate=yes unshare')
replace("fixture/fx",
        'nsenter --target "$(cat "$0/target/pid")" --net --mount chroot "$(cat "$0/target/root")"',
        'nsenter --target "$(cat "$0/target/manager.pid")" --net --mount --pid --cgroup --root --wd=/ --')

target = base / "fixture/target.sh"
content = target.read_text()
start = content[:content.index("# ufw and iptables-nft")]
config = content[content.index("install -m 0755"):content.index("# A firewall")]
config = config.replace("printf 'firewall\\n'", "printf 'host\\n'")
config = config.replace('mkdir -p "$M/etc/orbit/executor" "$M/var/lib/orbit/executor"',
                        '''mkdir -p "$M/etc/orbit/executor" "$M/var/lib/orbit/executor"
mount -t tmpfs -o mode=0700 restart-proof-journal "$M/var/lib/orbit/executor"''')
target.write_text(start + config + r'''
mkdir -p "$M/etc/orbit/restart-proof" "$M/run/sshd"
install -m 0600 "$E/keys/fixture-ssh.pub" "$M/etc/orbit/restart-proof/authorized_keys"
ssh-keygen -q -t ed25519 -N '' -f "$M/etc/orbit/restart-proof/host"
cat "$M/etc/orbit/restart-proof/host.pub" >"$T/host.pub"
cat >"$M/etc/orbit/restart-proof/sshd_config" <<'SSH'
Port 2222
ListenAddress 10.231.0.2
HostKey /etc/orbit/restart-proof/host
AuthorizedKeysFile /etc/orbit/restart-proof/authorized_keys
PubkeyAuthentication yes
PermitRootLogin prohibit-password
PasswordAuthentication no
KbdInteractiveAuthentication no
UsePAM no
PidFile /run/sshd-restart-proof.pid
SSH
bash "$(dirname "$0")/../manager" "$T" "$M"
enter() {
    nsenter --target "$(cat "$T/manager.pid")" --mount --pid --cgroup --root --wd=/ -- "$@"
}
enter /usr/sbin/sshd -D -e -f /etc/orbit/restart-proof/sshd_config >"$T/sshd.log" 2>&1 &
enter /usr/local/bin/orbit-agent execute serve 2>"$T/executor.log" &
echo $! >"$T/executor.pid"
touch "$T/ready"
wait
''')
replace("fixture/fx", 'mkdir -m 0700 "$E/keys" "$E/nats"',
        '''mkdir -m 0700 "$E/keys" "$E/nats"
    ssh-keygen -q -t ed25519 -N '' -f "$E/keys/fixture-ssh" || die "SSH fixture key"''')
replace("manager", "orbit-wr-", "orbit-pr-")
replace("manager", 'cat >"$units/orbit-process-1-worker.service" <<\'UNIT\'',
        'cat >"$M/etc/systemd/system/orbit-process-1-chart-worker.service" <<\'UNIT\'')
replace("manager", "Type=oneshot\nRemainAfterExit=yes\nExecStart=/bin/sh -c 'echo running >> /run/proof-service-starts'",
        "Type=simple\nExecStart=/bin/sleep infinity")
