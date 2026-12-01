"""Use the worker rehearsal's isolated processes, with the selected PHP release and dashboard fixture."""
from pathlib import Path
import sys

base, release = Path(sys.argv[1]), sys.argv[2]

def replace(path, before, after):
    file = base / path
    text = file.read_text()
    if text.count(before) != 1:
        raise ValueError(f'{path}: expected one occurrence of {before!r}')
    file.write_text(text.replace(before, after))

if release in ('stock', 'php'):
    replace('routing/start', 'start|rust) export ORBIT_RUST_FIREWALL_SOCKET="$socket"',
            'start|rust) unset ORBIT_RUST_FIREWALL_SOCKET')
    replace('routing/start', '["rust_family_sockets"]["firewall"];', '["rust_family_sockets"]["firewall"] ?? "";')
    replace('routing/start', '$([[ $action == php ]] && echo php || echo rust)', 'php')
if release == 'stock':
    replace('control', '\n        worker\n', '\n')
replace('control', '        launch nats ', '        "$B/realtime" "$D" "$B" init\n        launch nats ')
replace('fixture/holder.sh', 'ip link set lo up', 'ip link set lo up\nsysctl -qw net.ipv4.ip_unprivileged_port_start=443')

if release in ('php', 'rust'):
    migrations = sorted((base / 'php/apps/gateway/database/migrations').glob('2027_04_02_*_create_rust_firewall_*.php'))
    assert migrations, 'candidate has no firewall notice schema'
    commands = ''.join(f'        php artisan migrate --force --path={p.relative_to(base / "php/apps/gateway")}\n' for p in migrations)
    replace('control', '        "$B/realtime" "$D" "$B" init', f'{commands}        "$B/realtime" "$D" "$B" init')
