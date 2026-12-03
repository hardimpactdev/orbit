"""Specialize only the private copies of the proven namespace fixture."""
from pathlib import Path
import sys

root = Path(sys.argv[1])


def replace(path, before, after):
    path = root / path
    text = path.read_text()
    if text.count(before) != 1:
        raise ValueError(f'unexpected input {path}: {before}')
    path.write_text(text.replace(before, after))


replace('manager', 'orbit-process-1-worker.service', 'orbit-process-1-chart-worker.service')
replace('manager', '$M/etc/orbit/worker-proof/units', '$M/etc/systemd/system')
replace('manager', "Type=oneshot\nRemainAfterExit=yes\nExecStart=/bin/sh -c 'echo running >> /run/proof-service-starts'",
        'Type=simple\nExecStart=/usr/bin/sleep infinity')
replace('manager', 'SYSTEMD_UNIT_PATH=/etc/orbit/worker-proof/units:/etc/systemd/system',
        'SYSTEMD_UNIT_PATH=/etc/systemd/system')
replace('fixture/target.sh', 'bash "$(dirname "$0")/../manager"',
        '''mount -t tmpfs -o mode=0755 start-systemd-units "$M/etc/systemd/system"
bash "$(dirname "$0")/../manager"''')
replace('fixture/target.sh', 'mkdir -p "$M/etc/orbit/executor" "$M/var/lib/orbit/executor"',
        '''mkdir -p "$M/etc/orbit/executor" "$M/var/lib/orbit/executor"
mount -t tmpfs -o mode=0755 start-executor-config "$M/etc/orbit/executor"
mount -t tmpfs -o mode=0700 start-executor-state "$M/var/lib/orbit/executor"''')
replace('fixture/target.sh', "printf 'firewall\\nhost\\n'", "printf 'host\\n'")
replace('routing/start', '''    SPIKE_FIREWALL_SOCKET="$socket" SPIKE_TRACE_FAMILY_INGRESS=1 setsid "$bundle/rust-gateway" serve >"$R/rust.log" 2>&1 </dev/null &
    for i in {1..100}; do test -S "$socket" && break; sleep .1; done
    test -S "$socket" || { cat "$R/rust.log"; exit 1; }''', '''    if [[ -n ${ORBIT_RUST_PROCESS_SOCKET:-} ]]; then
        SPIKE_PROCESS_SOCKET="$ORBIT_RUST_PROCESS_SOCKET" SPIKE_TRACE_FAMILY_INGRESS=1 setsid "$bundle/gateway" serve >"$R/rust.log" 2>&1 </dev/null &
        echo $! >"$D/server.pid"
        for i in {1..100}; do test -S "$ORBIT_RUST_PROCESS_SOCKET" && break; sleep .1; done
        test -S "$ORBIT_RUST_PROCESS_SOCKET" || { cat "$R/rust.log"; exit 1; }
    fi''')
replace('routing/start', 'start|rust) export ORBIT_RUST_FAMILIES=firewall ORBIT_RUST_SOCKET="$socket" ;;', 'start|rust) unset ORBIT_RUST_FAMILIES ;;')
replace('routing/start', 'firewall_owner=$([[ $action == php ]] && echo php || echo rust)',
        'process_admission=$([[ -n ${ORBIT_RUST_PROCESS_SOCKET:-} ]] && echo rust || echo php)')
routing = root / 'routing/start'
routing.write_text(routing.read_text().replace('127.0.0.1', '10.231.0.1'))
