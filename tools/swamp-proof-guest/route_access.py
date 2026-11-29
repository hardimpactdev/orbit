"""route.create of a Route with Caddy access rows: a retained host (non-container) Laravel checkout on app-dev, created once on Swamp
and once on the signed executor on byte-identical trees, whose `getfacl -R` must match.

Only a host checkout gets access rows, and Orbit makes no new one, so each checkout's Instance row is a fixture (see the guest
helper), not marked Laravel: a Laravel Instance's own Route also rewrites its whole .env, which keeps it on Swamp. Its tree is one
real Laravel skeleton with `composer install` and `npm install` run, so `vendor/` and `node_modules/` hold
the paths a tree order keeps open."""
import difflib
import hashlib
import json
import re
import subprocess
import tempfile
import threading
import time
from pathlib import Path

from clone_lifecycle import STAGED, ProofFailure, require, wait_for
from route_lifecycle import RouteLane, traced

TREE = STAGED.parent / 'proof-access'
LARAVEL = 'https://github.com/laravel/laravel.git'
ACL_OUTPUT = {'changes', 'skipped_mounts', 'skipped_hard_links'}
# A Node's site steps that run before a refused access check: the account and trust checks, the access orders and their checks.
# Every other site step (APP_URL, links, pool reads, pools, units, reload, leaf and copies, trust, Caddyfile) must not start.
PRE_CHECK_PARTS = r'\A(acl-\d+|aclcheck-(\d+|all)|account-\d+|accounts|read-trust|trustcheck)\Z'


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
        # A second name for one file of vendor/, inside the tree, as pnpm and bun install node_modules/: main's setfacl -R -P
        # changes it, and so must every tree order (hard_links: change).
        self.guest(self.node, 'runuser', '-u', 'orbit', '--', 'sh', '-eu', '-c',
                   'first=$(find "$1/vendor" -type f | head -n 1); test -n "$first"; ln "$first" "$1/.proof-second-name"', 'sh', path)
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

    def static_page(self, domain):
        """A static file every Laravel skeleton serves from `public`, through Caddy, trusting only the nested root."""
        response = subprocess.run(['curl', '--noproxy', '*', '--silent', '--output', '/dev/null', '--write-out', '%{http_code}', '--max-time', '5',
                                   '--cacert', self.ca_path, '--resolve', f'{domain}:443:{self.node_ip}', f'https://{domain}/robots.txt'],
                                  capture_output=True, text=True, timeout=8, check=False)
        return response.stdout or '000'

    def tree_acl(self, path):
        """`getfacl -R` of one tree, each file's block sorted by path: a folder lists its entries in read order."""
        text = self.guest(self.node, 'sh', '-c', 'cd "$1" && getfacl -R -P . 2>/dev/null', 'sh', path, timeout=120)
        return '\n\n'.join(sorted(block.strip() for block in text.split('\n\n') if block.strip()))

    def sampled(self, sibling, act):
        """Runs `act` while the sibling's page is requested every 0.2 seconds: each sample as [start ms, end ms, HTTP code], on
        the clock the nested containers share with the copy, so it orders against the Gateway's step times."""
        samples, done = [], threading.Event()

        def sample():
            while not done.is_set():
                start = time.time() * 1000
                code = self.static_page(sibling)
                samples.append([round(start), round(time.time() * 1000), code])
                time.sleep(0.2)

        watcher = threading.Thread(target=sample, daemon=True)
        watcher.start()
        try:
            return act(), samples
        finally:
            done.set()
            watcher.join(10)

    @staticmethod
    def window_split(samples, window):
        """The samples whose request overlapped the access window [first order sent, last order done], and the others."""
        inside = [sample for sample in samples if sample[0] <= window[1] and sample[1] >= window[0]]
        return inside, [sample for sample in samples if sample not in inside]

    @traced
    def host_refused_site(self, name, host, web_root):
        """A second web root on a host fixture's checkout whose tree holds a bind mount: the engine create must refuse with
        `route.publish_failed` at the Node's site step, after every grant ran, and the fixture's own Route (the sibling web root,
        `public`) must answer 200 before the create, after the refusal and at every sample outside the access orders' window,
        with `getfacl` of its tree unchanged. Inside the window the checkout's deny comes before its grants, as on main, which
        `host_swamp_site` measures. """
        fixture = self.hosts[host]
        sibling = fixture['domain']
        served = fixture['path'] + '/public'
        mount = f"{fixture['path']}/{web_root}/.proof-mount"
        before = {'page': self.static_page(sibling), 'acl': self.tree_acl(served)}
        require(before['page'] == '200', f'sibling web root {sibling} answers {before["page"]} before the create')
        self.guest(self.node, 'runuser', '-u', 'orbit', '--', 'mkdir', '--', mount)
        self.guest(self.node, 'sh', '-eu', '-c', 'mkdir -p /run/orbit-proof-mount; mount --bind /run/orbit-proof-mount "$1"', 'sh', mount)
        self.set_dns(True)
        domain = self.domain(name)

        def create():
            row = self.admitted('POST', 'routes', {'instance_id': fixture['instance'], 'domain': domain, 'web_root': web_root}, name + '-route-create')
            self.terminal(int(row['id']), expect='failed', seconds=420)
            return int(row['id'])

        try:
            operation, samples = self.sampled(sibling, create)
        finally:
            self.guest(self.node, 'sh', '-c', 'umount "$1"; rmdir "$1" /run/orbit-proof-mount', 'sh', mount)
        summary = self.operation(operation, 'engine')
        failure = self.db(f"SELECT error_code, failed_step FROM operations WHERE id={operation}")[0]
        steps = {step['name']: step for step in summary['steps']}
        refused = [step for step in summary['steps'] if step['action'] == 'acl.check' and step['status'] == 'failed']
        orders = [step for step in summary['steps'] if step['action'] == 'posix.acl.ensure']
        window = [min(step['first_sent_ms'] for step in orders), max(step['done_ms'] for step in orders)]
        inside, outside = self.window_split(samples, window)
        after = {'page': self.static_page(sibling), 'acl': self.tree_acl(served)}
        result = {'operation': operation, 'error_code': failure['error_code'], 'failed_step': failure['failed_step'],
                  'refused': [step['name'] for step in refused], 'refused_done_ms': refused[0]['done_ms'] if refused else None,
                  'orders_done': sum(step['status'] == 'done' for step in orders), 'orders': len(orders), 'access_window_ms': window,
                  'samples': samples, 'inside_window': inside, 'failed_outside_window': [sample for sample in outside if sample[2] != '200'],
                  'before_page': before['page'], 'after_page': after['page'],
                  'sibling_acl_unchanged': after['acl'] == before['acl'], 'site_steps_after_checks': [name for name in steps
                  if name.startswith(f'site-{self.node_id}-') and steps[name]['first_sent_ms'] and not re.match(PRE_CHECK_PARTS, name.split('-', 2)[2])]}
        self.record(name + '-refused-site', result)
        require(failure['error_code'] == 'route.publish_failed' and failure['failed_step'] == f'Install cert, publish site-{self.node_id}',
                f'the refused create recorded {failure}')
        # A mount is a skip main's `setfacl -R -P` crosses and goes past: the refusal comes after every access order.
        require([step['name'] for step in refused] == [f'site-{self.node_id}-aclcheck-all'] and refused[0]['error_code'] == 'route.publish_failed',
                f'not the last access check refused: {result}')
        require(result['orders_done'] == result['orders'], f'a refusal stopped before every access order ran: {result}')
        require(not result['site_steps_after_checks'], f'site steps after the checks ran: {result}')
        require(outside and not result['failed_outside_window'] and after['page'] == '200',
                f'the sibling web root did not answer 200 outside the access window: {result}')
        require(all(sample[2] == '200' for sample in outside if sample[0] > refused[0]['done_ms']), f'the sibling failed after the refusal: {result}')
        require(result['sibling_acl_unchanged'], 'getfacl of the sibling web root changed')

    @traced
    def host_swamp_site(self, name, host, web_root):
        """The same second web root through main's Swamp path, with no mount, so it succeeds: the sibling is sampled as on the
        engine, so its answers inside main's deny-then-grant stand beside the engine's. It must answer 200 before and after."""
        fixture = self.hosts[host]
        sibling = fixture['domain']
        require(self.static_page(sibling) == '200', f'sibling web root {sibling} does not answer 200 before the Swamp create')
        self.set_dns(True, host=False)
        domain = self.domain(name)

        def create():
            row = self.admitted('POST', 'routes', {'instance_id': fixture['instance'], 'domain': domain, 'web_root': web_root}, name + '-route-create')
            self.terminal(int(row['id']), seconds=420)
            return int(row['id'])

        operation, samples = self.sampled(sibling, create)
        self.set_dns(True)
        summary = self.operation(operation, 'swamp')
        result = {'operation': operation, 'samples': samples, 'failed': [sample for sample in samples if sample[2] != '200'],
                  'after_page': self.static_page(sibling), 'native_steps': summary.get('native_steps')}
        self.record(name + '-swamp-site', result)
        require(result['after_page'] == '200', f'the sibling web root does not answer 200 after the Swamp create: {result}')

    def access_receipts(self, summary, operation):
        """Each `posix.acl.ensure` step is a Gateway-signed order whose receipt settles only on `output`: the step's recorded output
        is the executor's `{changes, skipped_mounts, skipped_hard_links}`, with no hard link left out, and the Node journal holds its
        one signed result."""
        acl = [step for step in summary['steps'] if step['action'] == 'posix.acl.ensure']
        require(acl, f'route.create {operation} sent no posix.acl.ensure order')
        journal = {entry['operation']: entry for entry in summary['journal'] if entry['record'] == 'done'}
        receipts = []
        for step in acl:
            output = json.loads(step['output'] or 'null')
            entry = journal.get(f'{operation}:{step["name"]}')
            require(step['status'] == 'done' and step['error_code'] is None and step['sends'] == 1 and isinstance(output, dict)
                    and ACL_OUTPUT <= set(output) and output['skipped_hard_links'] == 0 and entry and entry['outcome']['status'] == 'output',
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
