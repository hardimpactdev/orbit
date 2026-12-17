"""Same-seed runtime for the relay proof: the Station, the Technician and the Hub from one checkout.

`relay_seed` (setup, after `relay_guard`, before the proof's Project and default):

1. Checks that the runner's checkout is clean at HEAD and that the Gateway (Hub) and every app-dev agent (Technician)
   run binaries built from that HEAD: `VERSION` `commit=` of `/srv/orbit-runtime/current` and `/srv/orbit-agent/current`
   on the fan-out clone equals HEAD, and the SHA-256 of each running `/proc/<MainPID>/exe` equals the published binary.
2. Checks the staged Station release (`STAGE`, put there off-host, see below): its `COMMIT` is HEAD, its SHA-256 is the
   one in its `.sha256` file, and it holds `conn-server` and `sdk-host/index.mjs` in one top folder.
3. Creates a throwaway source Project and its default through the API (`POST /projects`, `POST /instances`), exactly as
   `project_fixture` and `instance_fixture` do, and replaces that default's Station with the staged release where the
   agent's `install` keeps it: `/opt/conn-server/<pinned version>`, `current` linking it. It adds the proof's Claude
   `ask` rule as `/etc/claude-code/managed-settings.json`. It checks the tree digest of both in the container.
4. Exports a snapshot of that default without its devices and uploads it with `POST /seed-archives`, as Orbit moves a
   default. `${<relay>.seed}` is the answer `{name, sha256, bytes}`, for `instance_fixture`'s `seed_archive`: the
   proof's default is then created from it, and every copy of the default (the task copy) inherits the Station and the
   rule from the default's seed snapshot. The Station is never pinned, cached or deployed anywhere else.

`relay_verify` (with `instance`): the Gateway and Technician checks again, then in the Instance's container the tree
digest of `/opt/conn-server/<pinned version>`, `current`, the SHA-256 of the running Station's `/proc/<MainPID>/exe`
and of the ask rule. Any difference fails the step.

Staging, off-host, at the candidate commit (the clone's `/srv/workspace` HEAD):

    cd conn/apps/server && node tools/release-tarball.mjs --platform linux-x64 --out "$OUT"
    # prints the tarball path and SHA-256, and writes <tarball>.sha256 (sha256sum format)
    git rev-parse HEAD > "$OUT/COMMIT"
    # copy the tarball, its .sha256 and COMMIT into the clone's STAGE folder, readable by the runner

The source Project and its default go after upload to release the repository for the destination Project.
On failure they stay registered for case cleanup. The export removes the stage container and snapshot on exit.
The case removes the copy on app-dev. The Gateway expires an unused archive after a day.
"""
import hashlib
import json
import os
import re
import shlex
import subprocess
import tarfile
from pathlib import Path

import fleet as fleet_module
import registry
import steps
from step_ops import relay_requests as rr

STAGE = Path(os.environ.get('ORBIT_PROOF_RELAY_SEED') or '/home/agent/relay-seed')
RUNTIME = Path('/srv/orbit-runtime/current')
AGENT_RUNTIME = Path('/srv/orbit-agent/current')
CORE_YAML = fleet_module.CHECKOUT / 'crates' / 'core-yaml' / 'core.yaml'
NODE = 'app-dev'
GUEST_FOLDER = '/run/orbit-proof-relay-seed'
TARBALL = re.compile(r'conn-server-[0-9A-Za-z.+-]+-linux-x64\.tar\.gz')
SHA256 = re.compile(r'[0-9a-f]{64}')
COMMIT = re.compile(r'[0-9a-f]{40}')
SNAPSHOT = 'orbit-proof-relay-seed'
# The proof's Claude rule, the same text the case wrote before: the `cat` of the approval marker asks for approval even
# in the task's full-access mode.
ASK_RULE = ('{"permissions":{"ask":["Bash(cat /tmp/orbit-proof-approval-:*)",'
            '"Bash(cat /tmp/orbit-proof-approval-*)"]}}\n')
ASK_PATH = '/etc/claude-code/managed-settings.json'


# ---- pure checks (unit tested) ---------------------------------------------------------------------------------

def sha256_bytes(data):
    return hashlib.sha256(data).hexdigest()


