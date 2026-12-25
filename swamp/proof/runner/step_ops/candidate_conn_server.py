"""`candidate_conn_server`: run a candidate Conn Server built from the clone's own checkout in task copies.

A task copy gets its Conn Server from the Gateway's promoted release manifest: Hub pins the approved
`conn-server-linux-x86_64` entry to the proof node (`app-dev`), and the agent downloads it, checks its sha256 and size,
installs it under `/opt/orbit-runtime/conn-server/<sha256>/` and records that identity in
`/var/lib/orbit/agent/conn-server.json`. `conn-server.service` in each Instance runs
`/opt/orbit-runtime/conn-server/current/conn-server` from the host's read-only runtime mount. The approved build is a
published release, so it lacks what the checkout's Conn Server adds. This step proves the checkout's Conn Server without
touching the promotion, the manifest, the node's release cache or the agent's install code:

1. It reads the proof node's manifest-backed Conn Server identity (`conn-server.json`: commit, sha256 and size). Without one
   the step fails closed: there is no embedded Conn Server to fall back to, so the Gateway needs a promoted release.
2. It reads the candidate release tarball that the pre-step `tools/release-tarball.mjs` built from
   `conn/apps/server` in the clone (`conn-server` plus its `sdk-host`), checks its sha256 against the sidecar file,
   and refuses the approved archive itself, because that would prove nothing.
3. It copies the tarball to the proof node once, and unpacks it into `/opt/orbit-proof-conn-server/<id>/`.
   There the candidate binary is `conn-server.candidate`, and `conn-server` is a small wrapper that writes the
   Conn Server's `settings.json` into its `--base-dir` when none exists yet (the custom provider instances of the
   case, such as `codex-work` on the codex driver), then runs the candidate.
4. It adds one read-only disk device to the node's `default` Incus profile that mounts that folder over
   `/opt/orbit-runtime/conn-server/<approved sha256>`. Every Instance container on the proof node, the seed and each
   task copy included, then runs the candidate from its first start: the copy does not exist yet when the case sets
   up, and its first turn starts inside `task:start`, so a later install into the copy would race the first turn. The
   agent on the host still sees the approved build in place and keeps it.
5. Its cleanup removes the device again. The fleet reset between batches restores the node as well.

Only the clone's proof node changes. The synthetic provider is `swamp/proof/task/scripted_model.py`.
"""
from pathlib import Path
import hashlib
import json
import os
import re
import shlex

import fleet
import registry
import steps

# Where the proof node's agent records the Conn Server it installed from the Gateway's promoted release manifest.
CONN_SERVER_IDENTITY = '/var/lib/orbit/agent/conn-server.json'
RUNTIME_CONN_SERVERS = '/opt/orbit-runtime/conn-server'
TARBALL_DIR = fleet.CHECKOUT / 'conn' / 'apps' / 'server' / 'target' / 'release-tarball'
TARBALL_ENV = 'ORBIT_PROOF_CONN_SERVER_TARBALL'
ROOT = '/opt/orbit-proof-conn-server'
DEVICE = 'orbit-proof-conn-server'
INCUS_PROJECT = 'orbit-instances'
INSTANCE_ID = re.compile(r'[A-Za-z0-9][A-Za-z0-9_.-]{0,63}')
DRIVERS = ('claudeAgent', 'codex')

SHA256 = re.compile(r'[0-9a-f]{64}')
COMMIT = re.compile(r'[0-9a-f]{40}')

# What `conn-server` is in the proof folder: seed the Conn Server's settings once, then run the candidate beside it.
WRAPPER = """#!/bin/sh
# Orbit proof fixture (swamp candidate_conn_server): seeds the Conn Server's settings, then runs the candidate build.
here=$(dirname "$0")
prev=
base=
for arg in "$@"; do
  if [ "$prev" = --base-dir ]; then base=$arg; fi
  prev=$arg
done
if [ -n "$base" ] && [ -f "$here/settings.seed.json" ] && [ ! -e "$base/settings.json" ]; then
  umask 077
  mkdir -p "$base" && cp "$here/settings.seed.json" "$base/settings.json"
fi
exec "$here/conn-server.candidate" "$@"
"""

