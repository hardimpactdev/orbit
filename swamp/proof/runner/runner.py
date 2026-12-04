#!/usr/bin/env python3
"""The proof runner: `runner plan --file F` prints the batches and cases; `runner case ID --file F` runs one case;
`runner batch BATCH --file F` runs every case of a batch, several at a time.

Format and verdicts: docs/reference/verification-cases. A case ends with one JSON line of at most 1 KB; the receipt goes to
the evidence directory ($PROOF_EVIDENCE). Exit 0 passed, 1 failed, 2 unrun.
"""
import argparse
import concurrent.futures
import datetime
import json
import subprocess
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import fleet as fleet_module
import selection
import spec as spec_module
import steps

BATCHES = Path(__file__).resolve().parents[1] / 'batches.yaml'
LINE_LIMIT = 1000
# A failure message's head, which holds its cause (fleet.failure_output puts an Ansible task failure first).
MESSAGE_LIMIT = 800
SHORT_MESSAGE_LIMIT = 200   # the cut a verdict line falls back to before it drops a message
CALL_LIMIT = 3   # the failed CLI calls a verdict keeps, the first ones


class OperationTimeout(Exception):
    """The CLI of a Node Operation (fleet.NODE_OPERATIONS) stopped waiting; its Operation may still hold the fleet."""


class Run:
    """The state of one case: bound names, the rules the case made, the baseline of `unchanged` and the evidence."""

    def __init__(self, fleet, spec, evidence, target=None, case=None):
        self.fleet, self.spec, self.evidence = fleet, spec, Path(evidence)
        self.target = target or spec.target   # the Node that plays the target of the file for this case
        self.cli_steps = [step for step in spec_module.case_steps(case) if step.name == 'cli'] if case else []
        self.names, self.rules, self.baseline, self.sources = {}, {}, {}, {}
        self.log, self.calls, self.acted, self.timings = [], 0, time.time(), {}
        self.shimmed, self.background = set(), []
        self.role_firewall_faults = set()
        self.failed_calls = []   # steps.failed_call of each CLI call whose expectation failed
        self.operation_wait = 0.0   # the seconds a Node Operation's CLI waited on its copy budget; the case timeout does not count them
        self.evidence.mkdir(parents=True, exist_ok=True)

    def cli(self, args, form='json', node=None):
        timeout = self.fleet.cli_timeout(args)
        started = time.monotonic()
        try:
            result = self.fleet.cli(args, timeout=timeout, form=form, **({'node': node} if node else {}))
        except subprocess.TimeoutExpired as error:
            if fleet_module.node_operation(args):
                raise OperationTimeout(f'{args[0]} CLI timed out after {error.timeout} seconds; Operation may still be running; batch stopped') from error
            raise
        finally:
            if timeout == fleet_module.COPY_OPERATION_SECONDS and fleet_module.node_operation(args):
                self.operation_wait += time.monotonic() - started
        return self.keep(result, 'json' if form == 'json' else 'txt')

    def cli_tty(self, args, script):
        return self.keep(self.fleet.cli_tty(args, script), 'txt')

    def keep(self, result, suffix):
        self.calls += 1
        (self.evidence / f'cli-{self.calls}.{suffix}').write_text(result['stdout'])
        (self.evidence / f'cli-{self.calls}.stderr').write_text(result['stderr'])
        return result

    def sleep(self, seconds):
        """Wait on the target Node, so that the wait is one fleet call and not a loop of the runner."""
        if seconds > 0:
            self.fleet.sh(self.target, f'sleep {int(seconds) + 1}', timeout=int(seconds) + 30)

    def evidence_text(self, name, text):
        (self.evidence / name).write_text(text)

    def value(self, name):
        if name in self.names:
            return self.names[name]
        found = spec_module.NODE_VALUE.match(name)
        if not found:
            raise steps.Infra(f'unbound placeholder ${{{name}}}')
        node, kind = found[1], found[2]
        if kind == 'id':
            return self.fleet.nodes[node]['node_id']
        key = (node, 6 if kind == 'src6' else 4)
        if key not in self.sources:
            self.sources[key] = self.source_of(*key)
        return self.sources[key]

    def source_of(self, node, family):
        """The address `node` really uses to reach the target, from the kernel route."""
        target = self.fleet.nodes[self.target].get('bridge6' if family == 6 else 'bridge')
        if target is None:
            raise steps.Infra(f'${{{node}.src6}}: {self.target} has no IPv6 address; the batch needs ipv6_addresses')
        words = self.fleet.sh(node, f'ip -{family} route get ' + target).stdout.split()
        if 'src' not in words:
            raise steps.Infra(f'no source address from {node} to {self.target}')
        return words[words.index('src') + 1]

    def resolve(self, value):
        if isinstance(value, str):
            whole = spec_module.PLACEHOLDER.fullmatch(value)
            if whole:
                return self.value(whole[1])
            return spec_module.PLACEHOLDER.sub(lambda match: str(self.value(match[1])), value)
        if isinstance(value, dict):
            return {key: self.resolve(item) for key, item in value.items()}
        if isinstance(value, list):
            return [self.resolve(item) for item in value]
        return value


