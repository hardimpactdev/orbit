"""Production pipeline proof steps for Orbit Omega (Slice 6).

Ported in structure from hardimpactdev/orbit (feat/gateway-rust-migration)
swamp/proof/runner/step_ops/instance_clone.py and production_release / production_route in steps.py,
adapted to Orbit Omega's release containers (`orbit-releases`, `/var/lib/orbit/production/<id>/`,
Gateway -> NATS -> agent).
"""
import json
import os
import shlex
import time

import fleet as fleet_module
import registry
import steps

DEFAULT_REPO = 'https://github.com/laravel/prompts.git'
DEFAULT_BRANCH = 'main'
RELEASES_PROJECT = 'orbit-releases'
RELEASES_POOL = 'orbit-releases'
INSTANCES_PROJECT = 'orbit-instances'
LOCAL_ROOT_CA = '/var/lib/orbit/caddy/orbit-ca/root.crt'
PRODUCTION_ROOT = '/var/lib/orbit/production'

# Minimal PHP app written into public/index.php during before_activation build steps.
# Returns exact 200 on /up and / with the checked-out commit SHA and APP_ENV from .env.
DEFAULT_INDEX_STEP = r"""mkdir -p public
SHA=$(git rev-parse HEAD)
cat > public/index.php <<PHP
<?php
\$env = 'unknown';
\$dotenv = @file_get_contents(__DIR__ . '/../.env');
if (\$dotenv !== false && preg_match('/^APP_ENV=(.*)$/m', \$dotenv, \$m)) {
    \$env = trim(\$m[1], " \t\r\n\"'");
}
header('Content-Type: text/plain');
http_response_code(200);
echo "release=${SHA} env=" . \$env . "\n";
PHP
"""

RELEASE_FACTS_SCRIPT = r"""
import json, os, subprocess, sys

inst_id = sys.argv[1]
prod_root = sys.argv[2]
rel_project = sys.argv[3]
rel_pool = sys.argv[4]
active_units = json.loads(sys.argv[5])
stopped_units = json.loads(sys.argv[6])

inst_dir = os.path.join(prod_root, inst_id)
rel_dir = os.path.join(inst_dir, '.release')

def read_json(path):
    if not os.path.exists(path):
        return None
    with open(path, 'r', encoding='utf-8') as f:
        return json.load(f)

def read_text(path):
    if not os.path.exists(path):
        return None
    with open(path, 'r', encoding='utf-8') as f:
        return f.read()

live_link_path = os.path.join(inst_dir, 'live')
live_link = os.readlink(live_link_path) if os.path.islink(live_link_path) else None

incus_list = subprocess.run(
    ['incus', 'list', '--project', rel_project, '--format', 'json'],
    capture_output=True, text=True, check=False,
)
containers = {}
prefix = f'instance-{inst_id}-'
prep_name = f'prepare-instance-{inst_id}'
if incus_list.returncode == 0 and incus_list.stdout.strip():
    for c in json.loads(incus_list.stdout):
        name = c.get('name', '')
        if name != prep_name and not name.startswith(prefix):
            continue
        state = c.get('state') or {}
        net = (state.get('network') or {}).get('eth0') or {}
        ipv4 = next((a['address'] for a in net.get('addresses') or [] if a.get('family') == 'inet'), None)
        if not ipv4:
            ipv4 = ((c.get('expanded_devices') or {}).get('eth0') or {}).get('ipv4.address')
        cfg = c.get('config') or {}
        snaps = [s.get('name') for s in (c.get('snapshots') or []) if isinstance(s, dict)]
        containers[name] = {
            'status': c.get('status'),
            'autostart': cfg.get('boot.autostart'),
            'role': cfg.get('user.orbit.release.role'),
            'commit': cfg.get('user.orbit.release.commit'),
            'artifact': cfg.get('user.orbit.release.artifact'),
            'ipv4': ipv4,
            'snapshots': snaps,
        }

vol_name = f'instance-{inst_id}-shared'
vol_list = subprocess.run(
    ['incus', 'storage', 'volume', 'list', '--project', rel_project, rel_pool, '--format', 'json'],
    capture_output=True, text=True, check=False,
)
has_volume = False
if vol_list.returncode == 0 and vol_list.stdout.strip():
    for v in json.loads(vol_list.stdout):
        if v.get('name') == vol_name:
            has_volume = True
            break

unit_states = {}
if live_link and live_link in containers and containers[live_link].get('status') == 'Running':
    wanted = list(active_units) + list(stopped_units)
    if wanted:
        listed = subprocess.run(
            ['incus', 'exec', '--project', rel_project, live_link, '--',
             'systemctl', 'list-units', '--all', '--plain', '--no-legend', '--no-pager'],
            capture_output=True, text=True, check=False,
        )
        lines = listed.stdout.splitlines() if listed.returncode == 0 else []
        for pattern in wanted:
            matched = []
            for line in lines:
                parts = line.split()
                if parts and pattern in parts[0]:
                    matched.append({'unit': parts[0], 'active': parts[2] if len(parts) > 2 else 'unknown'})
            unit_states[pattern] = matched

print(json.dumps({
    'inventory': read_json(os.path.join(rel_dir, 'inventory.json')),
    'operation': read_json(os.path.join(rel_dir, 'operation.json')),
    'live_link': live_link,
    'upstream': read_text(os.path.join(inst_dir, 'upstream')),
    'containers': containers,
    'shared_volume': has_volume,
    'unit_states': unit_states,
}))
""".strip()

