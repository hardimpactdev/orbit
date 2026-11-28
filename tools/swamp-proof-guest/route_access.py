"""route.create of a Route with Caddy access rows: a retained host (non-container) Laravel checkout on app-dev, created once on Swamp
and once on the signed executor on byte-identical trees, whose `getfacl -R` must match.

Only a host checkout gets access rows, and Orbit makes no new one, so each checkout's Instance row is a fixture (see the guest
helper), not marked Laravel: a Laravel Instance's own Route also rewrites its whole .env, which keeps it on Swamp. Its tree is one
real Laravel skeleton with `composer install` and `npm install` run, so `vendor/` and `node_modules/` hold
the paths a tree order keeps open."""
import difflib
import hashlib
import json
import subprocess
import tempfile
import time
from pathlib import Path

from clone_lifecycle import STAGED, ProofFailure, require, wait_for
from route_lifecycle import RouteLane, traced

TREE = STAGED.parent / 'proof-access'
LARAVEL = 'https://github.com/laravel/laravel.git'
ACL_OUTPUT = {'changes', 'skipped_mounts', 'skipped_hard_links'}


class AccessLane(RouteLane):
    KINDS = ('instance.create', 'instance.destroy', 'route.create')

    def __init__(self, run, fleet_contract):
        super().__init__(run, fleet_contract)
        self.hosts = {}
        self.host_project = None

    def setup(self, repository, branch, laravel_branch):
        """The clone fixture for the sibling, then the Laravel tree, built once on the outer host from `laravel_branch`."""
        super().setup(repository, branch)
        self.set_dns(True)
        archive = self.tree(laravel_branch)
        # The fleet's own laravel-app Project (`webtest`) owns the repository, and a second Project of it is refused: the host rows
        # are the lane's own under it, and the Project stays.
        found = self.db(f"SELECT id FROM projects WHERE repository_url='{LARAVEL}' AND type='laravel-app' AND root='public'")
        require(len(found) == 1, f'the fleet has no single laravel-app Project of {LARAVEL}')
        self.host_project = int(found[0]['id'])
        self.push(self.node, archive, '/run/orbit-proof-access.tgz')

    def tree(self, branch):
        archive = TREE / f'laravel-{branch}.tgz'
        if not archive.is_file():
            TREE.mkdir(parents=True, exist_ok=True)
            with tempfile.TemporaryDirectory(prefix='orbit-proof-access-', dir=TREE) as build:
                checkout = Path(build) / 'tree'
                for argv in (['git', 'clone', '-q', '--depth', '1', '-b', branch, LARAVEL, str(checkout)],
                             ['composer', 'install', '-q', '--no-interaction', '--no-scripts', '--no-progress', '--ignore-platform-reqs'],
                             ['npm', 'install', '--ignore-scripts', '--no-audit', '--no-fund', '--loglevel=error']):
                    done = subprocess.run(argv, cwd=checkout if argv[0] != 'git' else build, capture_output=True, timeout=300)
                    require(done.returncode == 0, f'the Laravel tree: {argv[0]} failed ({done.returncode})')
                (checkout / '.env').write_bytes((checkout / '.env.example').read_bytes())
                subprocess.run(['tar', 'czf', str(archive), '-C', str(checkout), '.'], check=True, timeout=120)
        return archive

    def route_create(self, name, clone, web_root=None):
        """The sibling's Route runs on Swamp: the VPN Node without the host family keeps it there, so the sibling stands apart
        from the engine's DNS step (ORB-6408)."""
        self.set_dns(True, host=False)
        try:
            super().route_create(name, clone, web_root)
        finally:
            self.set_dns(True)

    @traced
    def host_route(self, name, via, sibling):
        """One host checkout, its Instance row, and its Route through `via`. The VPN Node without the host family keeps the whole
        Operation on Swamp, main's path; with it, admission runs it on the engine, Caddy access as posix.acl.ensure tree orders."""
        require(name not in self.hosts and via in ('engine', 'swamp'), 'one host Route per name')
        label = f'{self.prefix}-{name}'
        path = '/home/orbit/' + label
        self.guest(self.node, 'sh', '-c', 'test ! -e "$1"', 'sh', path)
        self.guest(self.node, 'runuser', '-u', 'orbit', '--', 'sh', '-eu', '-c', 'mkdir "$1"; tar xzf /run/orbit-proof-access.tgz -C "$1"', 'sh', path, timeout=120)
        branch, commit = (self.guest(self.node, 'runuser', '-u', 'orbit', '--', 'git', '-C', path, 'rev-parse', *flag, 'HEAD') for flag in (['--abbrev-ref'], []))
        instance = int(self.helper('host-route-instance', self.host_project, self.node_id, label, path, branch, commit)['instance'])
        self.hosts[name] = {'instance': instance, 'label': label, 'path': path}
        paths = int(self.guest(self.node, 'sh', '-c', 'find "$1" | wc -l', 'sh', path))
        before_acl = self.acl(path)
        before = {'sibling': self.healthy(sibling), 'names': self.served_names(self.domain(name))}
        self.set_dns(True, host=via == 'engine')
        domain = self.domain(name)
        started = time.monotonic()
        row = self.admitted('POST', 'routes', {'instance_id': instance, 'domain': domain}, name + '-route-create')
        operation = int(row['id'])
        try:
            self.terminal(operation, seconds=420)
        except ProofFailure:
            self.run.evidence_text(name + '-route-create-failure.json', json.dumps(self.db(
                f'SELECT status,error_code,failed_step,result FROM operations WHERE id={operation}') + self.steps(operation), indent=2) + '\n')
            raise
        elapsed = round((time.monotonic() - started) * 1000)
        summary = self.operation(operation, via)
        route = self.db(f"SELECT id FROM routes WHERE domain='{domain}'")
        attempts = self.db(f"SELECT count(*) AS n FROM operations WHERE kind='route.create' AND target_id={int(route[0]['id']) if route else 0}")[0]['n']
        require(len(route) == 1 and attempts == 1, f'Route {domain}: {len(route)} records, {attempts} create Operations (first try expected)')
        scope = f'app-instance-{instance}'
        state = wait_for(lambda: self.present(found := self.state(domain, scope)) and found, f'Route {domain} does not answer', 40, interval=1)
        self.set_dns(True)
        after = {'sibling': self.healthy(sibling), 'names': self.served_names(domain)}
        require(after['names'] == before['names'], f'a name the VPN Node served changed its answer: {before["names"]} {after["names"]}')
        result = {'instance': instance, 'checkout': path, 'paths': paths, 'domain': domain, 'operation': operation, 'route': int(route[0]['id']),
                  'request_through_terminal_ms': elapsed, 'state': state, 'before': before, 'after': after, 'acl_before_sha256': before_acl['sha256']}
        if via == 'engine':
            result['access'] = self.access_receipts(summary, operation)
        self.hosts[name].update(result | {'acl': self.acl(path)})
        self.record(name + '-host-route', result | {'operation_summary': summary})

    def access_receipts(self, summary, operation):
        """Each `posix.acl.ensure` step is a Gateway-signed order whose receipt settles only on `output`: the step's recorded output
        is the executor's `{changes, skipped_mounts, skipped_hard_links}`, and the Node journal holds its one signed result."""
        acl = [step for step in summary['steps'] if step['action'] == 'posix.acl.ensure']
        require(acl, f'route.create {operation} sent no posix.acl.ensure order')
        journal = {entry['operation']: entry for entry in summary['journal'] if entry['record'] == 'done'}
        receipts = []
        for step in acl:
            output = json.loads(step['output'] or 'null')
            entry = journal.get(f'{operation}:{step["name"]}')
            require(step['status'] == 'done' and step['error_code'] is None and step['sends'] == 1 and isinstance(output, dict)
                    and set(output) == ACL_OUTPUT and entry and entry['outcome']['status'] == 'output',
                    f'step {step["name"]} of {operation} has no signed output receipt: {step} {entry}')
            receipts.append({'step': step['name'], 'output': output, 'journal': entry['outcome']})
        require(max(receipt['output']['changes'] for receipt in receipts) > 1024,
                'no tree order changed more paths than the default soft open-file limit')
        return receipts

    def acl(self, path):
        """`getfacl -R` of the checkout, paths relative to it, so two checkouts compare. -P: links are listed, never followed."""
        text = self.guest(self.node, 'sh', '-c', 'cd "$1" && getfacl -R -P -n . 2>/dev/null', 'sh', path, timeout=120)
        return {'text': text, 'sha256': hashlib.sha256(text.encode()).hexdigest(), 'entries': text.count('# file:')}

    def access_compare(self, engine, swamp):
        mine, main = self.hosts[engine]['acl'], self.hosts[swamp]['acl']
        self.run.evidence_text('getfacl-engine.txt', mine['text'] + '\n')
        self.run.evidence_text('getfacl-swamp.txt', main['text'] + '\n')
        differ = [line for line in difflib.unified_diff(main['text'].splitlines(), mine['text'].splitlines(), 'swamp', 'engine', lineterm='')][:80]
        self.record('access-comparison', {'engine_operation': self.hosts[engine]['operation'], 'swamp_operation': self.hosts[swamp]['operation'],
                                          'entries': {'engine': mine['entries'], 'swamp': main['entries']},
                                          'sha256': {'engine': mine['sha256'], 'swamp': main['sha256']}, 'diff': differ,
                                          'request_through_terminal_ms': {label: self.hosts[name]['request_through_terminal_ms'] for label, name in (('engine', engine), ('swamp', swamp))}})
        require(mine['entries'] == main['entries'] and not differ, f'getfacl -R differs between engine and Swamp: {differ[:20]}')

    def cleanup(self):
        """Each host fixture goes through `instance:destroy`, which withdraws its Route from Caddy and the VPN Node's DNS and deletes
        its checkout, so the Gateway and the Nodes stay in step for the clones' removal after it."""
        for name, host in self.hosts.items():
            if self.db(f"SELECT id FROM instances WHERE id={host['instance']}"):
                admitted = self.admitted('DELETE', f'instances/{host["instance"]}', {'force': True}, name + '-host-cleanup')
                self.terminal(int(admitted['id']), seconds=300)
            require(not self.db(f"SELECT id FROM instances WHERE id={host['instance']}"), f'host Instance fixture {name} was not removed')
            self.guest(self.node, 'sh', '-c', 'test ! -e "$1"', 'sh', host['path'])
        self.hosts = {}
        if self.installed and not self.closed:
            self.guest(self.node, 'rm', '-f', '/run/orbit-proof-access.tgz')
        super().cleanup()