def run_steps(run, items, section, failures, deadline):
    """Run the steps of one section. A setup failure raises Unrun; an act or expect failure is listed."""
    began = time.time()
    try:
        _run_steps(run, items, section, failures, deadline)
    finally:
        run.timings[section] = round(run.timings.get(section, 0) + time.time() - began, 2)


def _run_steps(run, items, section, failures, deadline):
    for index, step in enumerate(items):
        if time.time() > deadline + run.operation_wait:
            raise steps.Infra('the case timeout passed')
        started = time.time()
        resolved = run.resolve(step.args)
        expanded = spec_module.expand_args(step.name, resolved)
        if step.name == 'probe' and len(expanded) > 1:  # each blocked probe waits for its timeout; the probes do not depend on each other
            with concurrent.futures.ThreadPoolExecutor(len(expanded)) as pool:
                results = list(pool.map(lambda args: steps.FUNCTIONS['probe'](run, args), expanded))
        else:
            results = [steps.FUNCTIONS[step.name](run, args) for args in expanded]
        for found in results:
            run.log.append({'step': f'{section}[{index}] {step.name}', 'ok': not found, 'failed': found, 'secs': round(time.time() - started, 2)})
            if found and section == 'setup':
                raise steps.Unrun(found[0])
            failures.extend(f'{section}[{index}] {message}' for message in found)


