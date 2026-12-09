"""Case steps for Orbit proofs.

Declarative HTTP API, MCP, NATS/agent, SQLite, and local fixture steps for Orbit's Gateway -> NATS -> agent stack.
"""
import json
import os
import random
import re
import shlex
import time

import fleet as fleet_module
import registry

API_EXPECT = {'status', 'code', 'headers', 'json', 'text', 'operation', 'request', 'request_id', 'lacks_value'}
MCP_EXPECT = {'status', 'code', 'headers', 'json', 'operation', 'request', 'request_id'}
API_OPERATION_SECONDS = 180
CLEANUP_SECONDS = 30
BASELINE_PROVIDERS = ('operations',)

# Keys whose values are redacted in evidence files and receipts.
SECRET_FIELDS = frozenset({
    'token', 'access_token', 'admin_session', 'client_secret', 'master_password',
    'nats_seed', 'password', 'private_key', 'secret', 'authorization',
})


class Infra(Exception):
    """A step could not run: the case fails with cause infrastructure."""


class NotBuilt(Infra):
    pass


class Unrun(Exception):
    """A precondition did not hold: the case is unrun."""


class Failed(Exception):
    """An assertion failed and dependent steps cannot continue."""


def redacted(value, secret=None):
    if isinstance(value, dict):
        return {
            key: '[REDACTED]' if str(key).lower() in SECRET_FIELDS else redacted(item, secret)
            for key, item in value.items()
        }
    if isinstance(value, list):
        return [redacted(item, secret) for item in value]
    if secret and isinstance(value, str):
        return value.replace(secret, '[REDACTED]')
    return value


def redacted_names(names):
    return {
        name: '[REDACTED]' if any(s in name.lower() for s in ('token', 'secret', 'password', 'key', 'session')) else redacted(value)
        for name, value in names.items()
    }


MISSING = object()


def json_lookup(document, path):
    """Walk dotted path (supporting integer list indexes) in a JSON value. Returns MISSING when absent."""
    if path == '':
        return document
    value = document
    for part in str(path).split('.'):
        if isinstance(value, list) and part.isdigit():
            idx = int(part)
            if 0 <= idx < len(value):
                value = value[idx]
            else:
                return MISSING
        elif isinstance(value, dict) and part in value:
            value = value[part]
        else:
            return MISSING
    return value


def json_value(document, path):
    value = json_lookup(document, path)
    if value is MISSING:
        raise Failed(f'path {path!r} is missing from document')
    return value


def json_type(value):
    if value is MISSING:
        return 'missing'
    if value is None:
        return 'null'
    if isinstance(value, bool):
        return 'boolean'
    if isinstance(value, (int, float)):
        return 'number'
    if isinstance(value, str):
        return 'string'
    if isinstance(value, list):
        return 'array'
    if isinstance(value, dict):
        return 'object'
    return type(value).__name__


