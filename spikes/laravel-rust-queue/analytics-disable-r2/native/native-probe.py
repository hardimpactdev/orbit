#!/usr/bin/env python3
"""Use the pinned comparison checks against each native runner's verified release."""

import base64
from contextlib import closing, contextmanager
import json
import os
from pathlib import Path
import re
import shutil
import signal
import socket
import sqlite3
import subprocess
import sys
import time
from types import SimpleNamespace

BASE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(BASE / 'proof'))
import pair

PHP = Path(shutil.which('php') or '/usr/bin/php').resolve()
ARTIFACT = BASE / 'artifact'
BINARY = ARTIFACT / 'rust-gateway'
BUILD = ARTIFACT / 'build.json'
NATIVE = BASE / 'native'


def save(path, data):
    path.write_text(json.dumps(data, indent=2, sort_keys=True) + '\n')


def run(owner, attempt):
    assert socket.if_nameindex() == [(1, 'lo')]
    assert os.getuid() == 1000
    namespace = os.readlink('/proc/self/ns/net')
    opened_ns = time.monotonic_ns()
    (attempt / 'namespace').write_text(namespace + '\n')
    release = BASE / 'releases' / owner
    pair.ROOTS = {owner: release}
    work = attempt / 'runtime'
    build = json.loads(BUILD.read_text())
    source = json.loads((release / 'source.json').read_text())
    assert source['commit'] == (build['source'] if owner == 'rust' else pair.REFERENCE)

    (attempt / 'key').write_text(base64.b64encode(os.urandom(32)).decode())
    for directory in ('home/cache', 'home/tmp', 'home/storage/logs'):
        (work / directory).mkdir(parents=True, mode=0o700)
    db = work / 'gateway.sqlite'
    db.touch()
    base_environment = pair.environment

    def environment(leg, directory):
        env = base_environment(leg, directory)
        env.update({'AR2_OWNER': owner, 'APP_PACKAGES_CACHE': str(work / 'packages.php'),
                    'APP_SERVICES_CACHE': str(work / 'services.php'), 'TOKIO_WORKER_THREADS': '2'})
        return env

    pair.environment = environment
    gateway = release / 'apps/gateway'
    env = environment(owner, work)
    with (work / 'migrate.log').open('wb') as log:
        subprocess.run([PHP, 'artisan', 'migrate', '--force'], cwd=gateway, env=env,
                       stdout=log, stderr=subprocess.STDOUT, check=True, timeout=30)
    packages = work / 'packages.php'
    assert packages.is_file()
    packages.rename(work / 'original-packages.php')
    packages.write_text("""<?php
$packages = require __DIR__.'/original-packages.php';
if (PHP_SAPI === 'cli-server') {
    $packages['fixture/analytics-disable-notice-observer'] = ['providers' => [AnalyticsDisableNoticeObserver::class]];
}
return $packages;
""")
    with closing(sqlite3.connect(db)) as conn:
        conn.executescript((pair.FIXTURE / 'seed.sql').read_text())

    def traced(name, args):
        return ['env', f'LD_LIBRARY_PATH={ARTIFACT}/libs', ARTIFACT / 'strace',
                '-f', '-qq', '-e', 'trace=connect,sendto,sendmsg,sendmmsg,execve,execveat',
                '-s', '200', '-E', 'LD_LIBRARY_PATH', '-o', work / f'{name}.trace', *args]

    process = pair.process
    running = {}

    @contextmanager
    def owned_process(args, log, cwd, process_env):
        name = log.stem
        expected = PHP if name == 'php' else BINARY
        if name == 'php':
            args = [PHP, '-d', f'auto_prepend_file={NATIVE}/notice-observer.php',
                    '-S', args[2], '-t', 'public']
        with process(traced(name, args), log, cwd, process_env) as tracer:
            def verified():
                children = Path(f'/proc/{tracer.pid}/task/{tracer.pid}/children').read_text().split()
                for pid in children:
                    exe = Path(f'/proc/{pid}/exe')
                    if exe.exists() and exe.samefile(expected):
                        return int(pid), pair.digest(exe)
                return None

            pid, digest = pair.wait_until(verified, tracer)
            assert digest == pair.digest(expected)
            if name == 'rust':
                assert digest == build['sha256']
            running[name] = {'pid_in_namespace': pid, 'file': str(expected), 'sha256': digest}
            yield SimpleNamespace(pid=pid, poll=tracer.poll)

    pair.process = owned_process
    real_run = subprocess.run
    relay = []

    def run_relay(args, *other, **kwargs):
        if len(args) == 2 and args[0] == 'php' and args[1] == str(pair.FIXTURE / 'gateway.php'):
            relay.append(f'relay-{len(relay) + 1}')
            args = traced(relay[-1], [PHP, args[1]])
        return real_run(args, *other, **kwargs)

    pair.subprocess.run = run_relay
    http = []
    observed_request = pair.request

    def request(port, method, path, key=None, expected=200):
        data, request_id = observed_request(port, method, path, key, expected)
        http.append({'method': method, 'path': path, 'status': expected, 'key': key,
                     'request_id': request_id, 'data': data})
        return data, request_id

    pair.request = request
    snapshots = []
    persistence = pair.persistence

    def observe(path):
        result = persistence(path)
        snapshots.append(result)
        return result

    pair.persistence = observe
    original_sql = pair.sql
    outbox = []

    def sql(path, statement):
        result = original_sql(path, statement)
        if 'from rust_firewall_notices order by id' in statement:
            outbox.extend([{'type': kind, 'fleet': fleet, 'notice': json.loads(notice)}
                           for kind, fleet, notice in result])
        return result

    pair.sql = sql
    if owner == 'rust':
        with pair.process([str(BINARY), 'serve'], work / 'rust.log', gateway, env) as rust:
            pair.wait_until((work / 'admit.sock').is_socket, rust)
            observation = pair.compare_leg(owner, work, rust=rust)
    else:
        observation = pair.compare_leg(owner, work)

    actual_front = pair.rows(work / 'front.jsonl')
    front = gateway / 'public/index.php'
    assert actual_front == [{'path': str(front), 'sha256': pair.digest(front)}] * 4
    traces = {path.stem: path.read_text().splitlines() for path in sorted(work.glob('*.trace'))}
    assert set(traces) == ({'php', 'rust', 'relay-1', 'relay-2'} if owner == 'rust' else {'php'})
    calls = [line for lines in traces.values() for line in lines]
    ip_calls = [line for line in calls if re.search(r'sa_family=AF_INET6?\b', line)]
    assert not ip_calls, ip_calls
    connect = [line for line in calls if 'connect(' in line and 'admit.sock' in line]
    assert len(connect) == (owner == 'rust'), connect
    executions = [line for line in calls if re.search(r'\bexecve(at)?\(', line) and line.rstrip().endswith(' = 0')]
    expected = [str(PHP)] if owner == 'stock' else [str(PHP)] * 4 + [str(BINARY)]
    executed = []
    for line in executions:
        match = re.search(r'execve\("([^"]+)"', line)
        assert match, line
        executed.append(str(Path(match[1]).resolve()))
    assert sorted(executed) == sorted(expected), executions
    if owner == 'rust':
        assert sum('analytics-disable-r2-plan.php' in line for line in executions) == 1
        assert len(relay) == 2
    for name in traces:
        shutil.copyfile(work / f'{name}.trace', attempt / f'{name}.trace')

    operation = pair.sql(db, 'select id, worker, node_id, operation_version, state, sequence, status, lock_key, dispatched_at, request_id, idempotency_key, input from operations')
    assert len(operation) == 1
    counts = {}
    for table in ('operation_steps', 'jobs', 'engine_steps', 'engine_wakeups', 'rust_firewall_starts', 'rust_firewall_notices'):
        if pair.sql(db, f"select name from sqlite_master where type='table' and name='{table}'"):
            counts[table] = pair.sql(db, f'select count(*) from {table}')[0][0]
    assert all(value == 0 for value in counts.values())
    observation.update(owner=owner, source=source, source_manifest_sha256=pair.digest(release / 'source.sha256'),
                       actual_front=actual_front[0], executables=running, namespace=namespace,
                       fixture_lifetime_ns=[opened_ns, time.monotonic_ns()], http=http,
                       before=snapshots[0], after=snapshots[1], sqlite_receipt=operation[0], outbox=outbox,
                       traces={name: pair.digest(attempt / f'{name}.trace') for name in traces},
                       product_audit={'outbound_ip_calls': len(ip_calls), 'private_socket_calls': len(connect),
                                      'executions': executions, 'remaining_rows': counts})
    save(attempt / 'observation.json', observation)
    print(f'owner={owner} full_202=yes auth_compact=yes keyed_replay=yes sequence_1_2_redacted=yes '
          f'exact_binding_delete=yes settings_routes_unchanged=yes outbound_ip_calls=0 '
          f'product_execs=0 host_order_rows=0 private_admissions={len(connect)}')


