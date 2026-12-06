"""Process start/stop and Node-timer Schedule enable through the signed executor and through Swamp, read back on the Node."""
import json
import time
from pathlib import Path

from clone_lifecycle import (
    ENGINE_UNIT,
    EXECUTOR,
    EXECUTOR_UNIT,
    TERMINAL,
    CloneLane,
    require,
    wait_for,
)

IMAGE = 'busybox:1.37'
SHOW = ('ActiveState', 'SubState', 'UnitFileState', 'LoadState')


class ProcessLane(CloneLane):
    """Disposable Processes and Schedules on app-dev. Every fixture is created by this lane and removed by it; nothing that existed
    before the case is touched."""
    KINDS = ('process.start', 'process.stop', 'schedule.enable')
    # A unit's start and stop and a Node timer compose the host family's strict systemd.unit.ensure; a container's start and stop
    # the docker family's parity docker.container.ensure. The process family stays enabled, as app-dev's enabled file names it,
    # and holds no action. The family lines of the executor's `enabled` file.
    FAMILY, PRESENT, ABSENT = 'host\nprocess\ndocker', 'systemd.unit.ensure', 'systemd.unit.read'
    ALSO = ('docker.container.ensure',)
    # The Process lanes remove no Instance on the engine: they keep their own families.
    REMOVAL = ''
    # The process family's actions, deleted with ADR 0271 row 5: an executor with the family enabled reports none of them.
    DELETED = ('process.ensure_state', 'process.read_instance', 'process.restart', 'schedule.ensure_timer')
    UNIT_ACTION, CONTAINER_ACTION = 'systemd.unit.ensure', 'docker.container.ensure'
    # The inputs a family's acts in these lanes need, by the family line that enables them: a container's start or stop needs the
    # docker family's parity input, without which the whole Operation would go to Swamp. A lane that enables no docker family,
    # such as the restart and production lanes, needs none of them.
    FAMILY_FEATURES = {'docker': ('docker.container.parity',)}

    def __init__(self, run, fleet_contract):
        super().__init__(run, fleet_contract)
        self.prefix = 'proof-proc-' + self.prefix.rsplit('-', 1)[1]
        self.processes = {}
        self.schedules = {}
        self.instances = {}
        self.project = None
        self.timings = {}

    def setup(self):
        before = {'processes': self.db('SELECT count(*) AS n FROM processes')[0]['n'],
                  'schedules': self.db('SELECT count(*) AS n FROM schedules')[0]['n']}
        self.identify()
        self.record('start-state', before)

    # Reads -------------------------------------------------------------------------------------------------------------------

    def journal(self, operation):
        """The executor journal's records of the Operation, each `open` record with the order input the Node ran, so a case can
        show the exact primitive order."""
        code = '''import json, sys
found = []
for line in open('/var/lib/orbit/executor/journal'):
    try:
        row = json.loads(line)
    except ValueError:
        continue
    if str(row.get('operation', '')).startswith(sys.argv[1] + ':'):
        found.append({key: row.get(key) for key in ('record', 'operation', 'action', 'target', 'at_ms')}
                     | {'outcome': {key: row.get('outcome', {}).get(key) for key in ('status', 'code')}}
                     | ({'input': row.get('input')} if row.get('record') == 'open' else {}))
print(json.dumps(found))'''
        return json.loads(self.guest(self.node, 'python3', '-c', code, str(operation)))

    def strict_order(self, summary, expected, name, action=None):
        """The Node ran exactly one order, the strict systemd.unit.ensure (or `action`) with `expected` as its input, and no process
        action."""
        action = action or self.UNIT_ACTION
        opened = [item for item in summary['journal'] if item['record'] == 'open']
        require(len(opened) == 1 and opened[0]['action'] == action and opened[0].get('input') == expected
                and all(item['action'] == action for item in summary['journal']), f'{name}: Node order {summary["journal"]}')

    def container_order(self, name, verb):
        """The parity docker.container.ensure input the Gateway sends for a container's start or stop."""
        return {'parity': True, 'name': self.processes[name]['unit'], 'state': 'running' if verb == 'start' else 'stopped', 'image': IMAGE,
                'timeout_seconds': 20}

    def features(self):
        """The inputs the executor must report while this lane's families are on."""
        return tuple(feature for family in self.FAMILY.split('\n') for feature in self.FAMILY_FEATURES.get(family, ()))

    def set_capability(self, enabled):
        live = super().set_capability(enabled)
        if enabled:
            missing = [feature for feature in self.features() if feature not in live.get('features', [])]
            require(not missing, f'executor did not report {missing}: {live.get("features")}')
            kept = [action for action in self.DELETED if action in live['actions']]
            require(not kept, f'executor still reports the deleted {kept}')
        return live

    def cli(self, *args, timeout=150):
        return self.run.fleet.cli([str(arg) for arg in args], timeout=timeout)

    def unit(self, name, node=None):
        shown = self.guest(node or self.node, 'systemctl', 'show', '-p', ','.join(SHOW), name)
        return dict(line.split('=', 1) for line in shown.splitlines() if '=' in line)

    def timer(self, name):
        shown = self.guest(self.node, 'systemctl', 'show', '-p', 'ActiveState,UnitFileState,NextElapseUSecRealtime,LoadState', name)
        return dict(line.split('=', 1) for line in shown.splitlines() if '=' in line)

    def container(self, name):
        found = self.guest(self.node, 'docker', 'container', 'inspect', '--format', '{{json .State.Status}} {{json .Config.Image}} {{json .Name}}', name)
        status, image, named = (json.loads(part) for part in found.split(' '))
        return {'status': status, 'image': image, 'name': named.lstrip('/')}

    def process_row(self, process):
        rows = self.db(f'SELECT id,name,runtime,desired_state,status,failed_step,error_code FROM processes WHERE id={process}')
        return rows[0] if rows else None

    def schedule_row(self, schedule):
        rows = self.db(f"SELECT id,name,trigger,desired_timer_state,status,failed_step,error_code FROM schedules WHERE id='{schedule}'")
        return rows[0] if rows else None

    def native_artifacts(self, schedule, workflow):
        """Whether a native Schedule's own artifacts exist: its Swamp workflow file and command copy, and serve's trigger state."""
        swamp = self.node_checkout + '/swamp'
        paths = {'workflow_file': f'{swamp}/workflows/workflow-schedule-{schedule}.yaml',
                 'command_copy': f'{swamp}/.swamp/secrets/local_encryption/orbit-control-inputs/schedule-command-{schedule}.enc'}
        found = {key: self.guest('gateway', 'sh', '-c', 'if test -e "$1"; then echo 1; fi', 'sh', path) == '1' for key, path in paths.items()}
        state = f'{swamp}/.swamp/_control/schedule-states/{workflow}' if workflow else None
        text = self.guest('gateway', 'sh', '-c', 'if test -e "$1"; then cat "$1"; fi', 'sh', state) if state else ''
        found['trigger'] = {key: value for key, value in json.loads(text).items() if key in ('workflowName', 'cronExpression')} if text else None
        return found

    def state(self, name):
        fixture = self.processes[name]
        live = self.container(fixture['unit']) if fixture['runtime'] == 'docker' else self.unit(fixture['unit'], fixture.get('node'))
        return {'row': self.process_row(fixture['id']), 'node': live}

    def latest(self, kind, target):
        match = f"json_extract(input,'$.id')='{target}'" if kind.startswith('schedule.') else f"target_id='{target}'"
        rows = self.db(f"SELECT id FROM operations WHERE kind='{kind}' AND {match} ORDER BY id DESC LIMIT 1")
        return int(rows[0]['id']) if rows else 0

    # Fixtures ----------------------------------------------------------------------------------------------------------------

    def host_instance(self, name):
        """A host (non-container) app-dev Instance with its own Git checkout: the owner a retained Node timer has. Its Project comes
        from the public API; its row is a fixture (see the guest helper), as Orbit makes no new host Instance."""
        # One disposable Project holds every host Instance of the case: a sibling Instance shares it.
        if self.project is None:
            code, project, error = self.api('POST', 'projects', {'slug': self.prefix, 'type': 'laravel-package',
                                                                 'repository_url': 'https://github.com/laravel/prompts.git', 'default_branch': 'main', 'root': '.'})
            require(code == 201, f'disposable project admission: HTTP {code} {error}')
            self.project = int(project['id'])
        label = f'{self.prefix}-{name}'
        path = '/home/orbit/' + label
        self.guest(self.node, 'sh', '-c', 'test ! -e "$1"', 'sh', path)
        self.guest(self.node, 'runuser', '-u', 'orbit', '--', 'sh', '-eu', '-c',
                   'mkdir "$1"; cd "$1"; git init -q -b main; git -c user.email=proof@example.invalid -c user.name=proof commit -q --allow-empty -m proof', 'sh', path)
        instance = int(self.helper('host-instance', self.project, self.node_id, label, path)['instance'])
        self.instances[name] = instance
        self.host_paths = getattr(self, 'host_paths', []) + [(instance, label, path)]
        self.record(f'fixture-{name}', {'project': self.project, 'instance': instance, 'checkout': path})

    def process(self, name, runtime='systemd', start=False, instance=None, node=None):
        """A host Process on app-dev (or on `node`), created through Swamp's process:create. Its Node unit or container is read back
        before use."""
        require(name not in self.processes, 'one fixture per name')
        owner = '--node=' + str(self.run.fleet.nodes[node or self.node]['node_id']) if instance is None else '--instance=' + str(self.instances.get(instance, instance))
        args = ['process:create', f'{self.prefix}-{name}', owner, '--runtime=' + runtime, '--idempotency-key=' + self.prefix + '-create-' + name]
        if runtime == 'docker':
            args += ['--image=' + IMAGE, '--command=sleep', '--command=infinity']
        elif name == 'horizon':
            # The shape GatewayHorizon::runs recognises: a Node host unit running `artisan horizon`, whose stop waits for its drain.
            args += ['--command=/usr/bin/php', '--command=artisan', '--command=horizon']
        else:
            args += ['--command=/bin/sleep', '--command=infinity']
        if start:
            args.append('--start')
        # The name must be free before the create, and the create must say it made a new Process: a reconcile of an existing row
        # also succeeds, and the lane never adopts (and so never removes) a Process it did not make.
        require(not self.db(f"SELECT id FROM processes WHERE name='{self.prefix}-{name}'"), f'Process name {self.prefix}-{name} is already taken')
        created = self.cli(*args, timeout=300)
        reply = created['json'] or {}
        require(created['rc'] == 0 and reply.get('kind') == 'process.create' and reply.get('status') == 'succeeded'
                and (reply.get('input') or {}).get('created') is True, f'process:create {name}: exit {created["rc"]}, not a new Process')
        process, operation, unit = int(reply['target_id']), int(reply['id']), reply['input']['name']
        rows = self.db(f"SELECT id FROM processes WHERE name='{self.prefix}-{name}'")
        require([int(row['id']) for row in rows] == [process], f'process:create {name} did not record exactly its own Process')
        self.processes[name] = {'id': process, 'runtime': runtime, 'unit': unit, 'container': isinstance(instance, int), 'node': node or self.node,
                               'instance': instance}
        state = {'row': self.process_row(process)} if isinstance(instance, int) else self.state(name)
        self.record(f'fixture-{name}', {'process': process, 'unit': unit, 'create_operation': operation, **state})
        return process

    def schedule(self, name, calendar, retained=False, instance=None):
        owner = '--node=' + str(self.node_id) if instance is None else '--instance=' + str(self.instances[instance])
        args = ['schedule:create', f'{self.prefix}-{name}', owner, '--calendar=' + calendar,
                '--command=/bin/true', '--no-start', '--idempotency-key=' + self.prefix + '-create-' + name]
        require(not self.db(f"SELECT id FROM schedules WHERE name='{self.prefix}-{name}'"), f'Schedule name {self.prefix}-{name} is already taken')
        created = self.cli(*args, timeout=300)
        reply = created['json'] or {}
        require(created['rc'] == 0 and reply.get('kind') == 'schedule.create' and (reply.get('input') or {}).get('created') is True,
                f'schedule:create {name}: exit {created["rc"]}, not a new Schedule')
        rows = self.db(f"SELECT id,trigger,swamp_workflow_id FROM schedules WHERE name='{self.prefix}-{name}'")
        require([row['id'] for row in rows] == [reply['input']['id']], f'schedule:create {name} did not record exactly its own Schedule')
        self.schedules[name] = {'id': rows[0]['id'], 'trigger': rows[0]['trigger'], 'unit': f'orbit-schedule-{rows[0]["id"]}.timer', 'instance': instance,
                                'workflow': rows[0]['swamp_workflow_id'], 'calendar': calendar, 'native': self.native_artifacts(rows[0]['id'], rows[0]['swamp_workflow_id'])}
        require(all(self.schedules[name]['native'][key] for key in ('workflow_file', 'command_copy')),
                f'schedule:create {name} did not publish its own native workflow and command copy')
        if retained:
            # Fixture only: the public schedule:create makes a native cron Schedule; a host Node timer is a retained row (a systemd
            # calendar instantiated from a Project definition before ADR 0244). The lane turns its own new row into one and writes its
            # disabled timer pair on the Node, after checking both names are free there.
            unit = self.schedules[name]['unit']
            base = '/etc/systemd/system/' + unit[:-len('.timer')]
            self.guest(self.node, 'sh', '-c', 'test ! -e "$1.timer" && test ! -e "$1.service"', 'sh', base)
            self.put(self.node, base + '.service', '[Service]\nType=oneshot\nExecStart=/bin/true\n')
            self.put(self.node, base + '.timer', f'[Timer]\nOnCalendar={calendar}\n\n[Install]\nWantedBy=timers.target\n')
            self.systemctl(self.node, 'daemon-reload')
            self.guest('gateway', 'runuser', '-u', 'orbit', '--', 'sqlite3', '-cmd', '.timeout 3000', '/home/orbit/.orbit/gateway.sqlite',
                       f"UPDATE schedules SET trigger='node' WHERE id='{rows[0]['id']}'")
            self.schedules[name].update(trigger='node', files=[base + '.timer', base + '.service'])
        self.record(f'fixture-{name}', {**self.schedules[name], 'row': self.schedule_row(rows[0]['id'])})
        return rows[0]['id']

    # Acts --------------------------------------------------------------------------------------------------------------------

    def control(self, name, verb, via, key, expect='succeeded'):
        """One process:start or process:stop through the public CLI; asserts the engine or Swamp path by its recorded steps."""
        fixture = self.processes[name]
        advertised = self.set_capability(via == 'engine')
        started = time.monotonic()
        answer = self.cli(f'process:{verb}', fixture['id'], '--idempotency-key=' + self.prefix + '-' + key)
        elapsed = round((time.monotonic() - started) * 1000)
        operation = self.latest(f'process.{verb}', fixture['id'])
        terminal = self.terminal(operation, expect=expect)
        summary = self.operation(operation, via)
        state = self.state(name)
        self.record(f'{key}', {'cli': {'rc': answer['rc'], 'secs': answer['secs']}, 'advertised_version': advertised['version'],
                               'operation': summary, 'public': {k: terminal.get(k) for k in ('status', 'error_code', 'result')},
                               'state': state, 'request_through_terminal_ms': elapsed})
        self.timings[key] = elapsed
        return operation, summary, state, answer, {k: terminal.get(k) for k in ('status', 'error_code', 'result')}

    def start_stop(self, name, via, sibling=None, on_demand=False, peer=None):
        """Stop then start one Process and read the exact Node state back after each; a sibling Process and a sibling Instance
        stay as they were."""
        fixture = self.processes[name]
        watched = self.sibling(sibling) if sibling else None
        unseen = self.peer(peer) if peer else None
        results = {}
        for verb in ('stop', 'start'):
            operation, summary, state, answer, public = self.control(name, verb, via, f'{name}-{verb}-{via}')
            require(answer['rc'] == 0, f'process:{verb} {name}: exit {answer["rc"]}')
            node, row = state['node'], state['row']
            if fixture['runtime'] == 'docker':
                live = 'exited' if verb == 'stop' else 'running'
                require(node['status'] == live and node['image'] == IMAGE and node['name'] == fixture['unit'], f'{name}: container did not read back {verb}')
            else:
                live = 'inactive' if verb == 'stop' else 'active'
                boot = 'disabled' if verb == 'stop' or on_demand else 'enabled'
                require((node['ActiveState'], node['SubState'], node['UnitFileState'], node['LoadState'])
                        == (live, 'dead' if verb == 'stop' else 'running', boot, 'loaded'), f'{name}: unit read back {node} after {verb}')
            # The projection Swamp's end writes: the lifecycle stays active, the desired state follows the verb, no failure is left,
            # and the public result names the state the Node read back.
            require((row['status'], row['desired_state'], row['failed_step'], row['error_code']) == ('active', 'stopped' if verb == 'stop' else 'running', None, None)
                    and public['status'] == 'succeeded' and public['error_code'] is None and public['result'] == {'ready': True, 'state': live},
                    f'{name}: Process projection or result after {verb}: {row} {public}')
            if via == 'engine':
                steps = summary['steps']
                action = self.CONTAINER_ACTION if fixture['runtime'] == 'docker' else self.UNIT_ACTION
                require(len(steps) == 1 and steps[0]['action'] == action and steps[0]['status'] == 'done'
                        and steps[0]['target'] == f'{self.node_id}:process-{fixture["id"]}', f'{name}: engine step {steps}')
                require(sum(item['record'] == 'open' for item in summary['journal']) == 1, f'{name}: executor did not run once')
                if fixture['runtime'] == 'docker':
                    self.strict_order(summary, self.container_order(name, verb), f'{name} {verb}', self.CONTAINER_ACTION)
                else:
                    order = {'unit': fixture['unit'], 'enabled': verb == 'start' and not on_demand, 'budget_ms': 20000, 'strict': True,
                             'state': 'running' if verb == 'start' else 'stopped', **({'final_stop': True} if verb == 'stop' else {})}
                    self.strict_order(summary, order, f'{name} {verb}')
            results[verb] = operation
            if sibling:
                seen = self.sibling(sibling)
                require(seen == watched, f'sibling {sibling} changed after {name} {verb}: {watched} -> {seen}')
                self.record(f'{name}-{verb}-{via}-sibling', seen)
            if peer:
                self.unchanged_peer(peer, unseen, f'{name}-{verb}-{via}')
        return results

    def peer(self, name):
        """A distinct sibling Instance as it stands: its row, each of its Processes' rows and unit run (main PID, activation time,
        restarts), and each of its Schedules' rows and timer state. The same snapshot after an act means nothing touched it."""
        instance = self.instances[name]
        row = self.db(f'SELECT id,name,node_id,status,updated_at FROM instances WHERE id={instance}')
        processes = {key: {'row': self.process_row(fixture['id']), 'unit': self.guest(self.node, 'systemctl', 'show', '-p',
                           'ActiveState,SubState,MainPID,ActiveEnterTimestampMonotonic,NRestarts,UnitFileState', fixture['unit'])}
                     for key, fixture in sorted(self.processes.items()) if fixture.get('instance') == name}
        schedules = {key: {'row': self.schedule_row(fixture['id']), 'timer': self.timer(fixture['unit'])}
                     for key, fixture in sorted(self.schedules.items()) if fixture.get('instance') == name}
        require(row and processes and schedules, f'sibling Instance {name} needs its own Process and Schedule: {row} {processes} {schedules}')
        return {'instance': row[0], 'processes': processes, 'schedules': schedules}

    def unchanged_peer(self, name, before, act):
        after = self.peer(name)
        require(after == before, f'sibling Instance {name} changed after {act}: {before} -> {after}')
        self.record(f'peer-{name}-{act}', {'before': before, 'after': after})

    def sibling(self, name):
        """A running sibling unit's identity: the same main PID and activation time mean it ran on without a restart."""
        shown = self.guest(self.node, 'systemctl', 'show', '-p', 'ActiveState,SubState,MainPID,ActiveEnterTimestampMonotonic,NRestarts', self.processes[name]['unit'])
        found = dict(line.split('=', 1) for line in shown.splitlines() if '=' in line)
        require(found['ActiveState'] == 'active' and found['SubState'] == 'running' and int(found['MainPID']) > 0, f'sibling {name} is not running: {found}')
        return found

    def dropped(self, path, key, step, action, target, probe):
        """Admit one engine Operation with its receipt dropped: the Node runs the order, the receipt never reaches the Gateway, and
        `probe` runs while the Operation is outstanding. The engine then resends; the journal answers the second send."""
        self.set_capability(True)
        self.systemctl(self.node, 'kill', '--kill-whom=main', '--signal=STOP', EXECUTOR_UNIT)
        try:
            started = time.monotonic()
            admitted = self.admitted('POST', path, {}, key)
            operation = int(admitted['id'])
            # The order expires seconds after its send: the engine stops and the Node resumes at once, and the fence is probed after.
            wait_for(lambda: (rows := self.steps(operation)) and rows[0]['first_order_expires_ms'] and rows, f'{operation} did not publish', 10, 0.1)
            self.systemctl('gateway', 'stop', ENGINE_UNIT)
            queued = self.helper('pending-order', self.node_id, operation, target, step, action)
            self.systemctl(self.node, 'kill', '--kill-whom=main', '--signal=CONT', EXECUTOR_UNIT)
            dropped = wait_for(lambda: self.helper('drop-receipt', self.node_id, operation, target, step, action),
                               f'{operation} left no receipt to drop', 20)
            require(not dropped.get('kept'), f'{operation}: the Node answered {dropped.get("status")} {dropped.get("code")}, not a success to drop')
            replayed = self.admitted('POST', path, {}, key)
            require(replayed['id'] == operation and replayed['status'] not in TERMINAL and self.steps(operation)[0]['status'] != 'done',
                    f'{operation} ended or moved without its receipt')
            probed = probe()
        finally:
            self.systemctl(self.node, 'kill', '--kill-whom=main', '--signal=CONT', EXECUTOR_UNIT)
            self.systemctl('gateway', 'start', ENGINE_UNIT)
        terminal = self.terminal(operation)
        elapsed = round((time.monotonic() - started) * 1000)
        summary = self.operation(operation, 'engine')
        journal = summary['journal']
        require(summary['steps'][0]['sends'] >= 2 and sum(item['record'] == 'open' for item in journal) == 1
                and [item['outcome']['status'] for item in journal if item['record'] == 'done'] in (['applied'], ['output']),
                f'{operation} did not replay one execution on a second send')
        return operation, {'operation': summary, 'queued_signed_order': queued, 'dropped': dropped, 'probed_while_outstanding': probed,
                           'http_replay': {'id': replayed['id'], 'status': replayed['status']},
                           'public': {k: terminal.get(k) for k in ('status', 'error_code')}, 'request_through_terminal_ms': elapsed}

    def replay(self, name, parent=None, verb='stop'):
        """process:stop (or `verb`) with its receipt dropped: removal and the other verb of the Process, and destroy of its parent
        Instance, are refused with operation.target_busy until the replayed send ends it once."""
        fixture = self.processes[name]
        path = f'processes/{fixture["id"]}'
        instance = self.instances[parent] if parent else None
        docker = fixture['runtime'] == 'docker'
        other = 'start' if verb == 'stop' else 'stop'
        suffix = '' if verb == 'stop' else '-' + verb

        def live():
            # The Node acted before its receipt was dropped: the state reads as the verb left it.
            if docker:
                return self.container(fixture['unit'])['status'] == ('exited' if verb == 'stop' else 'running')
            return found['node']['ActiveState'] == ('inactive' if verb == 'stop' else 'active')

        def probe():
            nonlocal found
            found = {'process_destroy': self.api('DELETE', path, {}, f'replay-remove-{name}{suffix}')[2],
                     f'process_{other}': self.api('POST', f'{path}/{other}', {}, f'replay-{other}-{name}{suffix}')[2],
                     'node': self.container(fixture['unit']) if docker else self.unit(fixture['unit'])}
            if instance:
                found['instance_destroy'] = self.api('DELETE', f'instances/{instance}', {'force': True}, f'replay-parent-{name}')[2]
            require(found['process_destroy'] == found[f'process_{other}'] == 'operation.target_busy' and live()
                    and found.get('instance_destroy', 'operation.target_busy') == 'operation.target_busy', f'{name}: fence while outstanding {found}')
            return found

        found = {}
        action = self.CONTAINER_ACTION if docker else self.UNIT_ACTION
        operation, result = self.dropped(f'{path}/{verb}', f'replay-{verb}-{name}', 'converge', action, f'{self.node_id}:process-{fixture["id"]}', probe)
        if docker:
            self.strict_order(result['operation'], self.container_order(name, verb), f'{name} replayed {verb}', action)
        if instance:
            # After the terminal receipt the parent's destroy is no longer fenced by the Process. The proof's host Instance is a
            # fixture row, so the removal contract refuses it after the fence; the answer is recorded, not a removal.
            after = self.api('DELETE', f'instances/{instance}', {'force': True}, f'replay-parent-after-{name}')
            require(after[2] != 'operation.target_busy', f'{name}: the parent stayed fenced after the stop ended')
            result['instance_destroy_after_terminal'] = {'status': after[0], 'code': after[2]}
        result['state'] = self.state(name)
        row = result['state']['row']
        require(result['public']['status'] == 'succeeded' and (row['status'], row['desired_state'], row['error_code'])
                == ('active', 'stopped' if verb == 'stop' else 'running', None), f'{name}: replayed {verb} projection {result["public"]} {row}')
        self.record(f'replay-{name}{suffix}', result)
        self.timings[f'replay-{verb}-{name}'] = result['request_through_terminal_ms']

    def mismatch(self, name):
        """A container whose image is not the Process's: the parity start starts it, then fails its image read-back, and the public
        answer is the one Swamp records for the same container (`Verify the state`, `operation.native_failed`). The Process's own
        container is renamed aside for the fault and put back after, untouched; a public start then converges."""
        fixture = self.processes[name]
        require(fixture['runtime'] == 'docker', 'the image fault needs a container Process')
        container, aside, wrong = fixture['unit'], fixture['unit'] + '-proof-aside', f'{self.prefix}-wrong:1'
        original = self.container(container)
        require(original['image'] == IMAGE, f'{name}: needs its admitted image first: {original}')
        require(not self.guest(self.node, 'docker', 'container', 'ls', '--all', '--quiet', '--filter', f'name=^/{aside}$'), f'{aside} already exists')
        require(not self.guest(self.node, 'docker', 'image', 'ls', '--quiet', wrong), f'{wrong} already exists')
        self.guest(self.node, 'docker', 'image', 'tag', IMAGE, wrong)
        self.guest(self.node, 'docker', 'container', 'rename', container, aside)
        try:
            self.guest(self.node, 'docker', 'container', 'create', '--name', container, wrong, 'sleep', 'infinity')
            answers = {}
            for via in ('engine', 'swamp'):
                operation, summary, state, answer, public = self.control(name, 'start', via, f'{name}-start-wrong-image-{via}', expect='failed')
                failure = self.db(f"SELECT failed_step, error_code, json_extract(state, '$.native_failure') AS native FROM operations WHERE id={operation}")[0]
                answers[via] = {'operation': operation, 'rc': answer['rc'], 'public': public, 'failed_step': failure['failed_step'],
                                'native_failure': json.loads(failure['native']) if failure['native'] else None, 'steps': summary['steps'],
                                'journal': summary.get('journal'), 'state': state}
                require(answer['rc'] != 0 and public['status'] == 'failed' and public['error_code'] == 'operation.native_failed'
                        and failure['failed_step'] == 'Verify the state' and state['node']['image'] == wrong
                        and state['row']['error_code'] == 'operation.native_failed', f'{name}: {via} start of the wrong image {answers[via]}')
            engine = answers['engine']
            require(len(engine['steps']) == 1 and engine['steps'][0]['action'] == self.CONTAINER_ACTION and engine['steps'][0]['error_code'] == 'docker.image_mismatch'
                    and engine['native_failure'] == {'failed_step': 'Verify the state', 'detail': 'process.ensure_state process.state_mismatch', 'stderr_recorded': False},
                    f'{name}: engine wrong-image failure {engine}')
            self.strict_order(engine, self.container_order(name, 'start'), f'{name} wrong image', self.CONTAINER_ACTION)
            require((answers['engine']['failed_step'], answers['engine']['public']['error_code'], answers['engine']['state']['row']['failed_step'])
                    == (answers['swamp']['failed_step'], answers['swamp']['public']['error_code'], answers['swamp']['state']['row']['failed_step']),
                    f'{name}: engine and Swamp answers differ {answers}')
        finally:
            self.guest(self.node, 'docker', 'container', 'rm', '--force', container)
            self.guest(self.node, 'docker', 'container', 'rename', aside, container)
            self.guest(self.node, 'docker', 'image', 'rm', wrong)
        back = self.container(container)
        require(back == original, f'{name}: its own container changed: {original} -> {back}')
        again, summary, state, answer, public = self.control(name, 'start', 'engine', f'{name}-start-after-wrong-image')
        require(answer['rc'] == 0 and public == {'status': 'succeeded', 'error_code': None, 'result': {'ready': True, 'state': 'running'}}
                and state['node'] == {**original, 'status': 'running'} and state['row']['error_code'] is None, f'{name}: start after the fault {state} {public}')
        self.strict_order(summary, self.container_order(name, 'start'), f'{name} start after the fault', self.CONTAINER_ACTION)
        self.record('wrong-image', {'answers': answers, 'restored': back, 'converged': again, 'state': state})

    def retry(self, name):
        """A start that fails half-applied: the boot policy is enabled, then the start fails on a drop-in whose ExecStartPre exits 1.
        The Node keeps the enabled unit, not running; the Process records the Swamp step's failure. With the drop-in gone, a public
        retry converges."""
        fixture = self.processes[name]
        before = self.unit(fixture['unit'])
        require((before['ActiveState'], before['UnitFileState']) == ('inactive', 'disabled'), f'{name}: retry needs a stopped, disabled unit: {before}')
        directory = f'/etc/systemd/system/{fixture["unit"]}.d'
        # `mkdir` without -p refuses an existing directory, so the fault never touches a drop-in it did not make.
        self.guest(self.node, 'mkdir', directory)
        try:
            self.put(self.node, directory + '/proof-fail.conf', '[Service]\nExecStartPre=/bin/false\n')
            self.systemctl(self.node, 'daemon-reload')
            operation, summary, half, answer, public = self.control(name, 'start', 'engine', f'{name}-start-failed', expect='failed')
            step = summary['steps'][0]
            require(answer['rc'] != 0 and public['error_code'] == 'operation.native_failed' and step['status'] == 'failed'
                    and step['error_code'] == 'unit.apply_failed' and half['node']['UnitFileState'] == 'enabled'
                    and half['node']['ActiveState'] in ('failed', 'inactive') and half['row']['error_code'] == 'operation.native_failed',
                    f'{name}: half-applied start {step} {half}')
        finally:
            self.guest(self.node, 'rm', '-f', directory + '/proof-fail.conf')
            self.guest(self.node, 'rmdir', directory)
            self.systemctl(self.node, 'daemon-reload')
        again, summary, state, answer, public = self.control(name, 'start', 'engine', f'{name}-start-retried')
        row = state['row']
        require(answer['rc'] == 0 and (state['node']['ActiveState'], state['node']['SubState'], state['node']['UnitFileState']) == ('active', 'running', 'enabled')
                and (row['status'], row['desired_state'], row['failed_step'], row['error_code']) == ('active', 'running', None, None)
                and public['result'] == {'ready': True, 'state': 'active'}, f'{name}: retry did not converge {state} {public}')
        self.record('retry', {'failed': operation, 'node_and_process_after_failure': half, 'retried': again, 'state': state})

    def enable(self, name, via, fault=None, peer=None):
        """schedule:enable of a retained Node timer, read back on the Node: enabled, active, a next elapse; a sibling Instance
        stays as it was."""
        fixture = self.schedules[name]
        before = self.timer(fixture['unit'])
        unseen = self.peer(peer) if peer else None
        if fault == 'receipt':
            def probe():
                found = {'schedule_destroy': self.api('DELETE', f'schedules/{fixture["id"]}', {}, f'replay-schedule-remove-{name}')[2]}
                require(found['schedule_destroy'] == 'operation.target_busy', f'{name}: fence while outstanding {found}')
                return found

            operation, result = self.dropped(f'schedules/{fixture["id"]}/activate', f'replay-enable-{name}', 'timer', self.UNIT_ACTION,
                                             f'{self.node_id}:schedule-{fixture["id"]}', probe)
            summary, answer_rc, elapsed = result['operation'], 0, result['request_through_terminal_ms']
        else:
            self.set_capability(via == 'engine')
            started = time.monotonic()
            answer = self.cli('schedule:enable', fixture['id'], '--idempotency-key=' + self.prefix + '-enable-' + name + '-' + via)
            elapsed = round((time.monotonic() - started) * 1000)
            operation = self.latest('schedule.enable', fixture['id'])
            terminal = self.terminal(operation)
            summary, answer_rc = self.operation(operation, via), answer['rc']
            result = {'cli': {'rc': answer['rc'], 'secs': answer['secs']}, 'operation': summary,
                      'public': {k: terminal.get(k) for k in ('status', 'error_code')}, 'request_through_terminal_ms': elapsed}
        after = self.timer(fixture['unit'])
        row = self.schedule_row(fixture['id'])
        require(answer_rc == 0 and (after['ActiveState'], after['UnitFileState'], after['LoadState']) == ('active', 'enabled', 'loaded')
                and after['NextElapseUSecRealtime'] not in ('', '0', 'n/a') and row['status'] == 'active' and row['desired_timer_state'] == 'enabled',
                f'{name}: timer read back {after} {row}')
        if via == 'engine':
            require(len(summary['steps']) == 1 and summary['steps'][0]['action'] == self.UNIT_ACTION and summary['steps'][0]['status'] == 'done'
                    and sum(item['record'] == 'open' for item in summary['journal']) == 1, f'{name}: engine step {summary["steps"]}')
            self.strict_order(summary, {'unit': fixture['unit'], 'enabled': True, 'state': 'running', 'budget_ms': 20000, 'strict': True, 'report': True},
                              f'{name} enable')
        if peer:
            self.unchanged_peer(peer, unseen, f'enable-{name}-{via}' + (f'-{fault}' if fault else ''))
        self.record(f'enable-{name}-{via}' + (f'-{fault}' if fault else ''), {**result, 'before': before, 'after': after, 'row': row})
        self.timings[f'enable-{name}-{via}' + (f'-{fault}' if fault else '')] = elapsed

    def refused(self, name, kind):
        """With the family advertised, a shape outside the signed contract runs wholly on Swamp: no engine step."""
        self.set_capability(True)
        mark = self.db('SELECT coalesce(max(id), 0) AS id FROM operations')[0]['id']
        fixture = self.schedules[name] if kind == 'schedule.enable' else self.processes[name]
        before_trigger = self.native_artifacts(fixture['id'], fixture['workflow'])['trigger'] if kind == 'schedule.enable' else None
        if kind == 'schedule.enable':
            require(self.schedule_row(fixture['id'])['desired_timer_state'] == 'disabled', f'{name}: the cron Schedule is already enabled')
        answer = self.cli(kind.replace('.', ':'), fixture['id'], '--idempotency-key=' + self.prefix + '-refused-' + name + '-' + kind.split('.')[1])
        started = self.db(f'SELECT id, kind FROM operations WHERE id > {mark} ORDER BY id')
        require(len(started) == 1, f'{name}: {kind} started {len(started)} Operations (exit {answer["rc"]})')
        operation = int(started[0]['id'])
        terminal = self.terminal(operation)
        # A native cron Schedule's enable updates its Swamp trigger in the Gateway and starts no workflow run; any other shape runs
        # the Swamp workflow. Neither records an engine step.
        native = kind == 'schedule.enable' and self.schedules[name]['trigger'] == 'swamp'
        if native:
            fixture = self.schedules[name]
            row = self.schedule_row(fixture['id'])
            after = self.native_artifacts(fixture['id'], fixture['workflow'])
            # The enable must set the native trigger: no serve trigger before, one with the Schedule's own cron after.
            require(before_trigger is None and after['trigger'] == {'workflowName': f'schedule-{fixture["id"]}', 'cronExpression': fixture['calendar']}
                    and row['desired_timer_state'] == 'enabled', f'{name}: the native trigger did not change ({before_trigger} -> {after["trigger"]}, {row})')
            fixture['trigger_state_created'] = True
        summary = self.db(f'''SELECT id,kind,status,error_code,json_extract(state,'$.swamp_run_id') AS run FROM operations WHERE id={operation}''')[0] \
            if native else self.operation(operation, 'swamp')
        summary['steps'] = self.steps(operation)
        require(not summary['steps'] and summary['run'] != f'engine-{operation}', f'{name}: {kind} recorded engine work')
        self.record(f'refused-{name}-{kind}', {'trigger_before': before_trigger,
                                         'trigger_after': self.native_artifacts(fixture['id'], fixture['workflow'])['trigger'] if kind == 'schedule.enable' else None, 'kind': kind, 'started_kind': started[0]['kind'], 'cli_rc': answer['rc'], 'operation': summary,
                                         'public': {k: terminal.get(k) for k in ('status', 'error_code')}})

    def compare(self):
        self.record('timing', self.timings)

    # Cleanup -----------------------------------------------------------------------------------------------------------------

    def cleanup(self):
        if not self.installed or self.closed:
            return
        for name, fixture in self.processes.items():
            if self.process_row(fixture['id']) is not None:
                answer = self.cli('process:destroy', fixture['id'], '--yes', '--idempotency-key=' + self.prefix + '-cleanup-' + name, timeout=300)
                require(answer['rc'] == 0, f'cleanup of Process {fixture["id"]}: exit {answer["rc"]}')
        for name, fixture in self.schedules.items():
            if fixture.get('files') and self.schedule_row(fixture['id']) is not None:
                # The retained timer was published as a native Schedule before the fixture turned it into a Node timer: back to its
                # native trigger, so its destroy removes its own Swamp workflow and command copy.
                self.guest('gateway', 'runuser', '-u', 'orbit', '--', 'sqlite3', '-cmd', '.timeout 3000', '/home/orbit/.orbit/gateway.sqlite',
                           f"UPDATE schedules SET trigger='swamp' WHERE id='{fixture['id']}' AND trigger='node'")
            if self.schedule_row(fixture['id']) is not None:
                answer = self.cli('schedule:destroy', fixture['id'], '--yes', '--idempotency-key=' + self.prefix + '-cleanup-' + name, timeout=300)
                require(answer['rc'] == 0, f'cleanup of Schedule {fixture["id"]}: exit {answer["rc"]}')
        absent = {}
        for name, fixture in self.schedules.items():
            if fixture.get('files'):
                # The fixture's own timer was enabled: stop and disable it (its boot link) before its files go, so nothing is left
                # that points at a removed unit.
                self.guest(self.node, 'systemctl', 'disable', '--now', fixture['unit'], timeout=75)
                self.guest(self.node, 'systemctl', 'stop', fixture['unit'][:-len('.timer')] + '.service', timeout=75)
            for path in fixture.get('files', []):
                self.guest(self.node, 'rm', '-f', path)
            if fixture.get('trigger_state_created'):
                self.guest('gateway', 'rm', '-f', f'{self.node_checkout}/swamp/.swamp/_control/schedule-states/{fixture["workflow"]}')
            left = self.native_artifacts(fixture['id'], fixture['workflow'] if fixture.get('trigger_state_created') else None)
            require(not any(left.values()), f'Schedule {name} left native artifacts: {left}')
            absent[name] = left
        self.systemctl(self.node, 'daemon-reload')
        timers = {}
        for name, fixture in self.schedules.items():
            if not fixture.get('files'):
                continue
            unit = fixture['unit']
            # A failed record of a unit that is gone would stay listed; clear it, then require no boot link and a unit that is
            # neither active nor failed.
            self.guest(self.node, 'sh', '-c', 'systemctl reset-failed -- "$1" 2>/dev/null || :', 'sh', unit)
            link = self.guest(self.node, 'sh', '-c', 'if test -e "$1" || test -L "$1"; then echo 1; fi', 'sh', '/etc/systemd/system/timers.target.wants/' + unit)
            shown = self.guest(self.node, 'systemctl', 'show', '-p', 'LoadState,ActiveState', unit)
            found = dict(line.split('=', 1) for line in shown.splitlines() if '=' in line) | {'boot_link': link == '1'}
            require(not found['boot_link'] and found['ActiveState'] == 'inactive' and found['LoadState'] == 'not-found',
                    f'Schedule {name} left its timer on the Node: {found}')
            timers[name] = found
        for instance, label, path in getattr(self, 'host_paths', []):
            removed = self.helper('host-instance-remove', instance, label)
            self.guest(self.node, 'rm', '-rf', '--', path)
            require(removed['removed'] == 1, f'host Instance fixture {instance} was not removed')
        if self.project is not None:
            code, _data, error = self.api('DELETE', f'projects/{self.project}')
            require(code in (200, 204), f'disposable project cleanup: HTTP {code} {error}')
        self.uninstall()
        self.closed = True
        self.record('cleanup', {'native_artifacts_after': absent, 'node_timers_after': timers, 'processes_removed': [f['id'] for f in self.processes.values()],
                                'schedules_removed': [f['id'] for f in self.schedules.values()], 'temporary_services_removed': True})


