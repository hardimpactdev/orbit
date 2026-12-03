#!/usr/bin/python3 -I
"""Node entry point for the packaged UFW. Hold the lock before its frontend reads either rule file."""
import fcntl
import os
import re
import stat
import subprocess
import sys

UFW = '/usr/sbin/ufw.distrib'
LOCK = '/run/lock/orbit-firewall.lock'


def check_args(args):
    """Check an add as an append. A dry-run insert can skip a conflicting tuple with a different comment."""
    options = [arg for arg in args if arg.startswith(('--rootdir=', '--datadir='))]
    words = [arg for arg in args if arg not in options]
    route = []
    while words:
        word = words[0].lower()
        if word in ('allow', 'deny', 'reject', 'limit'):
            return ['--dry-run', *options, *route, *words]
        if word == 'route':
            route = ['route']
        elif word == 'insert':
            words = words[1:]
        elif word not in ('prepend', '--force'):
            break
        words = words[1:]
    return None


def main(args):
    # UFW also serves unprivileged --help and --version. Its privileged frontend enforces root.
    if os.getuid() != 0:
        os.execv(UFW, [UFW, *args])
    fd = os.open(LOCK, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600)
    with os.fdopen(fd, 'r+b') as lock:
        held = os.fstat(fd)
        if held.st_uid != os.geteuid() or not stat.S_ISREG(held.st_mode) or held.st_mode & 0o077:
            sys.exit('ufw: unsafe Node firewall lock')
        fcntl.flock(lock, fcntl.LOCK_EX)
        # Keep the lock in the package process too, even if a caller kills only this parent.
        inherit = (lock.fileno(),)
        if args[:1] == ['--if-comment']:
            if len(args) != 5 or args[2:4] != ['--force', 'delete'] or not args[4].isdecimal():
                sys.exit('ufw: invalid conditional delete')
            status = subprocess.check_output([UFW, 'status', 'numbered'], pass_fds=inherit, text=True)
            owners = {number: owner for number, owner in re.findall(r'^\[\s*(\d+)\] [^\n]*? # (.*)$', status, re.MULTILINE)}
            if owners.get(args[4]) != args[1]:
                sys.exit('ufw: rule number changed owner before deletion')
            args = args[2:]
        check = check_args(args)
        if check is None:
            os.set_inheritable(lock.fileno(), True)
            os.execv(UFW, [UFW, *args])
        applied = subprocess.run([UFW, *args], pass_fds=inherit, check=False)
        if applied.returncode:
            return applied.returncode if applied.returncode > 0 else 128 - applied.returncode
        # A fresh frontend rereads both saved files. A missing family, action or comment would write a ruleset
        # in dry-run mode. Suppress that dump and accept only UFW's exact-match response for every family.
        result = subprocess.run([UFW, *check], pass_fds=inherit, env={**os.environ, 'LC_ALL': 'C'},
                                stdout=subprocess.PIPE, check=False)
        lines = result.stdout.splitlines()
        if result.returncode or not lines or any(line not in (b'Skipping adding existing rule',
                                                               b'Skipping adding existing rule (v6)') for line in lines):
            sys.exit('ufw: added rule missing from saved rules')
    return 0


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))
