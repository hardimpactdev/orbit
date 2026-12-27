#!/usr/bin/env bash
# The virtual machine that runs the live proofs, and the GitHub runner in it. README.md says why it is one.
#
#   proofs/host/setup-vm.sh vm       make the machine and all a proof run needs in it, at pinned versions
#   proofs/host/setup-vm.sh runner   move this host's registered proof runner into it, without a new registration
#
# Run it on the host as a user who may use Incus and sudo. It only ever adds resources named orbit-proof-vm and
# orbitproof0, and it never changes the active project. CPUS, MEMORY, DISK, POOL and SUBNET override the sizes below.
# When Zabbly rotates out this build, set INCUS_DEBS to a folder with all three debs from Orbit's mirror.
set -euo pipefail

VM=orbit-proof-vm
BRIDGE=orbitproof0
CPUS=${CPUS:-12} MEMORY=${MEMORY:-24GiB} DISK=${DISK:-384GiB} POOL=${POOL:-400GiB} SUBNET=${SUBNET:-10.246.1}
INCUS=7.8
BUN=1.4.3 BUN_SHA256=3e730528d89775f03f87f05c06787c4df4099d0a37f3f252e7b829cb23816e18
NATS=2.15.2 NATS_SHA256=67cb8e10bc6f0c4b47f75a728529a20953dbae2a4f9a4a52ae8517d65ae303ff
ZABBLY=4EFC590696CB15B87C73A3AD82CC8797C838DCFD
HOME_DIR=/var/lib/orbit-proof RUNNER=/var/lib/orbit-proof/actions-runner
here=$(cd "$(dirname "$0")" && pwd)

die() { echo "setup-vm: $*" >&2; exit 1; }
in_vm() { incus --project "$VM" "$@" </dev/null; }
# Wait for the client's first line so the command cannot exit before the control socket connects.
run() { { echo; cat; } | incus --project "$VM" exec "$VM" -T -- sh -c 'IFS= read -r _ && exec "$@"' gate "$@"; }

make_vm() {
  # A block device or loop file on ZFS stalls every other project on that pool, and a RAM disk takes what the proofs need.
  local disks=/var/lib/incus/disks files
  files=$(stat -f -c %T "$disks")
  [[ $files == ext2/ext3 || $files == xfs ]] || die "$disks is on $files, and the loop file needs ext4 or xfs"
  [[ -e /dev/kvm ]] || die "no /dev/kvm"

  incus project create "$VM" -c features.images=true -c features.profiles=true -c features.storage.volumes=true </dev/null
  # Proof code reaches the internet and nothing of this host or its networks.
  incus network acl create "$VM" </dev/null
  incus network acl rule add "$VM" egress action=reject state=enabled destination=0.0.0.0/8,10.0.0.0/8,100.64.0.0/10,127.0.0.0/8,169.254.0.0/16,172.16.0.0/12,192.0.0.0/24,192.168.0.0/16,198.18.0.0/15,224.0.0.0/3 </dev/null
  incus network acl rule add "$VM" egress action=reject state=enabled destination=::/0 </dev/null
  incus network acl rule add "$VM" egress action=allow state=enabled destination=0.0.0.0/0 </dev/null
  incus network create "$BRIDGE" "ipv4.address=$SUBNET.1/24" ipv4.nat=true ipv6.address=none "security.acls=$VM" \
    security.acls.default.egress.action=reject security.acls.default.ingress.action=reject </dev/null
  if sudo ufw status 2>/dev/null | grep -q '^Status: active'; then
    sudo ufw route allow in on "$BRIDGE" comment "$VM"
  fi

  # Nothing in here outlives a crash usefully, so neither the filesystem nor the machine's disk waits for a flush.
  in_vm storage create "$VM" btrfs "size=$POOL" btrfs.mount_options=user_subvol_rm_allowed,nobarrier
  in_vm init images:ubuntu/26.04 "$VM" --no-profiles --vm -s "$VM" -d "root,size=$DISK" -d root,io.cache=unsafe \
    -c security.secureboot=false -c "limits.cpu=$CPUS" -c "limits.memory=$MEMORY" -c boot.autostart=true
  in_vm config device add "$VM" eth0 nic "network=$BRIDGE" name=eth0 "ipv4.address=$SUBNET.21"
  start_vm

  in_vm file push --create-dirs "$here"/setup-vm.sh "$here"/job-started-hook.{sh,py} "$VM/root/setup/"
  [[ -z ${INCUS_DEBS:-} ]] || in_vm file push "$INCUS_DEBS"/incus*.deb "$VM/root/setup/"
  run bash /root/setup/setup-vm.sh guest </dev/null
}