ROUTE_LOOP_SCRIPT = r"""
import http.client, json, os, socket, ssl, sys, time

domain = sys.argv[1]
path = sys.argv[2]
ca_path = sys.argv[3]
interval = float(sys.argv[4]) / 1000.0
stop_file = sys.argv[5]
summary_file = sys.argv[6]
expect_status = int(sys.argv[7])

ctx = ssl.create_default_context(cafile=ca_path) if ca_path else ssl.create_default_context()

class LocalHTTPSConnection(http.client.HTTPSConnection):
    def connect(self):
        raw = socket.create_connection(('127.0.0.1', 443), self.timeout)
        self.sock = self._context.wrap_socket(raw, server_hostname=domain)

total = 0
ok = 0
failures = 0
statuses = {}
bodies = {}
first_failures = []
started = time.monotonic()

while not os.path.exists(stop_file):
    total += 1
    ts = round(time.monotonic() - started, 3)
    conn = None
    try:
        conn = LocalHTTPSConnection(domain, 443, timeout=5, context=ctx)
        conn.request('GET', path, headers={'Host': domain, 'Connection': 'close'})
        resp = conn.getresponse()
        body = resp.read(512).decode('utf-8', errors='replace').strip()
        code = resp.status
        statuses[str(code)] = statuses.get(str(code), 0) + 1
        if code == expect_status:
            ok += 1
            if body:
                bodies[body] = bodies.get(body, 0) + 1
        else:
            failures += 1
            if len(first_failures) < 10:
                first_failures.append({'ts': ts, 'status': code, 'body': body[:160]})
    except Exception as exc:
        failures += 1
        statuses['err'] = statuses.get('err', 0) + 1
        if len(first_failures) < 10:
            first_failures.append({'ts': ts, 'error': str(exc)[:200]})
    finally:
        if conn is not None:
            try:
                conn.close()
            except Exception:
                pass
    time.sleep(interval)

summary = {
    'domain': domain,
    'path': path,
    'total': total,
    'ok': ok,
    'failures': failures,
    'statuses': statuses,
    'bodies': bodies,
    'first_failures': first_failures,
    'secs': round(time.monotonic() - started, 2),
}
tmp = summary_file + '.tmp'
with open(tmp, 'w', encoding='utf-8') as f:
    json.dump(summary, f, indent=2)
os.replace(tmp, summary_file)
""".strip()