def check_json(document, assertions):
    """Evaluate a list of structured assertions against `document`.

    Each item is a dict with `path` and one or more matchers:
      equals, not_equals, in, not_in, not_null, is_null, absent, present,
      contains, not_contains, matches, gte, lte, type, len, min_len, has_keys, lacks_keys.
    """
    failures = []
    for item in assertions or []:
        path = item.get('path', '')
        value = json_lookup(document, path)
        secret_path = any(part.lower() in SECRET_FIELDS for part in path.split('.'))

        def show(item):
            return '[REDACTED]' if secret_path and item is not MISSING else redacted(item)

        if item.get('absent'):
            if value is not MISSING:
                failures.append(f'{path}: expected absent, got {show(value)!r}')
            continue
        if item.get('present'):
            if value is MISSING:
                failures.append(f'{path}: expected present, was missing')
            continue
        if item.get('is_null'):
            if value is not None:
                failures.append(f'{path}: expected null, got {show(value)!r}')
            continue
        if item.get('not_null'):
            if value is MISSING or value is None:
                failures.append(f'{path}: expected non-null, got {show(value)!r}')
            continue
        if 'type' in item:
            got = json_type(value)
            if got != item['type']:
                failures.append(f'{path}: type {got!r}, expected {item["type"]!r}')
        if value is MISSING:
            if any(k in item for k in ('equals', 'not_equals', 'in', 'not_in', 'contains', 'not_contains', 'matches', 'gte', 'lte', 'len', 'min_len', 'has_keys', 'lacks_keys')):
                failures.append(f'{path}: missing')
            continue
        if 'equals' in item and value != item['equals']:
            failures.append(f'{path}: got {show(value)!r}, expected {show(item["equals"])!r}')
        if 'not_equals' in item and value == item['not_equals']:
            failures.append(f'{path}: got forbidden value {show(value)!r}')
        if 'in' in item and value not in item['in']:
            failures.append(f'{path}: got {show(value)!r}, expected one of {show(item["in"])!r}')
        if 'not_in' in item and value in item['not_in']:
            failures.append(f'{path}: got {show(value)!r}, expected none of {show(item["not_in"])!r}')
        if 'contains' in item:
            needle = item['contains']
            if isinstance(value, str):
                if str(needle) not in value:
                    failures.append(f'{path}: {show(value)!r} does not contain {show(needle)!r}')
            elif isinstance(value, list):
                if needle not in value:
                    failures.append(f'{path}: list does not contain {show(needle)!r}')
            else:
                failures.append(f'{path}: cannot check contains on {json_type(value)}')
        if 'not_contains' in item:
            needle = item['not_contains']
            if isinstance(value, str) and str(needle) in value:
                failures.append(f'{path}: unexpectedly contains {show(needle)!r}')
            elif isinstance(value, list) and needle in value:
                failures.append(f'{path}: list unexpectedly contains {show(needle)!r}')
        if 'matches' in item:
            if not isinstance(value, str) or not re.search(item['matches'], value):
                failures.append(f'{path}: {show(value)!r} does not match /{show(item["matches"])}/')
        if 'gte' in item:
            if not isinstance(value, (int, float)) or isinstance(value, bool) or value < item['gte']:
                failures.append(f'{path}: got {show(value)!r}, expected >= {show(item["gte"])}')
        if 'lte' in item:
            if not isinstance(value, (int, float)) or isinstance(value, bool) or value > item['lte']:
                failures.append(f'{path}: got {show(value)!r}, expected <= {show(item["lte"])}')
        if 'len' in item:
            if not isinstance(value, (list, dict, str)) or len(value) != item['len']:
                failures.append(f'{path}: length {len(value) if isinstance(value, (list, dict, str)) else "n/a"}, expected {item["len"]}')
        if 'min_len' in item:
            if not isinstance(value, (list, dict, str)) or len(value) < item['min_len']:
                failures.append(f'{path}: length {len(value) if isinstance(value, (list, dict, str)) else "n/a"}, expected >= {item["min_len"]}')
        if 'has_keys' in item:
            if not isinstance(value, dict):
                failures.append(f'{path}: expected object for has_keys, got {json_type(value)}')
            else:
                missing_keys = [k for k in item['has_keys'] if k not in value]
                if missing_keys:
                    failures.append(f'{path}: missing keys {missing_keys}')
        if 'lacks_keys' in item:
            if isinstance(value, dict):
                present_keys = [k for k in item['lacks_keys'] if k in value]
                if present_keys:
                    failures.append(f'{path}: unexpected keys {present_keys}')
    return failures


def take_baseline(run, expect_steps):
    needed = set(run.spec.baseline)
    for step in expect_steps:
        if step.name == 'unchanged':
            needed.update(step.args.get('what') or run.spec.baseline)
    if 'operations' in needed:
        try:
            ops = run.fleet.operations()
            run.baseline['operations'] = {str(row.get('id')) for row in ops if isinstance(row, dict)}
        except fleet_module.FleetError as error:
            raise Infra(f'baseline operations: {error}') from error


def check_reply(run, label, args, answer, document):
    expect = args.get('expect') or {}
    failures = []
    if 'status' in expect:
        want = expect['status']
        allowed = want if isinstance(want, list) else [want]
        if answer['status'] not in allowed:
            failures.append(f"{label}: HTTP {answer['status']}, expected {want}")
    if expect.get('request_id') and not answer.get('request_id'):
        failures.append(f'{label}: missing X-Orbit-Request-Id header')
    if 'headers' in expect:
        resp_headers = answer.get('headers') or {}
        for h_name, h_want in expect['headers'].items():
            got = resp_headers.get(str(h_name).lower())
            if isinstance(h_want, dict):
                failures += [f'{label} header {h_name}: {f}' for f in check_json({'v': got}, [{'path': 'v', **h_want}])]
            elif got != h_want:
                failures.append(f'{label}: header {h_name}={got!r}, expected {h_want!r}')
    if 'code' in expect:
        error = document.get('error') if isinstance(document, dict) else None
        code = error.get('code') if isinstance(error, dict) else None
        want_codes = expect['code'] if isinstance(expect['code'], list) else [expect['code']]
        if code not in want_codes:
            failures.append(f'{label}: code {code!r}, expected {expect["code"]!r}')
    failures += [f'{label}: {f}' for f in check_json(document if isinstance(document, (dict, list)) else {}, expect.get('json') or [])]
    if 'text' in expect:
        text_expect = expect['text']
        if isinstance(text_expect, dict):
            failures += [f'{label} text: {f}' for f in check_json({'text': answer.get('text') or ''}, [{'path': 'text', **text_expect}])]
        else:
            failures.append(f'{label}: expect.text must be a matcher mapping')
    if 'operation' in expect:
        if answer.get('operation_error'):
            failures.append(f"{label}: {answer['operation_error']}")
        else:
            op = answer.get('operation') or {}
            failures += [f'{label} Operation: {f}' for f in check_json(op, expect['operation'])]
    if not failures:
        for path, name in (args.get('save') or {}).items():
            if str(path).startswith('operation.'):
                op_doc = answer.get('operation') if isinstance(answer.get('operation'), dict) else {}
                run.names[name] = json_value(op_doc, str(path)[len('operation.'):])
            else:
                run.names[name] = json_value(document if isinstance(document, dict) else {}, path)
    return failures


