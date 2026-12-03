"""Run the pinned HTTP fixture inside a native workflow's disposable namespace."""

import json
import os
from pathlib import Path
import shutil
import signal
import socket
import subprocess
import sys

import probe


def run(owner, attempt, release, artifacts, rust):
    namespace = os.readlink('/proc/self/ns/net')
    assert socket.if_nameindex() == [(1, 'lo')]
    (attempt / 'namespace').write_text(namespace + '\n')
    assert os.getuid() == 1000  # orbit on this runner
    executables = {
        'vaultwarden': artifacts / 'vaultwarden',
        'nats': artifacts / 'nats-server',
        'php': Path(shutil.which('php')),
    }
    if rust:
        executables['rust'] = rust
    running = {}
    launch = probe.launch

    def verified_launch(stack, directory, name, args, env, cwd):
        process = launch(stack, directory, name, args, env, cwd)
        if name not in executables:
            return process
        expected = executables[name]
        expected_hash = probe.sha256(expected)

        def find_executable():
            if process.poll() is not None:
                raise RuntimeError(f'{name} exited during executable verification')
            children = Path(f'/proc/{process.pid}/task/{process.pid}/children')
            candidates = [int(pid) for pid in children.read_text().split()] if name in ('php', 'rust') else [process.pid]
            for pid in candidates:
                exe = Path(f'/proc/{pid}/exe')
                if exe.exists() and exe.samefile(expected):
                    return pid, probe.sha256(exe)
            return None

        pid, digest = probe.wait(find_executable)
        assert digest == expected_hash
        running[name] = {'namespace_pid': pid, 'staged_sha256': expected_hash, 'running_sha256': digest}
        (attempt / 'running.json').write_text(json.dumps(running, sort_keys=True) + '\n')
        return process

    probe.launch = verified_launch
    observation = probe.leg(owner, attempt / 'runtime', release / 'apps/gateway', artifacts, rust)
    commit, tree, sdk = (release / 'source').read_text().splitlines()
    observation.update(source_commit=commit, gateway_tree=tree, sdk_tree=sdk,
                       source_manifest_sha256=probe.sha256(release / 'source.sha256'),
                       front_controller_sha256=probe.sha256(release / 'apps/gateway/public/index.php'),
                       composer_lock_sha256=probe.sha256(release / 'apps/gateway/composer.lock'),
                       namespace=namespace, namespace_interfaces=['lo'], runner_user='orbit', running_executables=running)
    assert set(running) == set(executables)
    if rust:
        assert observation['rust_sha256'] == running['rust']['running_sha256']
    (attempt / 'observation.json').write_text(json.dumps(observation, sort_keys=True, indent=2) + '\n')
    print(json.dumps(observation, sort_keys=True))


def summarize(owner, path):
    data = json.loads(path.read_text())
    first, replay = data['replies']
    assert first['status'] == replay['status'] == 202
    assert first['data']['status'] == replay['data']['status'] == 'succeeded'
    assert first['data']['id'] == replay['data']['id'] == data['operation_id']
    assert first['data']['input'] == {'intent': {'keep_items': True}}
    assert first['data']['result'] == {'outcome': 'succeeded', 'data': {'backend': 'absent'}}
    assert data['owner'] == owner
    assert data['before'] == data['after'] and len(data['after']) == 1
    assert data['local_start'] == {'configured': True, 'items': 1}
    assert data['local_end']['configured'] is False and data['local_end']['items'] == 0
    assert len(data['notices']) == 3 and len(data['audit']) == 2
    assert data['network_connects'] == 0 and data['machine_stream_messages']['ORDERS'] == 0
    assert data['machine_stream_messages']['ENGINE'] == data['machine_stream_messages']['RECEIPTS'] == 0
    assert bool(data['ingress']) == (owner == 'rust')
    actual = data['running_executables'].get('rust')
    assert bool(actual) == (owner == 'rust')
    print(json.dumps({'owner': owner, 'http': first['status'], 'status': first['data']['status'],
                      'backend': first['data']['result']['data']['backend'], 'same_key_same_id': True,
                      'retained_item_revision': True, 'local_state_cleared': True,
                      'notice_count': len(data['notices']), 'activity_count': len(data['audit']),
                      'network_connects': data['network_connects'], 'machine_orders': data['machine_stream_messages']['ORDERS'],
                      'private_admissions': len(data['ingress']), 'running_rust_sha256': actual['running_sha256'] if actual else None},
                     sort_keys=True))


def namespace_gone(marker):
    if not marker.exists():
        return
    namespace = marker.read_text().strip()
    assert namespace != os.readlink('/proc/self/ns/net') or not namespace
    for process in Path('/proc').iterdir():
        if process.name.isdecimal():
            try:
                if os.readlink(process / 'ns/net') == namespace:
                    raise RuntimeError('a process still holds the disposable Vault namespace')
            except FileNotFoundError:
                pass


if __name__ == '__main__':
    action, *args = sys.argv[1:]
    if action == 'run':
        signal.signal(signal.SIGTERM, probe.signals_exit)
        os.umask(0o077)
        owner, attempt, release, artifacts, *rust = args
        run(owner, Path(attempt), Path(release), Path(artifacts), Path(rust[0]) if rust else None)
    elif action == 'summarize':
        summarize(args[0], Path(args[1]))
    elif action == 'namespace-gone':
        namespace_gone(Path(args[0]))
    else:
        raise SystemExit(2)
