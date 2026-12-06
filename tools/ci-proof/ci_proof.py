#!/usr/bin/env python3
"""The standalone CI proof (ADR 0277): one disposable copy of the base snapshot per selected command, on a self-hosted runner's host.

  ci_proof.py matrix --selection proof-selection.json      the GitHub matrix of the commands a pull request selects
  ci_proof.py run --command firewall:allow --sha SHA ...   copy the base, bring it to the head, run `runner.py job`, collect, destroy
  ci_proof.py janitor [--max-age-hours 6]                  destroy the copies a killed job left behind

No orbit CLI and no Gateway Operation is involved: the runner drives its host's Incus directly, confined to one project, and the job
runs inside the copy. The Swamp Club key comes from the host's per-boot tmpfs cache and reaches the copy only on standard input; it
is never an argument, an environment variable of a child, a log line or a file on the runner's disk.

Settings (environment):
  ORBIT_CI_PROOF_PROJECT        the Incus project of the base and the copies (default orbit-ci-proof)
  ORBIT_CI_PROOF_BASE           the base container (default ci-proof-base); the newest snapshot named base-* is copied
  ORBIT_CI_PROOF_SLOTS          copies at once on this host (default 2)
  ORBIT_CI_PROOF_SLOT_DIR       where the slot locks live (default /var/lib/orbit-ci-proof/slots)
  ORBIT_CI_PROOF_SLOT_WAIT      seconds to wait for a slot and the memory floor (default 1800)
  ORBIT_CI_PROOF_MEMORY_FLOOR   available memory in GiB below which no copy starts (default 12)
  ORBIT_CI_PROOF_CLUB_KEY_FILE  the host's Club key cache (default /run/orbit-ci-proof/club-key)
  ORBIT_CI_PROOF_REPOSITORY     where the copy fetches the head (default https://github.com/hardimpactdev/orbit.git)

Exit codes of `run`: the job's (0 every case passed, 1 not, 3 cases file refused), 10 the copy could not be made or brought to the
head (infrastructure), 11 no slot or memory within the wait (capacity), 12 the Club key cache is missing.
"""
import argparse
import contextlib
import datetime
import fcntl
import json
import os
import re
import shlex
import signal
import subprocess
import sys
import time
from pathlib import Path

PREFIX = 'ci-proof-'
WORKSPACE = '/srv/workspace'
NESTED_GATEWAY = 'nested-gateway'
NESTED_GUESTS = ('nested-gateway', 'nested-app-dev', 'nested-app-prod')
NESTED_CHECKOUT = '/home/orbit/orbit'
NESTED_SNAPSHOT = 'base'
INNER_POOL_DEVICE = 'inner-pool'
CLUB_PATH = '/run/orbit-club/swamp-club-api-key'
RUST_BIN = '/usr/local/libexec/orbit-gateway-rust'
RUST_ASSETS = NESTED_CHECKOUT + '/apps/gateway-rust/swamp/service-packaging'
RUST_UNITS = ('orbit-gateway-rust-worker.service', 'orbit-gateway-rust.service')
VERDICT = WORKSPACE + '/proof-evidence/ci-verdict.json'
EVIDENCE = WORKSPACE + '/proof-evidence'
SHA = re.compile(r'^[0-9a-f]{40}$')
CASE_ID = re.compile(r'^[a-z0-9][a-z0-9-]{0,80}$')
COMMAND = re.compile(r'^[a-z][a-z0-9-]*(:[a-z][a-z0-9-]*)+$')
EXIT = {'infrastructure': 10, 'capacity': 11, 'club_key_missing': 12}


class Refused(Exception):
    """A run that cannot start or finish for a reason other than a case: its `reason` picks the exit code."""

    def __init__(self, reason, message):
        super().__init__(message)
        self.reason = reason


