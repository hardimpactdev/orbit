"""Turn the cAdvisor and the Prometheus that Orbit runs into what an earlier release left behind. Standard library only.

That release ran cAdvisor without `--docker_only=true` and the prefix of the Instances, and with the image's own health check, so it
reported every cgroup of the Node. Its Prometheus kept all of that, and nothing checked its configuration. No API brings a managed
Process back to such a state, so a proof edits its own world's record and container:

- `record DATABASE ENV PROCESS`, on the gateway, takes the later settings out of the Process's stored spec. The spec is
  encrypted with the Hub's APP_KEY, which is read from ENV and never printed;
- `container NAME`, on the Node, replaces the container by one without them and prints the new container's ID. Its volumes stay.

A proof world has no room for many real Instances. What cAdvisor reads of one is its cgroups, so a proof adds those alone:

- `payloads FIRST COUNT`, on a Node, makes the cgroups of COUNT development Instances with the IDs from FIRST. Standard input
  names the groups inside each, one path per line, as a real Instance has them. A process runs in each, so it uses CPU and memory;
- `unpayload ID`, on the Node, ends one of them.

`refuse on|off`, on the Node, has the image's own promtool read a configuration with a mistake in its scrape rule, or the one it is
given again.

usage: legacy_cadvisor.py record DATABASE ENV PROCESS | container NAME | payloads FIRST COUNT | unpayload ID | refuse on|off
"""
import base64
import ctypes
import ctypes.util
import hashlib
import hmac
import http.client
import io
import json
import os
import re
import socket
import sqlite3
import subprocess
import sys
import tarfile
import time
import urllib.parse
from pathlib import Path

FLAGS = ('--docker_only=true', '--raw_cgroup_prefix_whitelist=/lxc.payload.')
CONFIG = '/etc/prometheus/prometheus.yml'
CGROUPS = Path('/sys/fs/cgroup')
PAYLOAD = 'lxc.payload.orbit-instances_instance-'
# Where Docker keeps the files of its images, with containerd's store and without.
LAYERS = ('/var/lib/containerd/io.containerd.snapshotter.v1.overlayfs/snapshots/*/fs', '/var/lib/docker/overlay2/*/diff')
# Reads the configuration it is given with one word of the rule changed, so the real promtool finds a real mistake.
REFUSES = """#!/bin/sh
for file; do :; done
sed 's/action: keep$/action: keeep/' "$file" | /bin/promtool.real check config /dev/stdin
"""


def earlier_config(text):
    """The configuration of Prometheus as the earlier release wrote it, for the same discovery feed."""
    feed = re.search(r'url: (http://\S+)', text).group(1)
    return f'scrape_configs:\n  - job_name: orbit\n    http_sd_configs:\n      - url: {feed}\n        refresh_interval: 30s\n'


def earlier(spec):
    """The stored spec as the earlier release wrote it."""
    startup = spec['startup']
    if CONFIG in startup.get('files', {}):
        del startup['check_command']
        startup['files'][CONFIG] = earlier_config(startup['files'][CONFIG])
        return spec
    del startup['healthcheck_command']
    startup['command'] = [arg for arg in startup['command'] if arg not in FLAGS]
    return spec


def aes(key, iv, data, encrypt):
    """AES-256-CBC with PKCS#7 padding by the libcrypto Python's own TLS uses, so the key never leaves this process."""
    lib = ctypes.CDLL(ctypes.util.find_library('crypto') or 'libcrypto.so.3')
    lib.EVP_CIPHER_CTX_new.restype = lib.EVP_aes_256_cbc.restype = ctypes.c_void_p
    context = ctypes.c_void_p(lib.EVP_CIPHER_CTX_new())
    out, size, last = ctypes.create_string_buffer(len(data) + 16), ctypes.c_int(), ctypes.c_int()
    try:
        done = (lib.EVP_CipherInit_ex(context, ctypes.c_void_p(lib.EVP_aes_256_cbc()), None, key, iv, int(encrypt))
                and lib.EVP_CipherUpdate(context, out, ctypes.byref(size), data, len(data))
                and lib.EVP_CipherFinal_ex(context, ctypes.byref(out, size.value), ctypes.byref(last)))
    finally:
        lib.EVP_CIPHER_CTX_free(context)
    if done != 1:
        raise SystemExit('the record could not be read or written with this key')
    return out.raw[:size.value + last.value]


def seal(key, value):
    """Laravel's encrypted string, as the Hub stores it."""
    iv = os.urandom(16)
    payload = {'iv': base64.b64encode(iv).decode(), 'value': base64.b64encode(aes(key, iv, value, True)).decode()}
    payload['mac'] = hmac.new(key, (payload['iv'] + payload['value']).encode(), hashlib.sha256).hexdigest()
    return base64.b64encode(json.dumps({**payload, 'tag': ''}, separators=(',', ':')).encode()).decode()


def unseal(key, stored):
    payload = json.loads(base64.b64decode(stored))
    mac = hmac.new(key, (payload['iv'] + payload['value']).encode(), hashlib.sha256).hexdigest()
    if not hmac.compare_digest(mac, payload['mac']):
        raise SystemExit('the record was not written with this key')
    return aes(key, base64.b64decode(payload['iv']), base64.b64decode(payload['value']), False)