def execute(case, fleet, spec, evidence, negative=False):
    """Run one case and return its verdict and the receipt. With `negative` the case breaks its own effect after `act`
    and is proven when each expectation named in `must_fail` fails."""
    started = time.time()
    deadline = started + case.timeout
    run = Run(fleet, spec, evidence, case.node, case)
    failures, verdict, cause = [], 'passed', None
    stop_batch = False
    try:
        if negative and (not case.negative or len(case.stages) > 1):
            raise steps.NotBuilt('negative needs a case with a negative key and one stage')
        run_steps(run, case.setup, 'setup', failures, deadline)
        for number, stage in enumerate(case.stages):
            steps.take_baseline(run, stage.expect)
            tag = f's{number}.' if len(case.stages) > 1 else ''
            run_steps(run, stage.act, tag + 'act', failures, deadline)
            run.acted = time.time()
            if negative:
                broken = []
                run_steps(run, case.negative['do'], 'negative', broken, deadline)
                if broken:
                    raise steps.Infra(broken[0])
            run_steps(run, stage.expect, tag + 'expect', failures, deadline)
        if negative:
            kept = [name for name in case.negative.get('must_fail') or [] if not any(f' {name}:' in message for message in failures)]
            if kept or not case.negative.get('must_fail'):
                verdict, cause, failures = 'failed', 'assertion', [f'negative: did not fail: {kept}' if kept else 'negative: must_fail names no expectation']
        elif failures:
            verdict, cause = 'failed', 'assertion'
    except OperationTimeout as error:
        verdict, cause, failures = 'failed', 'infrastructure', failures + [str(error)]
        stop_batch = True
    except steps.Unrun as error:
        verdict, cause, failures = 'unrun', 'precondition', [f'setup: {error}']
    except steps.Failed as error:
        verdict, cause, failures = 'failed', 'assertion', failures + [str(error)]
    except Exception as error:  # a step that could not run is a failed case, never a pass
        verdict, cause, failures = 'failed', 'infrastructure', failures + [f'{type(error).__name__}: {error}']
    try:
        steps.cleanup(run)
    except Exception as error:  # the next restore removes what is left
        failures.append(f'cleanup: {error}')
    result = {'id': case.id, 'verdict': verdict, 'secs': round(time.time() - started, 1)}
    if stop_batch:
        result['stop_batch'] = True
    if negative:
        result['negative'] = True
    if cause:
        result['cause'] = cause
        result['failed'] = failures
        if run.failed_calls:
            result['calls'] = run.failed_calls[:CALL_LIMIT]
    receipt = {**result, 'summary': case.summary, 'steps': run.log, 'phase_secs': run.timings, 'names': run.names, 'sources': {f'{node}/v{family}': address for (node, family), address in run.sources.items()}, 'failed': failures}
    return result, receipt


def verdict_line(result):
    """One JSON line of at most 1 KB: long failure messages are cut and the failures that do not fit are counted. The failed CLI calls
    are kept before the messages: their exit code, error code and stderr name a cause that no message does."""
    messages = result.get('failed', [])
    calls = result.get('calls', [])
    # A message is cut shorter (SHORT_MESSAGE_LIMIT) before any message is dropped, so a failure keeps its text next to its calls.
    for kept in range(len(calls), -1, -1):
        for shown in range(len(messages), -1, -1):
            for limit in (MESSAGE_LIMIT, SHORT_MESSAGE_LIMIT):
                failed = [message[:limit] for message in messages]
                trimmed = failed[:shown] + ([f'+{len(failed) - shown} more'] if shown < len(failed) else [])
                line = json.dumps({**result, **({'failed': trimmed} if failed else {}), **({'calls': calls[:kept]} if calls else {})},
                                  separators=(', ', ': '))
                if len(line) <= LINE_LIMIT:
                    return line
    return line[:LINE_LIMIT]


def plan_lines(spec):
    """One line a batch, for the workflow's forEach: `BATCH SETUP CASE...`, SETUP is 1 when the batch declares setup steps."""
    return [' '.join([batch['batch'], '1' if spec.batches[batch['batch']].get('setup') else '0', *batch['cases']]) for batch in spec_module.plan(spec)]


def command_plan(args):
    spec = spec_module.load(args.file, args.batches)
    if args.json:
        print(json.dumps(selection.definitions(Path(args.file).read_text(), Path(args.batches).read_text())[0], sort_keys=True))
        return 0
    if args.lines:
        print('\n'.join(plan_lines(spec)))
        return 0
    if args.budgets:
        print('\n'.join(f"{batch['batch']} {batch['budget_seconds'] - spec_module.BATCH_START_SECONDS}" for batch in spec_module.plan(spec)))
        return 0
    print(f'{spec.command}  {len(spec.cases)} cases')
    for batch in spec_module.plan(spec):
        print(f"batch {batch['batch']}: {batch['summary']}")
        for case_id in batch['cases']:
            case = spec.case(case_id)
            lock = {'all': 'alone', 'node': 'alone on its Node', 'read': 'reads its Node'}[case.lock]
            print(f'  {case_id}  on {case.node}, {lock}  covers {case.covers}')
            if args.steps:
                for step in case.setup + [item for stage in case.stages for item in stage.act + stage.expect]:
                    print(f'    {step.where.split(" ", 2)[-1]} {step.name} {json.dumps(step.args, sort_keys=True)}')
    return 0


