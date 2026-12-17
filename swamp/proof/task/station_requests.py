"""Reads and answers the open requests of a task Instance's Conn Station. Standard library only.

The relay proof (`swamp/proof/task/relay-requests.cases.yaml`) copies this file to the `app-dev` guest of a disposable
fan-out clone and runs it as root with `python3 -I`. It reaches the Station the way the Technician does: the Station's
CLI in the container issues a short-lived session under the proof's own subject, and the script calls the Station at
the address its `conn` proxy device publishes on the node. The session is revoked before the script exits. Its token
stays in memory: it is never printed, logged or passed on a command line.

    station_requests.py open   --instance ID --container NAME [--project P]
    station_requests.py answer --instance ID --container NAME [--project P] --thread T --request R

`open` reads the Station's own event stream up to `synchronized` and prints the requests that are open now:
`{"open": [{"thread_id", "request_id", "kind", "run_id", "event_id"}]}`, in the order the Station announces them.
`answer` answers one pending question with the first option of each of its questions and prints
`{"answered": R, "questions": n}`. Exit 0 on success, 2 on any refusal, with one short line on stderr.
"""
import argparse
import http.client
import json
import subprocess
import sys

CONN_BINARY = '/opt/conn-server/current/conn-server'
STATE_PARENT = '/home/agent/.conn'
AGENT_UID = '2750'
DEVICE = 'conn'
SUBJECT = 'orbit-proof-relay'
MCP_VERSION = '2025-06-18'
MAX_BODY = 4 * 1024 * 1024
TIMEOUT = 20


class Refused(Exception):
    pass


def incus(*args, timeout=30):
    done = subprocess.run(['incus', *args], capture_output=True, text=True, timeout=timeout, stdin=subprocess.DEVNULL)
    if done.returncode:
        raise Refused(f'incus {args[0]} failed: {done.stderr.strip()[-200:]}')
    return done.stdout


def project_of(container, project=None):
    """The Incus project that holds `container`; refuses none or several."""
    if project:
        return project
    rows = json.loads(incus('list', '--all-projects', '--format', 'json'))
    found = sorted({row.get('project') for row in rows if row.get('name') == container})
    if len(found) != 1:
        raise Refused(f'container {container} is in {len(found)} projects')
    return found[0]


def published(project, container):
    """The `host:port` the container's `conn` proxy device listens on, on this node."""
    listen = incus('config', 'device', 'get', '--project', project, container, DEVICE, 'listen').strip()
    return parse_listen(listen)


def parse_listen(listen):
    if not listen.startswith('tcp:'):
        raise Refused('the conn proxy device does not listen on TCP')
    host, _, port = listen[4:].rpartition(':')
    if not host or not port.isdigit():
        raise Refused('the conn proxy device has no host:port')
    return host, int(port)


def station_cli(project, container, instance, args):
    """Runs the Station's CLI in the container as the agent user, on the Instance's own state."""
    argv = ['exec', '--project', project, '--user', AGENT_UID, '--group', AGENT_UID, '--cwd', '/home/agent',
            container, '--', '/usr/bin/env', 'HOME=/home/agent', 'USER=agent', CONN_BINARY, *args,
            '--base-dir', f'{STATE_PARENT}/instance-{instance}']
    return incus(*argv)


class Session:
    """A session issued under the proof's subject; `close` revokes every session under it."""

    def __init__(self, project, container, instance):
        self.project, self.container, self.instance = project, container, instance
        self.revoke_all()
        answer = station_cli(project, container, instance, [
            'auth', 'session', 'issue', '--subject', SUBJECT, '--label', 'Orbit relay proof', '--ttl', '10m',
            '--scope', 'orchestration:read', '--scope', 'orchestration:operate', '--json'])
        try:
            doc = json.loads(answer)
        except ValueError:
            raise Refused('the Station answered no session') from None
        token = doc.get('token') if isinstance(doc, dict) else None
        if not isinstance(token, str) or not token or len(token) > 4096:
            raise Refused('the Station answered no session')
        self.token = token

    def revoke_all(self):
        listed = json.loads(station_cli(self.project, self.container, self.instance,
                                        ['auth', 'session', 'list', '--json']) or '[]')
        for row in listed if isinstance(listed, list) else []:
            if isinstance(row, dict) and row.get('subject') == SUBJECT and isinstance(row.get('sessionId'), str):
                station_cli(self.project, self.container, self.instance,
                            ['auth', 'session', 'revoke', row['sessionId']])

    def close(self):
        self.token = None
        self.revoke_all()


def read_events(lines):
    """The open requests in an Orbit event stream's initial state, up to `synchronized`."""
    open_now = []
    for line in lines:
        if not line.startswith('data:'):
            continue
        try:
            event = json.loads(line[5:].strip())
        except ValueError:
            continue
        if not isinstance(event, dict):
            continue
        if event.get('type') == 'synchronized':
            return open_now
        if event.get('type') == 'waiting_for_input' and event.get('initial') is True:
            open_now.append({key: event.get(name) for key, name in (
                ('thread_id', 'threadId'), ('request_id', 'requestId'), ('kind', 'kind'), ('run_id', 'runId'),
                ('event_id', 'eventId'))})
        elif event.get('type') == 'input_resolved' and event.get('initial') is True:
            open_now = [row for row in open_now if row['request_id'] != event.get('requestId')]
    raise Refused('the Station event stream ended before synchronized')


