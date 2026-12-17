"""A synthetic GitHub App on the disposable clone, and signed webhook deliveries to its Gateway.

`github_app_fixture` serves the recorded GitHub answers of swamp/proof/github/app_fixture_proof.py on 127.0.0.1:18787 in
the `gateway` guest, points the clone Gateway at them with ORBIT_GITHUB_API_URL, restarts it and adopts the synthetic App
with the throwaway test key and a fixture webhook secret. At cleanup it removes the App, the server and the setting and
restarts the Gateway again. No request reaches github.com.

`github_signed_delivery` posts one GitHub event to POST /api/v1/github/webhook, signed with that fixture secret, unsigned,
or signed over another body, and checks the answer like an `api` step.
"""

import hashlib
import hmac
import json
import os
import shlex

import registry
import steps

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, '..', '..', '..', '..'))
FIXTURE_SCRIPT = os.path.join(REPO, 'swamp', 'proof', 'github', 'app_fixture_proof.py')
FIXTURE_KEY = os.path.join(REPO, 'crates', 'gateway-test-support', 'fixtures', 'test_app_key.pem')
# The fixture's own App and secret (app_fixture_proof.py), never a real App's.
APP_ID = 77
WEBHOOK_SECRET = 'whsec-fixture-0123456789abcdef'
FIXTURE_URL = 'http://127.0.0.1:18787'
GUEST_DIR = '/run/orbit-proof-github'
UNIT = 'orbit-proof-github'
GATEWAY_ENV = '/etc/orbit/gateway.env'
SIGNATURES = ('valid', 'none', 'other_body')


def signature(raw):
    return 'sha256=' + hmac.new(WEBHOOK_SECRET.encode(), raw, hashlib.sha256).hexdigest()


def restart_gateway(run):
    done = run.fleet.sh('gateway', 'systemctl restart orbit-gateway.service', timeout=60)
    if done.returncode:
        return f'gateway restart failed: {done.stderr.strip()[-240:]}'
    run.fleet.wait_gateway_ready()
    return None


def unset_command():
    return (f'systemctl stop {UNIT}.service 2>/dev/null; systemctl reset-failed {UNIT}.service 2>/dev/null; '
            f"sed -i '/^ORBIT_GITHUB_API_URL=/d' {GATEWAY_ENV}; rm -rf {GUEST_DIR}; true")


class GitHubAppCleanup:
    """Remove the synthetic App, its answers and the Gateway setting, whatever state the case left."""

    def __init__(self, run):
        self.run = run

    def finish(self, _timeout):
        reply = self.run.fleet.api({'method': 'DELETE', 'path': '/api/v1/github/app'})
        steps.record_evidence(self.run, 'github-app-fixture-cleanup', {'method': 'DELETE', 'path': '/api/v1/github/app'}, reply)
        self.run.fleet.sh('gateway', unset_command(), timeout=60)
        problem = restart_gateway(self.run)
        if problem:
            raise steps.Infra(f'github_app_fixture cleanup: {problem}')