def settings(env=os.environ):
    return {
        'project': env.get('ORBIT_CI_PROOF_PROJECT', 'orbit-ci-proof'),
        'base': env.get('ORBIT_CI_PROOF_BASE', 'ci-proof-base'),
        'slots': int(env.get('ORBIT_CI_PROOF_SLOTS', '2')),
        'slot_dir': Path(env.get('ORBIT_CI_PROOF_SLOT_DIR', '/var/lib/orbit-ci-proof/slots')),
        'slot_wait': int(env.get('ORBIT_CI_PROOF_SLOT_WAIT', '1800')),
        'memory_floor_gib': float(env.get('ORBIT_CI_PROOF_MEMORY_FLOOR', '12')),
        'club_key_file': Path(env.get('ORBIT_CI_PROOF_CLUB_KEY_FILE', '/run/orbit-ci-proof/club-key')),
        'repository': env.get('ORBIT_CI_PROOF_REPOSITORY', 'https://github.com/hardimpactdev/orbit.git'),
    }


# ---- the matrix ----------------------------------------------------------------------------------------------------------------

def matrix(selection):
    """The GitHub matrix of a pull request's selection (`bin/ci-build-plan --proof-selection-output`): one entry per command that has
    something to run. `only` null runs the whole cases file; a list runs those cases; an empty list runs nothing."""
    entries = []
    for item in selection.get('files') or []:
        command, only = item.get('command'), item.get('only')
        if not isinstance(command, str) or not COMMAND.match(command):
            raise ValueError(f'proof selection names no valid command: {command!r}')
        if only == []:
            continue
        if only is not None and not (isinstance(only, list) and all(isinstance(case, str) and CASE_ID.match(case) for case in only)):
            raise ValueError(f'proof selection of {command} has invalid case ids')
        entries.append({'command': command, 'cases': ' '.join(only) if only else ''})
    return sorted(entries, key=lambda entry: entry['command'])


# ---- Incus ---------------------------------------------------------------------------------------------------------------------

class Incus:
    """The Incus calls of one project. Every call is an argv list (no shell on this side); `stdin` carries data that must not be an
    argument. Tests replace `call`."""

    def __init__(self, project, call=None):
        self.project = project
        self.call = call or self._call

    @staticmethod
    def _call(argv, stdin=None, timeout=600, check=True):
        done = subprocess.run(argv, input=stdin, capture_output=True, timeout=timeout)
        if check and done.returncode:
            raise Refused('infrastructure', f'{shlex.join(argv[:6])} … exit {done.returncode}: '
                                            f'{done.stderr.decode(errors="replace").strip()[-300:]}')
        return done

    def run(self, *args, stdin=None, timeout=600, check=True):
        return self.call(['incus', '--project', self.project, *args], stdin=stdin, timeout=timeout, check=check)

    def exec(self, container, *argv, stdin=None, timeout=600, check=True):
        return self.run('exec', '--force-noninteractive', container, '--', *argv, stdin=stdin, timeout=timeout, check=check)

    def nested(self, container, *argv, stdin=None, timeout=600, check=True):
        return self.exec(container, 'incus', 'exec', NESTED_GATEWAY, '--', *argv, stdin=stdin, timeout=timeout, check=check)

    def as_agent(self, container, *argv, cwd=WORKSPACE, timeout=600, check=True):
        return self.run('exec', '--force-noninteractive', '--cwd', cwd, container, '--', 'runuser', '-u', 'agent', '--', *argv,
                        timeout=timeout, check=check)

    def instances(self):
        return json.loads(self.run('list', '--format', 'json').stdout or b'[]')


def newest_base_snapshot(incus, base):
    rows = json.loads(incus.run('query', f'/1.0/instances/{base}/snapshots?recursion=1&project={incus.project}').stdout or b'[]')
    names = sorted((row.get('created_at', ''), row['name']) for row in rows if str(row.get('name', '')).startswith('base-'))
    if not names:
        raise Refused('infrastructure', f'{base} has no base-* snapshot in project {incus.project}')
    return names[-1][1]