def record(database, env, process):
    with open(env, encoding='utf-8') as file:
        line = next(line for line in file if line.startswith('APP_KEY=base64:'))
    key = base64.b64decode(line.split('base64:', 1)[1])
    with sqlite3.connect(database, timeout=30) as db:
        stored = db.execute('SELECT spec FROM processes WHERE id = ?', (process,)).fetchone()[0]
        spec = earlier(json.loads(unseal(key, stored)))
        db.execute('UPDATE processes SET spec = ? WHERE id = ?', (seal(key, json.dumps(spec, separators=(',', ':')).encode()), process))


class Docker(http.client.HTTPConnection):
    def __init__(self):
        super().__init__('localhost', timeout=60)

    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(60)
        self.sock.connect('/var/run/docker.sock')


def docker(method, path, wanted, body=None):
    raw = docker_raw(method, path, wanted, json.dumps(body).encode() if body else None)
    return json.loads(raw) if raw else None


def docker_raw(method, path, wanted, body=None, kind='application/json'):
    link = Docker()
    try:
        link.request(method, path, body, {'Content-Type': kind})
        reply = link.getresponse()
        raw = reply.read()
    finally:
        link.close()
    if reply.status not in wanted:
        raise SystemExit(f'Docker answered {method} {path} with {reply.status}')
    return raw


def config_archive(raw):
    """The archive of the configuration file with the earlier content, and the owner and mode it has."""
    out = io.BytesIO()
    with tarfile.open(fileobj=io.BytesIO(raw)) as found, tarfile.open(fileobj=out, mode='w') as made:
        entry = next(member for member in found if member.isfile())
        text = earlier_config(found.extractfile(entry).read().decode()).encode()
        entry.name, entry.size = CONFIG.lstrip('/'), len(text)
        made.addfile(entry, io.BytesIO(text))
    return out.getvalue()


def container(name):
    quoted = urllib.parse.quote(name, safe='')
    now = docker('GET', f'/containers/{quoted}/json', [200])
    config = None
    if f'--config.file={CONFIG}' in now['Config']['Cmd']:
        config = config_archive(docker_raw('GET', f"/containers/{now['Id']}/archive?path={CONFIG}", [200]))
        # It writes what it holds in memory to its volume.
        docker('POST', f"/containers/{now['Id']}/stop?t=30", [204])
    docker('DELETE', f"/containers/{now['Id']}?force=1", [204])
    host = now['HostConfig']
    labels = {**now['Config']['Labels'], 'orbit.process.spec': hashlib.sha256(b'an earlier release').hexdigest()}
    made = docker('POST', f'/containers/create?name={quoted}', [201], {
        'Image': now['Config']['Image'], 'Cmd': [arg for arg in now['Config']['Cmd'] if arg not in FLAGS], 'Labels': labels,
        'HostConfig': {key: host.get(key) for key in ('Mounts', 'NetworkMode', 'CgroupnsMode', 'RestartPolicy')},
    })
    if config:
        docker_raw('PUT', f"/containers/{made['Id']}/archive?path=/", [200], config, 'application/x-tar')
    docker('POST', f"/containers/{made['Id']}/start", [204])
    return made['Id']


def payloads(first, count, groups, root=CGROUPS, run=subprocess.Popen):
    """A parent comes before what is in it. Only a group without a process can have controllers for the groups in it."""
    groups = sorted({group.strip('/') for group in groups} - {''})
    parents = {str(Path(group).parent) for group in groups}
    leaf = next(group for group in groups if group not in parents)
    for number in range(first, first + count):
        top = root / f'{PAYLOAD}{number}'
        top.mkdir()
        for group in ['.', *groups]:
            (top / group).mkdir(exist_ok=True)
            if group in parents:
                (top / group / 'cgroup.subtree_control').write_text('+cpu +memory')
        null = subprocess.DEVNULL
        worker = run(['sh', '-c', 'while sleep 1; do :; done'], stdin=null, stdout=null, stderr=null, start_new_session=True)
        (top / leaf / 'cgroup.procs').write_text(str(worker.pid))


def unpayload(number, root=CGROUPS):
    top = root / f'{PAYLOAD}{number}'
    (top / 'cgroup.kill').write_text('1')
    for _ in range(100):
        if 'populated 0' in (top / 'cgroup.events').read_text():
            break
        time.sleep(0.1)
    for folder, _, _ in os.walk(top, topdown=False):
        os.rmdir(folder)


def refuse(on, layers=LAYERS):
    found = [path for layer in layers for path in Path('/').glob(layer.lstrip('/') + '/bin/promtool')]
    if not found:
        raise SystemExit('no image with promtool')
    for tool in found:
        real = tool.with_name('promtool.real')
        if on:
            tool.rename(real)
            tool.write_text(REFUSES)
            tool.chmod(0o755)
        else:
            real.replace(tool)


if __name__ == '__main__':
    if sys.argv[1:2] == ['record'] and len(sys.argv) == 5:
        record(sys.argv[2], sys.argv[3], int(sys.argv[4]))
    elif sys.argv[1:2] == ['container'] and len(sys.argv) == 3:
        print(container(sys.argv[2]))
    elif sys.argv[1:2] == ['payloads'] and len(sys.argv) == 4:
        payloads(int(sys.argv[2]), int(sys.argv[3]), sys.stdin.read().split('\n'))
    elif sys.argv[1:2] == ['unpayload'] and len(sys.argv) == 3:
        unpayload(int(sys.argv[2]))
    elif sys.argv[1:] in (['refuse', 'on'], ['refuse', 'off']):
        refuse(sys.argv[2] == 'on')
    else:
        raise SystemExit(__doc__.rsplit('\n\n', 1)[-1].strip())
