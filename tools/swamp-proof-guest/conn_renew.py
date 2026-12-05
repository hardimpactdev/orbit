"""The fixture of conn:environment:renew's cases: a disposable clone whose create registered its container server with the Gateway,
and the facts a renewal changes (swamp/proof/conn/environment-renew.cases.yaml)."""
import json
import shlex

from clone_lifecycle import CloneLane, ProofFailure, parsed, require

# The folder the Node's Incus keeps an instance's logs in; `record-output` would write an exec's output under its `exec-output`.
INCUS_LOGS = '/var/log/incus'
# The server programs a container runs, as the shared agent folder's `current` link places them, and the home of their store.
PROGRAMS = {'t3': '/opt/orbit-agent/current/agent/bin/t3', 'conn': '/opt/orbit-agent/current/agent/bin/conn-server'}
SERVER_HOME = '/home/agent/.t3'
GATEWAY_LABEL = 'Orbit Gateway'


class RenewLane(CloneLane):
    """A clone lane with one engine clone, `renewed`, made through the product path with Conn on, so its create registered the
    clone's server and the Gateway's first session on it."""

    def setup(self, repository, branch, project_type='laravel-package', root=None):
        self.enable_conn()
        super().setup(repository, branch, project_type, root)
        self.renewed = self.create('renewed', 'engine')['instance']
        found = self.db(f'SELECT environment_id FROM conn_environments WHERE instance_id={int(self.renewed)}')
        require(len(found) == 1, f'the create of Instance {self.renewed} registered no Conn server')
        self.environment = found[0]['environment_id']
        runtime = self.db(f'''SELECT incus_project, container_name, container_server FROM instance_runtimes
            WHERE instance_id={int(self.renewed)}''')
        require(runtime and runtime[0]['container_server'] in PROGRAMS, f'Instance {self.renewed} records no container server')
        self.container = runtime[0]
        self.record('renew-fixture', {'instance': self.renewed, 'environment': self.environment, 'container': self.container})
        return {'env': self.environment, 'instance': self.renewed}

    def facts(self, after=None, cleanup_seconds=0):
        """What a renewal changes, with no session in it: the Gateway's row and whether its stored session works at the server
        (conn-renew-facts.php), the sessions the server lists by label and subject, and the exec output files the Node's Incus keeps
        for the container."""
        request = {'environment': self.environment, 'cleanup_seconds': int(cleanup_seconds)}
        if after:
            request['after'] = after
        command = (f'cd {self.gateway_app} && exec runuser -u orbit -- '
                   + shlex.join(['php', self.node_checkout + '/tools/swamp-proof-guest/conn-renew-facts.php']))
        done = self.run.fleet.sh('gateway', command, timeout=90 + int(cleanup_seconds), stdin_text=json.dumps(request))
        lines = done.stdout.strip().splitlines()
        require(done.returncode == 0 and lines, f'conn-renew-facts failed ({done.returncode})')
        facts = parsed('conn-renew-facts', lines[-1])
        facts['server_sessions'] = self.server_sessions()
        facts['exec_output_files'] = self.exec_output_files()
        self.record('renew-facts', facts)
        return facts

    def server_sessions(self):
        """The sessions the clone's server lists, as the order's account reads its own store: the count of live `Orbit Gateway`
        sessions and their renewal subjects. The list holds no token."""
        program = PROGRAMS[self.container['container_server']]
        listed = parsed('auth session list', self.guest(self.node, 'incus', '--project', self.container['incus_project'], 'exec',
                                                        self.container['container_name'], '--', 'runuser', '-u', 'agent', '--', 'env',
                                                        'HOME=/home/agent', program, 'auth', 'session', 'list', '--json', '--base-dir', SERVER_HOME))
        sessions = listed if isinstance(listed, list) else listed.get('sessions', [])
        gateway = [row for row in sessions if isinstance(row, dict) and row.get('label') == GATEWAY_LABEL
                   and not row.get('revoked') and not row.get('revokedAt')]
        return {'gateway': len(gateway), 'renewal_subjects': sorted(str(row.get('subject')) for row in gateway
                                                                    if str(row.get('subject', '')).startswith('orbit-renew:'))}

    def exec_output_files(self):
        folder = f'{INCUS_LOGS}/{self.container["incus_project"]}_{self.container["container_name"]}/exec-output'
        listed = self.guest(self.node, 'sh', '-c', 'find "$1" -type f 2>/dev/null | wc -l', 'sh', folder)
        return int(listed or 0)


def setup(run, fleet_module, args):
    """The `renew_fixture` step: the lane, its clone, and the names the cases read (`env`, `instance`)."""
    lane = RenewLane(run, fleet_module)
    lane.anonymous_source = True
    run.clone_lane = lane
    try:
        names = lane.setup(**args)
    except ProofFailure as error:
        return [str(error)]
    run.names.update(names)
    return []
