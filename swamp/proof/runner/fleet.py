"""Orbit inner-fleet transport for the proof runner.

Drives the Gateway -> NATS -> agent inner fleet inside a fan-out clone
(gateway 10.232.2.11, app-dev 10.232.2.12, app-prod 10.232.2.13).

Request bodies and headers travel on stdin to the source guest.
"""
import json
import os
import posixpath
import re
import shlex
import subprocess
import time
import urllib.parse
from pathlib import Path

CHECKOUT = Path(__file__).resolve().parents[3]
ROLES = ('gateway', 'app-dev', 'app-prod')
DEFAULT_GATEWAY_URL = 'http://10.232.2.11:8080'
TERMINAL_STATUSES = ('succeeded', 'failed', 'cancelled')
READY_SECONDS = 120
OPERATION_SECONDS = 180
INNER_POOL = 'inner'
GATEWAY_UNIT = 'orbit-gateway.service'
AGENT_UNIT = 'orbit-agent.service'
GATEWAY_STAGED = '/opt/orbit-runtime/current/bin/orbit-gateway'
AGENT_STAGED = '/opt/orbit-agent/current/bin/orbit-agent'
SHA256 = re.compile(r'[0-9a-f]{64}')
READ_METHODS = frozenset({'GET', 'HEAD', 'OPTIONS'})
# Orbit `GET`s that change state: a session mint, the GitHub App manifest callback and an installation token mint.
MUTATING_GETS = (
    re.compile(r'/api/v1/conn/environments/[^/]+/session'),
    re.compile(r'/api/v1/github/app/callback'),
    re.compile(r'/api/v1/github/token'),
)

# Run inside the selected guest so the Gateway sees that guest's source address.
GUEST_HTTP_HELPER = r"""
import base64, http.client, json, sys, time, urllib.parse
req = json.load(sys.stdin)
parsed = urllib.parse.urlsplit(req['url'])
conn_cls = http.client.HTTPSConnection if parsed.scheme == 'https' else http.client.HTTPConnection
port = parsed.port or (443 if parsed.scheme == 'https' else 80)
target = parsed.path or '/'
if parsed.query:
    target += '?' + parsed.query
headers = dict(req.get('headers') or {})
body = req.get('raw_body')
if req.get('raw_body_base64') is not None:
    body = base64.b64decode(req['raw_body_base64'], validate=True)
if body is None and req.get('body') is not None:
    body = json.dumps(req['body'])
    headers.setdefault('Content-Type', 'application/json')
started = time.monotonic()
conn = conn_cls(parsed.hostname, port, timeout=req.get('timeout', 60))
try:
    conn.request(req['method'], target, body=body.encode('utf-8') if isinstance(body, str) else body, headers=headers)
    resp = conn.getresponse()
    raw = resp.read().decode('utf-8', errors='replace')
    resp_headers = {k.lower(): v for k, v in resp.getheaders()}
    status = resp.status
finally:
    conn.close()
print(json.dumps({'status': status, 'headers': resp_headers, 'text': raw, 'secs': round(time.monotonic() - started, 3)}))
""".strip()


class FleetError(Exception):
    def __init__(self, message, *, returncode=None):
        super().__init__(message)
        self.returncode = returncode


class ReadOnlyViolation(FleetError):
    """A `--read-only` run tried to change the fleet."""


def api_path(path):
    """A step's request path as the Gateway routes it: `/api/v1/` prefixed when relative, decoded and normalized."""
    path = urllib.parse.unquote(str(path).split('?', 1)[0].split('#', 1)[0])
    if not path.startswith('/'):
        path = '/api/v1/' + path
    return posixpath.normpath(re.sub('/+', '/', path))


def is_read_request(method, path):
    """Whether an HTTP request only reads: a read method on a path that is not one of Orbit's mutating `GET`s."""
    return (str(method).upper() in READ_METHODS
            and not any(pattern.fullmatch(api_path(path)) for pattern in MUTATING_GETS))


def parse_response_body(text):
    """Parse plain JSON or the last `data:` line of an SSE event stream."""
    if not text or not text.strip():
        return None
    try:
        return json.loads(text)
    except ValueError:
        pass
    data_lines = [line[5:].strip() for line in text.splitlines() if line.startswith('data:')]
    if data_lines:
        try:
            return json.loads(data_lines[-1])
        except ValueError:
            return None
    return None