# Check readiness through the VM's state to avoid the early command exit race.
start_vm() {
  in_vm start "$VM"
  for _ in {1..600}; do
    incus query "/1.0/instances/$VM/state?project=$VM" </dev/null | python3 -c '
import json, sys
state = json.load(sys.stdin)
found = [a["address"] for nic in (state["network"] or {}).values() for a in nic["addresses"]]
sys.exit(not (state["processes"] > 0 and sys.argv[1] in found))' "$SUBNET.21" && return
    sleep 0.5
  done
  die "the machine did not start"
}

fetch() { curl -fsSL --retry 3 -o "$2" "$1" && echo "$3  $2" | sha256sum -c --quiet; }

make_guest() {
  export DEBIAN_FRONTEND=noninteractive LC_ALL=C
  cd /root/setup
  local apt=(apt-get -qq -o Acquire::ForceIPv4=true -o Acquire::Retries=3)
  "${apt[@]}" update
  "${apt[@]}" install -y --no-install-recommends btrfs-progs uidmap qemu-system-x86 qemu-utils ovmf nftables iptables \
    git curl jq zstd unzip python3 gpg ca-certificates cloud-guest-utils "$(apt-cache pkgnames libicu | grep -E '^libicu[0-9]+$')" >/dev/null
  growpart /dev/sda 2 || true
  resize2fs /dev/sda2
  # Incus looks for /dev/kvm once, when it starts. At boot it can be ahead of udev, and then it runs no virtual machine.
  grep -q -w svm /proc/cpuinfo && echo kvm_amd >/etc/modules-load.d/kvm.conf || echo kvm_intel >/etc/modules-load.d/kvm.conf
  # Worlds freeze sleeping Instances and swap them out, which fails without swap.
  fallocate -l 24G /swapfile
  chmod 600 /swapfile
  mkswap -q /swapfile
  swapon /swapfile
  echo '/swapfile none swap sw 0 0' >>/etc/fstab
  # Enough IDs for the containers inside a world's own containers.
  for file in /etc/subuid /etc/subgid; do
    sed -i '/^root:/d' "$file"
    echo root:1000000:1000000000 >>"$file"
  done

  if ! compgen -G 'incus*.deb' >/dev/null; then
    curl -fsSL https://pkgs.zabbly.com/key.asc -o /etc/apt/keyrings/zabbly.asc
    gpg --show-keys --with-colons /etc/apt/keyrings/zabbly.asc | grep -q "^fpr:*$ZABBLY:" || die "wrong Zabbly key"
    echo "deb [signed-by=/etc/apt/keyrings/zabbly.asc] https://pkgs.zabbly.com/incus/stable $(. /etc/os-release && echo "$VERSION_CODENAME") main" \
      >/etc/apt/sources.list.d/zabbly-incus.list
    "${apt[@]}" update
    local build
    build=$(apt-cache madison incus | awk -v wanted="$INCUS-" '{v=$3; sub(/^[0-9]+:/, "", v)} index(v, wanted) == 1 {print $3; exit}')
    [[ -n $build ]] || die "Zabbly no longer has Incus $INCUS, set INCUS_DEBS"
    (cd /root/setup && apt-get -qq download "incus=$build" "incus-base=$build" "incus-client=$build")
  fi
  "${apt[@]}" install -y --no-install-recommends ./incus*.deb >/dev/null
  apt-mark hold incus incus-base incus-client >/dev/null
  incus admin waitready --timeout 60
  [[ $(incus query /1.0 </dev/null | jq -r .environment.server_version) == "$INCUS" ]] || die "Incus is not $INCUS"

  fetch "https://github.com/oven-sh/bun/releases/download/bun-v$BUN/bun-linux-x64.zip" bun.zip "$BUN_SHA256"
  fetch "https://github.com/nats-io/nats-server/releases/download/v$NATS/nats-server-v$NATS-linux-amd64.tar.gz" nats.tar.gz "$NATS_SHA256"
  unzip -qoj bun.zip '*/bun' -d /usr/local/bin
  tar -xzf nats.tar.gz -C /usr/local/bin --strip-components=1 --no-same-owner --wildcards '*/nats-server'

  # The runner's user drives Incus and has no other right, sudo included.
  useradd --system --create-home --home-dir "$HOME_DIR" --shell /bin/bash --groups incus-admin,kvm orbit-proof
  incus project create orbit-proofs -c features.images=true -c features.profiles=true -c features.storage.volumes=true </dev/null
  # The templates take 120 GiB, and an old one goes only when its replacement is ready.
  incus storage create orbit-proofs btrfs size=256GiB btrfs.mount_options=user_subvol_rm_allowed,nobarrier </dev/null

  install -d /etc/orbit-proof
  install -m 0755 job-started-hook.{sh,py} /etc/orbit-proof/
  cat >/etc/orbit-proof/runner.env <<'ENV'
LANG=C.UTF-8
ACTIONS_RUNNER_HOOK_JOB_STARTED=/etc/orbit-proof/job-started-hook.sh
ORBIT_RUNNER_WORK=/var/lib/orbit-proof/actions-runner/_work
ORBIT_PROOF_PROJECT=orbit-proofs
ORBIT_PROOF_POOL=orbit-proofs
ORBIT_PROOF_GOLDEN=1
ORBIT_TEST_NATS_SERVER=/usr/local/bin/nats-server
ENV
  rm -rf /root/setup
}

