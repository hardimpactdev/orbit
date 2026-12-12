"""Routed, local-only Docker connectivity controls for a disposable app-dev guest."""
from pathlib import Path
import shlex
import subprocess

import fleet
import registry
import steps

DIRECTORY = '/run/orbit-proof-process-egress'
NAMESPACE = 'orbit-proof-egress'
UNIT = 'orbit-proof-egress-listener'


@registry.step('docker_egress_fixture', ('setup',), {'on', 'actor'}, names_node=True, lock='global')
def docker_egress_fixture(run, args):
    node = args['on']
    actor = int(args['actor'])
    script = Path(__file__).resolve().parents[2] / 'process' / 'egress_fixture.py'
    result = run.fleet.sh(node, f'mkdir -m 700 {DIRECTORY} && cat > {DIRECTORY}/probe.py',
                          stdin_text=script.read_text())
    if result.returncode:
        raise steps.Infra(f'{node}: create Docker egress fixture: {result.stderr}')
    cleanup = (f'systemctl stop {UNIT}; docker rm -f orbit-proof-control; '
               f'ip route del 10.253.243.53/32 dev orbitinst0 proto 186; '
               f'ip route del 10.253.243.54/32 dev orbitinst0 proto 186; '
               f'ip route del 10.253.243.2/32 dev orbitinst0 proto 186; '
               f'ip netns del {NAMESPACE}; rm -rf {DIRECTORY}')
    run.background.append(fleet.Background(run.fleet, node, cleanup))
    # The second port joins the actual app-dev Instance bridge so DNS and private TCP/443
    # encounter the trusted-interface forward drop. The default route handles public replies.
    setup = f"""
set -eu
ns={NAMESPACE}
ip netns add "$ns"
ip link add proof-public type veth peer name wan netns "$ns"
ip link add proof-private type veth peer name lan netns "$ns"
ip link set proof-private master orbitinst0
ip link set proof-public up
ip link set proof-private up
ip addr add 198.18.221.1/30 dev proof-public
ip -n "$ns" link set lo up
ip -n "$ns" link set wan up
ip -n "$ns" link set lan up
ip -n "$ns" addr add 198.18.221.2/30 dev wan
ip -n "$ns" addr add 11.254.254.254/32 dev wan
ip -n "$ns" addr add 10.253.243.53/32 dev lan
ip -n "$ns" addr add 10.253.243.54/32 dev lan
ip -n "$ns" addr add 10.253.243.2/32 dev lan
ip -n "$ns" route add default via 198.18.221.1
ip route add 11.254.254.254/32 via 198.18.221.2
ip route add 10.253.243.53/32 dev orbitinst0 proto 186
ip route add 10.253.243.54/32 dev orbitinst0 proto 186
ip route add 10.253.243.2/32 dev orbitinst0 proto 186
# Route private replies back through the same bridge even with strict rp_filter.
bridge=$(ip -4 -o addr show dev orbitinst0 scope global | awk 'NR==1 {{split($4,a,"/");print a[1]}}')
test -n "$bridge"
ip -n "$ns" route add table 53 "$bridge"/32 dev lan
ip -n "$ns" route add table 53 default via "$bridge" dev lan
ip -n "$ns" rule add from 10.253.243.0/24 table 53
systemd-run --quiet --collect --unit={UNIT} -p Type=notify -p TimeoutStartSec=10 \
  -p NetworkNamespacePath="/run/netns/$ns" python3 {DIRECTORY}/probe.py serve
actor=orbit-process-{actor}-proof-egress-actor
test "$(docker inspect -f '{{{{.HostConfig.Runtime}}}}' "$actor")" = runc
docker run -d -p 127.0.0.1:19865:80 --name orbit-proof-control "$(docker inspect -f '{{{{.Image}}}}' "$actor")"
python3 {DIRECTORY}/probe.py host
python3 {DIRECTORY}/probe.py container orbit-proof-control unmanaged
curl --noproxy '*' -fsS --max-time 3 http://10.232.2.11:8080/health >/dev/null
"""
    result = run.fleet.sh(node, setup, timeout=60)
    if result.returncode:
        raise steps.Infra(f'{node}: routed listener setup or positive control failed: {result.stderr[-500:]}')
    return []


@registry.step('docker_egress_check', ('act',), {'on', 'actor', 'sibling', 'granted'}, names_node=True)
def docker_egress_check(run, args):
    actor = f"orbit-process-{int(args['actor'])}-proof-egress-actor"
    sibling = f"orbit-process-{int(args['sibling'])}-proof-egress-sibling"
    cmd = f'python3 {DIRECTORY}/probe.py container'
    mode = 'grant' if args['granted'] else 'deny'
    checks = [
        f'{cmd} {actor} {mode}', f'{cmd} {sibling} deny',
        "curl --noproxy '*' -fsS --max-time 3 http://127.0.0.1:19864/ -o /dev/null",
    ]
    if args['granted']:
        checks.append(f"pid=$(docker inspect -f '{{{{.State.Pid}}}}' {shlex.quote(actor)}) && test \"$pid\" -gt 1 && "
                      "nsenter -t \"$pid\" -n curl --noproxy '*' -fsS --max-time 3 http://10.232.2.11:8080/health -o /dev/null")
    result = run.fleet.sh(args['on'], ' && '.join(checks), timeout=40)
    return [] if result.returncode == 0 else [f'{mode} packet check failed: {result.stderr[-500:]}']

# Read as the Gateway guest. Signal the writer only after the snapshot is complete,
# then close the HTTP response as soon as the new access-log entry arrives.
FOLLOW_LOG = """
import json, sys, urllib.request
url, marker = sys.argv[1:]
with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(url, timeout=15) as stream:
    if stream.headers.get_content_type() != 'application/x-ndjson':
        sys.exit('expected an NDJSON log stream')
    ready = False
    for raw in stream:
        frame = json.loads(raw)
        if frame['event'] == 'log.ended':
            sys.exit('log stream ended: ' + frame['data']['reason'])
        if frame['event'] == 'log.lines':
            data = frame['data']
            if ready and any(marker in line for line in data['lines']):
                break
            if data.get('first_done'):
                print('ready', flush=True)
                ready = True
    else:
        sys.exit('log stream closed before the access-log entry')
"""


@registry.step('confined_process_log_follow', ('act',), {'on', 'actor'}, names_node=True)
def confined_process_log_follow(run, args):
    actor = int(args['actor'])
    path = f'/?orbit-follow-{actor}'
    url = f'{run.fleet.gateway_url}/api/v1/processes/{actor}/logs?follow=true&lines=1'
    guest = run.fleet.nodes['gateway']['instance']
    reader = run.fleet._incus_cmd('exec', guest, '--', 'timeout', '25', 'python3', '-c',
                                 FOLLOW_LOG, url, f'GET {path} HTTP/')
    with subprocess.Popen(reader, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, text=True) as follow:
        if follow.stdout.readline().strip() != 'ready':
            return ['confined Process log follow did not deliver the initial batch']
        hit = run.fleet.sh(args['on'], f"curl --noproxy '*' -fsS --max-time 4 -o /dev/null "
                                      f"{shlex.quote('http://127.0.0.1:19864' + path)}")
        if hit.returncode:
            return ['could not write the nginx access-log entry']
        if follow.wait():
            return ['confined Process log follow did not deliver the new access-log entry']
    return []
