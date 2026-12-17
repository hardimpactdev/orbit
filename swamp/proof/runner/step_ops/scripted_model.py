"""`model_stub`: run the scripted Anthropic Messages provider (`swamp/proof/task/scripted_model.py`) on an inner guest.

The AI Router takes its URL as `cliproxy_url`, so a task copy's agent edits through scripted shell calls instead of a
real model. The rules are proof data, never secrets; the step keeps no prompt text.
"""
from pathlib import Path
import json
import random
import re
import shlex
import time

import fleet
import registry
import steps

SERVER = Path(__file__).resolve().parents[2] / 'task' / 'scripted_model.py'


TOOL_NAME = re.compile(r'[A-Za-z][A-Za-z0-9_]{0,63}')
MAX_TOOLS = 4


def tools_problems(name, tools):
    """Problems of a rule's `tools`: one assistant message answers with one tool_use block per entry."""
    if not isinstance(tools, list) or not 1 <= len(tools) <= MAX_TOOLS:
        return [f'rule {name}: tools must be a list of 1 to {MAX_TOOLS} entries']
    problems = []
    for position, entry in enumerate(tools):
        if not isinstance(entry, dict) or set(entry) != {'name', 'input'}:
            problems.append(f'rule {name}: tool {position} must have exactly name and input')
            continue
        if not isinstance(entry['name'], str) or not TOOL_NAME.fullmatch(entry['name']):
            problems.append(f'rule {name}: tool {position} name must match [A-Za-z][A-Za-z0-9_]{{0,63}}')
        if not isinstance(entry['input'], dict):
            problems.append(f'rule {name}: tool {position} input must be a JSON object')
    return problems


def rule_problems(rules):
    if not isinstance(rules, list) or not rules:
        return ['rules must be a nonempty list']
    problems = []
    seen = set()
    for index, rule in enumerate(rules):
        if (not isinstance(rule, dict) or not {'id', 'when'} <= set(rule)
                or set(rule) - {'id', 'when'} not in ({'run'}, {'tools'})):
            problems.append(f'rule {index} must have id, when and exactly one of run or tools')
            continue
        if not isinstance(rule['id'], str) or not rule['id'] or rule['id'] in seen:
            problems.append(f'rule {index}: id must be a unique nonempty string')
        seen.add(rule['id'])
        try:
            re.compile(str(rule['when']))
        except re.error as error:
            problems.append(f"rule {rule['id']}: when is not a regular expression ({error})")
        if 'tools' in rule:
            problems.extend(tools_problems(rule['id'], rule['tools']))
        elif not isinstance(rule['run'], str) or not rule['run'].strip():
            problems.append(f"rule {rule['id']}: run must be a nonblank shell script")
    return problems


@registry.step(
    'model_stub',
    ('setup',),
    {'as', 'rules'},
    {'on', 'port'},
    lock='global',
    names_node=True,
    binds=lambda args: (f"{args['as']}.url", f"{args['as']}.port"),
)
def model_stub(run, args):
    """Start the scripted provider; `${as}.url` is its base URL and `/__stub/requests` its rule hits."""
    problems = rule_problems(args['rules'])
    if problems:
        raise steps.Infra('model_stub: ' + '; '.join(problems))
    node = args.get('on', 'gateway')
    port = int(args.get('port') or random.randint(25900, 26399))
    folder = f"/run/orbit-proof-model-{args['as']}-{port}"
    stop = f'systemctl stop {shlex.quote(f"orbit-proof-model-{port}")} 2>/dev/null; rm -rf {shlex.quote(folder)}'
    run.background.append(fleet.Background(run.fleet, node, stop))
    for name, text in (('server.py', SERVER.read_text()), ('rules.json', json.dumps(args['rules']))):
        done = run.fleet.sh(node, f'mkdir -p -m 700 {shlex.quote(folder)} && cat > {shlex.quote(folder + "/" + name)}',
                            stdin_text=text)
        if done.returncode:
            raise steps.Infra(f'model_stub {node}: write {name}: {done.stderr.strip()[-200:]}')
    start = shlex.join(['systemd-run', '--quiet', f'--unit=orbit-proof-model-{port}', 'python3', '-I',
                        f'{folder}/server.py', str(port), f'{folder}/rules.json'])
    done = run.fleet.sh(node, start)
    if done.returncode:
        raise steps.Infra(f'model_stub {node}: start: {done.stderr.strip()[-200:]}')
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        if run.fleet.sh(node, f"curl -sf --noproxy '*' http://127.0.0.1:{port}/__stub/health", timeout=5).returncode == 0:
            run.names[f"{args['as']}.url"] = f"http://{run.fleet.nodes[node]['ip']}:{port}"
            run.names[f"{args['as']}.port"] = str(port)
            return []
        time.sleep(0.2)
    return [f'model_stub {node}:{port} did not become ready']