class ProjectCleanup:
    """Destroy all Instances of a disposable proof Project (production first, then dev) and delete the Project."""

    def __init__(self, fleet, slug):
        self.fleet = fleet
        self.slug = slug
        self.stopped = False

    def finish(self, timeout=180):
        if self.stopped:
            return
        self.stopped = True
        try:
            listed = self.fleet.api({'method': 'GET', 'path': '/api/v1/instances', 'query': {'project': self.slug}})
            rows = (listed.get('body') or {}).get('data') or []
            # Destroy production Instances first, then development ones (so candidates go last).
            ordered = sorted(rows, key=lambda r: 0 if r.get('kind') == 'production' else 1)
            for row in ordered:
                iid = row.get('id')
                if iid is not None:
                    self.fleet.api({
                        'method': 'DELETE',
                        'path': f'/api/v1/instances/{iid}',
                        'follow': 'data.id',
                        'seconds': min(timeout, 180),
                    }, timeout=30)
            self.fleet.api({'method': 'DELETE', 'path': f'/api/v1/projects/{self.slug}'}, timeout=30)
        except Exception:
            pass


def _short(sha):
    return str(sha)[:12]


@registry.step(
    'prod_candidate_fixture',
    ('setup',),
    {'as'},
    {'slug', 'type', 'repository_url', 'default_branch', 'root', 'node', 'install_app_step', 'timeout'},
    lock='global',
    binds=lambda args: (
        f"{args['as']}.project",
        f"{args['as']}.project_id",
        f"{args['as']}.id",
        f"{args['as']}.container",
        f"{args['as']}.address",
        f"{args['as']}.domain",
        f"{args['as']}.commit0",
        f"{args['as']}.commit1",
        f"{args['as']}.commit2",
        f"{args['as']}.commit3",
        f"{args['as']}.commit4",
        f"{args['as']}.commit5",
    ),
)
def prod_candidate_fixture(run, args):
    """Create a disposable web Project with a fast PHP entrypoint setup step and its default dev Instance on app-dev,
    then resolve 6 real first-parent commits on the branch for production clone, deploy and rollback proofs."""
    prefix = str(args['as'])
    node = str(args.get('node', 'app-dev'))
    slug = str(args.get('slug') or f'proof-prod-{prefix}-{os.urandom(3).hex()}')
    kind = str(args.get('type', 'laravel-app'))
    repo = str(args.get('repository_url', DEFAULT_REPO))
    branch = str(args.get('default_branch', DEFAULT_BRANCH))
    root = str(args.get('root', 'public'))
    timeout = int(args.get('timeout', 600))
    install_step = bool(args.get('install_app_step', True))

    created = run.fleet.api({
        'method': 'POST',
        'path': '/api/v1/projects',
        'body': {
            'slug': slug,
            'type': kind,
            'repository_url': repo,
            'default_branch': branch,
            'root': root,
        },
    })
    if created['status'] not in (200, 201):
        return [f"prod_candidate_fixture project {slug}: HTTP {created['status']} {steps.redacted(created.get('body'))}"]
    pdata = (created.get('body') or {}).get('data') or {}
    run.background.append(ProjectCleanup(run.fleet, pdata.get('slug', slug)))

    # Keep candidate setup fast (no project setup-step needed); production releases use per-Instance deploy-steps.

    reply = run.fleet.api({
        'method': 'POST',
        'path': '/api/v1/instances',
        'body': {'project': slug, 'node': node, 'name': 'default'},
        'follow': 'data.id',
        'seconds': timeout,
    }, timeout=30)
    if reply['status'] != 202:
        return [f"prod_candidate_fixture instance:create {slug}: HTTP {reply['status']} {steps.redacted(reply.get('body'))}"]
    op = reply.get('operation') or {}
    if op.get('status') != 'succeeded':
        return [f"prod_candidate_fixture instance.create {slug}: {op.get('status')} ({op.get('error') or reply.get('operation_error')})"]

    listed = run.fleet.api({'method': 'GET', 'path': '/api/v1/instances', 'query': {'project': slug}})
    rows = (listed.get('body') or {}).get('data') or []
    inst = next((r for r in rows if r.get('name') == 'default' and r.get('node') == node), None)
    if not inst:
        return [f'prod_candidate_fixture {slug}: default Instance not found']

    container = inst.get('container') or ''
    if not container:
        return [f'prod_candidate_fixture {slug}: default Instance has no container']

    rev = run.fleet.sh(
        node,
        shlex.join(['incus', 'exec', '--project', INSTANCES_PROJECT, container, '--',
                    'git', '-c', 'safe.directory=/srv/workspace', '-C', '/srv/workspace', 'rev-list', '--first-parent', '-n', '6', 'HEAD']),
        timeout=30,
    )
    if rev.returncode != 0:
        return [f'prod_candidate_fixture rev-list: {rev.stderr.strip()[-240:]}']
    commits = [line.strip() for line in rev.stdout.splitlines() if len(line.strip()) == 40]
    min_commits = 4 if install_step else 1
    if len(commits) < min_commits:
        return [f'prod_candidate_fixture {slug}: expected at least {min_commits} commits on {branch}, got {len(commits)}']
    while len(commits) < 6:
        commits.append(commits[-1])

    run.names[f'{prefix}.project'] = pdata.get('slug', slug)
    run.names[f'{prefix}.project_id'] = pdata.get('id', slug)
    run.names[f'{prefix}.id'] = inst['id']
    run.names[f'{prefix}.container'] = container
    run.names[f'{prefix}.address'] = inst.get('address') or ''
    suffix_done = run.fleet.sh('gateway', "sed -n 's/^ORBIT_DOMAIN_SUFFIX=//p' /etc/orbit/gateway.env", timeout=10)
    suffix = suffix_done.stdout.strip() if suffix_done.returncode == 0 and suffix_done.stdout.strip() else 'orbit'
    run.names[f'{prefix}.domain'] = f'prod-{slug}.{suffix}'
    for idx, sha in enumerate(commits[:6]):
        run.names[f'{prefix}.commit{idx}'] = sha
    return []