def command_replay(args):
    base = Path(args.base_file)
    before = base.read_text() if base.is_file() else None
    ids = selection.replay_cases(before, Path(args.file).read_text(),
                                 Path(args.base_batches).read_text(), Path(args.batches).read_text())
    print(' '.join(ids))
    return 0


def run_case(case, fleet, spec, root, negative=False, discovery=0):
    """Run one case and write its receipt under `root/<case id>/<time>`. Returns the result."""
    evidence = case_evidence(root, case)
    result, receipt = execute(case, fleet, spec, evidence, negative)
    receipt['phase_secs']['discover'] = discovery
    try:
        (evidence / 'receipt.json').write_text(json.dumps(receipt, indent=2, default=str))
    except OSError as error:
        if not result.get('stop_batch'):
            raise
        # Losing the receipt must not lose the stop: its Operation can still hold the fleet.
        result['failed'].append(f'receipt: {error}')
    print('evidence ' + str(evidence), file=sys.stderr)
    return result


def case_evidence(root, case):
    stamp = datetime.datetime.now(datetime.timezone.utc).strftime('%Y%m%dT%H%M%SZ')
    return Path(root) / case.id / stamp


def stopped_receipt(root, case, result, discovery):
    evidence = case_evidence(root, case)
    evidence.mkdir(parents=True, exist_ok=True)
    receipt = {**result, 'summary': case.summary, 'steps': [], 'phase_secs': {'discover': discovery}, 'names': {}, 'sources': {}}
    (evidence / 'receipt.json').write_text(json.dumps(receipt, indent=2))
    print('evidence ' + str(evidence), file=sys.stderr)


def command_case(args):
    spec = spec_module.load(args.file, args.batches)
    case = spec.case(args.id)
    root = Path(args.evidence or fleet_module.evidence_root())
    discovered = time.time()
    try:
        fleet = fleet_module.from_environment()
        fleet.prepare_cli_callers(spec_module.case_steps(case))
    except fleet_module.FleetError as error:
        result = {'id': case.id, 'verdict': 'failed', 'cause': 'infrastructure', 'secs': 0, 'failed': [str(error)]}
        print(verdict_line(result))
        return 1
    result = run_case(case, fleet, spec, root, args.negative, round(time.time() - discovered, 2))
    print(verdict_line(result))
    return {'passed': 0, 'failed': 1, 'unrun': 2}[result['verdict']]


def may_start(case, active):
    """Several readers may share a Node. A writer holds its Node, and a global case holds the fleet."""
    if any(other.lock == 'all' for other in active):
        return False
    if case.lock == 'all':
        return not active
    return all(other.node != case.node or (other.lock == case.lock == 'read') for other in active)


def schedule(cases, limit, work):
    """Run `work(case)` for the cases, at most `limit` at a time, and yield `(case, result)` as each ends. The cases that share the fleet
    with others go first, in file order; the ones that run alone follow. A case waits for its Node lock, and the next that can start goes on."""
    waiting = [case for case in cases if case.lock != 'all'] + [case for case in cases if case.lock == 'all']
    running = {}
    stopped_by = None
    with concurrent.futures.ThreadPoolExecutor(limit) as pool:
        while waiting or running:
            if stopped_by:
                for case in waiting:
                    yield case, {'id': case.id, 'verdict': 'unrun', 'cause': 'infrastructure', 'secs': 0,
                                 'blocked_by': stopped_by, 'failed': [f'batch stopped after {stopped_by}: a Node Operation CLI timed out; Operation may still be running']}
                waiting.clear()
                if not running:
                    break
            for case in list(waiting):
                if len(running) < limit and may_start(case, list(running.values())):
                    waiting.remove(case)
                    running[pool.submit(work, case)] = case
            done, _ = concurrent.futures.wait(running, return_when=concurrent.futures.FIRST_COMPLETED)
            for future in done:
                case, result = running.pop(future), future.result()
                if result.get('stop_batch'):
                    stopped_by = case.id
                yield case, result


