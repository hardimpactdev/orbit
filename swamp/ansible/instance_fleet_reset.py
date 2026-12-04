"""Reset the nested fleet of a copy to its `base` snapshot with Incus: the one fleet-reset callable.

See docs/reference/development-containers.md#reset and docs/reference/verification-cases.mdx#the-proof-job.

Two callers share this code:
- the standalone proof job (`swamp/proof/runner/runner.py job <family>:<command>`), which runs inside the copy, where the inner Incus is
  local: `reset(Host.local(), ...)` before each batch. CI and a migration clone run that same job.
- the `fleet_reset` phase of instance-container.yml (tasks/instance-fleet-reset.yml), which runs on the copy's Node and reaches the inner
  Incus through `incus exec` into the copy: it calls `restore` and `recover` as a program and keeps its own start, which checks the
  fleet rules of the intent.

`reset` puts the Club key in place (or checks that it is there), stops the running nested containers in one call, restores the snapshot
on each, clears their stale network pid files (instance_fleet_runtime.py), starts them together, waits for the state mounts, migrates the
nested Gateway forward to its checkout and waits for readiness. Every failure after the stop starts again each nested container that ran
before, best effort, and then raises `ResetError` with the first reason. It never orchestrates a proof through the Gateway or the orbit
CLI: the readiness read is the nested Gateway's own health (`POST /doctor`, `GET /nodes`), as the Ansible reset reads it.

The Club key: the nested Gateway's Swamp reads `/run/orbit-club/swamp-club-api-key` of the copy (Orbit's layout, a tmpfs). A key given as
a file or as text is written there the way Orbit delivers it (owner 1000:1000, mode 0600, through a `.next` file and a rename); the key
goes only on standard input, never in an argument, a log line or an error. Without a key given, the file must already be there. A missing
key is an error, never a skip: without it the nested Swamp stays down.

As a program (the Ansible reset): `python3 -I instance_fleet_reset.py restore|recover --outer-json '<argv>' [--snapshot base] -- <name>...`.
`--outer-json` is the argv prefix that runs a command as root in the copy (`incus --project P exec C --`); empty runs it here. One JSON
line on standard output: `restore` prints `{"running": [...], "restored": [...], "pids_removed": [...]}`, a failure
`{"error": "..."}` with exit 1.
"""
import argparse
import json
import subprocess
import sys
import time
from pathlib import Path

GUESTS = ('nested-gateway', 'nested-app-dev', 'nested-app-prod')
SNAPSHOT = 'base'
POOLS = '/var/lib/incus/storage-pools'
RUNTIME_SCRIPT = Path(__file__).resolve().parent / 'instance_fleet_runtime.py'
CLUB_FOLDER = '/run/orbit-club'
CLUB_KEY = CLUB_FOLDER + '/swamp-club-api-key'
CLUB_OWNER = '1000:1000'
CHECKOUT = '/home/orbit/orbit'   # where the nested Nodes see the workspace (instance-fleet.yml `intent.fleet.checkout.path`)
APP_USER = 'orbit'
HUB = '10.45.0.1'
ROLES = ('gateway', 'app-dev', 'app-prod')
STATE_MOUNTS = ('home-orbit-orbit-apps-gateway-.env.mount', 'home-orbit-orbit-apps-gateway-storage.mount',
                'home-orbit-orbit-apps-gateway-bootstrap-cache.mount')
SWAMP_STATE_MOUNTS = ('home-orbit-orbit-swamp-.swamp.mount', 'home-orbit-orbit-swamp-vaults.mount', 'home-orbit-orbit-swamp-grants.mount')
GATEWAY_SERVICES = ('orbit-gateway-horizon.service', 'orbit-gateway-schedule.service', 'orbit-agent-view.service')
BOOT_SECONDS = 60
READY_SECONDS = 300
POLL_SECONDS = 1


class ResetError(Exception):
    """The reset failed; the message names the step and never holds the Club key."""


