"""Reset the nested fleet of a copy to a snapshot with Incus: the shared fleet-reset callable.

See docs/reference/development-containers.md#reset and docs/reference/verification-cases.mdx#the-proof-job.

Two callers share this code:
- the standalone proof job (`swamp/proof/runner/runner.py job <family>:<command>`), which runs inside the copy, where the inner Incus is
  local. Its whole reset (tools/swamp-proof-guest/fleet_reset.py) is `ensure_club_key`, `restore`, `start` and `migrate` from here, with
  the waits for the state mounts and readiness in between: Swamp code does not poll, so the waits live with the proof's guest programs.
  CI and a migration clone run that same job.
- the `fleet_reset` phase of instance-container.yml (tasks/instance-fleet-reset.yml), which runs on the copy's Node and reaches the inner
  Incus through `incus exec` into the copy: it calls `restore` and `recover` as a program and keeps its own start, which checks the
  fleet rules of the intent. This file and instance_fleet_runtime.py exist only on the controller, so the play reads both there
  (`lookup`) and runs this one as `python3 -I -c <source>` on the Node, with the runtime's source in `--runtime-source`.

`restore` stops the running nested containers in one call, restores the snapshot on all of them at once (one Incus call each, in
parallel threads) and clears their stale network pid files (instance_fleet_runtime.py); a failure after its stop waits for every
restore to end, starts each container that ran before again, best effort, and raises `ResetError` naming every container that did not
restore, in the order of the names. It times the stop, each restore and the clear (`secs`). It never runs the orbit CLI or a Gateway
Operation.

The Club key: the nested Gateway's Swamp reads `/run/orbit-club/swamp-club-api-key` of the copy (Orbit's layout, a tmpfs). A key given as
a file or as text is written there the way Orbit delivers it (owner 1000:1000, mode 0600, through a `.next` file and a rename); the key
goes only on standard input, never in an argument, a log line or an error. Without a key given, the file must already be there. A missing
key is an error, never a skip: without it the nested Swamp stays down.

As a program (the Ansible reset): `python3 -I -c <this file> restore|recover --runtime-source <instance_fleet_runtime.py's source>
--outer-json '<argv>' [--snapshot base] -- <name>...`. Run as a file, `--runtime-source` may be left out: the runtime is read beside it.
`--outer-json` is the argv prefix that runs a command as root in the copy (`incus --project P exec C --`); empty runs it here. One JSON
line on standard output: `restore` prints `{"running": [...], "restored": [...], "pids_removed": [...], "secs": {...}}`, a failure
`{"error": "..."}` with exit 1.
"""
import argparse
import concurrent.futures
import json
import subprocess
import sys
import time
from pathlib import Path

GUESTS = ('nested-gateway', 'nested-app-dev', 'nested-app-prod')
SNAPSHOT = 'base'
POOLS = '/var/lib/incus/storage-pools'
# Beside this file; None when it runs as `python3 -c <source>`, where the caller gives the runtime's source (Host.runtime_source).
RUNTIME_SCRIPT = Path(__file__).resolve().parent / 'instance_fleet_runtime.py' if '__file__' in globals() else None
CLUB_FOLDER = '/run/orbit-club'
CLUB_KEY = CLUB_FOLDER + '/swamp-club-api-key'
CLUB_OWNER = '1000:1000'
CHECKOUT = '/home/orbit/orbit'   # where the nested Nodes see the workspace (instance-fleet.yml `intent.fleet.checkout.path`)
APP_USER = 'orbit'
GATEWAY_SERVICES = ('orbit-gateway-horizon.service', 'orbit-gateway-schedule.service', 'orbit-agent-view.service')


class ResetError(Exception):
    """The reset failed; the message names the step and never holds the Club key."""


class Host:
    """How the reset reaches the copy. `root` is the argv prefix that runs a command as root in the copy, `incus` the one that runs its
    inner Incus, `project` the inner Incus project of the nested fleet (None: the default one), `runtime_source` the source of
    instance_fleet_runtime.py (None: the file beside this one). Tests replace `run`."""

    def __init__(self, root, incus, run=subprocess.run, project=None, runtime_source=None):
        self.root, self.run, self.project, self.runtime_source = list(root), run, project, runtime_source
        self.incus = [*incus, '--project', project] if project else list(incus)

    @classmethod
    def local(cls, **kwargs):
        """Inside the copy, as a user of `incus-admin` with passwordless sudo (`agent` of an Instance container), or as root. `sudo -n`
        drops `INCUS_PROJECT`, so a project goes to every Incus call as `--project`."""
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
    try:
        source = host.runtime_source if host.runtime_source is not None else runtime_source()
    except ResetError:
        if best_effort:
            return []
        raise
    project = ['--project', host.project] if host.project else []
    done = host.call(['timeout', '60', *host.root, 'python3', '-I', '-c', source, *project, POOLS, *names], 65)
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