def record_evidence(run, kind, request, answer):
    # Environment values can appear anywhere in a faulty response. Scrub that value even when
    # a handler echoed it in a message or used a field name the normal redactor doesn't know.
    secret = environment_value(request)
    evidence = json.dumps({'request': redacted(request, secret), 'answer': redacted(answer, secret)}, indent=2)
    run.calls += 1
    run.evidence_text(f'{kind}-{run.calls}.json', evidence)


def environment_value(request):
    body = request.get('body')
    if request.get('method') == 'PUT' and '/environment/' in request.get('path', '') and isinstance(body, dict):
        value = body.get('value')
        if isinstance(value, str):
            return value
    return None


def _op_ids(run):
    try:
        return {str(row.get('id')) for row in run.fleet.operations() if isinstance(row, dict)}
    except fleet_module.FleetError as error:
        raise Infra(f'operation list: {error}') from error


@registry.step(
    'api',
    ('setup', 'act', 'expect'),
    {'method', 'path'},
    {'query', 'body', 'raw_body', 'headers', 'as', 'key', 'expect', 'save', 'follow_path', 'operation_seconds'},
)
def api(run, args):
    """Send one HTTP request to the inner Gateway API (or root path starting with `/`)."""
    method = str(args['method']).upper()
    raw_path = str(args['path'])
    path = raw_path if raw_path.startswith('/') else '/api/v1/' + raw_path
    label = f'api {method} {path}'
    expect = args.get('expect') or {}
    unknown = set(expect) - API_EXPECT
    if unknown:
        raise Infra(f'{label} expect {sorted(unknown)} is unknown')
    if expect.get('request', 'none') != 'none':
        raise Infra(f'{label} expect request must be none')

    headers = {str(k): str(v) for k, v in (args.get('headers') or {}).items()}
    if args.get('key') is not None:
        headers['Idempotency-Key'] = str(args['key'])

    before_ops = _op_ids(run) if 'request' in expect else None
    request = {
        'method': method,
        'path': path,
        'query': args.get('query'),
        'body': args.get('body'),
        'raw_body': args.get('raw_body'),
        'headers': headers,
        'as': args.get('as'),
        'follow': (args.get('follow_path') or 'data.id') if 'operation' in expect else None,
        'seconds': int(args.get('operation_seconds') or API_OPERATION_SECONDS),
    }
    try:
        answer = run.fleet.api(request)
    except fleet_module.FleetError as error:
        raise Infra(str(error)) from error
    record_evidence(run, 'api', request, answer)
    failures = check_reply(run, label, args, answer, answer.get('body'))
    if expect.get('lacks_value'):
        value = environment_value(request)
        if not value:
            raise Infra(f'{label}: lacks_value needs a nonempty environment value')
        if json.dumps(value)[1:-1] in json.dumps(answer):
            failures.append(f'{label}: the reply or Operation exposes the supplied environment value')
    if before_ops is not None:
        new_ops = sorted(_op_ids(run) - before_ops)
        if new_ops:
            failures.append(f'{label}: started Operation(s) {new_ops}, expected no request')
    return redacted(failures, environment_value(request))


