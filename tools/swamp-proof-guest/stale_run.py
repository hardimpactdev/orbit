"""A task copy's stale run and the Node converge's T3 restart (ORB-6553): a copy whose group has no copy turn open does not hold the
restart on a run that a cancelled, cut or parked turn left open; a run requested after the converge read the copy still defers it."""
import json
import time
from datetime import datetime, timedelta, timezone

from clone_lifecycle import CancelLane, require, wait_for

RESTART_LIST = '/var/lib/orbit/instance-t3-restart.json'
RUN_ID = 'orbit-proof-stale-run'
# Writes one open run into the Conn Server's own store, as agent in the copy: `node - THREAD REQUESTED_AT`. The nested fleet has no AI
# router, so no provider run can start there; the row stands in for the run a cancelled turn leaves open. Its fields are the ones a
# live Conn Server keeps on a run.
STALE_RUN = r"""
const { DatabaseSync } = require("node:sqlite");
const [thread, requestedAt] = process.argv.slice(-2);
const db = new DatabaseSync(process.env.HOME + "/.t3/userdata/engine.sqlite");
const seq = (db.prepare("SELECT coalesce(max(seq), 0) + 1 AS next FROM entities").get().next);
const body = { id: "orbit-proof-stale-run", threadId: thread, status: "running", requestedAt, startedAt: requestedAt, completedAt: null,
    ordinal: 1, queuePosition: null, activeAttemptId: null, checkpointId: null, contextHandoffId: null, modelSelection: null,
    providerInstanceId: null, providerThreadId: null, rootNodeId: null, userMessageId: null };
db.prepare("INSERT OR REPLACE INTO entities (thread_id, kind, id, first_seq, seq, ordinal, body) VALUES (?, 'runs', ?, ?, ?, 1, ?)")
    .run(thread, body.id, seq, seq, JSON.stringify(body));
db.close();
process.stdout.write(JSON.stringify({ written: body.id, requestedAt }));
"""


class StaleRunLane(CancelLane):
    """One task copy, its group with no copy turn open, and `node:converge --full` of its Node with its T3 restart due."""

    def copy(self, name):
        runtime = self.runtime(self.clones[name]['instance'])
        require(runtime and runtime['status'] == 'active' and runtime['t3_port'], f'copy {name} has no T3')
        return runtime['incus_project'], runtime['container_name']

    def in_copy(self, name, *argv, stdin=None):
        project, container = self.copy(name)
        return self.guest(self.node, 'incus', 'exec', '--project', project, container, '--', *argv, stdin=stdin, timeout=75)

    def server_run(self, name):
        """The copy's Conn Server unit's run identity: it changes only when the unit restarts."""
        return self.in_copy(name, 'systemctl', 'show', 't3.service', '--property=InvocationID,ActiveEnterTimestampMonotonic,ActiveState')

    def stale_run(self, name, requested):
        """An open run in the copy's Conn Server, requested `requested` seconds from now (negative: before the converge)."""
        group = self.groups[name]
        open_turns = self.db(f"""SELECT count(*) AS open FROM operations WHERE kind='tasks.copy_turn' AND target_type='task_group'
            AND target_id={group} AND status NOT IN ('succeeded','failed','cancelled','interrupted')""")[0]['open']
        require(open_turns == 0, f'group {group} has a copy turn open')
        at = (datetime.now(timezone.utc) + timedelta(seconds=int(requested))).strftime('%Y-%m-%dT%H:%M:%S.') + '000Z'
        written = json.loads(self.in_copy(name, 'runuser', '-u', 'agent', '--', '/usr/bin/env', '-i', 'HOME=/home/agent',
                                          'PATH=/opt/orbit-runtime/current/bin:/usr/bin:/bin', 'node', '-', 'orbit-proof-thread', at,
                                          stdin=STALE_RUN))
        self.record(f'{name}-run-{"before" if int(requested) < 0 else "after"}', {'group': group, 'open_turns': open_turns, **written})

    def stale_converge(self, name, expect):
        """Put the copy on the Node's T3 restart list, converge the Node in full, and read whether its restart ran or was deferred."""
        require(expect in ('restarted', 'deferred'), 'invalid converge expectation')
        project, container = self.copy(name)
        listed = json.loads(self.guest(self.node, 'sh', '-c', f'cat {RESTART_LIST} 2>/dev/null || echo "[]"') or '[]')
        entry = {'project': project, 'name': container}
        if entry not in listed:
            listed.append(entry)
        self.put(self.node, RESTART_LIST, json.dumps(listed) + '\n')
        before = self.server_run(name)
        result = self.cli('node:converge', str(self.node_id), '--full')
        require(result['rc'] == 0, f'node:converge failed: rc {result["rc"]} {result["stderr"]}')
        operation = self.db("SELECT id, status, json_extract(result, '$.t3_restart_deferred') AS deferred FROM operations "
                            f"WHERE kind='node.converge' AND target_id={self.node_id} ORDER BY id DESC LIMIT 1")[0]
        deferred = json.loads(operation['deferred'] or '[]')
        after = wait_for(lambda: (run := self.server_run(name)) and 'ActiveState=active' in run and run, f'copy {name} T3 is not active', 120, 2)
        pending = json.loads(self.guest(self.node, 'sh', '-c', f'cat {RESTART_LIST} 2>/dev/null || echo "[]"') or '[]')
        evidence = {'operation': operation['id'], 'status': operation['status'], 't3_restart_deferred': deferred, 'restart_list': pending,
                    'server_before': before, 'server_after': after, 'expect': expect, 'at': time.time()}
        self.record(f'{name}-converge-{expect}', evidence)
        held = f'{project}/{container}' in deferred
        if expect == 'restarted':
            require(not held and entry not in pending and before != after,
                    f'node.converge {operation["id"]} deferred the idle copy {container} on its stale run: {deferred}')
        else:
            require(held and entry in pending and before == after,
                    f'node.converge {operation["id"]} restarted copy {container} past a run requested after its read: {deferred}')
