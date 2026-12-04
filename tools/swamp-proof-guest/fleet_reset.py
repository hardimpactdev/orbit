"""The whole fleet reset of the standalone proof job, inside a copy (docs/reference/verification-cases.mdx#the-proof-job).

Its Incus part is the shared fleet-reset callable, swamp/ansible/instance_fleet_reset.py, which the Ansible reset of a copy calls too:
the Club key, the stop, the restore of the snapshot, the pid-file clear, the start and the migrate. This file adds what a reset waits
for, as instance-fleet-mounts.yml and instance-fleet-ready.yml do. Swamp code does not poll, so the waits live here, with the proof's
other guest programs that loop by nature.

`reset` puts the Club key in place (or checks that it is there), restores the snapshot (the three containers at once), starts the
fleet, waits for the state mounts, migrates the nested Gateway forward and waits for readiness, read every second: Doctor healthy, the three agents online and the operator known. Every
failure after the stop starts again each nested container that ran before, then raises `ResetError` with the first reason. The
readiness read is the nested Gateway's own health over its API (`POST /doctor`, `GET /nodes`); nothing runs the orbit CLI or a
Gateway Operation.
"""
import json
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / 'swamp/ansible'))
import instance_fleet_reset as shared  # noqa: E402

ResetError = shared.ResetError
Host = shared.Host
SNAPSHOT = shared.SNAPSHOT
CLUB_KEY = shared.CLUB_KEY
GUESTS = shared.GUESTS
HUB = '10.45.0.1'
ROLES = ('gateway', 'app-dev', 'app-prod')
STATE_MOUNTS = ('home-orbit-orbit-apps-gateway-.env.mount', 'home-orbit-orbit-apps-gateway-storage.mount',
                'home-orbit-orbit-apps-gateway-bootstrap-cache.mount')
SWAMP_STATE_MOUNTS = ('home-orbit-orbit-swamp-.swamp.mount', 'home-orbit-orbit-swamp-vaults.mount', 'home-orbit-orbit-swamp-grants.mount')
BOOT_SECONDS = 60
READY_SECONDS = 300
# Doctor is read every second, as the Ansible reset's waits do (`fleet_ready_delay: 1`): a 5 s poll gave away up to 5 s a reset.
READY_POLL = 1


class Clock:
    """The time a wait reads and sleeps; tests replace it."""

    def __init__(self, now=time.monotonic, sleep=time.sleep):
        self.now, self.sleep = now, sleep


def wait(clock, seconds, poll, check):
    """Call `check` until it returns a true value or `seconds` pass; returns the last value."""
    deadline = clock.now() + seconds
    while True:
        found = check()
        if found or clock.now() >= deadline:
            return found
        clock.sleep(poll)


def wait_mounts(host, clock, gateway, app_dev, swamp, seconds=BOOT_SECONDS):
    """The state mounts of the nested Gateway (with its Swamp state when the Club key is there) and of app-dev are active."""
    for name, units in ((gateway, list(STATE_MOUNTS) + (list(SWAMP_STATE_MOUNTS) if swamp else [])), (app_dev, list(STATE_MOUNTS))):
        def active(name=name, units=units):
            done = host.guest(name, ['systemctl', 'is-active', *units], 30)
            return done.stdout.split() == ['active'] * len(units)
        if not wait(clock, seconds, 1, active):
            raise ResetError(f'the state mounts are not active after {seconds} s in {name}')


def api(host, method, path, timeout=90):
    """A read of the nested Gateway's own health over `wg-nested`, as the operator, never through a proxy."""
    argv = ['curl', '-sSk', '--noproxy', '*', '-m', str(timeout - 10), '-H', 'Host: gateway.orbit', '-H', 'Accept: application/json',
            '-X', method, f'https://{HUB}/api/v1{path}']
    if method == 'POST':
        argv += ['-H', 'Content-Type: application/json', '-d', '{}']
    return host.call(argv, timeout)


def wait_ready(host, clock, seconds=READY_SECONDS):
    """Doctor of the nested Gateway is healthy, the three agents are online and the Gateway knows the operator and its key."""
    last = {}

    def healthy():
        last['doctor'] = api(host, 'POST', '/doctor')
        return last['doctor'].stdout.startswith('{"data":{"healthy":true')

    if not wait(clock, seconds, READY_POLL, healthy):
        done = last.get('doctor')
        got = (done.stdout.strip()[:300] or shared.tail(done) or f'exit {done.returncode}') if done else 'no read'
        raise ResetError(f"readiness check 'doctor' failed after {seconds} s: {got}")
    nodes = api(host, 'GET', '/nodes')
    try:
        data = json.loads(nodes.stdout)['data']
    except (ValueError, KeyError, TypeError):
        raise ResetError(f'cannot read the Nodes of the nested Gateway: exit {nodes.returncode}, {shared.tail(nodes)}') from None
    online = {node.get('name') for node in data if (node.get('agent') or {}).get('state') == 'online'}
    offline = [role for role in ROLES if role not in online]
    if offline:
        raise ResetError(f"readiness check 'agents' failed: the agent of {', '.join(offline)} is not online")
    if not any(node.get('name') == 'operator' and node.get('wireguard_public_key') for node in data):
        raise ResetError("readiness check 'operator' failed: the nested Gateway does not know the operator and its key")


def reset(host, snapshot=SNAPSHOT, guests=GUESTS, club_key_file=None, club_key_text=None, club_key_path=CLUB_KEY,
          ready_seconds=READY_SECONDS, clock=None):
    """The whole reset of a copy's fleet to `snapshot`, timed by step. Raises ResetError; the fleet then runs again when it ran before."""
    clock = clock or Clock()
    timings, began = {}, clock.now()

    def lap(name, since):
        timings[name] = round(clock.now() - since, 2)
        return clock.now()

    at = began
    club = shared.ensure_club_key(host, club_key_file, club_key_text, club_key_path)
    at = lap('club_key', at)
    restored = shared.restore(host, guests, snapshot)
    at = lap('restore', at)
    timings['restore_split'] = restored['secs']
    try:
        shared.start(host, guests)
        at = lap('start', at)
        wait_mounts(host, clock, guests[0], guests[1], swamp=True)
        at = lap('mounts', at)
        migrated = shared.migrate(host, guests[0])
        at = lap('migrate', at)
        wait_ready(host, clock, ready_seconds)
        lap('ready', at)
    except ResetError:
        shared.recover(host, restored['running'])
        raise
    timings['total'] = round(clock.now() - began, 2)
    return {'snapshot': snapshot, 'club_key': club, 'migrated': migrated, 'pids_removed': restored['pids_removed'], 'secs': timings}