@registry.step(
    'prod_route_probe',
    ('act', 'expect'),
    {'domain'},
    {'on', 'path', 'publication', 'expect_status', 'contains', 'lacks', 'retries', 'timeout'},
    lock='read',
    names_node=True,
)
def prod_route_probe(run, args):
    """Probe a production Route through Caddy HTTPS on app-prod, verifying exact status and body."""
    node = str(args.get('on', 'app-prod'))
    domain = str(args['domain'])
    path = str(args.get('path', '/up'))
    publication = str(args.get('publication', 'private'))
    want_status = int(args.get('expect_status', 200))
    retries = max(1, int(args.get('retries', 1)))
    timeout = int(args.get('timeout', 10))

    curl_args = [
        'curl', '-sS', '--noproxy', '*', '--max-time', str(timeout),
        '--resolve', f'{domain}:443:127.0.0.1',
        '-w', '\n__STATUS__:%{http_code}',
    ]
    if publication == 'private':
        curl_args += ['--cacert', LOCAL_ROOT_CA]
    curl_args.append(f'https://{domain}:443{path}')

    last_code = None
    last_body = ''
    last_err = ''
    for attempt in range(retries):
        done = run.fleet.sh(node, shlex.join(curl_args), timeout=timeout + 10)
        out = done.stdout
        if '__STATUS__:' in out:
            body_part, code_part = out.rsplit('__STATUS__:', 1)
            last_body = body_part.strip()
            try:
                last_code = int(code_part.strip())
            except ValueError:
                last_code = None
        else:
            last_body = out.strip()
            last_code = None
        last_err = done.stderr.strip()
        if done.returncode == 0 and last_code == want_status:
            break
        if attempt + 1 < retries:
            time.sleep(1.0)

    run.calls += 1
    run.evidence_text(
        f'prod-route-probe-{run.calls}.json',
        json.dumps({
            'node': node,
            'domain': domain,
            'path': path,
            'status': last_code,
            'body': last_body[:2000],
            'stderr': last_err[:500],
        }, indent=2),
    )

    failures = []
    if last_code != want_status:
        failures.append(f'prod_route_probe {domain}{path}: HTTP {last_code}, expected {want_status} (stderr: {last_err[:160]})')
    for needle in args.get('contains') or []:
        if str(needle) not in last_body:
            failures.append(f'prod_route_probe {domain}{path}: body {last_body[:200]!r} missing {needle!r}')
    for needle in args.get('lacks') or []:
        if str(needle) in last_body:
            failures.append(f'prod_route_probe {domain}{path}: body unexpectedly contains {needle!r}')
    return failures