def dot_at(document, path):
    value = document
    for part in path.split('.'):
        if isinstance(value, list) and part.isdigit():
            idx = int(part)
            if 0 <= idx < len(value):
                value = value[idx]
            else:
                return None
        elif isinstance(value, dict) and part in value:
            value = value[part]
        else:
            return None
    return value


def extract_tool_reply(document):
    """Extract the API JSON document from an MCP tools/call result's first text content block."""
    text = dot_at(document, 'result.content.0.text')
    if not isinstance(text, str):
        return None
    try:
        return json.loads(text)
    except ValueError:
        return None


def evidence_root(env=os.environ):
    return Path(env.get('PROOF_EVIDENCE') or Path.cwd() / 'proof-evidence')


class Background:
    def __init__(self, fleet, node, stop_cmd):
        self.fleet = fleet
        self.node = node
        self.stop_cmd = stop_cmd
        self.stopped = False

    def finish(self, timeout=30):
        if self.stopped:
            return
        self.stopped = True
        try:
            self.fleet.sh(self.node, self.stop_cmd, timeout=timeout)
        except Exception:
            pass


class Fleet:
    """The inner fleet (`gateway`, `app-dev`, `app-prod`) inside a fan-out clone."""

    def __init__(self, nodes, gateway_url=None, incus_project=None, outer_clone=None, outer_project=None):
        self.nodes = nodes
        self.gateway_url = (gateway_url or os.environ.get('ORBIT_PROOF_GATEWAY_URL') or DEFAULT_GATEWAY_URL).rstrip('/')
        self.incus_project = incus_project or os.environ.get('ORBIT_PROOF_INCUS_PROJECT') or None
        self.outer_clone = outer_clone if outer_clone is not None else (os.environ.get('ORBIT_PROOF_CLONE') or None)
        self.outer_project = outer_project or os.environ.get('ORBIT_PROOF_CLONE_PROJECT') or 'orbit-instances-nested'
        self._domain_suffix = None
        # Set by a `--read-only` job: every request that could change the fleet raises ReadOnlyViolation.
        self.read_only = False

    def refuse_write(self, what):
        if self.read_only:
            raise ReadOnlyViolation(f'read-only run refuses {what}')

    def domain_suffix(self):
        if self._domain_suffix is None:
            done = self.sh('gateway', "sed -n 's/^ORBIT_DOMAIN_SUFFIX=//p' /etc/orbit/gateway.env", timeout=10, read=True)
            suffix = done.stdout.strip() if done.returncode == 0 and done.stdout.strip() else 'orbit'
            self._domain_suffix = suffix
        return self._domain_suffix

    def _incus_cmd(self, *args):
        inner = ['incus']
        if self.incus_project:
            inner += ['--project', self.incus_project]
        inner += list(args)
        if self.outer_clone:
            return ['incus', 'exec', '--project', self.outer_project, self.outer_clone, '--', *inner]
        return inner

    def sh(self, node, command, timeout=60, stdin_text=None, read=False):
        """Run `command` in a guest. Only a caller that passes `read=True` may run in a read-only job."""
        if node not in self.nodes:
            raise FleetError(f'unknown inner node: {node}')
        if not read:
            self.refuse_write(f'a guest command on {node}')
        guest = self.nodes[node]['instance']
        argv = self._incus_cmd('exec', guest, '--', 'bash', '-c', command)
        return subprocess.run(
            argv,
            input=stdin_text,
            capture_output=True,
            text=True,
            timeout=timeout,
            stdin=None if stdin_text is not None else subprocess.DEVNULL,
        )

    def put_file(self, node, local_path, remote_path, timeout=900):
        """Copy a file of the runner's own machine into a guest, as bytes, through `incus exec`.

        `remote_path` is written whole, through a temporary name that is renamed when the copy is complete, so a cut
        copy never leaves a file under the final name. The file is read from the runner's disk, so this runs in the
        clone that holds it, never through an outer clone.
        """
        if node not in self.nodes:
            raise FleetError(f'unknown inner node: {node}')
        if self.outer_clone:
            raise FleetError('put_file reads the runner\'s own disk: run the job inside the clone, not through an outer clone')
        self.refuse_write(f'a file copy to {node}')
        guest = self.nodes[node]['instance']
        script = 'set -eu; umask 077; cat > "$1.part" && mv -f "$1.part" "$1"'
        argv = self._incus_cmd('exec', guest, '--', 'bash', '-c', script, 'put-file', str(remote_path))
        with open(local_path, 'rb') as source:
            done = subprocess.run(argv, stdin=source, capture_output=True, timeout=timeout)
        if done.returncode != 0:
            raise FleetError(f'copy to {node}:{remote_path}: {done.stderr.decode("utf-8", "replace").strip()[-300:]}')

    def _raw_http(self, source_node, method, url, headers, body=None, raw_body=None, timeout=60,
                  raw_body_base64=None):
        payload = {
            'method': method,
            'url': url,
            'headers': headers,
            'body': body,
            'raw_body': raw_body,
            'raw_body_base64': raw_body_base64,
            'timeout': timeout,
        }
        # `api` refused a write before this transport runs.
        done = self.sh(source_node, shlex.join(['python3', '-I', '-c', GUEST_HTTP_HELPER]),
                       timeout=timeout + 15, stdin_text=json.dumps(payload), read=True)
        if done.returncode != 0:
            raise FleetError(f'{method} {url} as {source_node}: {done.stderr.strip()[-300:]}')
        try:
            return json.loads(done.stdout)
        except ValueError as error:
            raise FleetError(f'{method} {url} as {source_node}: helper returned non-JSON') from error

    def api(self, request, timeout=60):
        method = str(request.get('method', 'GET')).upper()
        path = str(request['path'])
        if not path.startswith('/'):
            path = '/' + path
        if not is_read_request(method, path):
            self.refuse_write(f'{method} {path}')
        query = request.get('query') or {}
        if query:
            qs = urllib.parse.urlencode(query, doseq=True)
            path = f'{path}?{qs}' if '?' not in path else f'{path}&{qs}'
        url = self.gateway_url + path

        headers = {'Accept': 'application/json, text/event-stream'}
        headers.update({str(k): str(v) for k, v in (request.get('headers') or {}).items()})

        raw = self._raw_http(
            request.get('as') or 'gateway', method, url, headers,
            body=request.get('body'),
            raw_body=request.get('raw_body'),
            raw_body_base64=request.get('raw_body_base64'),
            timeout=timeout,
        )
        body = parse_response_body(raw['text'])
        answer = {
            'status': raw['status'],
            'headers': raw['headers'],
            'request_id': raw['headers'].get('x-orbit-request-id'),
            'body': body,
            'text': None if body is not None else raw['text'][-2000:],
            'secs': raw['secs'],
            'operation': None,
            'operation_error': None,
        }
        if isinstance(body, dict) and body.get('jsonrpc') == '2.0':
            answer['tool'] = extract_tool_reply(body)

        follow_path = request.get('follow')
        if follow_path:
            source = answer.get('tool') if 'tool' in answer else body
            op_id = dot_at(source, follow_path) if isinstance(source, dict) else None
            if not (isinstance(op_id, (str, int)) and not isinstance(op_id, bool) and str(op_id).strip()):
                answer['operation_error'] = f'no Operation id at {follow_path}'
            else:
                answer['operation'], answer['operation_error'] = self.follow_operation(
                    str(op_id), seconds=int(request.get('seconds') or OPERATION_SECONDS),
                    source=request.get('as'),
                )
        return answer

    def follow_operation(self, op_id, seconds=OPERATION_SECONDS, source=None, gateway_restart=False):
        deadline = time.monotonic() + seconds
        last = None
        while True:
            try:
                reply = self.api({'method': 'GET', 'path': f'/api/v1/operations/{op_id}', 'as': source}, timeout=5 if gateway_restart else 30)
            except FleetError:
                if not gateway_restart or time.monotonic() >= deadline:
                    raise
                time.sleep(2)
                continue
            doc = reply.get('body')
            if reply['status'] != 200 or not isinstance(doc, dict) or not isinstance(doc.get('data'), dict):
                return last, f'operation-show {op_id}: HTTP {reply["status"]}'
            last = doc['data']
            if last.get('status') in TERMINAL_STATUSES:
                return last, None
            if time.monotonic() > deadline:
                return last, f'operation {op_id} still {last.get("status")} after {seconds}s'
            wait = last.get('poll_after_seconds')
            time.sleep(max(0.5, min(float(wait), 3.0)) if isinstance(wait, (int, float)) else 1.0)

    def operations(self, limit=200):
        reply = self.api({'method': 'GET', 'path': '/api/v1/operations', 'query': {'limit': limit}}, timeout=30)
        doc = reply.get('body')
        if reply['status'] != 200 or not isinstance(doc, dict) or not isinstance(doc.get('data'), list):
            raise FleetError(f'GET /api/v1/operations returned HTTP {reply["status"]}')
        return doc['data']

    def wait_gateway_ready(self, seconds=READY_SECONDS):
        deadline = time.monotonic() + seconds
        last_err = 'not tried'
        while time.monotonic() < deadline:
            try:
                health = self.api({'method': 'GET', 'path': '/health'}, timeout=5)
                if health['status'] == 200:
                    st = self.api({'method': 'GET', 'path': '/api/v1/gateway/status'}, timeout=5)
                    data = (st.get('body') or {}).get('data') if isinstance(st.get('body'), dict) else None
                    if st['status'] == 200 and isinstance(data, dict) and data.get('database_ok') and data.get('nats_connected'):
                        return data
                    last_err = f'status HTTP {st["status"]}'
                else:
                    last_err = f'health HTTP {health["status"]}'
            except FleetError as err:
                last_err = str(err)
            time.sleep(1.0)
        raise FleetError(f'inner Gateway did not become ready within {seconds}s ({last_err})')

    def wait_nodes_online(self, seconds=60):
        """Wait for any nodes already recorded in the base snapshot to deliver a post-reset heartbeat."""
        deadline = time.monotonic() + seconds
        last_err = 'not tried'
        while time.monotonic() < deadline:
            try:
                reply = self.api({'method': 'GET', 'path': '/api/v1/nodes', 'query': {'limit': 200}}, timeout=5)
                nodes = dot_at(reply.get('body'), 'data')
                if reply['status'] == 200 and isinstance(nodes, list):
                    offline = [node['name'] for node in nodes if (node.get('agent') or {}).get('state') != 'agentless' and not node['online']]
                    if not offline:
                        return
                    last_err = f'offline: {", ".join(offline)}'
                else:
                    last_err = f'node list HTTP {reply["status"]}'
            except FleetError as err:
                last_err = str(err)
            time.sleep(0.5)
        raise FleetError(f'inner nodes did not come online within {seconds}s ({last_err})')

    def pool_volumes(self):
        """The inner guests' Instance pools: custom volumes outside the guests' root disks, snapshotted beside them."""
        done = subprocess.run(self._incus_cmd('storage', 'volume', 'list', INNER_POOL, 'type=custom', '-f', 'csv', '-c', 'n'),
                              capture_output=True, text=True, timeout=30, stdin=subprocess.DEVNULL)
        if done.returncode != 0:
            raise FleetError(f'incus storage volume list {INNER_POOL}: {done.stderr.strip()}')
        return [line.strip() for line in done.stdout.splitlines() if line.strip()]

    def reset(self, snapshot='base', ready_seconds=READY_SECONDS):
        """Restore inner guests and their Instance pools to `base` and wait for Gateway, NATS, and enrolled nodes."""
        self.refuse_write('a fleet reset')
        started = time.monotonic()
        for role in ROLES:
            guest = self.nodes[role]['instance']
            subprocess.run(self._incus_cmd('stop', '--force', guest), capture_output=True, text=True, timeout=60, stdin=subprocess.DEVNULL)
        for role in ROLES:
            guest = self.nodes[role]['instance']
            done = subprocess.run(self._incus_cmd('snapshot', 'restore', guest, snapshot), capture_output=True, text=True, timeout=120, stdin=subprocess.DEVNULL)
            if done.returncode != 0:
                raise FleetError(f'incus snapshot restore {guest} {snapshot}: {done.stderr.strip()}')
        for volume in self.pool_volumes():
            done = subprocess.run(self._incus_cmd('storage', 'volume', 'snapshot', 'restore', INNER_POOL, volume, snapshot),
                                  capture_output=True, text=True, timeout=120, stdin=subprocess.DEVNULL)
            if done.returncode != 0:
                raise FleetError(f'incus storage volume snapshot restore {INNER_POOL} {volume} {snapshot}: {done.stderr.strip()}')
        for role in ROLES:
            guest = self.nodes[role]['instance']
            done = subprocess.run(self._incus_cmd('start', guest), capture_output=True, text=True, timeout=60, stdin=subprocess.DEVNULL)
            if done.returncode != 0:
                raise FleetError(f'incus start {guest}: {done.stderr.strip()}')
        status = self.wait_gateway_ready(seconds=ready_seconds)
        remaining = max(15, int(ready_seconds - (time.monotonic() - started)))
        self.wait_nodes_online(seconds=min(60, remaining))
        return {'snapshot': snapshot, 'secs': round(time.monotonic() - started, 1), 'gateway': status}

    def enroll_node(self, name, roles=(), harden_ssh=False, timeout=180):
        """Enroll an inner guest (`app-dev` or `app-prod`) via POST /api/v1/nodes and wait until online.
        Mirrors dev/fanout/fanout-fleet.py: uses `orbit` when root login was already closed and passes
        `instance_proxy` from the guest's HTTP_PROXY."""
        if name not in self.nodes:
            raise FleetError(f'enroll_node: unknown node {name}')
        existing = self.api({'method': 'GET', 'path': f'/api/v1/nodes/{name}'})
        if existing['status'] == 200:
            # An already-joined node in the base snapshot needs a few seconds after restore to heartbeat.
            wait_until = time.monotonic() + 25
            while time.monotonic() < wait_until:
                data = (existing.get('body') or {}).get('data') if isinstance(existing.get('body'), dict) else None
                if isinstance(data, dict) and data.get('online'):
                    return self.ensure_roles(name, roles, data=data, timeout=max(timeout, 1800))
                time.sleep(1.0)
                existing = self.api({'method': 'GET', 'path': f'/api/v1/nodes/{name}'})
            rem = self.api({
                'method': 'DELETE',
                'path': f'/api/v1/nodes/{name}',
                'body': {'offline': True, 'force': True},
                'follow': 'data.id',
                'seconds': 120,
            })
            if rem['status'] not in (200, 202, 204, 404):
                raise FleetError(f'node:remove {name} returned HTTP {rem["status"]}: {rem.get("body")}')
        fp_done = self.sh(name, "ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub | awk '{print $2}'", timeout=20)
        fp = fp_done.stdout.strip()
        if fp_done.returncode != 0 or not fp.startswith('SHA256:'):
            raise FleetError(f'cannot read SSH host fingerprint on {name}: {fp_done.stderr.strip()}')
        has_orbit = self.sh(name, 'id -u orbit >/dev/null 2>&1', timeout=10).returncode == 0
        proxy = self.sh(name, 'printf %s "$HTTP_PROXY"', timeout=10).stdout.strip()
        body = {
            'name': name,
            'host': self.nodes[name]['ip'],
            'wireguard_ip': self.nodes[name]['ip'],
            'ssh_host_fingerprint': fp,
            'ssh_user': 'orbit' if has_orbit else 'root',
            'harden_ssh': harden_ssh,
            'roles': list(roles),
        }
        if proxy:
            body['instance_proxy'] = proxy
        reply = self.api({
            'method': 'POST',
            'path': '/api/v1/nodes',
            'body': body,
            'follow': 'data.id',
            'seconds': timeout,
        }, timeout=30)
        if reply['status'] != 202:
            raise FleetError(f'node:add {name} returned HTTP {reply["status"]}: {reply.get("body")}')
        op = reply.get('operation') or {}
        if op.get('status') != 'succeeded':
            raise FleetError(f'node.add {name} ended {op.get("status")}: {op.get("error") or reply.get("operation_error")}')
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline:
            show = self.api({'method': 'GET', 'path': f'/api/v1/nodes/{name}'})
            data = (show.get('body') or {}).get('data') if isinstance(show.get('body'), dict) else None
            if show['status'] == 200 and isinstance(data, dict) and data.get('online'):
                return self.ensure_roles(name, roles, data=data, timeout=max(timeout, 1800))
            time.sleep(1.0)
        raise FleetError(f'node {name} did not report online within 60s after node:add')

    def ensure_roles(self, name, roles, data=None, timeout=1800):
        """Ensure every requested role is active on an online node via POST /api/v1/nodes/{name}/roles."""
        if not roles:
            return data
        if data is None:
            show = self.api({'method': 'GET', 'path': f'/api/v1/nodes/{name}'})
            data = (show.get('body') or {}).get('data') if isinstance(show.get('body'), dict) else None
        states = {r.get('role'): r.get('status') for r in (data or {}).get('roles') or [] if isinstance(r, dict)}
        for role in roles:
            if states.get(role) == 'active':
                continue
            reply = self.api({
                'method': 'POST',
                'path': f'/api/v1/nodes/{name}/roles',
                'body': {'role': role},
                'follow': 'data.id',
                'seconds': timeout,
            }, timeout=30)
            if reply['status'] != 202:
                raise FleetError(f'node:role:add {name} {role} returned HTTP {reply["status"]}: {reply.get("body")}')
            op = reply.get('operation') or {}
            if op.get('status') != 'succeeded':
                raise FleetError(f'node.role_add {name} {role} ended {op.get("status")}: {op.get("error") or reply.get("operation_error")}')
        show = self.api({'method': 'GET', 'path': f'/api/v1/nodes/{name}'})
        return (show.get('body') or {}).get('data') if isinstance(show.get('body'), dict) else data

    def staged_digest(self, node, path):
        """The SHA-256 of a file in a guest, or None when it cannot be read."""
        done = self.sh(node, 'sha256sum ' + shlex.quote(path), timeout=30, read=True)
        fields = done.stdout.split() if done.returncode == 0 else []
        return fields[0] if fields and SHA256.fullmatch(fields[0]) else None

    def running_binary(self, node, unit):
        """What a unit's main process executes: {'pid', 'digest', 'problem'}.

        The digest is the SHA-256 of /proc/<MainPID>/exe: the file the process runs, even after `current` flipped or
        the file on disk was replaced. A MainPID of 0 (no running process) or an unreadable exe is unobservable.
        """
        done = self.sh(node, 'systemctl show -p MainPID --value ' + shlex.quote(unit), timeout=30, read=True)
        raw = done.stdout.strip() if done.returncode == 0 else ''
        if not raw.isdigit():
            detail = (done.stderr or done.stdout or '').strip() or f'exit {done.returncode}'
            return {'pid': None, 'digest': None, 'problem': f'systemctl show -p MainPID {unit} on {node} failed: {detail[-200:]}'}
        pid = int(raw)
        if pid == 0:
            return {'pid': 0, 'digest': None, 'problem': f'{unit} on {node} has MainPID 0 (no running process)'}
        digest = self.staged_digest(node, f'/proc/{pid}/exe')
        if digest is None:
            return {'pid': pid, 'digest': None, 'problem': f'cannot hash /proc/{pid}/exe of {unit} on {node}'}
        return {'pid': pid, 'digest': digest, 'problem': None}

    def attest_placement(self):
        """Running-binary and role-placement evidence of the inner fleet, taken immediately before cases run.

        Hashes /proc/<MainPID>/exe of the Hub (orbit-gateway.service in `gateway`) against the staged
        orbit-runtime build, and of orbit-agent.service on each participating node (every app guest the Gateway
        lists with an agent, as `dev/fanout/fanout-fleet.py attest` does) against the agent build the Gateway stages. Records the active roles of every node.
        A stale binary or any unobservable evidence leaves `ok` false with an infrastructure `failure`.
        """
        problems = []
        roles, participating = {}, []
        try:
            reply = self.api({'method': 'GET', 'path': '/api/v1/nodes', 'query': {'limit': 200}}, timeout=30)
            listed = dot_at(reply.get('body'), 'data')
            if reply['status'] != 200 or not isinstance(listed, list):
                raise FleetError(f'node list HTTP {reply["status"]}')
        except FleetError as error:
            listed = None
            problems.append(f'role placement unobservable: {error}')
        for node in listed or []:
            if not isinstance(node, dict) or not isinstance(node.get('name'), str):
                problems.append('role placement unobservable: a node record has no name')
                continue
            name = node['name']
            roles[name] = sorted(item.get('role') for item in node.get('roles') or []
                                 if isinstance(item, dict) and item.get('status') == 'active' and isinstance(item.get('role'), str))
            if name in self.nodes and name != 'gateway' and (node.get('agent') or {}).get('state') != 'agentless':
                participating.append(name)
                if not node.get('online'):
                    problems.append(f'participating node {name} is offline')
        participating.sort()

        targets = [('gateway', 'hub', GATEWAY_UNIT, GATEWAY_STAGED)]
        targets += [(name, 'technician', AGENT_UNIT, AGENT_STAGED) for name in participating]
        expected = {staged: self.staged_digest('gateway', staged) for staged in (GATEWAY_STAGED, AGENT_STAGED)}
        processes = []
        for node, kind, unit, staged in targets:
            running = self.running_binary(node, unit)
            want = expected[staged]
            if want is None:
                status, problem = 'unobservable', f'no staged {staged} in gateway to compare with'
            elif running['digest'] is None:
                status, problem = 'unobservable', running['problem']
            elif running['digest'] != want:
                status, problem = 'stale', f'{unit} on {node} runs {running["digest"]}, staged {want}'
            else:
                status, problem = 'ok', None
            processes.append({'node': node, 'kind': kind, 'unit': unit, 'pid': running['pid'],
                              'running_sha256': running['digest'], 'expected_sha256': want,
                              'status': status, 'problem': problem})
        statuses = {p['status'] for p in processes}
        if problems or 'unobservable' in statuses:
            failure = 'running-binary or role-placement evidence unobservable'
        elif 'stale' in statuses:
            failure = 'a running process executes a stale binary'
        else:
            failure = None
        return {
            'ok': failure is None,
            'failure': failure,
            'problems': problems + [p['problem'] for p in processes if p['problem']],
            'processes': processes,
            'participating': participating,
            'roles': dict(sorted(roles.items())),
        }

    def fingerprint(self):
        status = self.api({'method': 'GET', 'path': '/api/v1/gateway/status'}).get('body', {}).get('data')
        nodes = self.api({'method': 'GET', 'path': '/api/v1/nodes'}).get('body', {}).get('data') or []
        return {
            'gateway_url': self.gateway_url,
            'gateway': status,
            'nodes': [{'name': n.get('name'), 'host': n.get('host'), 'online': n.get('online'), 'roles': n.get('roles')} for n in nodes],
        }


