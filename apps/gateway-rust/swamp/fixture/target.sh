#!/usr/bin/env bash
# The disposable firewall target, run as root by fixture/holder.sh inside its own network and mount namespaces
# (`unshare --net --mount`): a private copy of / (an overlay whose upper layer is a tmpfs, so nothing reaches the host's
# files), ufw and iptables-nft from the unpacked Ubuntu packages, the executor's settings, and the real `orbit-agent execute
# serve` chrooted into it. Its only link is the veth the namespace script gives it, 10.231.0.2/30.
#   firewall-target.sh <evidence dir> <unpacked package root> <orbit-agent binary> <gateway.pub>
set -euo pipefail
E=$1 PKG=$2 AGENT=$3 PUB=$4
T=$E/target
echo $$ >"$T/pid"
until [[ -e $T/go ]]; do sleep 0.1; done
ip link set lo up
ip addr add 10.231.0.2/30 dev vt
ip link set vt up

# The private root: an overlay of / with a tmpfs upper layer.
mkdir -p "$T/fs"
mount -t tmpfs -o mode=0700 spike-target "$T/fs"
mkdir -p "$T/fs/upper" "$T/fs/work" "$T/fs/root"
M=$T/fs/root
mount -t overlay spike-target -o "lowerdir=/,upperdir=$T/fs/upper,workdir=$T/fs/work" "$M"
mount -t proc proc "$M/proc"
mount --rbind /dev "$M/dev"
mount -t tmpfs tmpfs "$M/run"
mount -t tmpfs tmpfs "$M/tmp"
echo "$M" >"$T/root"

# ufw and iptables-nft, as the packages and ufw's postinst place them.
cp -a "$PKG/usr/sbin/ufw" "$PKG/usr/sbin/xtables-nft-multi" "$M/usr/sbin/"
for name in iptables iptables-restore iptables-save ip6tables ip6tables-restore ip6tables-save; do
    ln -sf xtables-nft-multi "$M/usr/sbin/$name"
done
cp -a "$PKG/usr/lib/x86_64-linux-gnu/." "$M/usr/lib/x86_64-linux-gnu/"
cp -a "$PKG/usr/lib/python3/dist-packages/ufw" "$M/usr/lib/python3/dist-packages/"
cp -a "$PKG/usr/share/ufw" "$M/usr/share/"
cp -a "$PKG/usr/lib/ufw" "$M/usr/lib/"
mkdir -p "$M/etc/ufw/applications.d" "$M/etc/default"
cp -a "$PKG/etc/default/ufw" "$M/etc/default/ufw"
cp -a "$PKG/etc/ufw/sysctl.conf" "$M/etc/ufw/"
for f in before.rules after.rules before6.rules after6.rules user.rules user6.rules ufw.conf before.init after.init; do
    cp "$M/usr/share/ufw/$f" "$M/etc/ufw/$f"
done
chmod 0640 "$M"/etc/ufw/*.rules
# The packages' files belong to root, as dpkg installs them (ufw warns about any other owner).
chown -R root:root "$M/etc/ufw" "$M/etc/default/ufw" "$M/usr/sbin/ufw" "$M/usr/lib/ufw" "$M/usr/share/ufw" "$M/usr/lib/python3/dist-packages/ufw"

# The executor: its binary, the test key it pins, the firewall family only, Node 2, and the private bus.
install -m 0755 "$AGENT" "$M/usr/local/bin/orbit-agent"
mkdir -p "$M/etc/orbit/executor" "$M/var/lib/orbit/executor"
install -m 0644 "$PUB" "$M/etc/orbit/executor/gateway.pub"
if [[ -f $E/enabled ]]; then
    install -m 0644 "$E/enabled" "$M/etc/orbit/executor/enabled"
else
    printf 'firewall\n' >"$M/etc/orbit/executor/enabled"
fi
printf '2\n' >"$M/etc/orbit/executor/node"
printf '16\n' >"$M/etc/orbit/executor/restore-threads"
printf '{"url":"nats://10.231.0.1:14222"}\n' >"$M/etc/orbit/executor/nats.json"

# A firewall that drops what it does not allow; SSH stays open as on a Node.
chroot "$M" ufw --force reset >"$T/ufw-setup.log" 2>&1
chroot "$M" ufw default deny incoming >>"$T/ufw-setup.log" 2>&1
chroot "$M" ufw allow 22/tcp >>"$T/ufw-setup.log" 2>&1
chroot "$M" ufw --force enable >>"$T/ufw-setup.log" 2>&1
# A service on the port the spike opens, to prove the rule admits real traffic.
setpriv --reuid=nobody --regid=nogroup --clear-groups python3 -I -m http.server 8443 --bind 10.231.0.2 --directory /usr/share \
    >"$T/service.log" 2>&1 &
chroot "$M" /usr/local/bin/orbit-agent execute serve 2>"$T/executor.log" &
echo $! >"$T/executor.pid"
touch "$T/ready"
wait
