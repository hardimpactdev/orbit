"""Turn a cAdvisor and a Prometheus that Orbit runs into the ones an earlier release left behind. Standard library only.

That release ran it for every control group and with the image's own health check, and recorded that. No API brings a
managed Process back to such a state, so a proof edits its own world's record and container:

- `record DATABASE ENV PROCESS`, on the gateway, takes these settings out of the Process's stored spec, and has its node not
  take the scrape rule yet. The spec is encrypted with the Hub's APP_KEY, which is read from ENV and never printed;
- `rules DATABASE ENV PROCESS`, in the same place, takes the scrape rule out of the stored spec of Prometheus;
- `container NAME`, on the Node, replaces the container by one without them and prints the new container's ID.

usage: legacy_cadvisor.py record | rules DATABASE ENV PROCESS, or container NAME
"""
import base64
import ctypes
import ctypes.util
import hashlib
import hmac
import http.client
import json
import os
import socket
import sqlite3
import sys
import urllib.parse

FLAGS = ('--docker_only=true', '--raw_cgroup_prefix_whitelist=/lxc.payload.')
CONFIG = '/etc/prometheus/prometheus.yml'
RULES = '    metric_relabel_configs:'


def earlier(spec):
    """The stored spec as the earlier release wrote it."""
    startup = spec['startup']
    del startup['healthcheck_command']
    startup['command'] = [arg for arg in startup['command'] if arg not in FLAGS]
    return spec


def without_rules(spec):
    """The stored spec of Prometheus as the earlier release wrote it."""
    files = spec['startup']['files']
    files[CONFIG] = files[CONFIG].split(RULES)[0]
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


def record(database, env, process, change):
    with open(env, encoding='utf-8') as file:
        line = next(line for line in file if line.startswith('APP_KEY=base64:'))
    key = base64.b64decode(line.split('base64:', 1)[1])
    with sqlite3.connect(database, timeout=30) as db:
        stored = db.execute('SELECT spec FROM processes WHERE id = ?', (process,)).fetchone()[0]
        spec = change(json.loads(unseal(key, stored)))
        db.execute('UPDATE processes SET spec = ? WHERE id = ?', (seal(key, json.dumps(spec, separators=(',', ':')).encode()), process))
        if change is earlier:
            db.execute('UPDATE metrics_exporters SET whole_instances = NULL WHERE node = (SELECT node FROM processes WHERE id = ?)', (process,))


class Docker(http.client.HTTPConnection):
    def __init__(self):
        super().__init__('localhost', timeout=60)

    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(60)
        self.sock.connect('/var/run/docker.sock')


def docker(method, path, wanted, body=None):
    link = Docker()
    try:
        link.request(method, path, json.dumps(body) if body else None, {'Content-Type': 'application/json'})
        reply = link.getresponse()
        raw = reply.read()
    finally:
        link.close()
    if reply.status not in wanted:
        raise SystemExit(f'Docker answered {method} {path} with {reply.status}')
    return json.loads(raw) if raw else None


def container(name):
    quoted = urllib.parse.quote(name, safe='')
    now = docker('GET', f'/containers/{quoted}/json', [200])
    docker('DELETE', f"/containers/{now['Id']}?force=1", [204])
    host = now['HostConfig']
    labels = {**now['Config']['Labels'], 'orbit.process.spec': hashlib.sha256(b'an earlier release').hexdigest()}
    made = docker('POST', f'/containers/create?name={quoted}', [201], {
        'Image': now['Config']['Image'], 'Cmd': [arg for arg in now['Config']['Cmd'] if arg not in FLAGS], 'Labels': labels,
        'HostConfig': {key: host.get(key) for key in ('Mounts', 'NetworkMode', 'CgroupnsMode', 'RestartPolicy')},
    })
    docker('POST', f"/containers/{made['Id']}/start", [204])
    return made['Id']


if __name__ == '__main__':
    changes = {'record': earlier, 'rules': without_rules}
    if sys.argv[1:2] and sys.argv[1] in changes and len(sys.argv) == 5:
        record(sys.argv[2], sys.argv[3], int(sys.argv[4]), changes[sys.argv[1]])
    elif sys.argv[1:2] == ['container'] and len(sys.argv) == 3:
        print(container(sys.argv[2]))
    else:
        raise SystemExit(__doc__.rsplit('\n\n', 1)[-1].strip())