@registry.step(
    'mcp',
    ('setup', 'act', 'expect'),
    set(),
    {'method', 'tool', 'arguments', 'params', 'id', 'raw_body', 'as', 'headers', 'is_error', 'rpc_error', 'expect', 'save', 'follow_path'},
)
def mcp(run, args):
    """Send one JSON-RPC request to POST /mcp.

    Supports either:
      - `tool: <name>` (shorthand for `method: tools/call`, `params: {name, arguments}`)
      - `method: <jsonrpc-method>` with optional `params` and `id` (use `id: null` for a notification)
      - `raw_body: <string>` for malformed JSON / parse-error tests.
    """
    expect = args.get('expect') or {}
    unknown = set(expect) - MCP_EXPECT
    if unknown:
        raise Infra(f'mcp expect {sorted(unknown)} is unknown')

    if 'raw_body' in args:
        label = 'mcp raw'
        body = None
        raw_body = str(args['raw_body'])
        is_tool_call = False
    elif 'tool' in args:
        label = f"mcp {args['tool']}"
        body = {
            'jsonrpc': '2.0',
            'id': args.get('id', 1),
            'method': 'tools/call',
            'params': {'name': str(args['tool']), 'arguments': args.get('arguments') or {}},
        }
        raw_body = None
        is_tool_call = True
    elif 'method' in args:
        label = f"mcp {args['method']}"
        body = {'jsonrpc': '2.0', 'method': str(args['method'])}
        if 'id' in args:
            if args['id'] is not None:
                body['id'] = args['id']
        else:
            body['id'] = 1
        if 'params' in args:
            body['params'] = args['params']
        raw_body = None
        is_tool_call = False
    else:
        raise Infra('mcp step requires tool, method, or raw_body')

    before_ops = _op_ids(run) if 'request' in expect else None
    request = {
        'method': 'POST',
        'path': '/mcp',
        'body': body,
        'raw_body': raw_body,
        'headers': args.get('headers') or {},
        'as': args.get('as'),
        'follow': (args.get('follow_path') or ('data.id' if not is_tool_call else 'data.id')) if 'operation' in expect else None,
        'seconds': API_OPERATION_SECONDS,
    }
    try:
        answer = run.fleet.api(request)
    except fleet_module.FleetError as error:
        raise Infra(str(error)) from error
    record_evidence(run, 'mcp', request, answer)

    reply = answer.get('body') if isinstance(answer.get('body'), dict) else {}
    failures = []
    if 'rpc_error' in args:
        want_status = expect.get('status', [200, 400, 404])
        allowed = want_status if isinstance(want_status, list) else [want_status]
        if answer['status'] not in allowed or 'error' not in reply or 'result' in reply:
            failures.append(f"{label}: HTTP {answer['status']} body={redacted(reply)!r}, expected JSON-RPC error with HTTP {want_status}")
        failures += [f'{label}: {f}' for f in check_json(reply.get('error') or {}, args['rpc_error'])]
    elif is_tool_call:
        if 'status' in expect:
            want = expect['status']
            allowed = want if isinstance(want, list) else [want]
            if answer['status'] not in allowed:
                failures.append(f"{label}: HTTP {answer['status']}, expected {want}")
        elif answer['status'] != 200 or 'result' not in reply:
            failures.append(f"{label}: HTTP {answer['status']}, expected JSON-RPC result (got {redacted(reply)!r})")
        if 'is_error' in args:
            got_err = bool((reply.get('result') or {}).get('isError'))
            if got_err != bool(args['is_error']):
                failures.append(f"{label}: isError={got_err!r}, expected {bool(args['is_error'])!r}")
        tool_doc = answer.get('tool') if isinstance(answer.get('tool'), dict) else reply
        tool_args = {**args, 'expect': {k: v for k, v in expect.items() if k != 'status'}}
        failures += check_reply(run, label, tool_args, answer, tool_doc)
    else:
        failures += check_reply(run, label, args, answer, reply)

    if before_ops is not None:
        new_ops = sorted(_op_ids(run) - before_ops)
        if new_ops:
            failures.append(f'{label}: started Operation(s) {new_ops}, expected no request')
    return failures


@registry.step('mcp_list', ('act', 'expect'), set(),
               {'has', 'none', 'min_count', 'schema_valid', 'required_inputs', 'as'}, lock='read')
def mcp_list(run, args):
    """Call `tools/list` on POST /mcp and verify present/absent tool names and schemas."""
    request = {
        'method': 'POST',
        'path': '/mcp',
        'body': {'jsonrpc': '2.0', 'id': 1, 'method': 'tools/list'},
        'as': args.get('as'),
    }
    try:
        answer = run.fleet.api(request)
    except fleet_module.FleetError as error:
        raise Infra(str(error)) from error
    record_evidence(run, 'mcp-list', request, answer)
    reply = answer.get('body') if isinstance(answer.get('body'), dict) else {}
    tools = (reply.get('result') or {}).get('tools') if isinstance(reply.get('result'), dict) else None
    if answer['status'] != 200 or not isinstance(tools, list):
        return [f"mcp tools/list: HTTP {answer['status']}, expected result.tools list (got {redacted(reply)!r})"]
    failures = []
    names = {t.get('name') for t in tools if isinstance(t, dict)}
    for name in args.get('has') or []:
        if name not in names:
            failures.append(f'mcp tools/list: missing expected tool {name!r}')
    for name in args.get('none') or []:
        if name in names:
            failures.append(f'mcp tools/list: forbidden tool {name!r} is listed')
    if 'min_count' in args and len(tools) < int(args['min_count']):
        failures.append(f'mcp tools/list: {len(tools)} tools, expected >= {args["min_count"]}')
    if args.get('schema_valid'):
        for t in tools:
            if not isinstance(t, dict) or not t.get('name') or not isinstance(t.get('inputSchema'), dict):
                failures.append(f'mcp tools/list: invalid tool entry {t!r}')
                break
    schemas = {tool['name']: tool.get('inputSchema') for tool in tools if isinstance(tool, dict) and 'name' in tool}
    for tool, required in (args.get('required_inputs') or {}).items():
        schema = schemas.get(tool)
        properties = schema.get('properties', {}) if isinstance(schema, dict) else {}
        declared = schema.get('required', []) if isinstance(schema, dict) else []
        for field in required:
            if field not in properties or field not in declared:
                failures.append(f'mcp tools/list: {tool!r} schema is missing required input {field!r}')
    return failures