# ---- capacity --------------------------------------------------------------------------------------------------------------------

def available_gib(meminfo=Path('/proc/meminfo')):
    for line in meminfo.read_text().splitlines():
        if line.startswith('MemAvailable:'):
            return int(line.split()[1]) / 1024 / 1024
    raise Refused('infrastructure', 'no MemAvailable in /proc/meminfo')


@contextlib.contextmanager
def slot(config, memory=None, sleep=time.sleep, clock=time.monotonic):
    """One of the host's copy slots, held for the run: a free lock file, and available memory above the floor at the start."""
    memory = memory or available_gib
    config['slot_dir'].mkdir(parents=True, exist_ok=True)
    deadline = clock() + config['slot_wait']
    while True:
        for index in range(config['slots']):
            handle = open(config['slot_dir'] / f'slot-{index}.lock', 'w')
            try:
                fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                handle.close()
                continue
            if memory() >= config['memory_floor_gib']:
                try:
                    yield index
                finally:
                    fcntl.flock(handle, fcntl.LOCK_UN)
                    handle.close()
                return
            fcntl.flock(handle, fcntl.LOCK_UN)
            handle.close()
            break
        if clock() >= deadline:
            raise Refused('capacity', f"no copy slot of {config['slots']} with {config['memory_floor_gib']} GiB available within "
                                      f"{config['slot_wait']} s")
        sleep(15)


# ---- the copy --------------------------------------------------------------------------------------------------------------------

def copy_name(run_id, attempt, command):
    """`ci-proof-<run>-<attempt>-<command>`, cut to Incus's 63 characters; the run and attempt keep it unique."""
    tail = re.sub(r'[^a-z0-9-]', '-', command.replace(':', '-'))
    return f'{PREFIX}{run_id}-{attempt}-{tail}'[:63].rstrip('-')


def base_volume(incus, base):
    """The base's inner Incus volume and its pool."""
    inner = incus.run('config', 'device', 'get', base, INNER_POOL_DEVICE, 'source').stdout.decode().strip()
    pool = incus.run('config', 'device', 'get', base, INNER_POOL_DEVICE, 'pool').stdout.decode().strip()
    if not inner or not pool:
        raise Refused('infrastructure', f'{base} has no {INNER_POOL_DEVICE} volume')
    return inner, pool


def create_copy(incus, base, snapshot, name, stamp=None):
    """The base snapshot and its inner Incus volume, copied under `name`, started; the copy is labelled so the janitor knows it. The
    caller destroys `name` (container and `inner-<name>`) on every end, so a copy that fails half way leaves nothing."""
    inner, pool = base_volume(incus, base)
    inner_copy = f'inner-{name}'
    incus.run('storage', 'volume', 'copy', f'{pool}/{inner}/{snapshot}', f'{pool}/{inner_copy}', timeout=900)
    incus.run('copy', f'{base}/{snapshot}', name, timeout=900)
    incus.run('config', 'device', 'set', name, INNER_POOL_DEVICE, 'source', inner_copy)
    incus.run('config', 'set', name, f'user.ci-proof.created={stamp or int(time.time())}', 'user.ci-proof.inner=' + inner_copy)
    incus.run('start', name)


def wait_fleet(incus, name, seconds=180, sleep=time.sleep, clock=time.monotonic):
    deadline = clock() + seconds
    while clock() < deadline:
        done = incus.exec(name, 'incus', 'list', '--format', 'csv', '-c', 'ns', check=False, timeout=30)
        states = dict(line.split(',', 1) for line in done.stdout.decode().splitlines() if ',' in line)
        if done.returncode == 0 and all(states.get(guest) == 'RUNNING' for guest in NESTED_GUESTS):
            return
        sleep(3)
    raise Refused('infrastructure', f'the nested fleet in {name} did not run within {seconds} s')