# $1 root, $2 tarball sha256, $3 folder, $4 settings seed text (may be empty); the wrapper arrives on stdin.
INSTALL = r'''
set -eu
root=$1
sha=$2
folder=$3
cd "$root"
echo "$sha  $sha.tar.gz" | sha256sum -c --status
rm -rf "$folder.new"
mkdir -p "$folder.new"
tar -xzf "$sha.tar.gz" -C "$folder.new" --strip-components=1 --no-same-owner
test -x "$folder.new/conn-server"
test -f "$folder.new/sdk-host/index.mjs"
mv "$folder.new/conn-server" "$folder.new/conn-server.candidate"
cat > "$folder.new/conn-server"
chmod 755 "$folder.new/conn-server"
if [ -n "$4" ]; then printf '%s\n' "$4" > "$folder.new/settings.seed.json"; fi
chmod -R go-w,a+rX "$folder.new"
rm -rf "$folder"
mv -T "$folder.new" "$folder"
'''.strip()

# $1 Incus project, $2 folder, $3 the approved Conn Server's runtime folder.
ACTIVATE = r'''
set -eu
incus --project "$1" profile device remove default orbit-proof-conn-server >/dev/null 2>&1 || true
incus --project "$1" profile device add default orbit-proof-conn-server disk \
  source="$2" path="$3" readonly=true
'''.strip()


def approved(text):
    """The manifest-backed Conn Server identity `{'commit', 'sha256', 'bytes'}` from the proof node's `conn-server.json`.

    The agent writes that file only after it downloaded, checksummed and activated the Gateway's approved
    `conn-server-linux-x86_64` entry, so it is the proof identity. Anything missing or malformed fails closed.
    """
    try:
        identity = json.loads(text)
    except (TypeError, ValueError):
        identity = None
    if not isinstance(identity, dict):
        raise steps.Infra('candidate_conn_server: the proof node holds no approved Conn Server release '
                          f'({CONN_SERVER_IDENTITY}); promote a release with a conn-server-linux-x86_64 entry first')
    commit, sha256, size = identity.get('commit'), identity.get('sha256'), identity.get('bytes')
    if not (isinstance(commit, str) and COMMIT.fullmatch(commit)
            and isinstance(sha256, str) and SHA256.fullmatch(sha256)
            and type(size) is int and size > 0):
        raise steps.Infra(f'candidate_conn_server: {CONN_SERVER_IDENTITY} is not a verified Conn Server identity')
    return {'commit': commit, 'sha256': sha256, 'bytes': size}


def node_conn_server(run, node):
    """The approved Conn Server the proof node's agent installed, read from its `conn-server.json`."""
    done = run.fleet.sh(node, shlex.join(['cat', '--', CONN_SERVER_IDENTITY]), timeout=30, read=True)
    return approved(done.stdout if done.returncode == 0 else '')


def file_sha256(path):
    digest = hashlib.sha256()
    with open(path, 'rb') as file:
        for chunk in iter(lambda: file.read(1 << 20), b''):
            digest.update(chunk)
    return digest.hexdigest()


def find_tarball(args, environ=os.environ, folder=None):
    """The candidate tarball: the `tarball` argument, `ORBIT_PROOF_CONN_SERVER_TARBALL`, or the only one built by default."""
    named = args.get('tarball') or environ.get(TARBALL_ENV)
    if named:
        path = Path(named)
    else:
        found = sorted((folder or TARBALL_DIR).glob('conn-server-*-linux-x64.tar.gz'))
        if len(found) != 1:
            raise steps.Infra(f'candidate_conn_server: expected one conn-server-*-linux-x64.tar.gz in {folder or TARBALL_DIR}, '
                              f'found {len(found)}: build it first, as the header of swamp/proof/task/model-set.cases.yaml says')
        path = found[0]
    if not path.is_file():
        raise steps.Infra(f'candidate_conn_server: no candidate tarball at {path}')
    return path


def checked_digest(path, pin):
    """The tarball's sha256 once it equals its sidecar and is not the approved archive."""
    sidecar = Path(str(path) + '.sha256')
    if not sidecar.is_file():
        raise steps.Infra(f'candidate_conn_server: {sidecar} is missing; rebuild with tools/release-tarball.mjs')
    named = sidecar.read_text().split()[:1]
    actual = file_sha256(path)
    if named != [actual]:
        raise steps.Infra(f'candidate_conn_server: {path.name} does not match its .sha256 sidecar; rebuild it')
    if actual == pin['sha256']:
        raise steps.Infra('candidate_conn_server: the tarball is the approved release, so it proves nothing about the checkout')
    return actual


