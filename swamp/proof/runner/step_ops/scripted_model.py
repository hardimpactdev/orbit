"""`model_stub`: run the scripted Anthropic Messages provider (`swamp/proof/task/scripted_model.py`) on an inner guest.

The AI Router takes its URL as `cliproxy_url`, so a task copy's agent edits through scripted shell calls instead of a
real model. An `ask` rule makes the agent ask a question and request an approval in one reply instead. The rules are proof data, never secrets; the step keeps no prompt text.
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


def rule_problems(rules):
    if not isinstance(rules, list) or not rules:
        return ['rules must be a nonempty list']
    problems = []
    seen = set()
    for index, rule in enumerate(rules):
        if not isinstance(rule, dict) or set(rule) not in ({'id', 'when', 'run'}, {'id', 'when', 'ask'}, {'id', 'when', 'review'}):
            problems.append(f'rule {index} must have id, when and exactly one of run, ask or review')
            continue
        if not isinstance(rule['id'], str) or not rule['id'] or rule['id'] in seen:
            problems.append(f'rule {index}: id must be a unique nonempty string')
        seen.add(rule['id'])
        try:
            re.compile(str(rule['when']))
        except re.error as error:
            problems.append(f"rule {rule['id']}: when is not a regular expression ({error})")
        if 'ask' in rule:
            problems.extend(f"rule {rule['id']}: {problem}" for problem in ask_problems(rule['ask']))
        elif 'review' in rule:
            markers = rule['review']
            if not isinstance(markers, list) or not markers or not all(isinstance(m, str) and m.strip() for m in markers):
                problems.append(f"rule {rule['id']}: review must list nonblank markers")
        elif not isinstance(rule['run'], str) or not rule['run'].strip():
            problems.append(f"rule {rule['id']}: run must be a nonblank shell script")
    return problems


def ask_problems(ask):
    """What is wrong with an `ask` rule's body: a question with two to four option labels and the command to approve."""
    if not isinstance(ask, dict) or set(ask) != {'question', 'options', 'approve'}:
        return ['ask must have exactly question, options and approve']
    problems = []
    if not isinstance(ask['question'], str) or not ask['question'].strip():
        problems.append('ask.question must be a nonblank string')
    options = ask['options']
    if (not isinstance(options, list) or not 2 <= len(options) <= 4
            or not all(isinstance(label, str) and label.strip() for label in options)
            or len(set(options)) != len(options)):
        problems.append('ask.options must be two to four distinct nonblank labels')
    if not isinstance(ask['approve'], str) or not ask['approve'].strip() or '\n' in ask['approve']:
        problems.append('ask.approve must be one nonblank command line')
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
