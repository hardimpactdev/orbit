set -eu
# Runs as root in the image build container, as Orbit's InstanceImage prepare: packages, the Fleet Root CA in the system
# trust store, the accounts, the workspace, the writable Vite+ home, apt's egress proxy and the container environment. `www-data` (33) runs FrankenPHP and the
# Processes; `agent` (2750) owns the workspace and runs the setup steps, with passwordless sudo. instance-image.sh has
# read the package index through the proxy.
export DEBIAN_FRONTEND=noninteractive
apt-get install --yes -q --no-install-recommends ca-certificates acl curl git sudo gcc libc6-dev binutils
{{fleet_root}}mkdir -p /etc/cloud
touch /etc/cloud/cloud-init.disabled
if id ubuntu >/dev/null 2>&1; then userdel --remove ubuntu; fi
if getent group lxd >/dev/null 2>&1; then groupdel lxd; fi
groupadd --gid 2750 agent
useradd --uid 2750 --gid agent --create-home --shell /bin/bash agent
usermod --append --groups www-data agent
install -d -o www-data -g www-data -m 0750 /var/www
passwd --lock agent
chmod 0700 /home/agent
find /etc/sudoers.d -mindepth 1 ! -name README -delete
printf 'agent ALL=(ALL) NOPASSWD:ALL\n' > /etc/sudoers.d/{{prefix}}-agent
chmod 0440 /etc/sudoers.d/{{prefix}}-agent
install -d -o root -g root -m 0755 /etc/{{prefix}}
install -d -o root -g root -m 0755 /var/lib/{{prefix}}
install -d -o agent -g www-data -m 2770 {{workspace}}
setfacl -m g:www-data:rwX -m d:u::rwX,d:g::rwX,d:g:www-data:rwX,d:o::--- {{workspace}}
install -d -o agent -g www-data -m 2770 {{vp_home}}
setfacl -m g:www-data:rwX -m d:u::rwX,d:g::rwX,d:g:www-data:rwX,d:o::--- {{vp_home}}
install -d -o agent -g www-data -m 2770 {{vp_home}}/cache
install -d -o agent -g www-data -m 2770 {{vp_home}}/js_runtime
install -d -o agent -g www-data -m 2770 {{vp_home}}/js_runtime/node
ln -s {{shared_vp_home}}/js_runtime/node/{{node_version}} {{vp_home}}/js_runtime/node/{{node_version}}
for part in bin current {{vp_version}} config.json; do
    ln -s {{shared_vp_home}}/$part {{vp_home}}/$part
done
{{apt_proxy}}mkdir -p /etc/netplan
printf '# Managed by Orbit.\nnetwork:\n  version: 2\n  ethernets:\n    eth0:\n      dhcp4: true\n      dhcp4-overrides:\n        use-dns: false\n        use-domains: false\n' > /etc/netplan/90-{{prefix}}-no-dns.yaml
chmod 0600 /etc/netplan/90-{{prefix}}-no-dns.yaml
mkdir -p /etc/systemd/resolved.conf.d
printf '# Managed by Orbit.\n[Resolve]\nDNS=\nFallbackDNS=\n' > /etc/systemd/resolved.conf.d/90-{{prefix}}-no-dns.conf
chmod 0644 /etc/systemd/resolved.conf.d/90-{{prefix}}-no-dns.conf
echo 'proc /proc proc defaults,hidepid=invisible 0 0' >> /etc/fstab
printf '# Managed by Orbit.\nuser.max_user_namespaces = 0\n' > /etc/sysctl.d/90-{{prefix}}-no-userns.conf
mkdir -p /etc/systemd/system.conf.d
printf '# Managed by Orbit.\n[Manager]\nDefaultEnvironment={{systemd_environment}}\n' > /etc/systemd/system.conf.d/90-{{prefix}}-runtime.conf
printf '# Managed by Orbit.\nexport {{shell_environment}}\n{{shell_pkg_cache}}' > /etc/profile.d/90-{{prefix}}-runtime.sh
systemctl mask systemd-networkd-wait-online.service
apt-get clean
find /var/lib/apt/lists -mindepth 1 -delete
# D-Bus links its copy to /etc/machine-id; a copy that is a file of its own would keep the build's id. The booted container
# cannot write /etc/machine-id itself: instance-image.sh empties it after the container stops.
if [ -f /var/lib/dbus/machine-id ] && [ ! -L /var/lib/dbus/machine-id ]; then rm /var/lib/dbus/machine-id; fi
rm -f /etc/ld.so.cache