@registry.step('node_enroll', ('setup',), {'nodes'}, {'roles', 'harden_ssh'}, lock='global')
def node_enroll(run, args):
    """Enroll one or more inner guests (`app-dev`, `app-prod`) via POST /api/v1/nodes."""
    roles_map = args.get('roles') or {}
    harden_ssh = bool(args.get('harden_ssh', False))
    for name in args['nodes']:
        roles = roles_map.get(name, []) if isinstance(roles_map, dict) else list(roles_map)
        try:
            run.fleet.enroll_node(name, roles=roles, harden_ssh=harden_ssh)
        except fleet_module.FleetError as error:
            return [f'node_enroll {name}: {error}']
    return []


@registry.step(
    'node_sh',
    ('setup', 'act', 'expect'),
    {'on', 'cmd'},
    {'stdin', 'expect_exit', 'contains', 'lacks', 'save_stdout', 'timeout'},
    names_node=True,
    binds=lambda args: (args['save_stdout'],) if args.get('save_stdout') else (),
)
def node_sh(run, args):
    """Run a shell command inside an inner guest (`gateway`, `app-dev`, `app-prod`)."""
    node = args['on']
    done = run.fleet.sh(node, str(args['cmd']), timeout=int(args.get('timeout', 60)), stdin_text=args.get('stdin'))
    want_exit = int(args.get('expect_exit', 0))
    failures = []
    if done.returncode != want_exit:
        failures.append(f"node_sh {node}: exit {done.returncode}, expected {want_exit} (stderr: {done.stderr.strip()[-240:]})")
    for needle in args.get('contains') or []:
        if str(needle) not in done.stdout:
            failures.append(f'node_sh {node}: stdout missing {needle!r}')
    for needle in args.get('lacks') or []:
        if str(needle) in done.stdout:
            failures.append(f'node_sh {node}: stdout unexpectedly contains {needle!r}')
    if args.get('save_stdout') and not failures:
        run.names[args['save_stdout']] = done.stdout.strip()
    return failures


@registry.step('env_file', ('expect',), {'path'}, {'on', 'container', 'expect'}, lock='read', names_node=True)
def env_file(run, args):
    """Read safe metadata & sorted key names (never values) of an `.env` file on a node or inside an Instance container."""
    node = args.get('on', 'app-dev')
    script = (
        '[ -e "$1" ] || { echo absent; exit 0; }; '
        'stat -c "%U %G %a %F" -- "$1"; '
        'sha256sum -- "$1" | cut -d" " -f1; '
        'sed -n "s/^[[:space:]]*\\(export[[:space:]]\\+\\)\\?\\([A-Za-z_][A-Za-z0-9_]*\\)[[:space:]]*=.*/\\2/p" -- "$1" | sort'
    )
    if args.get('container'):
        cmd = shlex.join(['incus', 'exec', '--project', 'orbit-instances', str(args['container']), '--', 'sh', '-c', script, 'sh', str(args['path'])])
    else:
        cmd = shlex.join(['sh', '-c', script, 'sh', str(args['path'])])
    done = run.fleet.sh(node, cmd)
    lines = done.stdout.splitlines()
    if done.returncode or not lines:
        raise Infra(f'env_file {node}: {done.stderr.strip()[-200:]}')
    if lines[0] == 'absent':
        facts = {'state': 'absent'}
    else:
        owner, group, mode, kind = lines[0].split(' ', 3)
        keys = lines[2:]
        facts = {
            'state': 'present',
            'type': kind,
            'owner': owner,
            'group': group,
            'mode': mode.zfill(4),
            'sha256': lines[1],
            'keys': keys,
            'has': {k: True for k in keys},
        }
    run.calls += 1
    run.evidence_text(f'env-file-{run.calls}.json', json.dumps(facts, indent=2))
    return check_json(facts, args.get('expect') or [])