@registry.step(
    'prod_release_facts',
    ('expect',),
    {'instance_id'},
    {
        'on', 'live', 'old', 'live_absent', 'old_absent', 'absent_commits',
        'operation_cleaned', 'operation_retired', 'prep_stopped', 'no_seals',
        'upstream_contains', 'shared_volume', 'active_units', 'stopped_units',
    },
    lock='read',
    names_node=True,
)
def prod_release_facts(run, args):
    """Read real on-node production release state on app-prod and verify inventory, symlink, upstream,
    containers, seals, shared volume and unit states."""
    node = str(args.get('on', 'app-prod'))
    inst_id = str(args['instance_id'])
    active_units = list(args.get('active_units') or [])
    stopped_units = list(args.get('stopped_units') or [])

    cmd = shlex.join([
        'python3', '-c', RELEASE_FACTS_SCRIPT,
        inst_id, PRODUCTION_ROOT, RELEASES_PROJECT, RELEASES_POOL,
        json.dumps(active_units), json.dumps(stopped_units),
    ])
    done = run.fleet.sh(node, cmd, timeout=30)
    if done.returncode != 0:
        raise steps.Infra(f'prod_release_facts {node} instance {inst_id}: {done.stderr.strip()[-240:]}')
    try:
        facts = json.loads(done.stdout)
    except ValueError as err:
        raise steps.Infra(f'prod_release_facts {node}: invalid JSON output') from err

    run.calls += 1
    run.evidence_text(f'prod-release-facts-{run.calls}.json', json.dumps(facts, indent=2))

    failures = []
    inv = facts.get('inventory') or {}
    op = facts.get('operation') or {}
    containers = facts.get('containers') or {}
    upstream = facts.get('upstream') or ''
    live_link = facts.get('live_link')
    prep_name = f'prepare-instance-{inst_id}'

    if args.get('shared_volume', True) and not facts.get('shared_volume'):
        failures.append(f'instance-{inst_id}-shared volume missing in {RELEASES_POOL}')

    if args.get('live_absent'):
        if inv.get('live') is not None:
            failures.append(f"inventory.live is {inv.get('live')!r}, expected null")
        if live_link is not None:
            failures.append(f'live symlink is {live_link!r}, expected absent')
    elif args.get('live'):
        want_live = str(args['live'])
        cname = f'instance-{inst_id}-{_short(want_live)}'
        if inv.get('live') != want_live:
            failures.append(f"inventory.live is {inv.get('live')!r}, expected {want_live!r}")
        if live_link != cname:
            failures.append(f'live symlink is {live_link!r}, expected {cname!r}')
        cinfo = containers.get(cname)
        if not cinfo:
            failures.append(f'live container {cname} missing in {RELEASES_PROJECT}')
        else:
            if cinfo.get('status') != 'Running':
                failures.append(f'live container {cname} is {cinfo.get("status")!r}, expected Running')
            if cinfo.get('autostart') != 'true':
                failures.append(f'live container {cname} boot.autostart is {cinfo.get("autostart")!r}, expected true')
            if cinfo.get('ipv4') and cinfo['ipv4'] not in upstream:
                failures.append(f'upstream file does not point to live IP {cinfo["ipv4"]}: {upstream.strip()!r}')

    if args.get('old_absent'):
        if inv.get('old') is not None:
            failures.append(f"inventory.old is {inv.get('old')!r}, expected null")
    elif args.get('old'):
        want_old = str(args['old'])
        cname = f'instance-{inst_id}-{_short(want_old)}'
        if inv.get('old') != want_old:
            failures.append(f"inventory.old is {inv.get('old')!r}, expected {want_old!r}")
        cinfo = containers.get(cname)
        if not cinfo:
            failures.append(f'old container {cname} missing in {RELEASES_PROJECT}')
        else:
            if cinfo.get('status') != 'Stopped':
                failures.append(f'old container {cname} is {cinfo.get("status")!r}, expected Stopped')
            if cinfo.get('autostart') != 'false':
                failures.append(f'old container {cname} boot.autostart is {cinfo.get("autostart")!r}, expected false')

    for sha in args.get('absent_commits') or []:
        cname = f'instance-{inst_id}-{_short(sha)}'
        if cname in containers:
            failures.append(f'discarded candidate container {cname} still exists ({containers[cname].get("status")})')

    if args.get('prep_stopped', True) and prep_name in containers:
        if containers[prep_name].get('status') != 'Stopped':
            failures.append(f'preparation container {prep_name} is {containers[prep_name].get("status")!r}, expected Stopped')

    if args.get('no_seals', True) and prep_name in containers:
        seals = [s for s in containers[prep_name].get('snapshots') or [] if str(s).startswith('built-')]
        if seals:
            failures.append(f'preparation container {prep_name} still holds seal snapshot(s) {seals}')

    if args.get('operation_cleaned'):
        if op.get('cleaned') is not True:
            failures.append(f"operation.json cleaned is {op.get('cleaned')!r}, expected true")

    if args.get('operation_retired'):
        if op.get('retired') is not True:
            failures.append(f"operation.json retired is {op.get('retired')!r}, expected true")

    if args.get('upstream_contains') and str(args['upstream_contains']) not in upstream:
        failures.append(f'upstream file {upstream.strip()!r} missing {args["upstream_contains"]!r}')

    unit_states = facts.get('unit_states') or {}
    for pattern in active_units:
        matches = unit_states.get(pattern) or []
        if not any(m.get('active') == 'active' for m in matches):
            failures.append(f'live container has no active unit matching {pattern!r} (seen: {matches})')
    for pattern in stopped_units:
        matches = unit_states.get(pattern) or []
        if any(m.get('active') == 'active' for m in matches):
            failures.append(f'live container still has active unit matching {pattern!r}: {matches}')

    return failures