def settings_seed(instances):
    """The `settings.json` text for the custom provider instances, or '' when there are none."""
    if not instances:
        return ''
    if not isinstance(instances, dict):
        raise steps.Infra('candidate_conn_server: provider_instances must map an instance ID to {driver}')
    entries = {}
    for name, entry in instances.items():
        if not isinstance(name, str) or not INSTANCE_ID.fullmatch(name):
            raise steps.Infra(f'candidate_conn_server: {name!r} is not a provider instance ID')
        if not isinstance(entry, dict) or set(entry) != {'driver'} or entry['driver'] not in DRIVERS:
            raise steps.Infra(f'candidate_conn_server: instance {name} must be {{driver: one of {", ".join(DRIVERS)}}}')
        entries[name] = {'driver': entry['driver']}
    return json.dumps({'providerInstances': entries}, sort_keys=True, separators=(',', ':'))


def remove_device(project):
    return shlex.join(['bash', '-c',
                       'incus --project "$1" profile device remove default orbit-proof-conn-server >/dev/null 2>&1 || true',
                       'remove', project])


@registry.step(
    'candidate_conn_server',
    ('setup',),
    {'as'},
    {'on', 'tarball', 'provider_instances', 'incus_project'},
    lock='global',
    names_node=True,
    binds=lambda args: (f"{args['as']}.sha256",),
)
def candidate_conn_server(run, args):
    """Mount the candidate Conn Server over the approved one on the proof node; `${as}.sha256` is the tarball's digest."""
    node = args.get('on', 'app-dev')
    project = args.get('incus_project', INCUS_PROJECT)
    if not isinstance(project, str) or not re.fullmatch(r'[a-z][a-z0-9-]{0,62}', project):
        raise steps.Infra('candidate_conn_server: incus_project is not a project name')
    tarball = find_tarball(args)
    pin = node_conn_server(run, node)
    sha = checked_digest(tarball, pin)
    seed = settings_seed(args.get('provider_instances'))
    variant = hashlib.sha256(seed.encode()).hexdigest()[:12] if seed else 'plain'
    folder = f'{ROOT}/{sha[:16]}-{variant}'
    remote = f'{ROOT}/{sha}.tar.gz'
    # Registered first: a step that fails half way still takes its device away.
    run.background.append(fleet.Background(run.fleet, node, remove_device(project)))
    have = run.fleet.sh(node, f'mkdir -p -m 755 {shlex.quote(ROOT)} && test -f {shlex.quote(remote)}', timeout=30)
    if have.returncode:
        try:
            run.fleet.put_file(node, tarball, remote)
        except fleet.FleetError as error:
            raise steps.Infra(f'candidate_conn_server {node}: {error}') from error
    done = run.fleet.sh(node, shlex.join(['bash', '-c', INSTALL, 'install', ROOT, sha, folder, seed]),
                        timeout=300, stdin_text=WRAPPER)
    if done.returncode:
        raise steps.Infra(f'candidate_conn_server {node}: install: {done.stderr.strip()[-240:]}')
    target = f"{RUNTIME_CONN_SERVERS}/{pin['sha256']}"
    done = run.fleet.sh(node, shlex.join(['bash', '-c', ACTIVATE, 'activate', project, folder, target]),
                        timeout=60)
    if done.returncode:
        raise steps.Infra(f'candidate_conn_server {node}: mount: {done.stderr.strip()[-240:]}')
    run.names[f"{args['as']}.sha256"] = sha
    run.evidence_text('candidate-conn-server.json', json.dumps({
        'node': node, 'tarball': tarball.name, 'sha256': sha, 'approved_commit': pin['commit'],
        'approved_sha256': pin['sha256'], 'approved_bytes': pin['bytes'], 'mounted_over': target,
        'folder': folder, 'provider_instances': json.loads(seed or '{}'),
    }, indent=2, sort_keys=True))
    return []