def runtime_source():
    if RUNTIME_SCRIPT is None:
        raise ResetError('cannot clear the network pid files: run as `python3 -c`, the reset needs --runtime-source')
    return RUNTIME_SCRIPT.read_text()


def recover(host, names):
    """After a failure past the stop: clear the pid files and start each container that ran before, one by one, best effort. One that
    already runs makes its start fail, which counts for nothing."""
    if not names:
        return
    clear_pid_files(host, names, best_effort=True)
    for name in names:
        host.inner(['start', name], 60)


def restore_each(host, names, snapshot):
    """Restore `snapshot` on every stopped container at once: each restore is its own Incus call, about 5-11 s on the inner volume, and
    one does not wait for another. Every call runs to its end, a failed one included, so what is restored never depends on which ended
    first. `(seconds by name, [(name, reason)])`, both in the order of `names`."""
    def one(name):
        began = time.monotonic()
        done = host.inner(['snapshot', 'restore', name, snapshot], 45)
        return round(time.monotonic() - began, 2), (None if done.returncode == 0 else tail(done, 150))

    with concurrent.futures.ThreadPoolExecutor(max(1, len(names))) as pool:
        ended = list(pool.map(one, names))
    return ({name: secs for name, (secs, _) in zip(names, ended)},
            [(name, why) for name, (_, why) in zip(names, ended) if why is not None])


def restore(host, names=GUESTS, snapshot=SNAPSHOT):
    """Stop the running containers in one call, restore `snapshot` on each, all at once, and clear their pid files. Leaves the fleet
    stopped. On a failure after the stop it recovers the ones that ran and raises with every container that did not restore, in the
    order of `names`. `secs` times the stop, each restore and the pid-file clear."""
    names = list(names)
    found = states(host)
    missing = [name for name in names if name not in found]
    if missing:
        raise ResetError(f'no nested container {", ".join(missing)} in the copy')
    running = [name for name in names if found[name] == 'RUNNING']
    secs = {}
    began = time.monotonic()
    if running:
        done = host.inner(['stop', '--force', *running], 60)
        if done.returncode != 0:
            raise ResetError(f'cannot stop {", ".join(running)}: exit {done.returncode}, {tail(done)}')
    secs['stop'] = round(time.monotonic() - began, 2)
    try:
        began = time.monotonic()
        secs['restore_each'], failed = restore_each(host, names, snapshot)
        secs['restore'] = round(time.monotonic() - began, 2)
        if failed:
            raise ResetError(f'{", ".join(name for name, _ in failed)} did not restore {snapshot}: ' + '; '.join(why for _, why in failed))
        began = time.monotonic()
        removed = clear_pid_files(host, names)
        secs['pids'] = round(time.monotonic() - began, 2)
    except ResetError:
        recover(host, running)
        raise
    return {'running': running, 'restored': names, 'pids_removed': removed, 'secs': secs}


def start(host, names=GUESTS):
    """Start the stopped containers in one call: Incus boots them in parallel."""
    found = states(host)
    stopped = [name for name in names if found.get(name) != 'RUNNING']
    if stopped:
        done = host.inner(['start', *stopped], 120)
        if done.returncode != 0:
            raise ResetError(f'{", ".join(stopped)} did not start: exit {done.returncode}, {tail(done)}')
    return stopped


# After the start: the nested Gateway's schema, as instance-fleet-migrate.yml brings it to its checkout.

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


def main(argv=None):
    parser = argparse.ArgumentParser(prog='instance_fleet_reset')
    parser.add_argument('action', choices=['restore', 'recover'])
    parser.add_argument('--outer-json', default='[]', help='argv prefix that runs a command as root in the copy, as JSON')
    parser.add_argument('--snapshot', default=SNAPSHOT)
    parser.add_argument('--runtime-source', help="instance_fleet_runtime.py's source; needed when this runs as `python3 -c`")
    parser.add_argument('names', nargs='+')
    args = parser.parse_args(argv)
    if args.runtime_source is None and RUNTIME_SCRIPT is None:
        # Refused before the stop: run as `python3 -c`, no runtime is beside this source.
        print(json.dumps({'error': 'run as `python3 -c`, the reset needs --runtime-source'}))
        return 1
    prefix = json.loads(args.outer_json)
    host = Host.outer(prefix, runtime_source=args.runtime_source) if prefix else Host([], ['incus'], runtime_source=args.runtime_source)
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
