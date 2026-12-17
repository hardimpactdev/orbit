"""The relay case's own task steps against an offline Gateway that keeps the Tasks extension's rules.

The case `task/relay-requests.cases.yaml` files its task, renames it and starts it. This test loads that case, runs its
real `task_fixture` setup step and then every `api` step on its task in stage order, up to and including the one
`task:start`, through the runner's real step functions. The fake Gateway answers as `crates/ext-tasks` does:

- `task:update` changes a title, brief or mode only in backlog (`409 tasks.not_in_backlog`);
- it moves a task only between backlog and todo (`422 tasks.status_move_refused`), and to todo only with a brief that
  holds its contract sections and deliverables;
- `task:start` takes a task in todo only (`409 tasks.not_ready`), and no start happens on its own: a todo task with
  no start request is never resumed or queued.
"""
import sys
import tempfile
import unittest
from pathlib import Path

RUNNER_DIR = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(RUNNER_DIR))

import runner  # noqa: E402
import spec as spec_module  # noqa: E402
import steps  # noqa: E402

PROOF = RUNNER_DIR.parent
CASE_FILE = PROOF / 'task' / 'relay-requests.cases.yaml'
CASE = 'relay-keeps-every-open-request-across-a-reconnect-and-replay'
CONTRACT = ('**Problem:**', '**Expected outcome:**', '**Guardrails:**')


def refusal(status, code):
    return {'status': status, 'body': {'error': {'code': code, 'message': code}}}


class TasksGateway:
    """The Tasks extension's task routes, offline. `statuses` records every status the task had, in order."""

    def __init__(self):
        self.task = None
        self.ops = []
        self.starts = 0
        self.statuses = []
        self.refusals = []

    def operations(self, limit=200):
        return list(self.ops)

    def view(self):
        return {'data': dict(self.task)}

    def move(self, status):
        self.task['status'] = status
        self.statuses.append(status)

    def operation(self, kind, result):
        op = {'id': f'op-{len(self.ops) + 1}', 'kind': kind, 'status': 'succeeded', 'result': result}
        self.ops.append(op)
        return op

    def api(self, request, timeout=60):
        answer = self.answer(request)
        if answer['status'] >= 400:
            self.refusals.append((request['method'], request['path'], answer['body']['error']['code']))
        return answer

    def answer(self, request):
        method, path, body = request['method'], request['path'], request.get('body') or {}
        if method == 'POST' and path == '/api/v1/tasks':
            if body.get('status', 'backlog') not in ('backlog', 'todo'):
                return refusal(422, 'validation_failed')
            self.task = {'id': 41, 'title': body['title'], 'brief': body['brief'], 'mode': body.get('mode'),
                         'deliverables': body.get('deliverables'), 'status': None, 'instance_id': None,
                         'needs_attention': False, 'attention': None}
            self.move(body.get('status', 'backlog'))
            return {'status': 201, 'body': self.view()}
        if self.task is None or not path.startswith('/api/v1/tasks/41'):
            return refusal(404, 'not_found')
        rest = path[len('/api/v1/tasks/41'):]
        if method == 'GET' and rest == '':
            return {'status': 200, 'body': self.view()}
        if method == 'PATCH' and rest == '':
            current = self.task['status']
            if any(key in body for key in ('title', 'brief', 'mode')) and current != 'backlog':
                return refusal(409, 'tasks.not_in_backlog')
            nxt = body.get('status', current)
            if nxt != current:
                if {current, nxt} != {'backlog', 'todo'}:
                    return refusal(422, 'tasks.status_move_refused')
                if nxt == 'todo' and (not all(part in self.task['brief'] for part in CONTRACT)
                                      or not self.task['deliverables']):
                    return refusal(422, 'tasks.brief_contract')
            for key in ('title', 'brief', 'mode'):
                if key in body:
                    self.task[key] = body[key]
            if nxt != current:
                self.move(nxt)
            return {'status': 200, 'body': self.view()}
        if method == 'POST' and rest == '/start':
            if self.task['status'] != 'todo':
                return refusal(409, 'tasks.not_ready')
            self.starts += 1
            self.task['instance_id'] = 77
            self.move('running')
            op = self.operation('tasks.provision', {'task_id': 41, 'instance_id': 77})
            answer = {'status': 202, 'body': {'data': {'id': op['id'], 'kind': op['kind']}}}
            if request.get('follow'):
                answer['operation'] = op
            return answer
        if method == 'POST' and rest == '/cancel':
            self.move('cancelled')
            op = self.operation('tasks.cancel', {'task_id': 41})
            return {'status': 202, 'body': {'data': {'id': op['id'], 'kind': op['kind']}}, 'operation': op}
        return refusal(404, 'not_found')