def compare(directory):
    stock, rust = [json.loads((directory / owner / 'observation.json').read_text()) for owner in ('stock', 'rust')]
    fields = ('full', 'compact', 'tracking_view', 'notices', 'id', 'before', 'after')
    for field in fields:
        assert stock[field] == rust[field], field
    assert stock['fixture_lifetime_ns'][1] <= rust['fixture_lifetime_ns'][0]
    assert stock['actual_front']['path'] != rust['actual_front']['path']
    assert stock['sqlite_receipt'][1] is None and rust['sqlite_receipt'][1] == 'rust'
    assert rust['executables']['rust']['sha256'] == json.loads(BUILD.read_text())['sha256']
    save(directory / 'comparison.json',
         {'parity': list(fields), 'stock': stock, 'rust': rust, 'build': json.loads(BUILD.read_text())})
    print('full_202_parity=yes authorized_compact_parity=yes notices_parity=yes '
          'independent_sqlite_parity=yes exact_execution_owners=yes separate_fixture_lifetimes=yes')


def namespace_gone(marker):
    if not marker.exists():
        return
    namespace = marker.read_text().strip()
    for process in Path('/proc').iterdir():
        if process.name.isdecimal():
            try:
                assert os.readlink(process / 'ns/net') != namespace, process
            except FileNotFoundError:
                pass


if __name__ == '__main__':
    os.umask(0o077)
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(124))
    command, *args = sys.argv[1:]
    if command == 'run':
        run(args[0], Path(args[1]))
    elif command == 'compare':
        compare(Path(args[0]))
    elif command == 'namespace-gone':
        namespace_gone(Path(args[0]))
    else:
        sys.exit(2)