def sha256_path(path):
    digest = hashlib.sha256()
    with open(path, 'rb') as handle:
        for block in iter(lambda: handle.read(1 << 20), b''):
            digest.update(block)
    return digest.hexdigest()


def version_commit(text):
    """The `commit=` of a runtime `VERSION` file; None unless it is one full lowercase SHA."""
    for line in (text or '').splitlines():
        name, sep, value = line.partition('=')
        if sep and name.strip() == 'commit':
            value = value.strip()
            return value if COMMIT.fullmatch(value) else None
    return None


def pinned_conn_version(core_yaml):
    """The Conn Server version the agent pins (`conn-server.version` in core.yaml): the folder its install keeps."""
    found = re.search(r'^  conn-server:\n(?:    .*\n|\s*#.*\n)*?    version: "([0-9A-Za-z.+-]+)"', core_yaml, re.M)
    if not found:
        raise ValueError('core.yaml names no conn-server version')
    return found[1]


def sha256_file_value(text, name):
    """The digest a `sha256sum` line gives for `name`; None unless exactly one line names it."""
    found = []
    for line in (text or '').splitlines():
        parts = line.strip().split()
        if len(parts) == 2 and parts[1].lstrip('*') == name and SHA256.fullmatch(parts[0]):
            found.append(parts[0])
    return found[0] if len(found) == 1 else None


def tree_digest(entries):
    """One SHA-256 for a release tree: `entries` maps `./path` to `f:<sha256>` (a file) or `l:<target>` (a link)."""
    lines = [f'{path}\0{entries[path]}' for path in sorted(entries)]
    return sha256_bytes('\n'.join(lines).encode())


def tarball_tree(path):
    """(entries, top folder) of a release tarball, its top folder stripped as the agent's install strips it.

    Raises ValueError unless every member is in one top folder, no path escapes it, and it holds `conn-server` and
    `sdk-host/index.mjs`.
    """
    entries, tops = {}, set()
    with tarfile.open(path, 'r:gz') as archive:
        for member in archive.getmembers():
            parts = member.name.strip('/').split('/')
            if not parts or parts[0] in ('', '.', '..') or '..' in parts or member.name.startswith('/'):
                raise ValueError(f'the release holds an unsafe path {member.name!r}')
            tops.add(parts[0])
            if len(parts) == 1:
                if not member.isdir():
                    raise ValueError('the release holds a file beside its top folder')
                continue
            rel = './' + '/'.join(parts[1:])
            if member.issym():
                entries[rel] = 'l:' + member.linkname
            elif member.isfile() or member.islnk():
                handle = archive.extractfile(member)
                if handle is None:
                    raise ValueError(f'the release member {member.name!r} cannot be read')
                entries[rel] = 'f:' + sha256_bytes(handle.read())
            elif not member.isdir():
                raise ValueError(f'the release holds a special file {member.name!r}')
    if len(tops) != 1:
        raise ValueError(f'the release has {len(tops)} top folders, not one')
    for needed in ('./conn-server', './sdk-host/index.mjs'):
        if not entries.get(needed, '').startswith('f:'):
            raise ValueError(f'the release has no {needed[2:]}')
    return entries, tops.pop()


# The release tree in a container, in `tree_digest`'s entries: `F <sha256>  ./path` per file, `L ./path<TAB>target` per
# link. Runs with sh in the container; needs find and sha256sum only.
LIST_TREE = r'''
set -eu
cd "$1"
find . -type f -exec sha256sum -- {} + | sed 's/^/F /'
find . -type l -printf 'L %p\t%l\n'
'''.strip()


def listing_tree(text):
    """`tree_digest` entries from `LIST_TREE`'s output. Raises ValueError on a line it cannot read."""
    entries = {}
    for line in text.splitlines():
        if line.startswith('F '):
            digest, _, path = line[2:].partition('  ')
            if not SHA256.fullmatch(digest) or not path.startswith('./'):
                raise ValueError(f'unreadable file line {line[:120]!r}')
            entries[path] = 'f:' + digest
        elif line.startswith('L '):
            path, sep, target = line[2:].partition('\t')
            if not sep or not path.startswith('./'):
                raise ValueError(f'unreadable link line {line[:120]!r}')
            entries[path] = 'l:' + target
        elif line.strip():
            raise ValueError(f'unreadable line {line[:120]!r}')
    return entries


