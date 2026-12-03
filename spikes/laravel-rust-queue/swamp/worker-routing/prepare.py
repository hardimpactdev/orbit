"""Specialize the existing namespace fixture without changing its code or starting a competing consumer."""
import pathlib
import sys

base = pathlib.Path(sys.argv[1])
def replace(path, before, after):
    file = base / path
    data = file.read_text()
    assert data.count(before) == 1, (path, before)
    file.write_text(data.replace(before, after))

holder = base / "fixture/holder.sh"
holder.write_text(holder.read_text().split('if [[ -n ${FX_FIREWALL_PARITY_BACKEND:-} ]]')[0] + 'readlink /proc/$$/ns/net >"$E/netns"\ntouch "$E/ready"\nsleep infinity &\nwait\n')
replace("fixture/fx", "sudo -n setsid unshare", 'sudo -n setsid systemd-run --quiet --scope --unit="orbit-$NAME" -p Delegate=yes unshare')
replace("fixture/target.sh", "printf 'firewall\\n'", "printf 'firewall\\nhost\\n'")
replace("fixture/target.sh", 'chroot "$M" /usr/local/bin/orbit-agent execute serve', 'bash "$(dirname "$0")/../manager" "$T" "$M"\nnsenter --target "$(cat "$T/manager.pid")" --mount --pid --cgroup --root --wd=/ -- /usr/local/bin/orbit-agent execute serve')
replace("routing/start", "unset ORBIT_EXECUTOR_SIGNING_KEY ORBIT_NATS_SEED", 'source "$D/worker-env"')
replace("routing/start", 'source "$D/env.sh"', 'source "$D/env.sh"\nsource "$D/worker-env"')
replace("routing/start", 'socket="$R/backend.sock"', 'socket="${WORKER_PROOF_FIREWALL_SOCKET:-$R/backend.sock}"')
replace("fixture/fx", 'nsenter --target "$(cat "$0/target/pid")" --net --mount chroot "$(cat "$0/target/root")"', 'nsenter --target "$(cat "$0/target/manager.pid")" --net --mount --pid --cgroup --root --wd=/ --')