def bring_to_head(incus, name, repository, sha, ref):
    """The pull request head in the copy's workspace: fetched by its ref, checked out detached, verified."""
    incus.as_agent(name, 'git', 'fetch', '--quiet', '--no-tags', repository, f'+{ref}:refs/remotes/ci/head', timeout=600)
    incus.as_agent(name, 'git', '-c', 'advice.detachedHead=false', 'checkout', '--quiet', '--force', sha, timeout=300)
    head = incus.as_agent(name, 'git', 'rev-parse', 'HEAD').stdout.decode().strip()
    if head != sha:
        raise Refused('infrastructure', f'{name}:{WORKSPACE} is at {head[:12]}, not {sha[:12]}')


def install_rust(incus, name, rust_bin, sha256):
    """The head's prebuilt Rust Gateway into the nested Gateway, its units installed from the checkout and restarted, its digest
    checked. The binary goes through a file push; no cargo runs in the copy."""
    incus.exec(name, 'install', '-d', '-m', '0700', '/tmp/ci-proof')
    incus.run('file', 'push', str(rust_bin), f'{name}/tmp/ci-proof/orbit-gateway-rust', '--mode', '0755', timeout=300)
    incus.exec(name, 'incus', 'file', 'push', '/tmp/ci-proof/orbit-gateway-rust', f'{NESTED_GATEWAY}{RUST_BIN}.next', '--mode', '0755',
               '--uid', '0', '--gid', '0', timeout=300)
    incus.nested(name, 'mv', '-f', f'{RUST_BIN}.next', RUST_BIN)
    incus.nested(name, 'bash', f'{RUST_ASSETS}/orbit-gateway-rust-install', RUST_ASSETS, 'orbit', timeout=300)
    incus.nested(name, 'runuser', '-u', 'orbit', '--', 'php', f'{NESTED_CHECKOUT}/apps/gateway/artisan', 'migrate', '--force', timeout=600)
    incus.nested(name, 'systemctl', 'restart', *RUST_UNITS, timeout=120)
    installed = incus.nested(name, 'sha256sum', RUST_BIN).stdout.decode().split()[:1]
    if installed != [sha256]:
        raise Refused('infrastructure', f'{NESTED_GATEWAY}:{RUST_BIN} is {installed[:1]}, not the head build {sha256[:12]}')


def retake_nested_base(incus, name):
    """The job's reset restores each nested guest's `base`: retake it after the head's install, so a reset keeps the head."""
    incus.exec(name, 'incus', 'stop', *NESTED_GUESTS, timeout=300)
    for guest in NESTED_GUESTS:
        incus.exec(name, 'incus', 'snapshot', 'create', guest, NESTED_SNAPSHOT, '--reuse', timeout=600)
    incus.exec(name, 'incus', 'start', *NESTED_GUESTS, timeout=300)


def push_club_key(incus, name, key_file):
    """The Club key from the host's tmpfs cache, on standard input only, into the copy in Orbit's layout."""
    try:
        key = key_file.read_bytes().strip()
    except OSError:
        key = b''
    if not key:
        raise Refused('club_key_missing', f'the Club key cache {key_file} is missing or empty on this host')
    incus.exec(name, 'install', '-d', '-m', '0750', '-o', '0', '-g', '1000', CLUB_PATH.rsplit('/', 1)[0])
    incus.run('file', 'push', '-', f'{name}{CLUB_PATH}', '--mode', '0600', '--uid', '1000', '--gid', '1000', stdin=key)


def run_job(incus, name, command, cases, timeout):
    argv = ['env', f'ORBIT_PROOF_VERDICT={VERDICT}', f'PROOF_EVIDENCE={EVIDENCE}', 'python3', 'swamp/proof/runner/runner.py', 'job', command]
    for case in cases:
        argv += ['--case', case]
    done = incus.as_agent(name, *argv, timeout=timeout, check=False)
    sys.stderr.write(done.stderr.decode(errors='replace')[-20000:])
    sys.stdout.write(done.stdout.decode(errors='replace')[-4000:])
    return done.returncode