def tree_problems(where, got, want):
    """The differences of two release trees, at most ten paths named."""
    if got == want:
        return []
    missing = sorted(set(want) - set(got))
    extra = sorted(set(got) - set(want))
    changed = sorted(path for path in set(got) & set(want) if got[path] != want[path])
    named = (missing + extra + changed)[:10]
    return [f'{where}: the Station tree differs from the staged release: {len(missing)} missing, {len(extra)} extra, '
            f'{len(changed)} changed ({", ".join(named)})']


def stage_problems(files, head):
    """Why the staged Station release is not HEAD's. `files` maps a STAGE file name to its bytes (the tarball's to its
    path). Returns (problems, tarball name)."""
    tarballs = sorted(name for name in files if TARBALL.fullmatch(name))
    if len(tarballs) != 1:
        return [f'the stage holds {len(tarballs)} Station releases, not one'], None
    name = tarballs[0]
    problems = []
    commit = (files.get('COMMIT') or b'').decode('ascii', 'replace').strip()
    if commit != head:
        problems.append(f'the staged Station is of commit {commit[:12] or "none"}, not HEAD {head[:12]}')
    want = sha256_file_value((files.get(name + '.sha256') or b'').decode('ascii', 'replace'), name)
    if want is None:
        problems.append(f'{name}.sha256 names no digest for {name}')
    elif sha256_path(files[name]) != want:
        problems.append(f'{name} does not match its .sha256')
    return problems, name


def convergence_problems(head, runtime_version, agent_version, gateway_bin, agent_bin, running):
    """Why the Hub and the Technician do not run HEAD's build. `running` maps a guest to its running exe's SHA-256."""
    problems = []
    if version_commit(runtime_version) != head:
        problems.append('the Gateway runtime VERSION commit is not HEAD')
    if version_commit(agent_version) != head:
        problems.append('the agent runtime VERSION commit is not HEAD')
    if running.get('gateway') != gateway_bin:
        problems.append('the running Gateway is not the published runtime binary')
    for node in ('app-dev', 'app-prod'):
        if running.get(node) != agent_bin:
            problems.append(f'the running agent on {node} is not the published agent binary')
    return problems


# ---- clone plumbing ----------------------------------------------------------------------------------------------

def _git(*args):
    done = subprocess.run(['git', '-C', str(fleet_module.CHECKOUT), *args], capture_output=True, text=True, timeout=30)
    if done.returncode:
        raise steps.Infra(f'relay_seed: git {args[0]}: {done.stderr.strip()[-160:]}')
    return done.stdout.strip()


def _head():
    head = _git('rev-parse', 'HEAD')
    if not COMMIT.fullmatch(head):
        raise steps.Infra('relay_seed: HEAD is not a commit')
    if _git('status', '--porcelain', '--untracked-files=no'):
        raise steps.Infra('relay_seed: the checkout has tracked changes, so it is not HEAD')
    return head


def _running_exe(run, node, unit):
    script = (f'pid=$(systemctl show -p MainPID --value {unit}); test "$pid" -gt 0; '
              'sha256sum "/proc/$pid/exe" | cut -d" " -f1')
    done = run.fleet.sh(node, script, timeout=30, read=True)
    value = done.stdout.strip()
    return value if done.returncode == 0 and SHA256.fullmatch(value) else None


def _convergence(run, head):
    try:
        runtime_version = (RUNTIME / 'VERSION').read_text()
        agent_version = (AGENT_RUNTIME / 'VERSION').read_text()
        gateway_bin = sha256_path(RUNTIME / 'bin' / 'orbit-gateway')
        agent_bin = sha256_path(AGENT_RUNTIME / 'bin' / 'orbit-agent')
    except OSError as error:
        raise steps.Infra(f'relay_seed: the clone runtime cannot be read: {error.strerror}') from error
    running = {'gateway': _running_exe(run, 'gateway', 'orbit-gateway.service'),
               'app-dev': _running_exe(run, 'app-dev', 'orbit-agent.service'),
               'app-prod': _running_exe(run, 'app-prod', 'orbit-agent.service')}
    facts = {'head': head, 'runtime_commit': version_commit(runtime_version),
             'agent_commit': version_commit(agent_version), 'gateway_bin': gateway_bin, 'agent_bin': agent_bin,
             'running': running}
    return convergence_problems(head, runtime_version, agent_version, gateway_bin, agent_bin, running), facts


