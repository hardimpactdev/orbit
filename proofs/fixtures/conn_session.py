"""One call to an Instance's own Conn Server, from inside the Instance as its `agent` user. Standard library only.

It issues a session for ten minutes, makes the call and revokes the session, so no token leaves this process. It reads one
JSON document from stdin and prints one:

- `{"base_dir", "tool", "arguments"}` calls an MCP tool: `{"error", "result"}`, `error` null unless it failed;
- `{"base_dir", "thread"}` reads a thread: its title, Orbit Project, status and requests, and the ID of its one pending
  question and its one pending approval, each null unless exactly one is pending.
"""
import json
import subprocess
import sys
import urllib.request

SERVER = '/opt/orbit-runtime/conn-server/current/conn-server'
ORIGIN = 'http://127.0.0.1:3773'
PROTOCOL = '2025-06-18'
SCOPES = ('orchestration:read', 'orchestration:operate')


def cli(base, *args):
    done = subprocess.run([SERVER, *args, '--base-dir', base], capture_output=True, text=True, timeout=60)
    if done.returncode:
        raise SystemExit('the Conn Server refused ' + ' '.join(args[:3]))
    return done.stdout


def http(token, method, path, body=None, headers=None):
    request = urllib.request.Request(ORIGIN + path, None if body is None else json.dumps(body).encode(), method=method)
    request.add_header('Authorization', 'Bearer ' + token)
    for name, value in {**(headers or {}), **({} if body is None else {'Content-Type': 'application/json'})}.items():
        request.add_header(name, value)
    with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(request, timeout=60) as reply:
        return {name.lower(): value for name, value in reply.headers.items()}, reply.read().decode()


def answer(text):
    """The JSON-RPC answer in a reply that is JSON or an event stream."""
    for line in text.splitlines():
        if line.startswith('data:'):
            found = json.loads(line[5:])
            if 'result' in found or 'error' in found:
                return found
    return json.loads(text)


def call(token, tool, arguments):
    headers = {'Accept': 'application/json, text/event-stream', 'MCP-Protocol-Version': PROTOCOL}
    hello = {'protocolVersion': PROTOCOL, 'capabilities': {}, 'clientInfo': {'name': 'orbit-proof', 'version': '1'}}
    replied, _ = http(token, 'POST', '/mcp', {'jsonrpc': '2.0', 'id': 0, 'method': 'initialize', 'params': hello}, headers)
    headers['Mcp-Session-Id'] = replied['mcp-session-id']
    http(token, 'POST', '/mcp', {'jsonrpc': '2.0', 'method': 'notifications/initialized'}, headers)
    ask = {'jsonrpc': '2.0', 'id': 1, 'method': 'tools/call', 'params': {'name': tool, 'arguments': arguments}}
    result = answer(http(token, 'POST', '/mcp', ask, headers)[1]).get('result') or {}
    failed = bool(result.get('isError', not result))
    return {'error': json.dumps(result.get('content')) if failed else None, 'result': result.get('structuredContent')}


def summary(projection):
    thread = projection.get('thread') or {}
    requests = [{key: each.get(key) for key in ('id', 'kind', 'status')} for each in projection.get('runtimeRequests') or []]

    def only(wanted):
        found = [each['id'] for each in requests if each['status'] == 'pending' and wanted(each['kind'])]
        return found[0] if len(found) == 1 else None

    return {'title': thread.get('title'), 'orbit_project': thread.get('orbitProject'), 'status': thread.get('status'), 'requests': requests,
            'pending_question': only(lambda kind: kind == 'user_input'),
            'pending_approval': only(lambda kind: kind not in ('user_input', 'auth_refresh'))}


def main(ask):
    issued = json.loads(cli(ask['base_dir'], 'auth', 'session', 'issue', '--subject', 'orbit-proof', '--label', 'Orbit proof',
                            '--ttl', '10m', *(part for scope in SCOPES for part in ('--scope', scope)), '--json'))
    try:
        if 'tool' in ask:
            return call(issued['token'], ask['tool'], ask.get('arguments') or {})
        path = '/api/orchestration/threads/' + ask['thread']
        return summary(json.loads(http(issued['token'], 'GET', path, headers={'X-Conn-Orchestration-Protocol': '2'})[1]).get('projection') or {})
    finally:
        cli(ask['base_dir'], 'auth', 'session', 'revoke', issued['sessionId'])


if __name__ == '__main__':
    print(json.dumps(main(json.load(sys.stdin))))
