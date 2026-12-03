"""Run as root inside a disposable UFW-enabled proof Node."""
import subprocess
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
    main()