SQLITE_HELPER = (
    "import json, sqlite3, sys; "
    "con = sqlite3.connect(f'file:{sys.argv[1]}?mode=ro', uri=True, timeout=3.0); "
    "con.row_factory = sqlite3.Row; "
    "print(json.dumps([dict(r) for r in con.execute(sys.argv[2]).fetchall()]))"
)


@registry.step('sqlite_facts', ('expect',), {'query'}, {'expect', 'lacks_substring', 'db'}, lock='read')
def sqlite_facts(run, args):
    """Run a read-only SQLite query against gateway:/var/lib/orbit/gateway.db and check safe facts."""
    db_path = str(args.get('db', '/var/lib/orbit/gateway.db'))
    cmd = shlex.join(['python3', '-c', SQLITE_HELPER, db_path, str(args['query'])])
    done = run.fleet.sh('gateway', cmd, timeout=30)
    if done.returncode != 0:
        raise Infra(f'sqlite_facts: {done.stderr.strip()[-240:]}')
    raw = done.stdout.strip()
    failures = []
    for forbidden in args.get('lacks_substring') or []:
        if str(forbidden) in raw:
            failures.append(f'sqlite_facts: database output unexpectedly exposes forbidden value')
    rows = json.loads(raw) if raw else []
    facts = {'count': len(rows), 'rows': rows}
    if 'lacks_substring' not in args:
        run.calls += 1
        run.evidence_text(f'sqlite-facts-{run.calls}.json', json.dumps(redacted(facts), indent=2))
    failures += check_json(facts, args.get('expect') or [])
    return failures


@registry.step(
    'project_fixture',
    ('setup',),
    {'as'},
    {'slug', 'type', 'repository_url', 'default_branch', 'root', 'node', 'setup_steps'},
    lock='global',
    binds=lambda args: (f"{args['as']}.slug", f"{args['as']}.id"),
)
def project_fixture(run, args):
    """Create a disposable Project via POST /api/v1/projects and optional setup steps."""
    slug = str(args.get('slug') or f"proof-{args['as']}-{os.urandom(3).hex()}")
    ptype = args.get('type', 'laravel-package')
    body = {'slug': slug, 'type': ptype}
    if ptype != 'generic':
        body['repository_url'] = args.get('repository_url', 'https://github.com/laravel/prompts.git')
        body['default_branch'] = args.get('default_branch', 'main')
        body['root'] = args.get('root', '.')
    if args.get('node'):
        body['node'] = args['node']
    request = {'method': 'POST', 'path': '/api/v1/projects', 'body': body}
    reply = run.fleet.api(request)
    record_evidence(run, 'project-fixture', request, reply)
    if reply['status'] not in (200, 201):
        return [f"project_fixture {slug}: HTTP {reply['status']} {redacted(reply.get('body'))}"]
    data = (reply.get('body') or {}).get('data') or {}
    if reply['status'] == 201:
        run.background.append(ProjectCleanup(run, slug))
    run.names[f"{args['as']}.slug"] = data.get('slug', slug)
    run.names[f"{args['as']}.id"] = data.get('id', slug)
    for step in args.get('setup_steps') or []:
        sr = run.fleet.api({'method': 'POST', 'path': f"/api/v1/projects/{slug}/setup-steps", 'body': step})
        if sr['status'] not in (200, 201):
            return [f"project_fixture setup-step {step.get('name')}: HTTP {sr['status']} {sr.get('body')}"]
    return []


@registry.step(
    'git_repo_fixture',
    ('setup',),
    {'as', 'files'},
    {'on', 'branch', 'serve'},
    lock='global',
    names_node=True,
    binds=lambda args: (f"{args['as']}.path", f"{args['as']}.url", f"{args['as']}.commit"),
)
def git_repo_fixture(run, args):
    """Create a local git repo on an inner guest with the given files and initial commit."""
    node = args.get('on', 'gateway')
    branch = str(args.get('branch', 'main'))
    tag = f"proof-repo-{args['as']}-{os.urandom(3).hex()}"
    repo_dir = f'/tmp/{tag}'
    script = r"""
import json, os, subprocess, sys
cfg = json.load(sys.stdin)
root = cfg['root']
os.makedirs(root, exist_ok=True)
for rel, content in cfg['files'].items():
    full = os.path.join(root, rel)
    os.makedirs(os.path.dirname(full), exist_ok=True)
    with open(full, 'w', encoding='utf-8') as f:
        f.write(content)
env = {**os.environ, 'GIT_AUTHOR_NAME': 'Orbit Proof', 'GIT_AUTHOR_EMAIL': 'proof@orbit.test',
       'GIT_COMMITTER_NAME': 'Orbit Proof', 'GIT_COMMITTER_EMAIL': 'proof@orbit.test'}
subprocess.run(['git', 'init', '-b', cfg['branch'], root], check=True, env=env, stdout=subprocess.DEVNULL)
subprocess.run(['git', '-C', root, 'add', '.'], check=True, env=env, stdout=subprocess.DEVNULL)
subprocess.run(['git', '-C', root, 'commit', '-m', 'initial proof fixture'], check=True, env=env, stdout=subprocess.DEVNULL)
commit = subprocess.check_output(['git', '-C', root, 'rev-parse', 'HEAD'], text=True).strip()
print(commit)
""".strip()
    done = run.fleet.sh(
        node,
        shlex.join(['python3', '-c', script]),
        stdin_text=json.dumps({'root': repo_dir, 'branch': branch, 'files': args['files']}),
    )
    if done.returncode != 0:
        return [f'git_repo_fixture {node}: {done.stderr.strip()[-240:]}']
    commit = done.stdout.strip()
    run.background.append(fleet_module.Background(run.fleet, node, f'rm -rf {shlex.quote(repo_dir)}'))
    run.names[f"{args['as']}.path"] = repo_dir
    run.names[f"{args['as']}.url"] = f'file://{repo_dir}'
    run.names[f"{args['as']}.commit"] = commit
    return []