def open_requests(host, port, token):
    connection = http.client.HTTPConnection(host, port, timeout=TIMEOUT)
    try:
        connection.request('GET', '/api/orbit/events', headers={
            'authorization': f'Bearer {token}', 'accept': 'text/event-stream'})
        response = connection.getresponse()
        if response.status != 200 or not (response.getheader('content-type') or '').startswith('text/event-stream'):
            raise Refused(f'the Station event stream answered HTTP {response.status}')

        def lines():
            read = 0
            while True:
                raw = response.fp.readline(65536)
                if not raw:
                    return
                read += len(raw)
                if read > MAX_BODY:
                    raise Refused('the Station event stream is too long before synchronized')
                yield raw.decode('utf-8', 'replace').rstrip('\r\n')
        return read_events(lines())
    finally:
        connection.close()


def rpc_reply(content_type, body):
    """The JSON-RPC reply with a result in a JSON or SSE answer."""
    text = body.decode('utf-8', 'replace')
    if content_type.startswith('text/event-stream'):
        for line in text.splitlines():
            if line.startswith('data:'):
                try:
                    reply = json.loads(line[5:].strip())
                except ValueError:
                    continue
                if isinstance(reply, dict) and ('result' in reply or 'error' in reply):
                    return reply
        raise Refused('the Station MCP answer holds no reply')
    try:
        return json.loads(text)
    except ValueError:
        raise Refused('the Station MCP answer is not JSON') from None


class Mcp:
    def __init__(self, host, port, token):
        self.host, self.port, self.token, self.session = host, port, token, None

    def post(self, document):
        connection = http.client.HTTPConnection(self.host, self.port, timeout=TIMEOUT)
        headers = {'authorization': f'Bearer {self.token}', 'content-type': 'application/json',
                   'accept': 'application/json, text/event-stream', 'mcp-protocol-version': MCP_VERSION}
        if self.session:
            headers['mcp-session-id'] = self.session
        try:
            connection.request('POST', '/mcp', body=json.dumps(document), headers=headers)
            response = connection.getresponse()
            body = response.read(MAX_BODY + 1)
            if len(body) > MAX_BODY:
                raise Refused('the Station MCP answer is too long')
            if response.status >= 300:
                raise Refused(f'the Station MCP answered HTTP {response.status}')
            return response, body
        finally:
            connection.close()

    def open(self):
        response, _ = self.post({'jsonrpc': '2.0', 'id': 0, 'method': 'initialize', 'params': {
            'protocolVersion': MCP_VERSION, 'capabilities': {},
            'clientInfo': {'name': 'orbit-proof-relay', 'version': '0'}}})
        self.session = response.getheader('mcp-session-id')
        if not self.session:
            raise Refused('the Station MCP gave no session')
        self.post({'jsonrpc': '2.0', 'method': 'notifications/initialized'})

    def tool(self, name, arguments):
        response, body = self.post({'jsonrpc': '2.0', 'id': 1, 'method': 'tools/call',
                                    'params': {'name': name, 'arguments': arguments}})
        reply = rpc_reply(response.getheader('content-type') or '', body)
        result = reply.get('result') if isinstance(reply, dict) else None
        if not isinstance(result, dict) or result.get('isError'):
            raise Refused(f'the Station refused {name}')
        structured = result.get('structuredContent')
        if isinstance(structured, dict):
            return structured
        for item in result.get('content') or []:
            if isinstance(item, dict) and item.get('type') == 'text':
                try:
                    return json.loads(item.get('text') or '')
                except ValueError:
                    break
        raise Refused(f'the Station answered {name} without content')

    def close(self):
        if not self.session:
            return
        connection = http.client.HTTPConnection(self.host, self.port, timeout=5)
        try:
            connection.request('DELETE', '/mcp', headers={'authorization': f'Bearer {self.token}',
                                                          'mcp-session-id': self.session})
            connection.getresponse().read(1024)
        except OSError:
            pass
        finally:
            connection.close()


def first_answers(questions):
    """Each question's first option label, keyed by question id, as the Station's `answers` takes them."""
    if not isinstance(questions, list) or not questions:
        raise Refused('the request has no questions')
    answers = {}
    for question in questions:
        options = question.get('options') if isinstance(question, dict) else None
        key = question.get('id') if isinstance(question, dict) else None
        label = options[0].get('label') if isinstance(options, list) and options and isinstance(options[0], dict) else None
        if not isinstance(key, str) or not isinstance(label, str):
            raise Refused('a question has no id or no option')
        answers[key] = label
    return answers


def answer(host, port, token, thread, request):
    mcp = Mcp(host, port, token)
    try:
        mcp.open()
        read = mcp.tool('conn_pending_request', {'threadId': thread, 'action': 'read', 'requestId': request})
        answers = first_answers(read.get('questions'))
        mcp.tool('conn_pending_request', {'threadId': thread, 'action': 'respond', 'requestId': request,
                                          'answers': answers})
        return {'answered': request, 'questions': len(answers)}
    finally:
        mcp.close()


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('command', choices=('open', 'answer'))
    parser.add_argument('--instance', required=True, type=int)
    parser.add_argument('--container', required=True)
    parser.add_argument('--project')
    parser.add_argument('--thread')
    parser.add_argument('--request')
    args = parser.parse_args(argv)
    try:
        if args.command == 'answer' and not (args.thread and args.request):
            raise Refused('answer needs --thread and --request')
        project = project_of(args.container, args.project)
        host, port = published(project, args.container)
        session = Session(project, args.container, args.instance)
        try:
            if args.command == 'open':
                result = {'open': open_requests(host, port, session.token)}
            else:
                result = answer(host, port, session.token, args.thread, args.request)
        finally:
            session.close()
    except (Refused, OSError, subprocess.TimeoutExpired, ValueError) as error:
        print(f'station_requests: {error}', file=sys.stderr)
        return 2
    print(json.dumps(result, sort_keys=True))
    return 0


if __name__ == '__main__':
    sys.exit(main())