def collect(incus, name, out):
    out.mkdir(parents=True, exist_ok=True)
    incus.run('file', 'pull', f'{name}{VERDICT}', str(out / 'verdict.json'), check=False)
    archive = incus.exec(name, 'tar', '-C', EVIDENCE, '-czf', '-', '.', check=False, timeout=300)
    if archive.returncode == 0:
        (out / 'evidence.tar.gz').write_bytes(archive.stdout)


def destroy_copy(incus, name, pool=None):
    """The copy and its inner volume `inner-<name>`, gone; the Club key in its /run goes with it. Only names this tool makes. A missing
    copy or volume is no error, so this also cleans up after a create that failed between the volume copy and the container copy."""
    if not name.startswith(PREFIX):
        raise ValueError(f'{name} is no CI proof copy')
    row = {row['name']: row for row in incus.instances()}.get(name)
    if row is not None:
        pool = ((row.get('expanded_devices') or {}).get(INNER_POOL_DEVICE) or {}).get('pool') or pool
        incus.run('delete', '--force', name, check=False, timeout=300)
    if pool:
        incus.run('storage', 'volume', 'delete', pool, f'inner-{name}', check=False, timeout=300)


def sweep(incus, pool, max_age_hours, now=None):
    """The janitor: CI proof copies older than the bound, and `inner-ci-proof-*` volumes that no copy uses and that are older than an
    hour (a create in flight copies its volume a moment before its container). Returns the names it removed."""
    now = now or time.time()
    removed = []
    rows = incus.instances()
    for row in rows:
        name = row.get('name', '')
        created = copy_created(row)
        if name.startswith(PREFIX) and created is not None and now - created > max_age_hours * 3600:
            destroy_copy(incus, name, pool)
            removed.append(name)
    if pool:
        live = {row.get('name') for row in rows} - set(removed)
        volumes = json.loads(incus.run('storage', 'volume', 'list', pool, '--format', 'json', check=False).stdout or b'[]')
        for volume in volumes:
            name = str(volume.get('name', ''))
            owner = name.removeprefix('inner-')
            if volume.get('type') == 'custom' and name.startswith('inner-' + PREFIX) and owner not in live \
                    and now - created_epoch(volume.get('created_at')) > 3600:
                incus.run('storage', 'volume', 'delete', pool, name, check=False, timeout=300)
                removed.append(name)
    return removed


def copy_created(row):
    """When a copy was made: its `user.ci-proof.created` label, or, for a copy whose run was cancelled during `incus copy` before the
    label was set, Incus's own `created_at`. None when neither is readable: the sweep keeps that copy."""
    label = (row.get('config') or {}).get('user.ci-proof.created')
    if label and str(label).isdigit():
        return int(label)
    try:
        return datetime.datetime.fromisoformat(str(row.get('created_at')).replace('Z', '+00:00')).timestamp()
    except ValueError:
        return None


def created_epoch(stamp):
    try:
        return datetime.datetime.fromisoformat(str(stamp).replace('Z', '+00:00')).timestamp()
    except ValueError:
        return time.time()


def interrupted(signum, frame):
    raise KeyboardInterrupt(f'signal {signum}')


