"""The proof-ready state of one nested guest, as the batch setup left it (docs/reference/verification-cases.mdx#the-proof-ready-base).

Runs on the guest as root, from its source: `python3 -I -c <this file> --stamp <path> [--gateway]`. It reads, never writes. What it
reads is the setup's own list below (`GUEST`, and `GATEWAY` too on the nested Gateway); tests give `--unit` and globs after `--`.
One JSON line: `stamp` is the stamp file the base preparation wrote (null when absent or not JSON), `state` the SHA-256 of every file
the globs match (each file's path, mode, owner, group and content; a symlink's target; a glob that matches nothing is recorded as absent) and of each unit's running program (`/proc/<MainPID>/exe`, null when the unit does not run).

The batch setup compares `state` with the one the stamp recorded, so a guest whose setup files or running programs changed after the
preparation never counts as prepared. Every value is hashed here; no file content leaves the guest.
"""
import argparse
import glob
import hashlib
import json
import os
import stat
import subprocess

CHECKOUT = '/home/orbit/orbit'   # where the nested Nodes see the tested checkout
# What the batch setup leaves on each guest: the observer and the executor with their units and configuration, and the delivery's files.
GUEST = ('/usr/local/bin/orbit-agent', '/usr/local/libexec/orbit-executor', '/etc/orbit/executor', '/etc/systemd/system/orbit-executor.service',
         '/etc/systemd/system/orbit-agent.service', '/etc/sudoers.d/orbit-executor-relay', '/var/cache/orbit-proof/agent')
# And on the nested Gateway: its collections, grants, `.env` (the proof release line) and the executor proof key.
GATEWAY = ('/opt/orbit/ansible/collections/ansible_collections/*.info', CHECKOUT + '/swamp/grants', CHECKOUT + '/apps/gateway/.env',
           CHECKOUT + '/apps/gateway/storage/app/private/executor-proof.key')
UNITS = ('orbit-agent.service', 'orbit-executor.service')


def file_digest(path):
    digest = hashlib.sha256()
    with open(path, 'rb') as stream:
        for block in iter(lambda: stream.read(1 << 20), b''):
            digest.update(block)
    return digest.hexdigest()


def entries(pattern):
    """`(path, record)` for each file under what `pattern` matches, in path order."""
    matched = sorted(glob.glob(pattern))
    if not matched:
        yield pattern, 'absent'
        return
    for top in matched:
        paths = [top]
        if os.path.isdir(top) and not os.path.islink(top):
            paths = []
            for folder, folders, files in os.walk(top):
                folders.sort()
                paths += [os.path.join(folder, name) for name in sorted(files)]
        for path in paths:
            info = os.lstat(path)
            if stat.S_ISLNK(info.st_mode):
                yield path, f'link {os.readlink(path)}'
            elif stat.S_ISREG(info.st_mode):
                yield path, f'{stat.S_IMODE(info.st_mode):o} {info.st_uid}:{info.st_gid} {file_digest(path)}'
            else:
                yield path, f'other {stat.S_IFMT(info.st_mode):o}'


def running(unit):
    """The SHA-256 of the program the unit runs, or None when it does not run."""
    try:
        done = subprocess.run(['systemctl', 'show', '-p', 'MainPID', '--value', unit], capture_output=True, text=True, timeout=30,
                              stdin=subprocess.DEVNULL, check=False)
    except (OSError, subprocess.TimeoutExpired):   # unreadable counts as not running, which never equals a stamped program
        return None
    pid = done.stdout.strip()
    if done.returncode != 0 or not pid.isdigit() or pid == '0':
        return None
    try:
        return file_digest(f'/proc/{pid}/exe')
    except OSError:
        return None


def read_stamp(path):
    try:
        with open(path, encoding='utf-8') as stream:
            stamp = json.load(stream)
    except (OSError, ValueError):
        return None
    return stamp if isinstance(stamp, dict) else None


def main(argv=None):
    parser = argparse.ArgumentParser(prog='setup_state')
    parser.add_argument('--stamp', required=True)
    parser.add_argument('--gateway', action='store_true', help='the nested Gateway: read GATEWAY too')
    parser.add_argument('--unit', action='append', help='a unit whose program to read (default UNITS)')
    parser.add_argument('globs', nargs='*', help='what to read (default GUEST, and GATEWAY with --gateway)')
    args = parser.parse_args(argv)
    if not args.globs:
        args.globs = list(GUEST) + (list(GATEWAY) if args.gateway else [])
    if args.unit is None:
        args.unit = list(UNITS)
    digest = hashlib.sha256()
    for pattern in args.globs:
        for path, record in entries(pattern):
            digest.update(f'{path}\0{record}\n'.encode())
    for unit in args.unit:
        digest.update(f'unit {unit}\0{running(unit)}\n'.encode())
    print(json.dumps({'stamp': read_stamp(args.stamp), 'state': digest.hexdigest()}))
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