STUB_SERVER_CODE = r"""
import http.server, json, os, socketserver, sys

port = int(sys.argv[1])
routes = json.loads(sys.argv[2])
state_file = sys.argv[3]
recorded = []

class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        pass

    def _handle(self):
        length = int(self.headers.get('Content-Length') or 0)
        raw = self.rfile.read(length).decode('utf-8', errors='replace') if length else ''
        if self.path == '/__stub/health':
            self._send(200, {'ok': True})
            return
        if self.path == '/__stub/requests':
            self._send(200, {'requests': recorded})
            return
        recorded.append({'method': self.command, 'path': self.path, 'body_len': len(raw)})
        try:
            with open(state_file, 'w', encoding='utf-8') as f:
                json.dump({'requests': recorded}, f)
        except OSError:
            pass
        key = f'{self.command} {self.path}'
        spec = routes.get(key) or routes.get(self.path) or routes.get('*')
        if spec is None:
            self._send(404, {'error': 'stub route not matched', 'key': key})
            return
        self._send(int(spec.get('status', 200)), spec.get('body', {}), spec.get('headers') or {})

    def _send(self, status, body, headers=None):
        data = json.dumps(body).encode('utf-8') if not isinstance(body, str) else body.encode('utf-8')
        self.send_response(status)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(data)))
        for k, v in (headers or {}).items():
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(data)

    do_GET = _handle
    do_POST = _handle
    do_PUT = _handle
    do_PATCH = _handle
    do_DELETE = _handle

socketserver.TCPServer.allow_reuse_address = True
with socketserver.TCPServer(('0.0.0.0', port), Handler) as httpd:
    httpd.serve_forever()
""".strip()


@registry.step(
    'http_stub',
    ('setup',),
    {'as', 'routes'},
    {'on', 'port'},
    lock='global',
    names_node=True,
    binds=lambda args: (f"{args['as']}.url", f"{args['as']}.port"),
)
def http_stub(run, args):
    """Start a temporary programmable HTTP stub server on an inner guest (default `gateway`)."""
    node = args.get('on', 'gateway')
    port = int(args.get('port') or random.randint(25400, 25899))
    tag = f"proof-stub-{args['as']}-{port}"
    script_path = f'/tmp/{tag}.py'
    state_path = f'/tmp/{tag}.state.json'
    pid_path = f'/tmp/{tag}.pid'
    run.fleet.sh(node, f'cat > {shlex.quote(script_path)}', stdin_text=STUB_SERVER_CODE)
    start_cmd = (
        f'nohup python3 {shlex.quote(script_path)} {port} {shlex.quote(json.dumps(args["routes"]))} '
        f'{shlex.quote(state_path)} >/tmp/{tag}.log 2>&1 </dev/null & echo $! > {shlex.quote(pid_path)}'
    )
    started = run.fleet.sh(node, start_cmd)
    if started.returncode != 0:
        return [f'http_stub {node}: failed to start ({started.stderr.strip()})']
    stop_cmd = f'[ -f {shlex.quote(pid_path)} ] && kill $(cat {shlex.quote(pid_path)}) 2>/dev/null || true; rm -f {shlex.quote(script_path)} {shlex.quote(state_path)} {shlex.quote(pid_path)} /tmp/{tag}.log'
    run.background.append(fleet_module.Background(run.fleet, node, stop_cmd))

    ip = run.fleet.nodes[node]['ip']
    url = f'http://{ip}:{port}'
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        check = run.fleet.sh(node, f'curl -sf --noproxy "*" http://127.0.0.1:{port}/__stub/health', timeout=5)
        if check.returncode == 0:
            run.names[f"{args['as']}.url"] = url
            run.names[f"{args['as']}.port"] = str(port)
            return []
        time.sleep(0.2)
    return [f'http_stub {node}:{port} did not become ready']