CAPACITY_FAULT_FILE = '/dev/shm/proof-capacity-fault'
GIB = 1024 ** 3
# A release container's memory limit is 8 GiB; what live holds stays well under it.
CAPACITY_FAULT_LIVE_MAX = 6 * GIB


def capacity_fault_bytes(mem_available):
    """What the live release and app-prod itself hold so a deploy needs more memory than the node has left.

    A deploy needs twice what live holds plus 1 GiB (h). Live holds h; app-prod holds y beside it, so what is left is
    available - h - y. With y = available - 3h + 1 GiB, that is 2h - 1 GiB, 2 GiB short of the need.
    """
    live = min(CAPACITY_FAULT_LIVE_MAX, mem_available // 4)
    node = max(0, mem_available - 3 * live + GIB)
    return live, node


def _fill(path, size):
    return ['dd', 'if=/dev/zero', f'of={path}', 'bs=1M', f'count={size // 1024 ** 2}', 'status=none']


@registry.step(
    'prod_capacity_fault',
    ('setup', 'act', 'expect'),
    {'instance_id', 'live_commit'},
    {'on', 'action'},
    lock='global',
    names_node=True,
)
def prod_capacity_fault(run, args):
    """Make the live release and app-prod really hold memory (tmpfs files in /dev/shm), or free it again.

    The Gateway's capacity check counts what release containers hold and what the node has available, not configured
    limits, so the fault is real resident memory, sized from app-prod's MemAvailable.
    """
    node = str(args.get('on', 'app-prod'))
    inst_id = str(args['instance_id'])
    cname = f"instance-{inst_id}-{_short(args['live_commit'])}"
    in_live = ['incus', 'exec', '--project', RELEASES_PROJECT, cname, '--']
    remove = (shlex.join(in_live + ['rm', '-f', CAPACITY_FAULT_FILE]) + ' 2>/dev/null; '
              + shlex.join(['rm', '-f', CAPACITY_FAULT_FILE]))
    if str(args.get('action', 'plant')) == 'restore':
        done = run.fleet.sh(node, remove, timeout=60)
        if done.returncode != 0:
            return [f'prod_capacity_fault restore {cname}: {done.stderr.strip()[-200:]}']
        return []
    done = run.fleet.sh(node, "awk '/^MemAvailable:/ { print $2 * 1024 }' /proc/meminfo", timeout=30)
    try:
        live, held = capacity_fault_bytes(int(done.stdout.strip()))
    except ValueError:
        return [f'prod_capacity_fault {node}: cannot read MemAvailable: {done.stderr.strip()[-200:]}']
    run.background.append(fleet_module.Background(run.fleet, node, remove))
    for where, argv, size in (('live', in_live + _fill(CAPACITY_FAULT_FILE, live), live),
                              (node, _fill(CAPACITY_FAULT_FILE, held), held)):
        done = run.fleet.sh(node, shlex.join(argv), timeout=600)
        if done.returncode != 0:
            return [f'prod_capacity_fault plant {where} {size // 1024 ** 2} MiB (exit {done.returncode}): {done.stderr.strip()[-200:]}']
    return []


@registry.step(
    'route_loop_start',
    ('act',),
    {'as', 'domain'},
    {'on', 'path', 'publication', 'interval_ms', 'expect_status'},
    lock='global',
    names_node=True,
    binds=lambda args: (f"{args['as']}.tag",),
)
def route_loop_start(run, args):
    """Start a continuous HTTPS request loop through Caddy on app-prod during a live deploy or rollback."""
    node = str(args.get('on', 'app-prod'))
    name = str(args['as'])
    domain = str(args['domain'])
    path = str(args.get('path', '/up'))
    publication = str(args.get('publication', 'private'))
    interval_ms = int(args.get('interval_ms', 50))
    expect_status = int(args.get('expect_status', 200))
    tag = f'{name}-{os.urandom(3).hex()}'

    script_path = f'/tmp/proof-loop-{tag}.py'
    stop_path = f'/tmp/proof-loop-{tag}.stop'
    summary_path = f'/tmp/proof-loop-{tag}.summary.json'
    pid_path = f'/tmp/proof-loop-{tag}.pid'
    ca_arg = LOCAL_ROOT_CA if publication == 'private' else ''

    run.fleet.sh(node, f'rm -f {shlex.quote(stop_path)} {shlex.quote(summary_path)} && cat > {shlex.quote(script_path)}', stdin_text=ROUTE_LOOP_SCRIPT)
    cmd = (
        f'nohup python3 {shlex.quote(script_path)} '
        f'{shlex.quote(domain)} {shlex.quote(path)} {shlex.quote(ca_arg)} {interval_ms} '
        f'{shlex.quote(stop_path)} {shlex.quote(summary_path)} {expect_status} '
        f'>/tmp/proof-loop-{tag}.log 2>&1 </dev/null & echo $! > {shlex.quote(pid_path)}'
    )
    started = run.fleet.sh(node, cmd, timeout=20)
    if started.returncode != 0:
        return [f'route_loop_start {node}: {started.stderr.strip()[-200:]}']

    cleanup_cmd = (
        f'touch {shlex.quote(stop_path)}; '
        f'[ -f {shlex.quote(pid_path)} ] && kill $(cat {shlex.quote(pid_path)}) 2>/dev/null || true; '
        f'rm -f {shlex.quote(script_path)} {shlex.quote(stop_path)} {shlex.quote(summary_path)} {shlex.quote(pid_path)} /tmp/proof-loop-{tag}.log'
    )
    run.background.append(fleet_module.Background(run.fleet, node, cleanup_cmd))
    run.names[f'{name}.tag'] = tag
    run.names[f'__route_loop__{name}'] = {'node': node, 'tag': tag, 'stop': stop_path, 'summary': summary_path, 'pid': pid_path}
    # Let the loop fire a few warm requests against the pre-switch release before the Operation starts.
    time.sleep(0.4)
    return []


@registry.step(
    'route_loop_stop',
    ('act', 'expect'),
    {'loop'},
    {'min_requests', 'max_failures', 'expect_bodies'},
    lock='read',
)
def route_loop_stop(run, args):
    """Stop a running route_loop_start probe and assert zero failed requests (and observed release bodies)."""
    name = str(args['loop'])
    meta = run.names.get(f'__route_loop__{name}')
    if not isinstance(meta, dict):
        raise steps.Infra(f'route_loop_stop: unknown loop {name!r}')
    node = meta['node']
    stop_path = meta['stop']
    summary_path = meta['summary']

    run.fleet.sh(node, f'touch {shlex.quote(stop_path)}', timeout=15)
    deadline = time.monotonic() + 20
    raw = None
    while time.monotonic() < deadline:
        done = run.fleet.sh(node, f'[ -f {shlex.quote(summary_path)} ] && cat {shlex.quote(summary_path)}', timeout=15)
        if done.returncode == 0 and done.stdout.strip():
            raw = done.stdout
            break
        time.sleep(0.2)
    if not raw:
        return [f'route_loop_stop {name}: summary file never appeared on {node}']

    summary = json.loads(raw)
    run.calls += 1
    run.evidence_text(f'route-loop-{name}-{run.calls}.json', json.dumps(summary, indent=2))

    failures = []
    min_req = int(args.get('min_requests', 10))
    max_fail = int(args.get('max_failures', 0))
    if summary.get('total', 0) < min_req:
        failures.append(f"route_loop {name}: only {summary.get('total')} requests ran, expected >= {min_req}")
    if summary.get('failures', 0) > max_fail:
        failures.append(
            f"route_loop {name}: {summary.get('failures')}/{summary.get('total')} requests failed "
            f"(statuses={summary.get('statuses')}, sample={summary.get('first_failures', [])[:3]})"
        )
    seen_bodies = list((summary.get('bodies') or {}).keys())
    for want in args.get('expect_bodies') or []:
        if not any(str(want) in b for b in seen_bodies):
            failures.append(f'route_loop {name}: never observed {want!r} in response bodies (seen: {seen_bodies})')
    return failures

@registry.step(
    'prod_app_step',
    ('setup', 'act'),
    {'instance_id'},
    {'mode', 'name', 'phase', 'required'},
    lock='global',
)
def prod_app_step(run, args):
    """Install or replace the production Instance's `render-app` deploy step via the real deploy-steps API.
    mode: ok (default, 200 on /up with release SHA & APP_ENV), not_ready (500), public_fail (200 direct, 503 via Caddy)."""
    inst_id = str(args['instance_id'])
    mode = str(args.get('mode', 'ok'))
    name = str(args.get('name', 'render-app'))
    phase = str(args.get('phase', 'before_activation'))
    required = bool(args.get('required', True))

    if mode == 'ok':
        cmd = DEFAULT_INDEX_STEP
    elif mode == 'not_ready':
        cmd = "mkdir -p public && cat > public/index.php <<'PHP'\n<?php http_response_code(500); echo \"not-ready\n\";\nPHP\n"
    elif mode == 'public_fail':
        cmd = (
            "mkdir -p public && cat > public/index.php <<'PHP'\n"
            "<?php\n"
            "if (!empty($_SERVER['HTTP_X_FORWARDED_FOR'])) {\n"
            "    http_response_code(503);\n"
            "    echo \"public-check-fail\n\";\n"
            "    exit;\n"
            "}\n"
            "http_response_code(200);\n"
            "echo \"direct-ready-ok\n\";\n"
            "PHP\n"
        )
    else:
        return [f'prod_app_step: unknown mode {mode!r}']

    # Check if step already exists so PATCH updates it or POST creates it.
    listed = run.fleet.api({'method': 'GET', 'path': f'/api/v1/instances/{inst_id}/deploy-steps'})
    rows = (listed.get('body') or {}).get('data') or []
    exists = any(isinstance(r, dict) and r.get('name') == name for r in rows)
    if exists:
        reply = run.fleet.api({
            'method': 'PATCH',
            'path': f'/api/v1/instances/{inst_id}/deploy-steps/{name}',
            'body': {'command': cmd, 'timeout_seconds': 60, 'required': required},
        })
        want = (200,)
    else:
        reply = run.fleet.api({
            'method': 'POST',
            'path': f'/api/v1/instances/{inst_id}/deploy-steps',
            'body': {'name': name, 'phase': phase, 'command': cmd, 'timeout_seconds': 60, 'required': required},
        })
        want = (200, 201)
    if reply['status'] not in want:
        return [f"prod_app_step {mode}: HTTP {reply['status']} {steps.redacted(reply.get('body'))}"]
    return []
