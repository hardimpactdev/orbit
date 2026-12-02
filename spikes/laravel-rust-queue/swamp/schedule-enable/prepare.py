"""Adapt the pinned Process Restart namespace and transport scaffolding to Schedule Enable."""
from pathlib import Path
import runpy
import sys

base = Path(sys.argv[1])
runpy.run_path(str(base / "reference/prepare.py"), run_name="__main__")


def replace(file, before, after):
    path = base / file
    source = path.read_text()
    if source.count(before) != 1:
        raise ValueError(f"{path}: fixture template changed")
    path.write_text(source.replace(before, after))


replace("fixture/fx", 'cp "$A/gateway.sqlite" "$E/gateway.sqlite" && sqlite3 "$E/gateway.sqlite" <"$HERE/fixtures.sql" || die "database"',
        'test ! -e "$E/gateway.sqlite" && touch "$E/gateway.sqlite" || die "database"')
manager = base / "manager"
source = manager.read_text()
start = source.index('cat >"$M/etc/systemd/system/orbit-process-1-chart-worker.service"')
end = source.index('\n(\n', start)
standard_targets = r'''
for target in sysinit timers shutdown network-online; do
    printf '[Unit]\nDescription=Fixture %s target\nDefaultDependencies=no\n' "$target" >"$units/$target.target"
done
'''
manager.write_text((source[:start] + standard_targets + source[end:]).replace("orbit-pr-", "orbit-se-"))
control = (base / "reference/control").read_text()
control = control.replace("ORBIT_ENGINE_KINDS=process.restart", "ORBIT_ENGINE_KINDS=schedule.enable")
start = control.index("sqlite3 ")
end = control.index("php artisan migrate", start)
control = control[:start] + control[end:]
control = control.replace('php artisan migrate --force --no-ansi >"$D/migrate.log" 2>&1',
                          'php artisan migrate --force --no-ansi >"$D/migrate.log" 2>&1\nphp "$B/proof/seed.php" "$D" rows')
control = control.replace("process-restart-fixture", "schedule-enable-fixture")
control = control.replace("systemd.unit.read\", \"systemd.unit.restart", "systemd.unit.ensure")
control = control.replace("systemd.unit.read_replay\", \"systemd.unit.restart_parity", "systemd.unit.strict\", \"systemd.unit.strict_parity")
control_path = base / "proof/control"
control_path.write_text(control)
control_path.chmod(0o700)