@registry.step(
    'instance_fixture',
    ('setup',),
    {'as', 'project'},
    {'node', 'name', 'timeout', 'branch', 'seed_archive'},
    lock='global',
    binds=lambda args: (f"{args['as']}.id", f"{args['as']}.container", f"{args['as']}.address", f"{args['as']}.name"),
)
def instance_fixture(run, args):
    """Create a disposable dev Instance through POST /api/v1/instances and follow instance.create."""
    node = str(args.get('node', 'app-dev'))
    name = str(args.get('name', 'default'))
    project = str(args['project'])
    timeout = int(args.get('timeout', 600))
    body = {'project': project, 'node': node, 'name': name}
    body.update({key: args[key] for key in ('branch', 'seed_archive') if key in args})
    request = {'method': 'POST', 'path': '/api/v1/instances', 'body': body,
               'follow': 'data.id', 'seconds': timeout}
    reply = run.fleet.api(request, timeout=30)
    record_evidence(run, 'instance-fixture', request, reply)
    if reply['status'] != 202:
        return [f"instance_fixture {project}/{name}: HTTP {reply['status']} {redacted(reply.get('body'))}"]
    op = reply.get('operation') or {}
    if op.get('status') != 'succeeded':
        return [f"instance_fixture {project}/{name}: instance.create {op.get('status')} ({op.get('error') or reply.get('operation_error')})"]
    listed = run.fleet.api({'method': 'GET', 'path': '/api/v1/instances', 'query': {'project': project}})
    rows = (listed.get('body') or {}).get('data') or []
    inst = next((r for r in rows if r.get('name') == name and r.get('node') == node), None)
    if not inst:
        return [f'instance_fixture {project}/{name}: created Instance not found in GET /api/v1/instances']
    prefix = args['as']
    run.names[f'{prefix}.id'] = inst['id']
    run.names[f'{prefix}.container'] = inst.get('container') or ''
    run.names[f'{prefix}.address'] = inst.get('address') or ''
    run.names[f'{prefix}.name'] = inst['name']
    return []


@registry.step('unchanged', ('expect',), {'since'}, {'what'}, lock='read')
def unchanged(run, args):
    """Assert that recorded baselines (`operations`) did not change."""
    what = args.get('what') or run.spec.baseline or ['operations']
    failures = []
    if 'operations' in what and 'operations' in run.baseline:
        after = _op_ids(run)
        extra = sorted(after - run.baseline['operations'])
        if extra:
            failures.append(f'unchanged operations: new Operation(s) {extra}')
    return failures


def cleanup(run):
    errors = []
    for proc in reversed(run.background):
        try:
            proc.finish(CLEANUP_SECONDS)
        except Exception as error:
            errors.append(str(error))
    run.background.clear()
    if errors:
        raise Infra('; '.join(errors))


class ProjectCleanup:
    """Remove a case's Project after its Instances and other fixtures have been cleaned up."""

    def __init__(self, run, project):
        self.run = run
        self.project = project

    def request(self, method, path, **options):
        call = {'method': method, 'path': '/api/v1/' + path, **options}
        reply = self.run.fleet.api(call)
        record_evidence(self.run, 'fixture-cleanup', call, reply)
        return reply

    def finish(self, _timeout):
        project_path = f'projects/{self.project}'
        current = self.request('GET', project_path)
        if current['status'] == 404:
            return
        if current['status'] != 200:
            raise Infra(f'{project_path}: HTTP {current["status"]}')
        found = self.request('GET', 'instances', query={'project': self.project})
        if found['status'] != 200:
            raise Infra(f'list Instances of {self.project}: HTTP {found["status"]}')
        instances = found['body']['data']
        # Production releases and branch copies go before the default they came from.
        for instance in sorted(instances, key=lambda row: (row['kind'] != 'production', row['default'])):
            if instance['project'] != self.project:
                raise Infra(f'Instance list contains a different Project: {instance["project"]}')
            deleted = self.request('DELETE', f'instances/{instance["id"]}', follow='data.id', seconds=180)
            if deleted['status'] != 404 and (deleted.get('operation') or {}).get('status') != 'succeeded':
                raise Infra(f'destroy fixture Instance {instance["id"]}: HTTP {deleted["status"]}, see receipt')
        deleted = self.request('DELETE', project_path)
        if deleted['status'] not in (200, 404):
            raise Infra(f'destroy {project_path}: HTTP {deleted["status"]}, see receipt')


# Register family-specific step modules (following Orbit's swamp/proof/runner/step_ops/).
import step_ops.production  # noqa: E402, F401
import step_ops.slice4  # noqa: E402, F401

import step_ops.slice5  # noqa: E402, F401
