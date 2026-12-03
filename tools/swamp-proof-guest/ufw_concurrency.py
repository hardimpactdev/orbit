"""Run as root inside a disposable UFW-enabled proof Node."""
import json
import subprocess
import sys
import tempfile
import threading
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path


def ufw(*args):
    subprocess.run(['/usr/sbin/ufw', *args], stdout=subprocess.DEVNULL, check=True, timeout=60)


def route(index, *, delete=False):
    address = f'192.0.2.{index}'
    owner = f'proof:clone-{index}-conn'
    ufw(*(['--force', 'route', 'delete'] if delete else ['route']), 'allow', 'in', 'on', 'proofwg0',
        'out', 'on', 'proofbr0', 'from', 'any', 'to', address, 'port', '3773', 'proto', 'tcp', 'comment', owner)


def check_rules(indices, removed, stage):
    saved = Path('/etc/ufw/user.rules').read_text().splitlines()
    for index in indices:
        address = f'192.0.2.{index}'
        comment = f'proof:clone-{index}-conn'.encode().hex()
        record = f'### tuple ### route:allow tcp 3773 {address} any 0.0.0.0/0 in_proofwg0!out_proofbr0 comment={comment}'
        expected = index != removed
        if saved.count(record) != int(expected):
            raise AssertionError(f'{stage}: saved rule for {address}, expected {int(expected)}')
        status = subprocess.run(['iptables', '-w', '5', '-C', 'ufw-user-forward', '-i', 'proofwg0', '-o', 'proofbr0',
                                 '-p', 'tcp', '-d', address, '--dport', '3773', '-j', 'ACCEPT'], capture_output=True, timeout=10, check=False)
        if status.returncode != (0 if expected else 1):
            raise AssertionError(f'{stage}: live rule for {address}, expected {int(expected)}')


def route_removal(agent_sha256, route_id, prefix=()):
    envelope = {'agent_sha256': agent_sha256, 'deadline_ms': 15000,
                'input': {'operation': 'remove', 'route_id': route_id}}
    result = subprocess.run([*prefix, '/usr/local/bin/orbit-agent', 'command', 'firewall.route-lan'],
                            input=json.dumps(envelope), capture_output=True, text=True, timeout=20, check=False)
    return json.loads(result.stdout)


def check_agent_changed_owner(agent_sha256):
    # A private package double lets two successive reads see different owners without touching Node rules.
    package = subprocess.check_output(['dpkg-divert', '--truename', '/usr/sbin/ufw'], text=True).strip()
    with tempfile.TemporaryDirectory(dir='/run') as directory:
        root = Path(directory)
        backend = root / 'backend'
        backend.write_text("""#!/usr/bin/python3
import os
import sys
from pathlib import Path
root = Path(os.environ['UFW_PROOF_DIR'])
if sys.argv[1:] == ['status', 'numbered']:
    owner = 'proof:sibling' if (root / 'observed').exists() else 'orbit:route-7-lan'
    print('Status: active\\n[ 1] 443/tcp ALLOW IN 192.0.2.90 # ' + owner)
    (root / 'observed').touch()
else:
    (root / 'mutation').touch()
""")
        backend.chmod(0o755)
        # Run the supervised half of the pinned command in a fresh systemd invocation. Only this
        # unit sees the fixture backend. The installed frontend and agent run at their normal paths.
        unit = ['systemd-run', '--quiet', '--pipe', '--wait', '--collect',
                '--setenv=ORBIT_AGENT_SUPERVISED=1', f'--setenv=ORBIT_AGENT_LOCK_DIR={root}',
                f'--setenv=UFW_PROOF_DIR={root}', f'--property=BindReadOnlyPaths={backend}:{package}',
                '--property=TemporaryFileSystem=/run/orbit-firewall:mode=0700', '--']
        reply = route_removal(agent_sha256, 7, unit)
        if (reply.get('error', {}).get('code') != 'firewall.remove_failed' or not (root / 'observed').exists()
                or (root / 'mutation').exists()):
            raise AssertionError(f'The delivered caller did not preserve the changed owner: {reply}')


def check_agent_removal(agent_sha256):
    # Exercise the binary that base converge just installed, with the same digest its Gateway sends.
    route_id = 9876543210
    owner = f'orbit:route-{route_id}-lan'
    sibling = 'proof:agent-sibling'
    def status():
        return subprocess.check_output(['/usr/sbin/ufw', 'status', 'numbered'], text=True, timeout=10)
    before = status()
    if owner in before or sibling in before:
        raise AssertionError('The fixture requires unused agent rules')
    rules = [('192.0.2.90', owner), ('192.0.2.91', sibling)]
    try:
        for address, comment in rules:
            ufw('allow', 'from', address, 'to', 'any', 'port', '443', 'proto', 'tcp', 'comment', comment)
        reply = route_removal(agent_sha256, route_id)
        after = status()
        if reply != {'ok': True, 'data': {'matches': True}} or owner in after or sibling not in after:
            raise AssertionError('The delivered firewall command must remove only its own rule')
    finally:
        for address, comment in rules:
            ufw('--force', 'delete', 'allow', 'from', address, 'to', 'any', 'port', '443', 'proto', 'tcp', 'comment', comment)


def main():
    indices = range(1, 10)
    removed = indices[-1]
    if 'proofwg0' in Path('/etc/ufw/user.rules').read_text():
        raise AssertionError('The fixture requires unused proof interfaces')
    route(removed)
    barrier = threading.Barrier(len(indices), timeout=10)

    def change(index):
        barrier.wait()
        route(index, delete=index == removed)

    try:
        with ThreadPoolExecutor(max_workers=len(indices)) as pool:
            list(pool.map(change, indices))
        check_rules(indices, removed, 'before reload')
        # A destroy can plan against an earlier owner of the same traffic tuple.
        ufw('--force', 'route', 'delete', 'allow', 'in', 'on', 'proofwg0', 'out', 'on', 'proofbr0',
            'from', 'any', 'to', '192.0.2.1', 'port', '3773', 'proto', 'tcp', 'comment', 'proof:previous-owner')
        ufw('reload')
        check_rules(indices, removed, 'after reload')
        print('8 surviving routes saved and live before and after reload, deleted route absent')
    finally:
        for index in indices:
            route(index, delete=True)


if __name__ == '__main__':
    check_agent_removal(sys.argv[1])
    check_agent_changed_owner(sys.argv[1])
    main()