# The Incus project of one container on app-dev; prints nothing unless exactly one project holds it.
FIND_PROJECT = (
    'set -eu; incus list --all-projects --format json | python3 -I -c '
    '\'import json,sys; r=[i["project"] for i in json.load(sys.stdin) if i["name"]==sys.argv[1]]; '
    'print(r[0] if len(r)==1 else "")\' "$1"'
)


def _project(run, container):
    """The Incus project of `container` on app-dev; refuses none or several."""
    done = run.fleet.sh(NODE, shlex.join(['bash', '-c', FIND_PROJECT, '_', container]), timeout=30, read=True)
    project = done.stdout.strip()
    if done.returncode or not re.fullmatch(r'[A-Za-z0-9_-]{1,63}', project):
        raise steps.Infra(f'relay_seed: container {container} is in no single Incus project')
    return project


def _in_container(run, project, container, script, *args, timeout=120, read=True):
    argv = ['incus', 'exec', '--project', project, container, '--', 'sh', '-c', script, 'sh', *args]
    return run.fleet.sh(NODE, shlex.join(argv), timeout=timeout, read=read)


def _station_facts(run, project, container, version):
    """(tree entries, current link, running Station exe SHA-256 or None, ask rule SHA-256 or None) in a container."""
    listed = _in_container(run, project, container, LIST_TREE, f'/opt/conn-server/{version}')
    if listed.returncode:
        raise steps.Infra(f'relay_seed: the Station tree of {container} cannot be listed')
    try:
        entries = listing_tree(listed.stdout)
    except ValueError as error:
        raise steps.Infra(f'relay_seed: {error}') from error
    probe = _in_container(run, project, container, (
        'readlink /opt/conn-server/current; '
        'pid=$(systemctl show -p MainPID --value conn-server.service); '
        'if [ "$pid" -gt 0 ]; then sha256sum "/proc/$pid/exe" | cut -d" " -f1; else echo none; fi; '
        f'if [ -f {ASK_PATH} ]; then sha256sum {ASK_PATH} | cut -d" " -f1; else echo none; fi'))
    lines = probe.stdout.split('\n')
    if probe.returncode or len(lines) < 3:
        raise steps.Infra(f'relay_seed: the Station of {container} cannot be read')
    station = lines[1].strip() if SHA256.fullmatch(lines[1].strip()) else None
    ask = lines[2].strip() if SHA256.fullmatch(lines[2].strip()) else None
    return entries, lines[0].strip(), station, ask


# In the source default, as root: the staged release replaces the pinned folder the agent's install keeps, exactly as
# that install lays it out (top folder stripped, owned by root, no group or other write), and the ask rule goes in.
INSTALL = r'''
set -eu
v=$1 want=$2 rule=$3
archive=/opt/conn-server/.proof-stage.tar.gz stage=/opt/conn-server/.proof-stage
test "$(sha256sum "$archive" | cut -d' ' -f1)" = "$want"
systemctl stop conn-server.service
rm -rf "$stage"
mkdir -p "$stage"
tar -xzf "$archive" -C "$stage" --strip-components=1 --no-same-owner
rm -f "$archive"
test -x "$stage/conn-server"
test -f "$stage/sdk-host/index.mjs"
chmod -R go-w "$stage"
rm -rf "/opt/conn-server/$v"
mv -T "$stage" "/opt/conn-server/$v"
ln -sfn -- "$v" /opt/conn-server/current.new
mv -T /opt/conn-server/current.new /opt/conn-server/current
mkdir -p /etc/claude-code
printf '%s' "$rule" > /etc/claude-code/managed-settings.json
chmod 0644 /etc/claude-code/managed-settings.json
sync
'''.strip()