def command_run(args, config, incus):
    if not SHA.match(args.sha):
        raise SystemExit('ci_proof: --sha must be a full lowercase commit')
    if not COMMAND.match(args.command):
        raise SystemExit(f'ci_proof: invalid command {args.command!r}')
    cases = args.cases.split() if args.cases else []
    if any(not CASE_ID.match(case) for case in cases):
        raise SystemExit('ci_proof: invalid case id')
    rust_sha = json.loads(Path(str(args.rust_bin) + '.json').read_text())['sha256']
    name = copy_name(args.run_id, args.attempt, args.command)
    _, pool = base_volume(incus, config['base'])
    # Copies a killed job left behind (a cancel can SIGKILL this process before its `finally`; the workflow's cleanup step and this
    # sweep cover that). Three hours is above any job's timeout, so no running job's copy is touched.
    sweep(incus, pool, 3)
    # A cancel (SIGTERM from the runner) unwinds like Ctrl-C, so the `finally` below still destroys the copy.
    signal.signal(signal.SIGTERM, interrupted)
    with slot(config):
        try:
            destroy_copy(incus, name, pool)
            create_copy(incus, config['base'], newest_base_snapshot(incus, config['base']), name)
            wait_fleet(incus, name)
            bring_to_head(incus, name, config['repository'], args.sha, args.ref)
            install_rust(incus, name, args.rust_bin, rust_sha)
            retake_nested_base(incus, name)
            wait_fleet(incus, name)
            push_club_key(incus, name, config['club_key_file'])
            code = run_job(incus, name, args.command, cases, args.timeout)
            collect(incus, name, args.out)
            return code
        finally:
            destroy_copy(incus, name, pool)


def command_janitor(args, incus, pool=None, now=None):
    now = now or time.time()
    removed = sweep(incus, pool, args.max_age_hours, now)
    print(json.dumps({'removed': removed, 'at': datetime.datetime.fromtimestamp(now, datetime.timezone.utc).isoformat()}))
    return 0


def main(argv=None, env=os.environ, incus=None):
    parser = argparse.ArgumentParser(prog='ci_proof', description=__doc__.split('\n', 1)[0])
    commands = parser.add_subparsers(dest='action', required=True)
    plan = commands.add_parser('matrix', help='the GitHub matrix of a proof selection')
    plan.add_argument('--selection', type=Path, required=True)
    run = commands.add_parser('run', help='prove one command in a disposable copy of the base snapshot')
    run.add_argument('--command', required=True)
    run.add_argument('--cases', default='', help='case ids separated by spaces; empty runs the whole cases file')
    run.add_argument('--sha', required=True)
    run.add_argument('--ref', required=True, help='the ref the copy fetches, for example refs/pull/123/head')
    run.add_argument('--rust-bin', type=Path, required=True, help='the head\'s Rust Gateway build, with <file>.json naming its sha256')
    run.add_argument('--run-id', required=True)
    run.add_argument('--attempt', required=True)
    run.add_argument('--out', type=Path, required=True)
    run.add_argument('--timeout', type=int, default=3600)
    janitor = commands.add_parser('janitor', help='destroy CI proof copies older than the bound, and unused inner volumes')
    janitor.add_argument('--max-age-hours', type=float, default=6)
    destroy = commands.add_parser('destroy', help='destroy the copy of one run, attempt and command (the workflow\'s always-run cleanup)')
    destroy.add_argument('--command', required=True)
    destroy.add_argument('--run-id', required=True)
    destroy.add_argument('--attempt', required=True)
    args = parser.parse_args(argv)
    if args.action == 'matrix':
        print(json.dumps(matrix(json.loads(args.selection.read_text())), separators=(',', ':')))
        return 0
    config = settings(env)
    incus = incus or Incus(config['project'])
    if args.action == 'janitor':
        return command_janitor(args, incus, base_volume(incus, config['base'])[1])
    if args.action == 'destroy':
        if not COMMAND.match(args.command):
            raise SystemExit(f'ci_proof: invalid command {args.command!r}')
        destroy_copy(incus, copy_name(args.run_id, args.attempt, args.command), base_volume(incus, config['base'])[1])
        return 0
    try:
        return command_run(args, config, incus)
    except Refused as refused:
        print(f'::error title=CI proof {refused.reason}::{refused}', file=sys.stderr)
        return EXIT[refused.reason]


if __name__ == '__main__':
    sys.exit(main())