def verdict_lines(results):
    """Keep every verdict. Swamp stores full outputs as data artifacts; history tails are not reports."""
    return [verdict_line(result) for result in sorted(results, key=lambda result: result['verdict'] == 'passed')]


def command_batch(args):
    """Run the cases of one batch with the fleet (guests, addresses, Node IDs) read once. One verdict line a case, those that did not pass first.
    The exit status is the worst verdict. `--only` names the cases to run, in one argument."""
    spec = spec_module.load(args.file, args.batches)
    if args.batch not in spec.batches:
        raise spec_module.SpecError('unknown batch: ' + args.batch)
    cases = [case for case in spec.cases if case.batch == args.batch]
    if args.only is not None:
        wanted = args.only.split()
        unknown = [name for name in wanted if name not in {case.id for case in cases}]
        if unknown:
            raise spec_module.SpecError(f'unknown case in batch {args.batch}: {unknown[0]}')
        cases = [case for case in cases if case.id in wanted]
    root = Path(args.evidence or fleet_module.evidence_root())
    limit = args.parallel or spec.parallel
    discovered = time.time()
    try:
        fleet = fleet_module.from_environment()
        fleet.prepare_cli_callers([step for case in cases for step in spec_module.case_steps(case)])
    except fleet_module.FleetError as error:
        print('\n'.join(verdict_lines([{'id': case.id, 'verdict': 'failed', 'cause': 'infrastructure', 'secs': 0, 'failed': [str(error)]} for case in cases])))
        return 1
    discovery = round(time.time() - discovered, 2)

    def work(case):
        try:
            return run_case(case, fleet, spec, root, False, discovery)
        except Exception as error:  # a case whose receipt cannot be written is a failed case, never a pass
            return {'id': case.id, 'verdict': 'failed', 'cause': 'infrastructure', 'secs': 0, 'failed': [f'{type(error).__name__}: {error}']}

    results = []
    for case, result in schedule(cases, limit, work):
        if result.get('blocked_by'):
            try:
                stopped_receipt(root, case, result, discovery)
            except OSError as error:
                result['failed'].append(f'receipt: {error}')
        results.append(result)
    print('\n'.join(verdict_lines(results)), flush=True)
    verdicts = {result['verdict'] for result in results}
    return 1 if 'failed' in verdicts else 2 if 'unrun' in verdicts else 0


def record_fingerprint(fleet, directory, batch):
    """The fleet as the batch finds it, before its setup: `fingerprint.json` in the batch's evidence, and one JSON line after the setup line.
    Evidence, never a verdict: a read or a write that fails is named in `error`."""
    try:
        mark = fleet_module.fingerprint(fleet)
    except Exception as error:  # evidence only: nothing here may stop the batch
        mark = {'error': f'fingerprint: {type(error).__name__}'}
    try:
        directory.mkdir(parents=True, exist_ok=True)
        (directory / 'fingerprint.json').write_text(json.dumps({'batch': batch, 'at': round(time.time(), 1), **mark}) + '\n')
    except Exception as error:  # evidence only
        mark = {**mark, 'error': '; '.join(filter(None, [mark.get('error'), f'fingerprint.json: {type(error).__name__}']))}
    return mark