class Host:
    """How the reset reaches the copy. `root` is the argv prefix that runs a command as root in the copy, `incus` the one that runs its
    inner Incus. Tests replace `run` and `sleep`."""

    def __init__(self, root, incus, run=subprocess.run, sleep=time.sleep, clock=time.monotonic):
        self.root, self.incus, self.run, self.sleep, self.clock = list(root), list(incus), run, sleep, clock

    @classmethod
    def local(cls, **kwargs):
        """Inside the copy, as a user of `incus-admin` with passwordless sudo (`agent` of an Instance container), or as root."""
        return cls(['sudo', '-n'], ['incus'], **kwargs)

    @classmethod
    def outer(cls, prefix, **kwargs):
        """On the copy's Node: every command goes through `prefix` (`incus --project P exec C --`), as root in the copy."""
        return cls(prefix, [*prefix, 'incus'], **kwargs)

    def call(self, argv, timeout, stdin=None):
        try:
            return self.run(argv, capture_output=True, text=True, timeout=timeout,
                            **({'input': stdin} if stdin is not None else {'stdin': subprocess.DEVNULL}))
        except subprocess.TimeoutExpired:
            return subprocess.CompletedProcess(argv, 124, '', f'timed out after {timeout} s')
        except OSError as error:
            return subprocess.CompletedProcess(argv, 127, '', f'{type(error).__name__}: {error.strerror or error}')

    def must(self, argv, what, timeout, stdin=None):
        done = self.call(argv, timeout, stdin)
        if done.returncode != 0:
            raise ResetError(f'{what}: exit {done.returncode}, {tail(done)}')
        return done

    def inner(self, args, timeout):
        return self.call(['timeout', str(timeout), *self.incus, *args], timeout + 5)

    def guest(self, name, argv, timeout, cwd=None):
        return self.inner(['exec', name, *(['--cwd', cwd] if cwd else []), '--', *argv], timeout)


def tail(done, limit=300):
    return ((done.stderr or '').strip() or (done.stdout or '').strip())[-limit:]


def wait(host, seconds, poll, check):
    """Call `check` until it returns a true value or `seconds` pass; returns the last value."""
    deadline = host.clock() + seconds
    while True:
        found = check()
        if found or host.clock() >= deadline:
            return found
        host.sleep(poll)


# The Club key.

def ensure_club_key(host, key_file=None, key_text=None, path=CLUB_KEY):
    """Write the given key (a file path or the text) into `path` of the copy as Orbit does, or check that `path` holds a key. Returns
    `given` or `present`. The key is never an argument, never printed and never in an error."""
    if key_file is not None and key_text is not None:
        raise ResetError('the Club key: give a file or the text, not both')
    if key_file is not None:
        try:
            key_text = Path(key_file).read_text()
        except OSError as error:
            raise ResetError(f'the Club key: cannot read the file {key_file}: {type(error).__name__}') from None
    if key_text is not None:
        if not key_text.strip():
            raise ResetError('the Club key: the given key is empty')
        folder, name = path.rsplit('/', 1)
        staged = f'{folder}/.{name}.next'
        script = (f'set -e; umask 077; test -d {folder}; cat > {staged}; chown {CLUB_OWNER} {staged}; chmod 0600 {staged}; '
                  f'mv -f {staged} {path}')
        done = host.call([*host.root, 'sh', '-c', script], 30, stdin=key_text)
        if done.returncode != 0:
            # stderr of `sh` names paths only; the key went on stdin.
            raise ResetError(f'the Club key: cannot write {path} in the copy: exit {done.returncode}, {tail(done, 200)}')
        return 'given'
    done = host.call([*host.root, 'test', '-s', path], 30)
    if done.returncode != 0:
        raise ResetError(f'the Club key is missing: {path} is absent or empty in the copy. Give it with --club-key-file or '
                         f'ORBIT_PROOF_CLUB_KEY_FILE, or put it there first; without it the nested Swamp stays down')
    return 'present'


# The Incus part, shared with the Ansible reset.

def states(host):
    done = host.inner(['list', '--format', 'csv', '--columns', 'ns'], 30)
    if done.returncode != 0:
        raise ResetError(f'cannot read the nested containers: exit {done.returncode}, {tail(done)}')
    return dict(line.split(',', 1) for line in done.stdout.splitlines() if ',' in line)


