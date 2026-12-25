"""A signed apt repository behind a login, with packages a proof made itself, for one proof guest.

  apt_repository.py build DIR NAME=VERSION...   make DIR's packages, index and signature anew, and print the key's
                                                fingerprint
  apt_repository.py serve DIR PORT              serve DIR on loopback. Reading /deb needs the login in DIR/login

Every package installs one shell script, /usr/bin/NAME, that prints its version. `NAME serve` stays in the foreground,
except for a version from 9.0.0 up, which fails at once. Requests go to DIR/requests as method, path and status.
"""
import base64
import gzip
import hashlib
import hmac
import http.server
import os
import re
import shutil
import socket
import subprocess
import sys
from email.utils import formatdate
from pathlib import Path

SUITE, COMPONENT, ARCHITECTURE = 'stable', 'main', 'amd64'


def run(*command, **options):
    return subprocess.run(command, check=True, capture_output=True, text=True, **options).stdout


def package(folder, name, version):
    """One .deb and its paragraph of the package index."""
    tree = folder / 'build' / f'{name}-{version}'
    (tree / 'DEBIAN').mkdir(parents=True)
    (tree / 'usr/bin').mkdir(parents=True)
    broken = int(version.split('.')[0]) >= 9
    program = tree / 'usr/bin' / name
    program.write_text(f'#!/bin/sh\necho {version}\ntest "$1" = serve || exit 0\n' + ('exit 7\n' if broken else 'exec sleep infinity\n'))
    program.chmod(0o755)
    control = (f'Package: {name}\nVersion: {version}\nArchitecture: {ARCHITECTURE}\nMaintainer: Proof <proof@example.com>\n'
               f'Description: A package for one proof\n')
    (tree / 'DEBIAN/control').write_text(control)
    target = Path('pool') / f'{name}_{version}_{ARCHITECTURE}.deb'
    (folder / 'deb/pool').mkdir(parents=True, exist_ok=True)
    run('dpkg-deb', '--root-owner-group', '--build', str(tree), str(folder / 'deb' / target))
    data = (folder / 'deb' / target).read_bytes()
    return f'{control}Filename: {target}\nSize: {len(data)}\nSHA256: {hashlib.sha256(data).hexdigest()}\n'


def build(folder, packages):
    home = folder / 'gnupg'
    gpg = ('gpg', '--batch', '--homedir', str(home))
    if not home.exists():
        home.mkdir(mode=0o700)
        run(*gpg, '--passphrase', '', '--quick-generate-key', 'Proof <proof@example.com>', 'ed25519', 'sign', '2d')
        (folder / 'key.asc').write_text(run(*gpg, '--armor', '--export'))
    shutil.rmtree(folder / 'build', ignore_errors=True)
    index = '\n'.join(package(folder, *pair.split('=')) for pair in packages).encode()
    release = folder / 'deb/dists' / SUITE
    binary = Path(COMPONENT) / f'binary-{ARCHITECTURE}'
    (release / binary).mkdir(parents=True, exist_ok=True)
    listed = []
    for name, data in (('Packages', index), ('Packages.gz', gzip.compress(index, mtime=0))):
        (release / binary / name).write_bytes(data)
        listed.append(f' {hashlib.sha256(data).hexdigest()} {len(data)} {binary / name}')
    text = (f'Origin: Proof\nSuite: {SUITE}\nCodename: {SUITE}\nComponents: {COMPONENT}\nArchitectures: {ARCHITECTURE}\n'
            f'Date: {formatdate(usegmt=True)}\nSHA256:\n' + '\n'.join(listed) + '\n')
    signed = run(*gpg, '--clearsign', input=text)
    (release / 'InRelease').write_text(signed)
    return re.search(r'^fpr:+([0-9A-F]{40}):', run(*gpg, '--list-keys', '--with-colons'), re.M)[1]


class Repository(http.server.BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'
    folder = None

    def log_message(self, *_args):
        pass

    def admitted(self):
        wanted = 'Basic ' + base64.b64encode((self.folder / 'login').read_bytes().strip()).decode()
        return hmac.compare_digest(self.headers.get('Authorization', ''), wanted)

    def do_GET(self):
        status, body = 200, b''
        if self.path == '/key.asc':
            body = (self.folder / 'key.asc').read_bytes()
        elif not self.path.startswith('/deb/') or '..' in self.path:
            status = 404
        elif not self.admitted():
            status = 401
        elif (path := self.folder / self.path[1:]).is_file():
            body = path.read_bytes()
        else:
            status = 404
        # A login never reaches the log: the path carries none.
        with open(self.folder / 'requests', 'a', encoding='utf-8') as log:
            log.write(f'{self.command} {self.path} {status}\n')
        self.send_response(status)
        if status == 401:
            self.send_header('WWW-Authenticate', 'Basic realm="proof"')
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)


if __name__ == '__main__':
    root = Path(sys.argv[2])
    if sys.argv[1] == 'build':
        print(build(root, sys.argv[3:]))
    else:
        Repository.folder = root
        server = http.server.ThreadingHTTPServer(('127.0.0.1', int(sys.argv[3])), Repository)
        if address := os.environ.get('NOTIFY_SOCKET'):
            with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as notify:
                notify.sendto(b'READY=1', '\0' + address[1:] if address.startswith('@') else address)
        server.serve_forever()