def command_setup(args):
    """Run the setup steps a batch declares, on the fleet. One JSON line; exit 1 when a step fails or is not built."""
    spec = spec_module.load(args.file, args.batches)
    if args.batch not in spec.batches:
        raise spec_module.SpecError('unknown batch: ' + args.batch)
    started = time.time()
    failures = []
    mark = None
    agent = None
    root = Path(args.evidence or fleet_module.evidence_root())
    try:
        items = spec_module.expand_steps(spec.batches[args.batch].get('setup') or [], 'setup', f'batch {args.batch} setup', {}, {}, {})
        fleet = fleet_module.prepare()
        agent = fleet.agent
        mark = record_fingerprint(fleet, root / ('batch-' + args.batch), args.batch)
        fleet.prepare_cli_callers(items)
        run = Run(fleet, spec, root / ('batch-' + args.batch))
        run_steps(run, items, 'setup', failures, time.time() + 120)
    except steps.Unrun as error:
        failures.append(str(error))
    except Exception as error:
        failures.append(f'{type(error).__name__}: {error}')
    print(json.dumps({'batch': args.batch, 'setup': 'failed' if failures else 'ok', 'secs': round(time.time() - started, 1), 'failed': [message[:MESSAGE_LIMIT] for message in failures][:3]}))
    if mark is not None:
        print(json.dumps({'batch': args.batch, 'fingerprint': mark}))
    if agent is not None:
        print(json.dumps({'batch': args.batch, 'agent': agent}))
    return 1 if failures else 0


def command_build(args):
    """Prepare the delivery of the checkout's agent source once for the run: the pin's artifacts, or a build, each cached by delivery and commit
    (fleet.candidate_delivery). One JSON line that names the commit; exit 1 when it fails, which fails the run."""
    try:
        manifest, _folder, source = fleet_module.candidate_delivery(build=True)
    except fleet_module.FleetError as error:
        print(json.dumps({'build': 'failed', 'failed': [str(error)[:300]]}))
        return 1
    print(json.dumps({'build': 'ok', 'agent': {'commit': manifest['commit'], 'version': manifest['version'], 'source': source,
                                                'executor_sha256': manifest['artifacts'][fleet_module.EXECUTOR_KEY]['sha256']}}))
    return 0


def main(argv=None):
    parser = argparse.ArgumentParser(prog='runner')
    commands = parser.add_subparsers(dest='command', required=True)
    plan = commands.add_parser('plan', help='print the ordered batches and cases; no fleet')
    plan.add_argument('--json', action='store_true', help='print canonical expanded case definitions; no fleet')
    plan.add_argument('--steps', action='store_true', help='also print the resolved steps')
    plan.add_argument('--lines', action='store_true', help='print one line a batch, `BATCH SETUP CASE...`, for the workflow')
    plan.add_argument('--budgets', action='store_true', help='print one line a batch, `BATCH SECONDS`: what its own deadline leaves its runner step after the reset and setup bounds')
    replay = commands.add_parser('replay', help='list added or changed fails_on_base cases; no fleet')
    replay.add_argument('--base-file', required=True)
    replay.add_argument('--base-batches', required=True)
    case = commands.add_parser('case', help='run one case on the nested fleet')
    case.add_argument('id')
    case.add_argument('--negative', action='store_true')
    case.add_argument('--evidence')
    setup = commands.add_parser('setup', help='run the setup steps of one batch on the fleet')
    setup.add_argument('batch')
    setup.add_argument('--evidence')
    batch = commands.add_parser('batch', help='run every case of one batch on the fleet, several at a time')
    batch.add_argument('batch')
    batch.add_argument('--evidence')
    batch.add_argument('--parallel', type=int, help='cases at a time; the cases file sets the default')
    batch.add_argument('--only', help='run only these cases of the batch: their IDs in one argument, separated by spaces')
    commands.add_parser('build', help='build the agent source of the checkout for the nested Nodes, once a commit; no fleet')
    for command in (plan, replay, case, setup, batch):
        command.add_argument('--file', required=True)
        command.add_argument('--batches', default=str(BATCHES))
    args = parser.parse_args(argv)
    try:
        if args.command == 'build':
            return command_build(args)
        return {'plan': command_plan, 'replay': command_replay, 'case': command_case, 'setup': command_setup, 'batch': command_batch}[args.command](args)
    except spec_module.SpecError as error:
        print(f'cases file refused: {error}', file=sys.stderr)
        return 3


if __name__ == '__main__':
    sys.exit(main())