def clear_pid_files(host, names, best_effort=False):
    """instance_fleet_runtime.py, as root in the copy: the stale network pid files of the stopped, restored containers."""
    source = RUNTIME_SCRIPT.read_text()
    done = host.call(['timeout', '60', *host.root, 'python3', '-I', '-c', source, POOLS, *names], 65)
    try:
        result = json.loads(done.stdout.strip().splitlines()[-1]) if done.returncode == 0 else None
    except (ValueError, IndexError):
        result = None
    if result is None:
        if best_effort:
            return []
        raise ResetError(f'cannot clear the network pid files: exit {done.returncode}, {tail(done)}')
    bad = result.get('skipped', []) + result.get('unsafe', [])
    if bad and not best_effort:
        raise ResetError(f'cannot clear the network pid files of {", ".join(bad)}: not stopped, or a link on the way')
    return result.get('removed', [])


def recover(host, names):
    """After a failure past the stop: clear the pid files and start each container that ran before, one by one, best effort. One that
    already runs makes its start fail, which counts for nothing."""
    if not names:
        return
    clear_pid_files(host, names, best_effort=True)
    for name in names:
        host.inner(['start', name], 60)


def restore(host, names=GUESTS, snapshot=SNAPSHOT):
    """Stop the running containers in one call, restore `snapshot` on each and clear their pid files. Leaves the fleet stopped. On a
    failure after the stop it recovers the ones that ran and raises."""
    found = states(host)
    missing = [name for name in names if name not in found]
    if missing:
        raise ResetError(f'no nested container {", ".join(missing)} in the copy')
    running = [name for name in names if found[name] == 'RUNNING']
    if running:
        done = host.inner(['stop', '--force', *running], 60)
        if done.returncode != 0:
            raise ResetError(f'cannot stop {", ".join(running)}: exit {done.returncode}, {tail(done)}')
    try:
        failed = []
        for name in names:
            done = host.inner(['snapshot', 'restore', name, snapshot], 45)
            if done.returncode != 0:
                failed.append((name, tail(done, 150)))
        if failed:
            raise ResetError(f'{", ".join(name for name, _ in failed)} did not restore {snapshot}: ' + '; '.join(why for _, why in failed))
        removed = clear_pid_files(host, list(names))
    except ResetError:
        recover(host, running)
        raise
    return {'running': running, 'restored': list(names), 'pids_removed': removed}


def start(host, names=GUESTS):
    """Start the stopped containers in one call: Incus boots them in parallel."""
    found = states(host)
    stopped = [name for name in names if found.get(name) != 'RUNNING']
    if stopped:
        done = host.inner(['start', *stopped], 120)
        if done.returncode != 0:
            raise ResetError(f'{", ".join(stopped)} did not start: exit {done.returncode}, {tail(done)}')
    return stopped


# After the start: what the Ansible reset does through instance-fleet-mounts.yml, -migrate.yml and -ready.yml.

def wait_mounts(host, gateway, app_dev, swamp, seconds=BOOT_SECONDS):
    wanted = [(gateway, list(STATE_MOUNTS) + (list(SWAMP_STATE_MOUNTS) if swamp else [])), (app_dev, list(STATE_MOUNTS))]
    for name, units in wanted:
        def active(name=name, units=units):
            done = host.guest(name, ['systemctl', 'is-active', *units], 30)
            return done.stdout.split() == ['active'] * len(units)
        if not wait(host, seconds, POLL_SECONDS, active):
            raise ResetError(f'the state mounts are not active after {seconds} s in {name}')


def migrate(host, gateway):
    """Migrate the nested Gateway to its checkout; restart its services when a migration applied. True when one applied."""
    done = host.guest(gateway, ['runuser', '-u', APP_USER, '--', 'php', 'artisan', 'migrate', '--force'], 120,
                      cwd=CHECKOUT + '/apps/gateway')
    if done.returncode != 0:
        raise ResetError(f'cannot migrate the nested Gateway: exit {done.returncode}, {tail(done)}')
    if 'Nothing to migrate' in done.stdout:
        return False
    restarted = host.guest(gateway, ['systemctl', 'restart', *GATEWAY_SERVICES], 120)
    if restarted.returncode != 0:
        raise ResetError(f'cannot restart the nested Gateway services: exit {restarted.returncode}, {tail(restarted)}')
    return True


