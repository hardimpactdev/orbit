"""A container registry with images a proof made itself, for one proof guest. Standard library only.

An Orbit Docker Process names its image by digest, and Docker pulls it from the registry in that name. This one listens
on loopback, where Docker speaks plain HTTP, so a proof pulls real images through the real path and never leaves the
guest. Every image is one layer: the guest's static busybox and a page that busybox serves on port 80.

  registry.py DIR NAME...   build one image per NAME into DIR, print {NAME: "repository@sha256:..."} and serve them

Each request's method and path is appended to DIR/requests.
"""
import gzip
import hashlib
import http.server
import io
import json
import os
import re
import socket
import sys
import tarfile
from pathlib import Path

BUSYBOX = '/usr/bin/busybox'
ADDRESS = ('127.0.0.1', 5000)
MANIFEST = 'application/vnd.oci.image.manifest.v1+json'
CONFIG = 'application/vnd.oci.image.config.v1+json'
LAYER = 'application/vnd.oci.image.layer.v1.tar+gzip'


def digest(data):
    return 'sha256:' + hashlib.sha256(data).hexdigest()


def layer(name):
    out = io.BytesIO()
    # No time and no owner of this run, so the same guest always makes the same digest.
    with tarfile.open(fileobj=out, mode='w') as tar:
        for path in ('bin', 'etc', 'tmp', 'www'):
            entry = tarfile.TarInfo(path)
            entry.type, entry.mode = tarfile.DIRTYPE, 0o755
            tar.addfile(entry)
        for path, data, mode in (('bin/busybox', Path(BUSYBOX).read_bytes(), 0o755),
                                 ('www/index.html', name.encode(), 0o644)):
            entry = tarfile.TarInfo(path)
            entry.size, entry.mode = len(data), mode
            tar.addfile(entry, io.BytesIO(data))
        for applet in ('sh', 'false', 'true'):
            entry = tarfile.TarInfo('bin/' + applet)
            entry.type, entry.linkname = tarfile.SYMTYPE, 'busybox'
            tar.addfile(entry)
    return out.getvalue()


def build(folder, name):
    plain = layer(name)
    packed = gzip.compress(plain, 1, mtime=0)
    config = json.dumps({
        'architecture': 'amd64', 'os': 'linux', 'rootfs': {'type': 'layers', 'diff_ids': [digest(plain)]},
        # Foreground, with one line per request on stderr. As the first process of a container busybox ignores a
        # polite signal, and every stop would wait ten seconds for the other one.
        # The entrypoint takes a subcommand, so a Process `command` replaces only what follows it.
        'config': {'StopSignal': 'SIGKILL', 'Entrypoint': ['/bin/busybox'], 'Cmd': ['httpd', '-f', '-vv', '-p', '80', '-h', '/www'], 'Env': ['PATH=/bin']},
    }).encode()
    describe = lambda kind, data: {'mediaType': kind, 'digest': digest(data), 'size': len(data)}
    manifest = json.dumps({
        'schemaVersion': 2, 'mediaType': MANIFEST, 'config': describe(CONFIG, config), 'layers': [describe(LAYER, packed)],
    }).encode()
    for data in (packed, config, manifest):
        (folder / digest(data)).write_bytes(data)
    return digest(manifest)


class Registry(http.server.BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'
    folder = None

    def log_message(self, *_args):
        pass

    def handle(self):
        # Docker tries TLS first. It turns to plain HTTP only when an HTTP status line answers.
        if self.connection.recv(1, socket.MSG_PEEK) == b'\x16':
            self.wfile.write(b'HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n')
        else:
            super().handle()

    def do_GET(self):
        with open(self.folder / 'requests', 'a', encoding='utf-8') as log:
            log.write(f'{self.command} {self.path}\n')
        found = re.fullmatch(r'/v2/proof/web/(manifests|blobs)/(sha256:[0-9a-f]{64})', self.path)
        path = self.folder / found[2] if found else None
        known = self.path == '/v2/' or (path and path.exists())
        body = path.read_bytes() if path and known else b'{}'
        self.send_response(200 if known else 404)
        self.send_header('Content-Type', MANIFEST if found and found[1] == 'manifests' else 'application/octet-stream')
        self.send_header('Content-Length', str(len(body)))
        self.send_header('Docker-Distribution-Api-Version', 'registry/2.0')
        if path and known:
            self.send_header('Docker-Content-Digest', found[2])
        self.end_headers()
        if self.command == 'GET':
            self.wfile.write(body)

    do_HEAD = do_GET


if __name__ == '__main__':
    Registry.folder = Path(sys.argv[1])
    images = {name: f'127.0.0.1:{ADDRESS[1]}/proof/web@{build(Registry.folder, name)}' for name in sys.argv[2:]}
    server = http.server.ThreadingHTTPServer(ADDRESS, Registry)
    (Registry.folder / 'images.json').write_text(json.dumps(images))
    if address := os.environ.get('NOTIFY_SOCKET'):
        with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as notify:
            notify.sendto(b'READY=1', '\0' + address[1:] if address.startswith('@') else address)
    server.serve_forever()