def task_steps(case):
    """The case's api steps on its task, in stage order, up to and including its task:start."""
    found = []
    for number, stage in enumerate(case.stages):
        for section, items in (('act', stage.act), ('expect', stage.expect)):
            for index, step in enumerate(items):
                if step.name == 'api' and str(step.args.get('path', '')).startswith('tasks/${task.id}'):
                    found.append((f's{number}.{section}[{index}]', step))
                    if step.args['path'] == 'tasks/${task.id}/start':
                        return found
    raise AssertionError('the case has no task:start')


class RelayTaskFlow(unittest.TestCase):
    def test_the_case_files_renames_and_starts_its_task_once_within_the_task_rules(self):
        loaded = spec_module.load(CASE_FILE, PROOF / 'batches.yaml')
        case = next(case for case in loaded.cases if case.id == CASE)
        gateway = TasksGateway()
        with tempfile.TemporaryDirectory() as evidence:
            run = runner.Run(gateway, loaded, evidence)
            run.names.update({'proj.id': 3})
            fixture = [step for step in case.setup if step.name == 'task_fixture']
            self.assertEqual(len(fixture), 1)
            failures = steps.FUNCTIONS['task_fixture'](run, run.resolve(fixture[0].args))
            self.assertEqual(failures, [], 'the task_fixture')
            for label, step in task_steps(case):
                failures = steps.FUNCTIONS['api'](run, run.resolve(step.args))
                self.assertEqual(failures, [], f'{label} {step.args["method"]} {step.args["path"]}: '
                                                f'refused {gateway.refusals}')
            self.assertEqual(run.names['copy_id'], 77)
            steps.cleanup(run)
        self.assertEqual(gateway.refusals, [])
        self.assertEqual(gateway.starts, 1)
        # Filed in backlog and renamed there, moved to todo by the case, started once, cancelled at cleanup.
        self.assertEqual(gateway.statuses, ['backlog', 'todo', 'running', 'cancelled'])
        self.assertEqual(gateway.task['title'], 'Proof relay requests renamed')

    def test_the_fake_keeps_the_rules_the_old_flow_broke(self):
        gateway = TasksGateway()
        brief = '\n'.join(CONTRACT)
        gateway.api({'method': 'POST', 'path': '/api/v1/tasks',
                     'body': {'title': 't', 'brief': brief, 'status': 'todo', 'deliverables': [{'id': 'd'}]}})
        self.assertEqual(gateway.api({'method': 'PATCH', 'path': '/api/v1/tasks/41', 'body': {'title': 'x'}})['status'],
                         409)
        self.assertEqual(gateway.refusals[-1][2], 'tasks.not_in_backlog')
        self.assertEqual(gateway.api({'method': 'PATCH', 'path': '/api/v1/tasks/41', 'body': {'status': 'backlog'}})
                         ['status'], 200)
        self.assertEqual(gateway.api({'method': 'POST', 'path': '/api/v1/tasks/41/start'})['status'], 409)
        self.assertEqual(gateway.refusals[-1][2], 'tasks.not_ready')
        self.assertEqual(gateway.api({'method': 'PATCH', 'path': '/api/v1/tasks/41', 'body': {'status': 'running'}})
                         ['status'], 422)

    def test_the_fixture_keeps_todo_by_default_and_refuses_other_statuses(self):
        gateway = TasksGateway()
        with tempfile.TemporaryDirectory() as evidence:
            run = runner.Run(gateway, spec_module.load(CASE_FILE, PROOF / 'batches.yaml'), evidence)
            self.assertEqual(steps.FUNCTIONS['task_fixture'](run, {'as': 't', 'project_id': 3}), [])
            self.assertEqual(gateway.task['status'], 'todo')
            with self.assertRaises(steps.Infra):
                steps.FUNCTIONS['task_fixture'](run, {'as': 'u', 'project_id': 3, 'status': 'running'})
            run.background.clear()


if __name__ == '__main__':
    unittest.main()