@registry.step('github_app_fixture', ('setup',), set(), set(), lock='global')
def github_app_fixture(run, args):
    """Adopt the synthetic GitHub App on the clone Gateway, served from recorded answers."""
    with open(FIXTURE_SCRIPT) as script, open(FIXTURE_KEY) as key:
        files = {'app_fixture_proof.py': script.read(), 'test_app_key.pem': key.read()}
    for name, text in files.items():
        target = f'{GUEST_DIR}/{name}'
        done = run.fleet.sh('gateway', f'install -d -m 700 {GUEST_DIR} && cat > {shlex.quote(target)}', stdin_text=text)
        if done.returncode:
            return [f'github_app_fixture: copy {name}: {done.stderr.strip()[-240:]}']
    run.background.append(GitHubAppCleanup(run))
    serve = shlex.join(['systemd-run', f'--unit={UNIT}', '--collect', 'python3', '-I', f'{GUEST_DIR}/app_fixture_proof.py',
                        '--serve', '--key', f'{GUEST_DIR}/test_app_key.pem'])
    command = (f"{serve} && sed -i '/^ORBIT_GITHUB_API_URL=/d' {GATEWAY_ENV} && "
               f'echo ORBIT_GITHUB_API_URL={FIXTURE_URL} >> {GATEWAY_ENV} && '
               f'for i in $(seq 50); do python3 -c "import socket; socket.create_connection((\'127.0.0.1\', 18787), 1)" '
               f'2>/dev/null && exit 0; sleep 0.2; done; exit 1')
    done = run.fleet.sh('gateway', command, timeout=60)
    if done.returncode:
        return [f'github_app_fixture: serve the recorded answers: {done.stderr.strip()[-240:]}']
    problem = restart_gateway(run)
    if problem:
        return [f'github_app_fixture: {problem}']
    request = {'method': 'POST', 'path': '/api/v1/github/app/adopt',
               'body': {'app_id': APP_ID, 'private_key': files['test_app_key.pem'], 'webhook_secret': WEBHOOK_SECRET}}
    reply = run.fleet.api(request)
    steps.record_evidence(run, 'github-app-fixture', request, reply)
    if reply['status'] != 200:
        return [f"github_app_fixture: adopt: HTTP {reply['status']} {steps.redacted(reply.get('body'))}"]
    return []


@registry.step(
    'github_signed_delivery',
    ('act', 'expect'),
    {'event', 'body'},
    {'delivery', 'signature', 'as', 'expect', 'save'},
)
def github_signed_delivery(run, args):
    """Post one GitHub event to the webhook receiver, signed with the fixture secret unless `signature` says otherwise."""
    kind = args.get('signature', 'valid')
    if kind not in SIGNATURES:
        raise steps.Infra(f'github_signed_delivery: signature must be one of {SIGNATURES}')
    raw = json.dumps(args['body'], separators=(',', ':'), sort_keys=True)
    headers = {'X-GitHub-Event': str(args['event']), 'Content-Type': 'application/json'}
    if args.get('delivery') is not None:
        headers['X-GitHub-Delivery'] = str(args['delivery'])
    if kind == 'valid':
        headers['X-Hub-Signature-256'] = signature(raw.encode())
    elif kind == 'other_body':
        headers['X-Hub-Signature-256'] = signature(b'{}')
    call = {'method': 'POST', 'path': 'github/webhook', 'raw_body': raw, 'headers': headers,
            'expect': args.get('expect') or {}}
    for key in ('as', 'save'):
        if args.get(key) is not None:
            call[key] = args[key]
    return steps.api(run, call)


# Fixtures the 3-guest fan-out clone cannot provide yet. Each is declared so its cases validate, and `validate` refuses
# any case that uses one unless the case is `pending` and names it.
registry.register(
    # Drives a top-level automated task to waiting_for_review with its approved commit published on an open, ready pull
    # request of a synthetic GitHub repository, on its own task Instance, with auto_merge off. Needs an isolated
    # implementer and reviewer provider. Binds `${as}.id` and `${as}.instance_id`.
    'published_task_fixture', None, ('setup',), {'as', 'project_id'}, lock='global',
    binds=lambda args: (f"{args['as']}.id", f"{args['as']}.instance_id"))
registry.register(
    # Makes the synthetic GitHub API answer `mergeable` (false, null or true) for the task's pull request at a pinned
    # head and base. Binds `${as}.repository`, `${as}.number`, `${as}.head`, `${as}.base` and `${as}.base_branch`.
    'github_conflict_fixture', None, ('setup', 'act'), {'as', 'task', 'mergeable'}, lock='global',
    binds=lambda args: tuple(f"{args['as']}.{name}" for name in ('repository', 'number', 'head', 'base', 'base_branch')))
