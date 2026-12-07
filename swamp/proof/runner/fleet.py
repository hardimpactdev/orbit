"""Orbit Omega inner-fleet transport for the proof runner.

Ported from hardimpactdev/orbit (feat/gateway-rust-migration) swamp/proof/runner/fleet.py and
tools/swamp-proof-guest/api_call.py, adapted to Orbit Omega's Gateway -> NATS -> agent inner fleet
inside an Omega fan-out clone (gateway 10.232.2.11, app-dev 10.232.2.12, app-prod 10.232.2.13).

Secrets (ORBIT_TOKEN and response tokens) are never passed on command lines or written to evidence.
"""
import http.client
import json
import os
import shlex
import socket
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

# Helper executed via stdin on an inner guest when a step sends an HTTP request `as: <node>`
# so the Gateway observes that guest's source IP and no bearer token ever appears in argv.
GUEST_HTTP_HELPER = r"""
import http.client, json, sys, time, urllib.parse
req = json.load(sys.stdin)
parsed = urllib.parse.urlsplit(req['url'])
conn_cls = http.client.HTTPSConnection if parsed.scheme == 'https' else http.client.HTTPConnection
port = parsed.port or (443 if parsed.scheme == 'https' else 80)
target = parsed.path or '/'
if parsed.query:
    target += '?' + parsed.query
headers = dict(req.get('headers') or {})
body = req.get('raw_body')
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
    """The inner fleet (`gateway`, `app-dev`, `app-prod`) inside an Omega fan-out clone."""

    def __init__(self, nodes, gateway_url=None, token=None, incus_project=None, outer_clone=None, outer_project=None):
        self.nodes = nodes
        self.gateway_url = (gateway_url or os.environ.get('ORBIT_PROOF_GATEWAY_URL') or DEFAULT_GATEWAY_URL).rstrip('/')
        self._token = token
        self.incus_project = incus_project or os.environ.get('ORBIT_PROOF_INCUS_PROJECT') or None
        self.outer_clone = outer_clone if outer_clone is not None else (os.environ.get('ORBIT_PROOF_CLONE') or None)
        self.outer_project = outer_project or os.environ.get('ORBIT_PROOF_CLONE_PROJECT') or 'orbit-instances-nested'

    def _incus_cmd(self, *args):
        inner = ['incus']
        if self.incus_project:
            inner += ['--project', self.incus_project]
        inner += list(args)
        if self.outer_clone:
            return ['incus', 'exec', '--project', self.outer_project, self.outer_clone, '--', *inner]
        return inner

    def token(self):
        if self._token is None:
            done = self.sh('gateway', "sed -n 's/^ORBIT_TOKEN=//p' /etc/orbit/gateway.env", timeout=15)
            tok = done.stdout.strip()
            if done.returncode != 0 or not tok:
                raise FleetError('cannot read ORBIT_TOKEN from gateway:/etc/orbit/gateway.env')
            self._token = tok
        return self._token

    def scrub(self, text):
        if not isinstance(text, str) or not self._token:
            return text
        return text.replace(self._token, '[REDACTED]')

    def sh(self, node, command, timeout=60, stdin_text=None):
        if node not in self.nodes:
            raise FleetError(f'unknown inner node: {node}')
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

    def _raw_http(self, method, url, headers, body=None, raw_body=None, timeout=60, source_node=None):
        if source_node is None and self.outer_clone:
            source_node = 'gateway'
        if source_node is not None:
            payload = {
                'method': method,
                'url': url,
                'headers': headers,
                'body': body,
                'raw_body': raw_body,
                'timeout': timeout,
            }
            done = self.sh(source_node, shlex.join(['python3', '-I', '-c', GUEST_HTTP_HELPER]),
                           timeout=timeout + 15, stdin_text=json.dumps(payload))
            if done.returncode != 0:
                raise FleetError(f'{method} {url} as {source_node}: {self.scrub((done.stderr or done.stdout).strip())[-300:]}')
            try:
                return json.loads(done.stdout)
            except ValueError as error:
                raise FleetError(f'{method} {url} as {source_node}: helper returned non-JSON') from error

        parsed = urllib.parse.urlsplit(url)
        conn_cls = http.client.HTTPSConnection if parsed.scheme == 'https' else http.client.HTTPConnection
        port = parsed.port or (443 if parsed.scheme == 'https' else 80)
        target = parsed.path or '/'
        if parsed.query:
            target += '?' + parsed.query
        req_headers = dict(headers)
        wire_body = raw_body
        if wire_body is None and body is not None:
            wire_body = json.dumps(body)
            req_headers.setdefault('Content-Type', 'application/json')
        started = time.monotonic()
        conn = conn_cls(parsed.hostname, port, timeout=timeout)
        try:
            conn.request(
                method,
                target,
                body=wire_body.encode('utf-8') if isinstance(wire_body, str) else wire_body,
                headers=req_headers,
            )
            resp = conn.getresponse()
            raw = resp.read().decode('utf-8', errors='replace')
            resp_headers = {k.lower(): v for k, v in resp.getheaders()}
            return {
                'status': resp.status,
                'headers': resp_headers,
                'text': raw,
                'secs': round(time.monotonic() - started, 3),
            }
        except (OSError, http.client.HTTPException, socket.timeout) as error:
            raise FleetError(f'{method} {url}: {self.scrub(str(error))}') from error
        finally:
            conn.close()

    def api(self, request, timeout=60):
        method = str(request.get('method', 'GET')).upper()
        path = str(request['path'])
        if not path.startswith('/'):
            path = '/' + path
        query = request.get('query') or {}
        if query:
            qs = urllib.parse.urlencode(query, doseq=True)
            path = f'{path}?{qs}' if '?' not in path else f'{path}&{qs}'
        url = self.gateway_url + path

        headers = {'Accept': 'application/json, text/event-stream'}
        headers.update({str(k): str(v) for k, v in (request.get('headers') or {}).items()})

        tok_mode = request.get('token', 'gateway')
        if tok_mode == 'gateway':
            headers.setdefault('Authorization', f'Bearer {self.token()}')
        elif tok_mode not in (None, 'none', ''):
            headers['Authorization'] = f'Bearer {tok_mode}'

        source_node = request.get('as')
        raw = self._raw_http(
            method, url, headers,
            body=request.get('body'),
            raw_body=request.get('raw_body'),
            timeout=timeout,
            source_node=source_node,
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
                )
        return answer

    def follow_operation(self, op_id, seconds=OPERATION_SECONDS):
        deadline = time.monotonic() + seconds
        last = None
        while True:
            reply = self.api({'method': 'GET', 'path': f'/api/v1/operations/{op_id}'}, timeout=30)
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
                health = self.api({'method': 'GET', 'path': '/health', 'token': 'none'}, timeout=5)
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
                st = self.api({'method': 'GET', 'path': '/api/v1/gateway/status'}, timeout=5)
                data = (st.get('body') or {}).get('data') if isinstance(st.get('body'), dict) else None
                nodes = data.get('nodes') if isinstance(data, dict) else None
                if st['status'] == 200 and isinstance(nodes, dict):
                    total = int(nodes.get('total') or 0)
                    online = int(nodes.get('online') or 0)
                    if online >= total:
                        return data
                    last_err = f'{online}/{total} online'
                else:
                    last_err = f'status HTTP {st["status"]}'
            except FleetError as err:
                last_err = str(err)
            time.sleep(0.5)
        raise FleetError(f'inner nodes did not come online within {seconds}s ({last_err})')

    def reset(self, snapshot='base', ready_seconds=READY_SECONDS):
        """Restore inner guests to their `base` snapshot and wait for Gateway, NATS, and enrolled nodes."""
        started = time.monotonic()
        self._token = None
        for role in ROLES:
            guest = self.nodes[role]['instance']
            subprocess.run(self._incus_cmd('stop', '--force', guest), capture_output=True, text=True, timeout=60, stdin=subprocess.DEVNULL)
        for role in ROLES:
            guest = self.nodes[role]['instance']
            done = subprocess.run(self._incus_cmd('snapshot', 'restore', guest, snapshot), capture_output=True, text=True, timeout=120, stdin=subprocess.DEVNULL)
            if done.returncode != 0:
                raise FleetError(f'incus snapshot restore {guest} {snapshot}: {done.stderr.strip()}')
        for role in ROLES:
            guest = self.nodes[role]['instance']
            done = subprocess.run(self._incus_cmd('start', guest), capture_output=True, text=True, timeout=60, stdin=subprocess.DEVNULL)
            if done.returncode != 0:
                raise FleetError(f'incus start {guest}: {done.stderr.strip()}')
        self.wait_gateway_ready(seconds=ready_seconds)
        remaining = max(15, int(ready_seconds - (time.monotonic() - started)))
        status = self.wait_nodes_online(seconds=min(60, remaining))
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
