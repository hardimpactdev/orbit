"""Start the real executor under the target fixture's system manager so its allowlist can be reloaded by restart."""
from pathlib import Path
p = Path('fixture/target.sh')
s = p.read_text()
begin = s.index('nsenter --target "$(cat "$T/manager.pid")"')
end = s.index('touch "$T/ready"', begin)
s = s[:begin] + '''unit_dir="$M/etc/orbit/worker-proof/units"
touch "$T/executor.log" "$M/run/capability-executor.log"
# The manager has its own mount namespace; its /run is the fixture's shared tmpfs.
cat >"$unit_dir/orbit-executor.service" <<'UNIT'
[Unit]
Description=Disposable Orbit executor
DefaultDependencies=no
[Service]
ExecStart=/usr/local/bin/orbit-agent execute serve
StandardError=append:/run/capability-executor.log
UNIT
target_systemctl() {
    nsenter --target "$(cat "$T/manager.pid")" --mount --pid --cgroup --root --wd=/ -- systemctl "$@"
}
target_systemctl daemon-reload
target_systemctl start orbit-executor.service
tail -n +1 -F "$M/run/capability-executor.log" >>"$T/executor.log" &
''' + s[end:]
p.write_text(s)