# On app-dev: a snapshot of the source default, copied without its devices, exported and uploaded as Orbit moves a
# default. The copy, the snapshot and the export go when the script ends, whatever happens.
EXPORT = r'''
set -eu
umask 077
project=$1 source=$2 stage=$3 url=$4 snapshot=$5
work=$(mktemp -d /var/tmp/orbit-proof-relay-seed.XXXXXX)
trap 'incus --project "$project" delete --force "$stage" >/dev/null 2>&1 || true; incus --project "$project" snapshot delete "$source" "$snapshot" >/dev/null 2>&1 || true; rm -rf "$work"' EXIT
incus --project "$project" snapshot create "$source" "$snapshot" >&2
incus --project "$project" copy "$source/$snapshot" "$stage" >&2
devices=$(incus --project "$project" config device list "$stage")
if ! printf '%s\n' "$devices" | grep -qx root; then
  incus --project "$project" config device override "$stage" root >&2
fi
for device in $devices; do
  if [ "$device" != root ]; then
    incus --project "$project" config device remove "$stage" "$device" >&2
  fi
done
incus --project "$project" export "$stage" "$work/seed.tar.zst" --instance-only --compression zstd >&2
sha256sum "$work/seed.tar.zst" | cut -d' ' -f1
curl --silent --show-error --noproxy '*' --header 'Content-Type: application/octet-stream' \
  --request POST --upload-file "$work/seed.tar.zst" --write-out '\n%{http_code}' "$url"
'''.strip()


def _push_to_node(run, source, dest):
    if run.fleet.outer_clone:
        raise steps.Infra('relay_seed: the runner must run inside the fan-out clone')
    guest = run.fleet.nodes[NODE]['instance']
    argv = run.fleet._incus_cmd('file', 'push', '--create-dirs', '--mode=0600', str(source), f'{guest}{dest}')
    done = subprocess.run(argv, capture_output=True, text=True, timeout=300, stdin=subprocess.DEVNULL)
    if done.returncode:
        raise steps.Infra(f'relay_seed: push to {NODE}: {done.stderr.strip()[-160:]}')


# ---- steps -------------------------------------------------------------------------------------------------------

@registry.step('relay_seed', ('setup',), {'relay'}, {'type', 'root'}, lock='global',
               binds=lambda args: (f"{args['relay']}.seed",))