def discover(incus_project=None, outer_clone=None, outer_project=None):
    """Discover the inner guests (`gateway`, `app-dev`, `app-prod`) and their IPv4 addresses."""
    clone = outer_clone if outer_clone is not None else (os.environ.get('ORBIT_PROOF_CLONE') or None)
    clone_proj = outer_project or os.environ.get('ORBIT_PROOF_CLONE_PROJECT') or 'orbit-instances-nested'
    cmd = ['incus']
    if incus_project:
        cmd += ['--project', incus_project]
    cmd += ['list', '--format', 'json']
    if clone:
        cmd = ['incus', 'exec', '--project', clone_proj, clone, '--', *cmd]
    done = subprocess.run(cmd, capture_output=True, text=True, timeout=30, stdin=subprocess.DEVNULL)
    if done.returncode != 0:
        raise FleetError(f'incus list failed: {done.stderr.strip()}')
    instances = {item['name']: item for item in json.loads(done.stdout)}
    nodes = {}
    for role in ROLES:
        if role not in instances:
            raise FleetError(f'inner container {role!r} not found (have {sorted(instances)})')
        state = instances[role].get('state') or {}
        net = (state.get('network') or {}).get('eth0') or {}
        ipv4 = next((a['address'] for a in net.get('addresses') or [] if a.get('family') == 'inet'), None)
        if not ipv4:
            # Fall back to static config ipv4.address when stopped or starting
            ipv4 = ((instances[role].get('expanded_devices') or {}).get('eth0') or {}).get('ipv4.address')
        if not ipv4:
            raise FleetError(f'inner container {role!r} has no IPv4 address')
        nodes[role] = {'instance': role, 'name': role, 'ip': ipv4}
    gateway_url = os.environ.get('ORBIT_PROOF_GATEWAY_URL') or f"http://{nodes['gateway']['ip']}:8080"
    return Fleet(nodes, gateway_url=gateway_url, incus_project=incus_project, outer_clone=clone, outer_project=clone_proj)


def from_environment(outer_clone=None, outer_project=None):
    return discover(
        os.environ.get('ORBIT_PROOF_INCUS_PROJECT') or None,
        outer_clone=outer_clone,
        outer_project=outer_project,
    )