def api(host, method, path, timeout=90):
    """A read of the nested Gateway's own health over `wg-nested`, as the operator, never through a proxy."""
    argv = ['curl', '-sSk', '--noproxy', '*', '-m', str(timeout - 10), '-H', 'Host: gateway.orbit', '-H', 'Accept: application/json',
            '-X', method, f'https://{HUB}/api/v1{path}']
    if method == 'POST':
        argv += ['-H', 'Content-Type: application/json', '-d', '{}']
    return host.call(argv, timeout)


def wait_ready(host, seconds=READY_SECONDS):
    """Doctor of the nested Gateway is healthy, the three agents are online and the Gateway knows the operator and its key."""
    last = {}

    def healthy():
        last['doctor'] = api(host, 'POST', '/doctor')
        return last['doctor'].stdout.startswith('{"data":{"healthy":true')

    if not wait(host, seconds, 5, healthy):
        done = last.get('doctor')
        raise ResetError(f"readiness check 'doctor' failed after {seconds} s: "
                         + (done.stdout.strip()[:300] or tail(done) or f'exit {done.returncode}' if done else 'no read'))
    nodes = api(host, 'GET', '/nodes')
    try:
        data = json.loads(nodes.stdout)['data']
    except (ValueError, KeyError, TypeError):
        raise ResetError(f'cannot read the Nodes of the nested Gateway: exit {nodes.returncode}, {tail(nodes)}') from None
    online = {node.get('name') for node in data if (node.get('agent') or {}).get('state') == 'online'}
    offline = [role for role in ROLES if role not in online]
    if offline:
        raise ResetError(f"readiness check 'agents' failed: the agent of {', '.join(offline)} is not online")
    if not any(node.get('name') == 'operator' and node.get('wireguard_public_key') for node in data):
        raise ResetError("readiness check 'operator' failed: the nested Gateway does not know the operator and its key")


def reset(host, snapshot=SNAPSHOT, guests=GUESTS, club_key_file=None, club_key_text=None, club_key_path=CLUB_KEY,
          ready_seconds=READY_SECONDS):
    """The whole reset of a copy's fleet to `snapshot`, timed by step. Raises ResetError; the fleet then runs again when it ran before."""
    timings, began = {}, host.clock()

    def lap(name, since):
        timings[name] = round(host.clock() - since, 2)
        return host.clock()

    at = began
    club = ensure_club_key(host, club_key_file, club_key_text, club_key_path)
    at = lap('club_key', at)
    restored = restore(host, guests, snapshot)
    at = lap('restore', at)
    try:
        start(host, guests)
        at = lap('start', at)
        wait_mounts(host, guests[0], guests[1], swamp=True)
        at = lap('mounts', at)
        migrated = migrate(host, guests[0])
        at = lap('migrate', at)
        wait_ready(host, ready_seconds)
        lap('ready', at)
    except ResetError:
        recover(host, restored['running'])
        raise
    timings['total'] = round(host.clock() - began, 2)
    return {'snapshot': snapshot, 'club_key': club, 'migrated': migrated, 'pids_removed': restored['pids_removed'], 'secs': timings}


def main(argv=None):
    parser = argparse.ArgumentParser(prog='instance_fleet_reset')
    parser.add_argument('action', choices=['restore', 'recover'])
    parser.add_argument('--outer-json', default='[]', help='argv prefix that runs a command as root in the copy, as JSON')
    parser.add_argument('--snapshot', default=SNAPSHOT)
    parser.add_argument('names', nargs='+')
    args = parser.parse_args(argv)
    prefix = json.loads(args.outer_json)
    host = Host.outer(prefix) if prefix else Host([], ['incus'])
    try:
        if args.action == 'restore':
            print(json.dumps(restore(host, args.names, args.snapshot)))
        else:
            recover(host, args.names)
            print(json.dumps({'recovered': args.names}))
    except ResetError as error:
        print(json.dumps({'error': str(error)[:400]}))
        return 1
    return 0


if __name__ == '__main__':
    sys.exit(main())
