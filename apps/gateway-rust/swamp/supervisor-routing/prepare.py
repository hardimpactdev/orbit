"""Install the private supervisor in the pinned worker rehearsal and select the registered Gateway queue."""
from pathlib import Path
import sys

base = Path(sys.argv[1])


def replace(file, before, after):
    path = base / file
    source = path.read_text()
    if source.count(before) != 1:
        raise ValueError(f"{path}: expected one occurrence of {before!r}")
    path.write_text(source.replace(before, after))


replace("fx", "/home/orbit/fw-proof/worker-routing", str(base))
replace("fixture/holder.sh", 'touch "$E/ready"', f'bash "{base}/rehearsal/manager" "$E" "{base}" || fail "Gateway systemd"\ntouch "$E/ready"')
queue_env = "ORBIT_GATEWAY_QUEUE_DRIVER=redis ORBIT_GATEWAY_QUEUE_CONNECTION=supervisor-local"
for path in ["control", "routing/start"]:
    replace(path, "ORBIT_GATEWAY_QUEUE_DRIVER=database", queue_env)
replace("control", '        launch consumer php artisan orbit:engine-consume\n        launch queue php artisan queue:work database --queue=operation-starts --sleep=1 --tries=1 --timeout=120',
        '        "$B/rehearsal/services" "$D" "$B" start')
replace("control", "        worker\n", "")

replace("probe.py", "elif action=='php':", """elif action=='queued-php':
    admitted=admit('process')
    assert owner('process') is None and operation('process')['status']=='queued'
    assert tap('process','order') == [] and tap('process','receipt') == []
    print(json.dumps({'queued_php':admitted,'orders_while_horizon_stopped':0}))
elif action=='php':""")

# The dashboard candidate adds an outbox table. Apply its shipped migration
# before this fixture's first ordinary FPM request or consumer startup.
for path in sorted((base / "php/apps/gateway/database/migrations").glob("2027_04_02_*_create_rust_firewall_*.php")):
    migration = str(path.relative_to(base / "php/apps/gateway"))
    replace("control", f"        php artisan migrate --force --path={migration}\n", "")
    hook = 'php "$gateway/artisan" config:cache --no-ansi >/dev/null'
    replace("routing/start", hook, f'if [[ $action == start ]]; then php "$gateway/artisan" migrate --force --path={migration}; fi\n{hook}')