def relay_seed(run, args):
    """Check that the Hub, the Technician and the staged Station are HEAD's, and make a seed archive whose default
    runs that Station with the proof's ask rule. `${<relay>.seed}` is for `instance_fixture`'s `seed_archive`."""
    state = rr._state(run, args['relay'])
    head = _head()
    problems, facts = _convergence(run, head)
    if problems:
        raise steps.Infra('relay_seed: ' + '; '.join(problems))
    try:
        files = {path.name: (path if TARBALL.fullmatch(path.name) else path.read_bytes())
                 for path in STAGE.iterdir() if path.is_file()}
    except OSError as error:
        raise steps.Infra(f'relay_seed: the stage {STAGE} cannot be read: {error.strerror}') from error
    problems, name = stage_problems(files, head)
    if problems:
        raise steps.Infra('relay_seed: ' + '; '.join(problems))
    tarball = files[name]
    tarball_sha = sha256_path(tarball)
    try:
        entries, top = tarball_tree(tarball)
        version = pinned_conn_version(CORE_YAML.read_text())
    except (ValueError, OSError, tarfile.TarError) as error:
        raise steps.Infra(f'relay_seed: {error}') from error
    seed = {'commit': head, 'release': name, 'top': top, 'tarball_sha256': tarball_sha,
            'tree_sha256': tree_digest(entries), 'files': len(entries), 'station_sha256': entries['./conn-server'][2:],
            'pinned_version': version, 'ask_sha256': sha256_bytes(ASK_RULE.encode())}
    state['seed'] = {**seed, 'entries': entries}

    # The source default, through the API, as the proof's own Project and default are made.
    source = 'relay-seed'
    before = len(run.background)
    found = steps.project_fixture(run, {'as': source, 'type': args.get('type', 'laravel-app'),
                                        'root': args.get('root', 'public')})
    if found:
        return [f'relay_seed: {problem}' for problem in found]
    slug = run.names[f'{source}.slug']
    # Only a 201 registers ProjectCleanup. Never modify or remove a Project returned as an idempotent retry.
    owned = [item for item in run.background[before:] if isinstance(item, steps.ProjectCleanup)
             and item.project == slug]
    if len(owned) != 1:
        raise steps.Infra('relay_seed: the source Project was not freshly created')
    found = steps.instance_fixture(run, {'as': f'{source}_def', 'project': slug, 'node': NODE, 'name': 'default'})
    if found:
        return [f'relay_seed: {problem}' for problem in found]
    container = run.names[f'{source}_def.container']
    project = _project(run, container)

    run.background.append(fleet_module.Background(run.fleet, NODE, f'rm -rf {GUEST_FOLDER}'))
    _push_to_node(run, tarball, f'{GUEST_FOLDER}/station.tar.gz')
    pushed = run.fleet.sh(NODE, shlex.join(['incus', 'file', 'push', '--project', project, '--mode=0600',
                                            f'{GUEST_FOLDER}/station.tar.gz',
                                            f'{container}/opt/conn-server/.proof-stage.tar.gz']), timeout=300)
    if pushed.returncode:
        raise steps.Infra(f'relay_seed: push into {container}: {pushed.stderr.strip()[-160:]}')
    installed = _in_container(run, project, container, INSTALL, version, tarball_sha, ASK_RULE, timeout=300,
                              read=False)
    if installed.returncode:
        raise steps.Infra(f'relay_seed: the Station could not be put in {container}: {installed.stderr.strip()[-200:]}')
    got, link, _, ask = _station_facts(run, project, container, version)
    problems = tree_problems(container, got, entries)
    if link != version:
        problems.append(f'{container}: current links {link!r}, not {version}')
    if ask != seed['ask_sha256']:
        problems.append(f'{container}: the ask rule is not the proof rule')
    if problems:
        raise steps.Infra('relay_seed: ' + '; '.join(problems))

    stage = f'orbit-proof-relay-seed-{os.urandom(3).hex()}'
    exported = run.fleet.sh(NODE, shlex.join(['bash', '-c', EXPORT, 'relay-seed', project, container, stage,
                                              run.fleet.gateway_url + '/api/v1/seed-archives', SNAPSHOT]),
                            timeout=1200)
    if exported.returncode:
        raise steps.Infra(f'relay_seed: export or upload failed: {exported.stderr.strip()[-300:]}')
    local_sha, _, rest = exported.stdout.partition('\n')
    body, _, status = rest.rpartition('\n')
    try:
        reply = {'status': int(status), 'body': json.loads(body)}
    except ValueError as error:
        raise steps.Infra('relay_seed: the seed upload answered no JSON') from error
    data = (reply['body'] or {}).get('data') if isinstance(reply['body'], dict) else None
    if reply['status'] != 201 or not isinstance(data, dict) or data.get('sha256') != local_sha.strip():
        raise steps.Infra(f'relay_seed: POST /seed-archives answered {reply["status"]} without the exported digest')
    # Orbit allows only one Project per repository. Keep cleanup registered until both deletes succeed.
    owned[0].finish(steps.CLEANUP_SECONDS)
    run.background.remove(owned[0])
    run.names[f"{args['relay']}.seed"] = data
    rr._evidence(run, 'relay-seed', {**seed, 'convergence': facts, 'source': container, 'archive': data})
    return []


@registry.step('relay_verify', ('setup', 'act', 'expect'), {'relay', 'instance'}, lock='read')
def relay_verify(run, args):
    """The Hub and the Technician still run HEAD's build, and the Instance runs the staged Station with the ask rule."""
    state = rr._state(run, args['relay'])
    seed = state.get('seed')
    if not seed:
        raise steps.Infra('relay_verify: no relay_seed ran in this case')
    instance = int(args['instance'])
    problems, facts = _convergence(run, seed['commit'])
    if _head() != seed['commit']:
        problems.append('the checkout moved since relay_seed')
    container = rr._container(run, state, instance)
    project = _project(run, container)
    entries, link, station, ask = _station_facts(run, project, container, seed['pinned_version'])
    problems += tree_problems(f'Instance {instance}', entries, seed['entries'])
    if link != seed['pinned_version']:
        problems.append(f'Instance {instance}: current links {link!r}, not {seed["pinned_version"]}')
    if station != seed['station_sha256']:
        problems.append(f'Instance {instance}: the running Station is not the staged conn-server')
    if ask != seed['ask_sha256']:
        problems.append(f'Instance {instance}: the ask rule is not the proof rule')
    rr._evidence(run, 'relay-verify', {
        'instance': instance, 'container': container, 'commit': seed['commit'], 'convergence': facts,
        'tree_sha256': tree_digest(entries), 'want_tree_sha256': seed['tree_sha256'], 'current': link,
        'station_sha256': station, 'ask_sha256': ask, 'problems': problems})
    return problems