class ProductionLane(ProcessLane):
    """The non-production limit: the executor runs on app-dev and on app-prod, and both report every unit primitive a Process verb
    composes. A Process on app-dev runs on the engine; one on app-prod, the Node the Gateway's roles place in production, runs
    wholly on Swamp."""
    KINDS = ('process.start', 'process.stop', 'process.restart')
    FAMILY, PRESENT, ABSENT = 'host\nprocess', 'systemd.unit.ensure', 'systemd.unit.read'
    ALSO = ('systemd.unit.read', 'systemd.unit.restart')
    PROD = 'app-prod'
    PROD_IP = '10.45.0.3'
    # What the engine composes each verb of a unit from (ProcessControlEngineFlow): app-prod reports all of it at the verb, so only
    # the Gateway's placement keeps the verb on Swamp, never a missing action or feature.
    VERB_NEEDS = {'process.stop': (('systemd.unit.ensure',), ('systemd.unit.strict', 'systemd.unit.strict_parity')),
                  'process.start': (('systemd.unit.ensure',), ('systemd.unit.strict', 'systemd.unit.strict_parity')),
                  'process.restart': (('systemd.unit.read', 'systemd.unit.restart'), ('systemd.unit.read_replay', 'systemd.unit.restart_parity'))}
    PROD_PATHS = ('/etc/orbit/executor', '/var/lib/orbit/executor', EXECUTOR, '/etc/systemd/system/' + EXECUTOR_UNIT)
    # What the fleet's own enrollment (the converge's tasks/node-executor.yml) leaves on a Node: an executor with all of it is adopted,
    # one with only part of it is refused. The state directory is not part of it, but a lone one still counts as part of an executor.
    PROD_ENROLLED = ('user:orbit-executor-relay', 'path:' + EXECUTOR, 'path:/etc/systemd/system/' + EXECUTOR_UNIT, 'path:/etc/orbit/executor',
                     'path:/etc/orbit/executor/gateway.pub', 'path:/etc/orbit/executor/node', 'path:/etc/orbit/executor/enabled')

    def __init__(self, run, fleet_contract):
        super().__init__(run, fleet_contract)
        self.prod_installed = False
        self.prod_firewall = False
        # True when app-prod already ran the fleet's own executor and the fixture took it (adopt): cleanup gives back its settings
        # through `give_back_executor` and never removes the executor, its relay user or its bus guard.
        self.prod_adopted = False

    def prod_state(self):
        """`(found, missing)`: what app-prod holds of an executor (any of PROD_PATHS, the relay user and the PROD_ENROLLED files), and
        the parts of the fleet's enrollment (PROD_ENROLLED) it lacks."""
        paths = dict.fromkeys((*self.PROD_PATHS, *(item[len('path:'):] for item in self.PROD_ENROLLED if item.startswith('path:'))))
        found = set(self.guest(self.PROD, 'sh', '-c', '''
            if getent passwd orbit-executor-relay >/dev/null; then echo user:orbit-executor-relay; fi
            for path; do if test -e "$path"; then echo "path:$path"; fi; done
        ''', 'sh', *paths).split())
        return found, set(self.PROD_ENROLLED) - found

    def prod_executor(self):
        """The executor this checkout builds, running on app-prod as on app-dev, with the process family enabled. The Gateway's
        record of app-prod keeps its app-prod role; only the Node's own report changes. When the fleet's converge already enrolled an
        executor on app-prod (every managed Linux Node runs the host family), the fixture adopts it as `CloneLane` adopts a bus;
        on a Node without one it installs the same delivery's. A foreign or partial executor is refused."""
        node = self.PROD
        prod_id = int(self.run.fleet.nodes[node]['node_id'])
        roles = [row['role'] for row in self.db(f'SELECT role FROM node_roles WHERE node_id={prod_id} ORDER BY role')]
        require(roles == ['app-prod'], f'{node}: the proof needs the app-prod role alone, found {roles}')
        found, missing = self.prod_state()
        if found:
            require(not missing, f'{node} holds only part of an executor, so the fixture can neither adopt it nor install its own: '
                    f'it has {", ".join(sorted(found))} but lacks {", ".join(sorted(missing))}')
            self.prod_adopt(prod_id, roles)
            return
        self.guest(node, 'sh', '-c', 'if nft list table inet orbit_bus_guard >/dev/null 2>&1; then exit 1; fi')
        settings = self.helper('configuration')
        self.prod_installed = True
        self.guest(node, 'useradd', '--system', '--home-dir=/nonexistent', '--shell=/usr/sbin/nologin', 'orbit-executor-relay')
        # The batch setup installed no executor on app-prod (its roles enabled no family): the fixture installs the same delivery's.
        self.push(node, Path(self.run.fleet.executor['file']), EXECUTOR)
        self.guest(node, 'install', '-d', '/etc/orbit/executor')
        self.put(node, '/etc/systemd/system/' + EXECUTOR_UNIT, settings['executor_unit'])
        for name, content in {'gateway.pub': settings['executor_keys'], 'node': str(prod_id) + '\n', 'nats.json': settings['executor_bus'],
                              'bus-guard.nft': settings['executor_guard'], 'restore-threads': '32\n', 'enabled': self.FAMILY + '\n' + self.FAMILIES}.items():
            self.put(node, '/etc/orbit/executor/' + name, content)
        firewall = self.guest('gateway', 'ufw', 'allow', 'in', 'on', 'orbit', 'from', self.PROD_IP, 'to', self.gateway_address,
                              'port', 4222, 'proto', 'tcp', 'comment', self.prefix + '-prod')
        self.prod_firewall = 'Rule added' in firewall
        require(self.prod_firewall, 'the proof Gateway NATS rule for app-prod was already present')
        self.systemctl(node, 'daemon-reload')
        self.systemctl(node, 'start', EXECUTOR_UNIT)
        self.executor_digests(node)
        self.prod_advertised(prod_id, roles, adopted=False)

    def prod_adopt(self, prod_id, roles):
        """Take the executor the fleet's own enrollment runs on app-prod. It must name app-prod and run the batch setup's delivery. On a
        fleet whose bus the fixture adopted, it must already be on that bus and trust the Gateway's keys; on a fleet the fixture gave its
        bus, it must not be on a bus yet and joins the fixture's as app-dev's executor does. Its settings are kept aside, and cleanup
        puts them back; the executor, its relay user and the fleet's bus guard stay."""
        node = self.PROD
        held = self.guest(node, 'cat', '/etc/orbit/executor/node').strip()
        require(held == str(prod_id), f'{node}: the executor names Node {held or "none"}, not {prod_id}, so it is not the fleet\'s own')
        self.take_executor(node)
        self.prod_adopted = True
        settings = self.helper('configuration')
        files = {}
        if self.adopted:
            self.check_executor(node, prod_id, settings)
        else:
            files = {'gateway.pub': settings['executor_keys'], 'nats.json': settings['executor_bus'], 'bus-guard.nft': settings['executor_guard']}
            firewall = self.guest('gateway', 'ufw', 'allow', 'in', 'on', 'orbit', 'from', self.PROD_IP, 'to', self.gateway_address,
                                  'port', 4222, 'proto', 'tcp', 'comment', self.prefix + '-prod')
            self.prod_firewall = 'Rule added' in firewall
            require(self.prod_firewall, 'the proof Gateway NATS rule for app-prod was already present')
        files['enabled'] = self.FAMILY + '\n' + self.FAMILIES
        for name, content in files.items():
            self.put(node, '/etc/orbit/executor/' + name, content)
        self.guest(node, 'sh', '-c', 'systemctl reset-failed "$1" 2>/dev/null || :', 'sh', EXECUTOR_UNIT)
        self.systemctl(node, 'restart', EXECUTOR_UNIT)
        self.executor_digests(node)
        self.prod_advertised(prod_id, roles, adopted=True)

    def prod_advertised(self, prod_id, roles, adopted):
        """Wait for app-prod to report the unit primitives without the deleted process actions, and record the advertisement."""
        def advertised():
            found = self.helper('capabilities', prod_id)
            actions = found['actions']
            return found if all(action in actions for action in (self.PRESENT, *self.ALSO)) and not any(action in actions for action in self.DELETED) else None

        report = wait_for(advertised, f'{self.PROD}: the executor did not report the unit primitives without the deleted process actions', 30)
        self.record('prod-executor', {'node': prod_id, 'roles': roles, 'adopted': adopted, 'advertisement': report})

    def prod_refused(self, name):
        """process:stop, process:start and process:restart of an app-prod Process while app-prod reports every process action: each
        starts one Operation that runs its Swamp workflow with no engine step, and the Node's unit follows the verb."""
        fixture = self.processes[name]
        require(fixture['node'] == self.PROD, f'{name} is not an app-prod Process')
        prod_id = int(self.run.fleet.nodes[self.PROD]['node_id'])
        found = {}
        for kind, live in (('process.stop', 'inactive'), ('process.start', 'active'), ('process.restart', 'active')):
            report = self.helper('capabilities', prod_id)
            actions, features = report['actions'], report.get('features', [])
            require(all(action in actions for action in (self.PRESENT, *self.ALSO)), f'{self.PROD} stopped reporting the unit primitives: {actions}')
            needed, inputs = self.VERB_NEEDS[kind]
            require(all(action in actions for action in needed) and all(feature in features for feature in inputs),
                    f'{self.PROD} does not report what the engine needs for {kind}: {needed} {inputs} in {report}')
            before = self.unit(fixture['unit'], self.PROD) | {'InvocationID': self.guest(self.PROD, 'systemctl', 'show', '-p', 'InvocationID', '--value', fixture['unit'])}
            self.refused(name, kind)
            operation = self.latest(kind, fixture['id'])
            row = self.db(f"SELECT status, json_extract(state,'$.swamp_run_id') AS run FROM operations WHERE id={operation}")[0]
            after = self.unit(fixture['unit'], self.PROD) | {'InvocationID': self.guest(self.PROD, 'systemctl', 'show', '-p', 'InvocationID', '--value', fixture['unit'])}
            require(row['status'] == 'succeeded' and row['run'] and not row['run'].startswith('engine-') and after['ActiveState'] == live
                    and (kind != 'process.restart' or after['InvocationID'] != before['InvocationID']), f'{name}: {kind} on Swamp {row} {before} -> {after}')
            found[kind] = {'operation': operation, 'swamp_run': row['run'], 'engine_steps': len(self.steps(operation)), 'before': before, 'after': after,
                           'advertised_actions': sorted(a for a in actions if a.startswith('systemd.unit.')),
                           'engine_actions': list(needed), 'engine_features': list(inputs)}
        self.record(f'prod-refused-{name}', found)

    def cleanup(self):
        if self.prod_adopted:
            # The fleet's own executor stays: `uninstall` gives back its settings (app-prod is in `taken`); only the fixture's NATS rule goes.
            if self.prod_firewall:
                self.guest('gateway', 'ufw', '--force', 'delete', 'allow', 'in', 'on', 'orbit', 'from', self.PROD_IP,
                           'to', self.gateway_address, 'port', 4222, 'proto', 'tcp')
                self.prod_firewall = False
            self.prod_adopted = False
        if self.prod_installed:
            self.guest(self.PROD, 'sh', '-c', '''
                systemctl stop orbit-executor.service 2>/dev/null || :
                nft delete table inet orbit_bus_guard 2>/dev/null || :
                rm -rf /etc/orbit/executor /var/lib/orbit/executor /usr/local/libexec/orbit-executor /etc/systemd/system/orbit-executor.service
                userdel orbit-executor-relay 2>/dev/null || :
                systemctl daemon-reload
            ''')
            if self.prod_firewall:
                self.guest('gateway', 'ufw', '--force', 'delete', 'allow', 'in', 'on', 'orbit', 'from', self.PROD_IP,
                           'to', self.gateway_address, 'port', 4222, 'proto', 'tcp')
            self.prod_installed = False
        super().cleanup()