# The registration is a few files, and GitHub takes one connection for it. So the host's service ends first and for good.
move_runner() {
  local unit backup=$RUNNER.host-backup
  unit=$(sudo cat "$RUNNER/.service")
  [[ $unit == actions.runner.* ]] || die "no registered runner in $RUNNER"
  sudo test ! -e "$backup" || die "$backup exists already"
  sudo systemctl disable --now "$unit"
  sudo install -d "$backup"
  sudo tar -C "$RUNNER" --exclude=./_work --exclude=./_diag -cf - . | sudo tar -C "$backup" --no-same-owner -xf -
  sudo cp "/etc/systemd/system/$unit" "$backup/"
  # The copy brought the folder's own mode with it, and the credentials in it are for root alone.
  sudo chmod 0700 "$backup"
  sudo tar -C "$backup" -cf - . | run bash -c "
    set -e
    install -d -o orbit-proof -g orbit-proof $RUNNER
    tar -C $RUNNER -xf -
    mv $RUNNER/$unit /etc/systemd/system/
    cp /etc/orbit-proof/runner.env $RUNNER/.env
    ! test -e $RUNNER/job-started-hook.sh || install -m 0755 $RUNNER/job-started-hook.sh /etc/orbit-proof/earlier-hook.sh
    rm -f $RUNNER/job-started-hook.sh
    chown -R orbit-proof:orbit-proof $RUNNER
    # After a restart of the machine, Incus must be up before a job comes in.
    install -d /etc/systemd/system/$unit.d
    printf '[Unit]\nWants=incus.service\nAfter=incus.service\n' >/etc/systemd/system/$unit.d/incus.conf
    systemctl daemon-reload
    systemctl enable --now $unit
  "
}

case ${1:-} in
  vm) make_vm ;;
  runner) move_runner ;;
  guest) make_guest ;;
  *) die "usage: setup-vm.sh vm | runner" ;;
esac
