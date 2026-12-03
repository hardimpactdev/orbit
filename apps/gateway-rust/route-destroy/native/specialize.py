"""Adapt the systemd target from the worker proof in the destroy-owned staged copy."""
from pathlib import Path

def change(name, old, new):
    p = Path(name)
    source = p.read_text()
    assert source.count(old) == 1, (name, old)
    p.write_text(source.replace(old, new))

change("manager", "orbit-wr-*.scope", "orbit-rd-*.scope")
change("fixture/target.sh", '# The executor: its binary', '''# Mask the inherited executor journal, identity, bus seed and reports in this overlay.
rm -rf "$M/var/lib/orbit/executor" "$M/etc/orbit/executor"
# The executor: its binary''')
change("fixture/target.sh", 'chroot "$M" ufw --force enable', '''for port in 443/tcp 53/udp 53/tcp; do chroot "$M" ufw allow "$port" >>"$T/ufw-setup.log" 2>&1; done
chroot "$M" ufw --force enable''')

