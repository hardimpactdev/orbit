#!/usr/bin/env python3
"""Orbit Swamp proof runner.

Drives declarative proof cases on fan-out clones (`gateway`, `app-dev`, `app-prod`, HTTP API + MCP, NATS + agent).

Subcommands:
  plan     --file F                 Print ordered batches and cases (no fleet needed)
  validate [--openapi FILE]         Validate every cases file, batches, and OpenAPI operation coverage (no fleet needed)
  case     ID --file F              Run one case on the running inner fleet (--negative beside a matched control)
  setup    BATCH --file F           Run a batch's setup steps on the running inner fleet
  batch    BATCH --file F           Run all cases of one batch on the running inner fleet
  job      FAMILY:COMMAND [--file]  Reset inner fleet to `base` per batch, set up, run cases, write verdict JSON
  slice    --families ...           Run every matching cases file under swamp/proof and emit a combined report

Before any case runs (after reset and setup), the runner attests the fleet: the SHA-256 of /proc/<MainPID>/exe of
the Hub and each participating Technician against the staged builds, and the active role of every node. Receipts
record that evidence with the case's fixture digest and the run's identity (positive, control or candidate). A stale
binary, unobservable evidence (MainPID 0) or a negative candidate without a matched control (same fixture digest,
participants, roles and running binaries) is an infrastructure failure (`unrun`), never a product result.

Exit codes: 0 passed, 1 failed, 2 unrun, 3 invalid cases file.
"""
import argparse
import concurrent.futures
import datetime
import hashlib
import json
import os
import re
import socket
import subprocess
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import fleet as fleet_module
import selection
import spec as spec_module
import steps

PROOF_ROOT = Path(__file__).resolve().parents[1]
BATCHES = PROOF_ROOT / 'batches.yaml'
LINE_LIMIT = 1000


class Run:
    """State of one case execution."""

    def __init__(self, fleet, spec, evidence, target=None, case=None):
        self.fleet = fleet
        self.spec = spec
        self.evidence = Path(evidence)
        self.target = target or spec.target
        self.names = {}
        self.baseline = {}
        self.log = []
        self.calls = 0
        self.acted = time.time()
        self.timings = {}
        self.background = []
        self.evidence.mkdir(parents=True, exist_ok=True)

    def evidence_text(self, name, text):
        (self.evidence / name).write_text(text)

    def value(self, name):
        if name in self.names:
            return self.names[name]
        found = spec_module.NODE_VALUE.match(name)
        if not found:
            raise steps.Infra(f'unbound placeholder ${{{name}}}')
        node, kind = found[1], found[2]
        if kind == 'name':
            return self.fleet.nodes[node]['name']
        if kind == 'domain_suffix':
            return self.fleet.domain_suffix()
        return self.fleet.nodes[node]['ip']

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
    began = time.time()
    try:
        for index, step in enumerate(items):
            if time.time() > deadline:
                raise steps.Infra('the case timeout passed')
            started = time.time()
            resolved = run.resolve(step.args)
            expanded = spec_module.expand_args(step.name, resolved)
            for args in expanded:
                found = steps.FUNCTIONS[step.name](run, args)
                run.log.append({'step': f'{section}[{index}] {step.name}', 'ok': not found, 'failed': found, 'secs': round(time.time() - started, 2)})
                if found and section == 'setup':
                    raise steps.Unrun(found[0])
                if found and section.rsplit('.', 1)[-1] == 'act':
                    raise steps.Failed(f'{section}[{index}] ' + '\n'.join(found))
                failures.extend(f'{section}[{index}] {msg}' for msg in found)
    finally:
        run.timings[section] = round(run.timings.get(section, 0) + time.time() - began, 2)


# Attach step functions lookup from registry after steps import
steps.FUNCTIONS = {name: item.function for name, item in steps.registry.table().items()}


RUNNER_ROOT = Path(__file__).resolve().parent
DIGEST_VERSION = 1


def sha256_text(text):
    return hashlib.sha256(text.encode('utf-8')).hexdigest()


def runner_inputs(root=RUNNER_ROOT):
    """The SHA-256 of every runner input file (sources, step operations and their data), by relative path."""
    found = {}
    for path in sorted(root.rglob('*')):
        relative = path.relative_to(root)
        if not path.is_file() or relative.parts[0] == 'tests' or '__pycache__' in relative.parts or path.suffix == '.pyc':
            continue
        found[relative.as_posix()] = hashlib.sha256(path.read_bytes()).hexdigest()
    return found


def fixture_digests(cases_file, batches_file, inputs=None):
    """A deterministic digest per case: its expanded definition (fixtures, variants, stages, negative), the file's
    settings, its batch's expanded setup and the runner inputs. Paths, clocks and fleet state stay out of it."""
    definitions, _ = selection.definitions(Path(cases_file).read_text(), Path(batches_file).read_text())
    inputs = runner_inputs() if inputs is None else inputs
    return {case_id: sha256_text(json.dumps({'version': DIGEST_VERSION, 'definition': definition, 'runner': inputs},
                                            sort_keys=True, separators=(',', ':'), default=str))
            for case_id, definition in sorted(definitions.items())}


def selection_digest(digests):
    """The digest of a selection of cases: their ids and per-case digests."""
    return sha256_text(json.dumps(dict(sorted(digests.items())), separators=(',', ':')))


def proof_record(case_id, digest, placement, role, commit=None):
    """What a receipt records about the run's inputs and fleet: fixture digest, running binaries, roles, identity."""
    return {
        'fixture_digest': digest,
        'placement': placement,
        'identity': {'role': role, 'case': case_id, 'commit': commit},
    }


def attest(fleet):
    """The fleet's running-binary and role-placement evidence; any error is unobservable evidence."""
    try:
        placement = fleet.attest_placement()
    except Exception as error:
        return {'ok': False, 'failure': 'running-binary or role-placement evidence unobservable',
                'problems': [f'{type(error).__name__}: {error}'], 'processes': [], 'participating': [], 'roles': {}}
    if not isinstance(placement, dict) or 'ok' not in placement:
        return {'ok': False, 'failure': 'running-binary or role-placement evidence unobservable',
                'problems': ['attestation returned no evidence'], 'processes': [], 'participating': [], 'roles': {}}
    return placement


def placement_refusal(placement):
    """The infrastructure failure lines of a refused attestation."""
    return ['infrastructure: ' + str(placement.get('failure') or 'attestation failed')] + [str(p) for p in placement.get('problems') or []]


def running_digests(placement):
    return {f"{p.get('node')} {p.get('unit')}": p.get('running_sha256') for p in placement.get('processes') or []}


def match_control(control, candidate):
    """Why a control cannot stand beside a negative candidate, or [] when it matches.

    A matched control passed the same case with the same fixture digest, the same participating nodes, the same
    active role placement and the same running binaries, all observed. Anything else, including missing evidence,
    is an infrastructure failure: never a product regression and never a passing negative proof.
    """
    if not isinstance(control, dict) or not isinstance(control.get('proof'), dict):
        return ['control evidence missing']
    proof = control['proof']
    identity = proof.get('identity') or {}
    problems = []
    if identity.get('role') not in ('control', 'positive'):
        problems.append(f'control identity is {identity.get("role")!r}, not a control run')
    if identity.get('case') != candidate['identity']['case']:
        problems.append(f'control ran case {identity.get("case")!r}, candidate is {candidate["identity"]["case"]!r}')
    if control.get('verdict') != 'passed':
        problems.append(f'control did not pass (verdict {control.get("verdict")!r})')
    for side, record in (('control', proof), ('candidate', candidate)):
        placement = record.get('placement')
        if not isinstance(placement, dict):
            problems.append(f'{side} running-binary and role evidence missing')
        elif not placement.get('ok'):
            problems.append(f'{side} ' + '; '.join(placement_refusal(placement)))
    if problems:
        return problems
    if not proof.get('fixture_digest') or proof.get('fixture_digest') != candidate.get('fixture_digest'):
        problems.append(f'fixture digest mismatch: control {proof.get("fixture_digest")}, candidate {candidate.get("fixture_digest")}')
    ours, theirs = proof['placement'], candidate['placement']
    if ours.get('participating') != theirs.get('participating'):
        problems.append(f'participating nodes differ: control {ours.get("participating")}, candidate {theirs.get("participating")}')
    if ours.get('roles') != theirs.get('roles'):
        problems.append(f'role drift: control {ours.get("roles")}, candidate {theirs.get("roles")}')
    if running_digests(ours) != running_digests(theirs):
        problems.append(f'running binaries differ: control {running_digests(ours)}, candidate {running_digests(theirs)}')
    return problems


def execute(case, fleet, spec, evidence, negative=False, proof=None):
    started = time.time()
    deadline = started + case.timeout
    run = Run(fleet, spec, evidence, case.node, case)
    failures, verdict, cause = [], 'passed', None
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
            kept = [name for name in case.negative.get('must_fail') or [] if not any(f' {name}:' in m for m in failures)]
            if kept or not case.negative.get('must_fail'):
                verdict, cause, failures = 'failed', 'assertion', [f'negative: did not fail: {kept}']
        elif failures:
            verdict, cause = 'failed', 'assertion'
    except steps.Unrun as error:
        verdict, cause, failures = 'unrun', 'precondition', [f'setup: {error}']
    except steps.Failed as error:
        verdict, cause, failures = 'failed', 'assertion', failures + [str(error)]
    except Exception as error:
        verdict, cause, failures = 'failed', 'infrastructure', failures + [f'{type(error).__name__}: {error}']
    try:
        steps.cleanup(run)
    except Exception as error:
        failures.append(f'cleanup: {error}')
        if verdict == 'passed':
            verdict, cause = 'failed', 'infrastructure'
    result = {'id': case.id, 'verdict': verdict, 'secs': round(time.time() - started, 1)}
    if negative:
        result['negative'] = True
    if cause:
        result['cause'] = cause
        result['failed'] = failures
    receipt = {
        **result,
        'summary': case.summary,
        'steps': run.log,
        'phase_secs': run.timings,
        'names': steps.redacted_names(run.names),
        'failed': failures,
    }
    if proof is not None:
        receipt['proof'] = proof
    return result, receipt


def verdict_line(result):
    failed = [message[:240] for message in result.get('failed', [])]
    for shown in range(len(failed), -1, -1):
        trimmed = failed[:shown] + ([f'+{len(failed) - shown} more'] if shown < len(failed) else [])
        line = json.dumps({**result, **({'failed': trimmed} if failed else {})}, separators=(', ', ': '))
        if len(line) <= LINE_LIMIT:
            return line
    return line[:LINE_LIMIT]


def plan_lines(spec):
    return [' '.join([batch['batch'], '1' if spec.batches[batch['batch']].get('setup') else '0', *batch['cases']]) for batch in spec_module.plan(spec)]


def command_plan(args):
    cases_file = Path(args.file) if args.file else cases_file_of(args.command_name)
    spec = spec_module.load(cases_file, args.batches)
    if args.json:
        print(json.dumps(selection.definitions(cases_file.read_text(), Path(args.batches).read_text())[0], sort_keys=True))
        return 0
    if args.lines:
        print('\n'.join(plan_lines(spec)))
        return 0
    if args.budgets:
        print('\n'.join(f"{batch['batch']} {batch['budget_seconds'] - spec_module.BATCH_START_SECONDS}" for batch in spec_module.plan(spec)))
        return 0
    print(f'{spec.command}  {len(spec.cases)} cases' + (f', {len(spec.pending)} pending' if spec.pending else ''))
    for batch in spec_module.plan(spec):
        print(f"batch {batch['batch']}: {batch['summary']}")
        for case_id in batch['cases']:
            case = spec.case(case_id)
            lock = {'all': 'alone', 'node': 'alone on its Node', 'read': 'reads its Node'}[case.lock]
            print(f'  {case_id}  on {case.node}, {lock}  covers {case.covers}')
            if args.steps:
                for step in case.setup + [item for stage in case.stages for item in stage.act + stage.expect]:
                    print(f'    {step.where.split(" ", 2)[-1]} {step.name} {json.dumps(step.args, sort_keys=True)}')
    for case in spec.pending.values():
        print(f'  {case.id}  [PENDING: {case.pending}]  covers {case.covers}')
    return 0


def case_evidence(root, case):
    stamp = datetime.datetime.now(datetime.timezone.utc).strftime('%Y%m%dT%H%M%SZ')
    return Path(root) / case.id / stamp


def write_receipt(evidence, receipt):
    evidence.mkdir(parents=True, exist_ok=True)
    (evidence / 'receipt.json').write_text(json.dumps(receipt, indent=2, default=str))
    print('evidence ' + str(evidence), file=sys.stderr)


def run_case(case, fleet, spec, root, negative=False, proof=None, receipt_out=None):
    evidence = case_evidence(root, case)
    if negative:
        evidence = evidence.with_name(evidence.name + '-negative')
    result, receipt = execute(case, fleet, spec, evidence, negative, proof)
    write_receipt(evidence, receipt)
    if receipt_out is not None:
        receipt_out.update(receipt)
    return result


def refused(case, failures, proof, root, negative=False):
    """An infrastructure refusal of a case that never ran: recorded in a receipt, never a product result."""
    result = {'id': case.id, 'verdict': 'unrun', 'cause': 'infrastructure', 'secs': 0, 'failed': failures}
    if negative:
        result['negative'] = True
    evidence = case_evidence(root, case)
    write_receipt(evidence.with_name(evidence.name + ('-negative' if negative else '-refused')),
                  {**result, 'summary': case.summary, 'steps': [], 'proof': proof})
    return result


def attested_run(case, fleet, spec, root, digest, role, commit):
    """Attest the fleet immediately before the case runs; refuse a failed attestation as infrastructure."""
    placement = attest(fleet)
    proof = proof_record(case.id, digest, placement, role, commit)
    if not placement.get('ok'):
        return refused(case, placement_refusal(placement), proof, root, negative=role == 'candidate'), proof, None
    receipt = {}
    result = run_case(case, fleet, spec, root, role == 'candidate', proof, receipt)
    return result, proof, receipt


def run_negative(case, fleet, spec, root, digest, commit, control=None):
    """A negative proof beside a role-preserving matched control.

    Without a recorded control receipt the control (the positive case) runs first on the same fleet. The candidate
    runs only after a fresh attestation matches the control's fixture digest, participating nodes, active roles and
    running binaries. A mismatched or unobservable control is an infrastructure failure, never a passing negative.
    """
    if control is None:
        control_result, _, control = attested_run(case, fleet, spec, root, digest, 'control', commit)
        if control is None:
            return {**control_result, 'negative': True, 'failed': ['control: ' + m for m in control_result['failed']]}
    placement = attest(fleet)
    candidate = proof_record(case.id, digest, placement, 'candidate', commit)
    candidate['control'] = {'fixture_digest': (control.get('proof') or {}).get('fixture_digest') if isinstance(control, dict) else None,
                            'identity': (control.get('proof') or {}).get('identity') if isinstance(control, dict) else None}
    problems = match_control(control, candidate)
    if problems:
        return refused(case, ['infrastructure: unmatched control: ' + m for m in problems], candidate, root, negative=True)
    return run_case(case, fleet, spec, root, True, candidate)


def command_case(args):
    spec = spec_module.load(args.file, args.batches)
    case = spec.case(args.id)
    root = Path(args.evidence or fleet_module.evidence_root())
    try:
        fleet = fleet_module.from_environment()
    except fleet_module.FleetError as error:
        print(verdict_line({'id': case.id, 'verdict': 'failed', 'cause': 'infrastructure', 'secs': 0, 'failed': [str(error)]}))
        return 1
    digest = fixture_digests(args.file, args.batches)[case.id]
    commit = checkout_identity()['commit']
    if args.negative:
        control = json.loads(Path(args.control).read_text()) if args.control else None
        result = run_negative(case, fleet, spec, root, digest, commit, control)
    else:
        result, _, _ = attested_run(case, fleet, spec, root, digest, 'positive', commit)
    print(verdict_line(result))
    return {'passed': 0, 'failed': 1, 'unrun': 2}[result['verdict']]


def may_start(case, active):
    if any(other.lock == 'all' for other in active):
        return False
    if case.lock == 'all':
        return not active
    return all(other.node != case.node or (other.lock == case.lock == 'read') for other in active)


def schedule(cases, limit, work):
    waiting = [case for case in cases if case.lock != 'all'] + [case for case in cases if case.lock == 'all']
    running = {}
    with concurrent.futures.ThreadPoolExecutor(limit) as pool:
        while waiting or running:
            for case in list(waiting):
                if len(running) < limit and may_start(case, list(running.values())):
                    waiting.remove(case)
                    running[pool.submit(work, case)] = case
            done, _ = concurrent.futures.wait(running, return_when=concurrent.futures.FIRST_COMPLETED)
            for future in done:
                case, result = running.pop(future), future.result()
                yield case, result


def batch_cases(spec, batch, only=None):
    if batch not in spec.batches:
        raise spec_module.SpecError('unknown batch: ' + batch)
    cases = [case for case in spec.cases if case.batch == batch]
    if only is not None:
        wanted = only.split()
        unknown = [name for name in wanted if name not in {case.id for case in cases}]
        if unknown:
            raise spec_module.SpecError(f'unknown case in batch {batch}: {unknown[0]}')
        cases = [case for case in cases if case.id in wanted]
    return cases


def run_batch(cases, fleet, spec, root, limit, proofs=None):
    def work(case):
        try:
            return run_case(case, fleet, spec, root, False, (proofs or {}).get(case.id))
        except Exception as error:
            return {'id': case.id, 'verdict': 'failed', 'cause': 'infrastructure', 'secs': 0, 'failed': [f'{type(error).__name__}: {error}']}

    return [result for _, result in schedule(cases, limit, work)]


def setup_batch(spec, batch, fleet, root):
    if batch not in spec.batches:
        raise spec_module.SpecError('unknown batch: ' + batch)
    started = time.time()
    failures = []
    directory = root / ('batch-' + batch)
    try:
        items = spec_module.expand_steps(spec.batches[batch].get('setup') or [], 'setup', f'batch {batch} setup', {}, {}, {})
        run = Run(fleet, spec, directory)
        run_steps(run, items, 'setup', failures, time.time() + 300)
    except steps.Unrun as error:
        failures.append(str(error))
    except Exception as error:
        failures.append(f'{type(error).__name__}: {error}')
    return {'failed': failures, 'secs': round(time.time() - started, 1)}


def command_setup(args):
    spec = spec_module.load(args.file, args.batches)
    root = Path(args.evidence or fleet_module.evidence_root())
    try:
        fleet = fleet_module.from_environment()
        fleet.wait_gateway_ready()
    except fleet_module.FleetError as error:
        print(json.dumps({'batch': args.batch, 'setup': 'failed', 'secs': 0, 'failed': [str(error)]}))
        return 1
    done = setup_batch(spec, args.batch, fleet, root)
    print(json.dumps({'batch': args.batch, 'setup': 'failed' if done['failed'] else 'ok', 'secs': done['secs'], 'failed': done['failed']}))
    return 1 if done['failed'] else 0


def command_batch(args):
    spec = spec_module.load(args.file, args.batches)
    cases = batch_cases(spec, args.batch, args.only)
    root = Path(args.evidence or fleet_module.evidence_root())
    limit = args.parallel or spec.parallel
    try:
        fleet = fleet_module.from_environment()
    except fleet_module.FleetError as error:
        for case in cases:
            print(verdict_line({'id': case.id, 'verdict': 'failed', 'cause': 'infrastructure', 'secs': 0, 'failed': [str(error)]}))
        return 1
    digests = fixture_digests(args.file, args.batches)
    placement = attest(fleet)
    commit = checkout_identity()['commit']
    proofs = {case.id: proof_record(case.id, digests[case.id], placement, 'positive', commit) for case in cases}
    if placement.get('ok'):
        results = run_batch(cases, fleet, spec, root, limit, proofs)
    else:
        results = [refused(case, placement_refusal(placement), proofs[case.id], root) for case in cases]
    for result in sorted(results, key=lambda r: r['verdict'] == 'passed'):
        print(verdict_line(result), flush=True)
    verdicts = {r['verdict'] for r in results}
    return 1 if 'failed' in verdicts else 2 if 'unrun' in verdicts else 0


def declared_command(path):
    for line in path.read_text().splitlines():
        if line.startswith('command:'):
            return line.split(':', 1)[1].split('#', 1)[0].strip().strip('\'"')
    return None


_DECLARED_COMMANDS_CACHE = {}


def declared_commands(path):
    st = path.stat()
    key = (str(path), st.st_mtime_ns, st.st_size)
    cached = _DECLARED_COMMANDS_CACHE.get(key)
    if cached is not None:
        return list(cached)
    data = spec_module.read_yaml(path)
    primary = data.get('command')
    extras = data.get('commands') or []
    result = tuple(([primary] if primary else []) + list(extras))
    _DECLARED_COMMANDS_CACHE[key] = result
    return list(result)


def cases_file_of(command, root=PROOF_ROOT):
    if not command or '/' in command:
        raise spec_module.SpecError(f'{command}: invalid command name')
    family, sep, rest = command.partition(':')
    candidates = []
    if sep and family and rest:
        direct = root / family / (rest.replace(':', '-') + '.cases.yaml')
        if direct.is_file():
            candidates.append(direct)
    candidates.extend(sorted(p for p in root.glob('*/*.cases.yaml') if p not in candidates))
    for path in candidates:
        if path.is_file() and command in declared_commands(path):
            return path
    raise spec_module.SpecError(f'no cases file under {root} declares command: {command}')


def checkout_identity(checkout=fleet_module.CHECKOUT):
    def git(*args):
        done = subprocess.run(['git', '-C', str(checkout), *args], capture_output=True, text=True, timeout=30, stdin=subprocess.DEVNULL)
        return done.stdout.strip() if done.returncode == 0 else None
    status = git('status', '--porcelain', '--untracked-files=no')
    return {'commit': git('rev-parse', 'HEAD'), 'branch': git('rev-parse', '--abbrev-ref', 'HEAD'), 'dirty': None if status is None else bool(status)}


def summarize(results):
    counts = {v: sum(1 for r in results if r['verdict'] == v) for v in ('passed', 'failed', 'unrun')}
    return {'total': len(results), **counts}


def write_verdict(path, verdict):
    path.parent.mkdir(parents=True, exist_ok=True)
    staged = path.with_name(f'.{path.name}.{os.getpid()}')
    staged.write_text(json.dumps(verdict, indent=2, default=str) + '\n')
    staged.replace(path)


def run_job(operation, cases_file, batches_file, *, batch_filter=None, case_filter=None, snapshot='base', no_reset=False,
            read_only=False, evidence=None, verdict_path=None, parallel=None, ready_seconds=fleet_module.READY_SECONDS,
            fleet=None, outer_clone=None):
    began = time.monotonic()
    started_at = datetime.datetime.now(datetime.timezone.utc).isoformat(timespec='seconds')
    spec = spec_module.load(cases_file, batches_file)
    if operation not in spec.all_commands:
        raise spec_module.SpecError(f'{cases_file}: declares commands {spec.all_commands}, not {operation}')
    planned = spec_module.plan(spec)
    planned_cases = sum(len(b['cases']) for b in planned)
    if read_only:
        no_reset = True
        ro_ids = {c.id for c in spec.cases if c.read_only}
        planned = [{**b, 'cases': [cid for cid in b['cases'] if cid in ro_ids]} for b in planned]
        planned = [b for b in planned if b['cases']]
    if batch_filter:
        unknown = sorted(set(batch_filter) - {b['batch'] for b in planned})
        if unknown:
            raise spec_module.SpecError(f'no case of {operation} is in batch {unknown[0]}')
        planned = [b for b in planned if b['batch'] in batch_filter]
    if case_filter:
        wanted = list(dict.fromkeys(case_filter))
        held = {cid for b in planned for cid in b['cases']}
        for cid in wanted:
            if cid not in held:
                raise spec_module.SpecError(f'no case {cid} of {operation}')
        planned = [{**b, 'cases': [cid for cid in b['cases'] if cid in wanted]} for b in planned]
        planned = [b for b in planned if b['cases']]

    stamp = datetime.datetime.now(datetime.timezone.utc).strftime('%Y%m%dT%H%M%SZ')
    root = Path(evidence or fleet_module.evidence_root()) / f"job-{operation.replace(':', '-')}-{stamp}"
    root.mkdir(parents=True, exist_ok=True)
    verdict_file = Path(verdict_path) if verdict_path else root / 'verdict.json'

    if fleet is None and planned:
        fleet = fleet_module.from_environment(outer_clone=outer_clone)
    if fleet is not None:
        # The spec check keeps writes out of read_only cases; the transport refuses any that still reach it.
        fleet.read_only = bool(read_only)

    digests = fixture_digests(cases_file, batches_file)
    selected = {cid: digests[cid] for b in planned for cid in b['cases']}
    identity = checkout_identity()
    verdict = {
        'job': operation,
        'file': str(cases_file.relative_to(fleet_module.CHECKOUT) if cases_file.is_relative_to(fleet_module.CHECKOUT) else cases_file),
        'orbit': identity,
        'fixture_digest': selection_digest(selected),
        'fixture_digests': selected,
        'snapshot': None if no_reset else snapshot,
        'read_only': bool(read_only),
        'evidence': str(root),
        'started_at': started_at,
        'secs': {},
        'batches': [],
        'cases': [],
        'waiting': [{'id': c.id, 'reason': c.waits} for c in spec.waiting.values()],
        'pending': [{'id': c.id, 'reason': c.pending} for c in spec.pending.values()],
        'scope': {
            'partial': bool(batch_filter or case_filter or read_only),
            'read_only': bool(read_only),
            'batches': [b['batch'] for b in planned],
            'planned_cases': planned_cases,
            'selected_cases': sum(len(b['cases']) for b in planned),
            'pending_cases': len(spec.pending),
        },
    }
    results = []
    print(f'job {operation}: {sum(len(b["cases"]) for b in planned)} cases in {len(planned)} batches'
          + (f' ({len(spec.pending)} pending)' if spec.pending else '')
          + f', evidence {root}', file=sys.stderr, flush=True)

    for batch in planned:
        name = batch['batch']
        cases = batch_cases(spec, name, ' '.join(batch['cases']) if (case_filter or read_only) else None)
        entry = {'batch': name, 'cases': batch['cases'], 'secs': {}}
        verdict['batches'].append(entry)

        if not no_reset:
            print(f'batch {name}: reset inner fleet to {snapshot}', file=sys.stderr, flush=True)
            at = time.monotonic()
            try:
                entry['reset'] = fleet.reset(snapshot=snapshot, ready_seconds=ready_seconds)
            except fleet_module.FleetError as error:
                entry['reset'] = {'error': str(error)[:400]}
                entry['secs']['reset'] = round(time.monotonic() - at, 1)
                results += [{'id': c.id, 'batch': name, 'verdict': 'unrun', 'cause': 'infrastructure', 'secs': 0, 'failed': [f'fleet reset: {error}']} for c in cases]
                continue
            entry['secs']['reset'] = round(time.monotonic() - at, 1)
        else:
            try:
                fleet.wait_gateway_ready(seconds=ready_seconds)
            except fleet_module.FleetError as error:
                results += [{'id': c.id, 'batch': name, 'verdict': 'unrun', 'cause': 'infrastructure', 'secs': 0, 'failed': [f'gateway ready: {error}']} for c in cases]
                continue

        if not read_only:
            print(f'batch {name}: setup', file=sys.stderr, flush=True)
            setup = setup_batch(spec, name, fleet, root)
            entry['secs']['setup'] = setup['secs']
            try:
                entry['fingerprint'] = fleet.fingerprint()
            except Exception as error:
                entry['fingerprint'] = {'error': str(error)}
            if setup['failed']:
                entry['setup'] = {'failed': setup['failed']}
                results += [{'id': c.id, 'batch': name, 'verdict': 'unrun', 'cause': 'infrastructure', 'secs': 0, 'failed': ['batch setup: ' + '; '.join(setup['failed'])]} for c in cases]
                continue
        else:
            entry['secs']['setup'] = 0.0
            try:
                entry['fingerprint'] = fleet.fingerprint()
            except Exception as error:
                entry['fingerprint'] = {'error': str(error)}

        # After reset and setup, immediately before the cases: what runs and where the roles are.
        placement = attest(fleet)
        entry['placement'] = placement
        proofs = {c.id: proof_record(c.id, digests[c.id], placement, 'positive', identity['commit']) for c in cases}
        if not placement.get('ok'):
            print(f'batch {name}: attestation refused: {placement.get("failure")}', file=sys.stderr, flush=True)
            results += [{**refused(c, placement_refusal(placement), proofs[c.id], root), 'batch': name} for c in cases]
            continue

        print(f'batch {name}: running {len(cases)} cases', file=sys.stderr, flush=True)
        at = time.monotonic()
        ran = run_batch(cases, fleet, spec, root, parallel or spec.parallel, proofs)
        entry['secs']['cases'] = round(time.monotonic() - at, 1)
        results += [{**r, 'batch': name, 'evidence': str(root / r['id'])} for r in ran]

    verdict['cases'] = results
    verdict['summary'] = {**summarize(results), 'pending': len(spec.pending)}
    verdict['ok'] = (all(r['verdict'] == 'passed' for r in results) if results else bool(spec.pending or read_only))
    verdict['ended_at'] = datetime.datetime.now(datetime.timezone.utc).isoformat(timespec='seconds')
    verdict['secs']['total'] = round(time.monotonic() - began, 1)
    write_verdict(verdict_file, verdict)
    return verdict, verdict_file


def command_job(args):
    cases_file = Path(args.file) if args.file else cases_file_of(args.operation)
    verdict, verdict_file = run_job(
        args.operation, cases_file, args.batches,
        batch_filter=args.batch, case_filter=args.case,
        snapshot=args.snapshot, no_reset=args.no_reset,
        read_only=args.read_only,
        evidence=args.evidence, verdict_path=args.verdict,
        parallel=args.parallel, ready_seconds=args.ready_seconds,
        outer_clone=args.clone,
    )
    print(json.dumps({
        'job': args.operation,
        'ok': verdict['ok'],
        **verdict['summary'],
        'commit': verdict['orbit']['commit'],
        'secs': verdict['secs']['total'],
        'verdict': str(verdict_file),
    }))
    return 0 if verdict['ok'] else 1


def run_files(files, args, *, fleet=None, require_all=False, scope=None):
    if not files:
        print('no cases files selected', file=sys.stderr)
        return 3
    if fleet is None:
        fleet = fleet_module.from_environment(outer_clone=args.clone)
    jobs = []
    all_ok = True
    for path in files:
        op = declared_command(path)
        verdict, verdict_file = run_job(
            op, path, args.batches,
            snapshot=args.snapshot, no_reset=args.no_reset,
            read_only=args.read_only,
            evidence=args.evidence, parallel=args.parallel,
            ready_seconds=args.ready_seconds, fleet=fleet,
        )
        jobs.append({
            'job': op,
            'file': verdict['file'],
            'ok': verdict['ok'],
            **verdict['summary'],
            'cases': [{'id': c['id'], 'verdict': c['verdict'], 'failed': c.get('failed', [])} for c in verdict['cases']],
            'pending_cases': verdict['pending'],
            'verdict': str(verdict_file),
        })
        if not verdict['ok'] or (require_all and (verdict['pending'] or verdict['waiting'])):
            all_ok = False
    summary = {
        'ok': all_ok,
        'read_only': bool(args.read_only),
        'commit': checkout_identity()['commit'],
        'jobs': jobs,
    }
    if scope:
        summary.update(scope)
        summary['counts'] = {key: sum(job[key] for job in jobs)
                             for key in ('total', 'passed', 'failed', 'unrun', 'pending')}
    if args.verdict:
        write_verdict(Path(args.verdict), summary)
    print(json.dumps(summary, indent=2))
    return 0 if all_ok else 1


def _run_families(families, args):
    files = [path for path in sorted(PROOF_ROOT.glob('*/*.cases.yaml'))
             if families is None or path.parent.name in families]
    return run_files(files, args)


SLICE5_HOSTS = ('beast', 'sabre', 'shark')
SLICE5_IPS = dict(zip(fleet_module.ROLES, ('10.232.2.11', '10.232.2.12', '10.232.2.13'), strict=True))


def slice5_files(host, root=PROOF_ROOT):
    entries = (root / 'slice5.txt').read_text().splitlines()
    if (len(entries) != len(set(entries)) or
            any(not re.fullmatch(r'[a-z0-9-]+/[a-z0-9-]+\.cases\.yaml', entry)
                or not (root / entry).is_file() for entry in entries)):
        raise spec_module.SpecError('invalid Slice 5 suite list')
    return [root / entry for entry in entries[SLICE5_HOSTS.index(host)::len(SLICE5_HOSTS)]]


def slice5_fleet(host):
    # Check the outer clone before discovering the inner guests or sending any request.
    marker = Path('/etc/orbit/orbit-fanout')
    marker = marker if marker.is_file() else None
    hostname = socket.gethostname()
    if not re.fullmatch(r'orbit-s5-proof-[a-z0-9-]+', hostname) or marker is None:
        raise spec_module.SpecError('Slice 5 requires a disposable orbit-s5-proof-* fan-out clone')
    settings = dict(line.split('=', 1) for line in marker.read_text().splitlines() if '=' in line)
    fanout_base = settings.get('FANOUT_BASE', '')
    fanout_from = settings.get('FANOUT_FROM', '')
    if (settings.get('FANOUT_CONTAINER') != hostname or settings.get('FANOUT_HOST') != host or
            fanout_base != 'orbit-base' or
            not fanout_from.startswith(f'{fanout_base}/base-') or
            'VERSION_ID="26.04"' not in Path('/etc/os-release').read_text().splitlines()):
        raise spec_module.SpecError('clone marker must identify this host and an Ubuntu 26.04 fan-out clone')
    if any(key.startswith(('ORBIT_PROOF_', 'INCUS_')) for key in os.environ):
        raise spec_module.SpecError('Slice 5 uses the clone-local Incus and Gateway configuration')
    remote = subprocess.run(['incus', 'remote', 'get-default'], capture_output=True, text=True, timeout=10)
    if remote.returncode or remote.stdout.strip() != 'local':
        raise spec_module.SpecError('Slice 5 requires the local Incus remote')
    fleet = fleet_module.from_environment()
    for role, expected in SLICE5_IPS.items():
        if fleet.nodes[role]['ip'] != expected:
            raise spec_module.SpecError(f'expected clone address {expected} for {role}')
        if role == 'gateway':
            continue
        release = fleet.sh(role, 'cat /etc/os-release', timeout=10)
        if release.returncode or 'VERSION_ID="26.04"' not in release.stdout.splitlines():
            raise spec_module.SpecError(f'{role} must be an Ubuntu 26.04 clone guest')
    fleet.slice5_clone = True
    return fleet


def command_slice5(args):
    files = slice5_files(args.host)
    if args.suite:
        selected = set(args.suite)
        files = [path for path in files if declared_command(path) in selected]
        missing = selected - {declared_command(path) for path in files}
        if missing:
            raise spec_module.SpecError(f'not assigned to {args.host}: {", ".join(sorted(missing))}')
    if args.plan:
        for path in files:
            print(declared_command(path))
        return 0
    return run_files(files, args, fleet=slice5_fleet(args.host), require_all=True,
                     scope={'host': args.host, 'clone': socket.gethostname(), 'partial': bool(args.suite)})


# Distinct Operation-level proof aliases backed by an existing OpenAPI endpoint.
# Proof-only commands: suites that cover an operation's branches outside its main cases file.
OPERATION_PROOF_ALIASES = frozenset({'conn:event-path', 'database:write', 'gateway:auto-release:busy-swap',
                                     'node:converge:busy-swap', 'node:provider-rollout',
                                     'node:role:relocate:nats-cutover', 'node:show:restart'})


def load_suite(proof_root, batches_file):
    for path in sorted(proof_root.glob('*/*.cases.yaml')):
        loaded, raw = spec_module.load_with_raw(path, batches_file)
        yield path, loaded, raw


def validate_suite(proof_root=PROOF_ROOT, batches_file=BATCHES, openapi_path=None):
    """Validate every cases file, batch setup, slice5 manifest, and optional OpenAPI coverage."""
    proof_root = Path(proof_root)
    batches_file = Path(batches_file)
    return validate_loaded_suite(proof_root, batches_file, openapi_path, load_suite(proof_root, batches_file))


def validate_loaded_suite(proof_root, batches_file, openapi_path, suites):
    # Report an unreadable batches file before any suite errors, even for an empty suite.
    batches_file.read_text()
    errors = []
    declared_map = {}
    loaded_specs = []
    total_cases = 0
    total_pending = 0

    for path, loaded, raw in suites:
        rel = str(path.relative_to(proof_root))
        if not loaded.cases and not loaded.pending:
            errors.append(f'{rel}: has no cases or pending entries')
        if loaded.cases and not spec_module.plan(loaded):
            errors.append(f'{rel}: planned no batches')
        defs = selection.definitions_from_spec(loaded, raw)
        if len(defs) != len(loaded.cases):
            errors.append(f'{rel}: canonical definition count mismatch ({len(defs)} != {len(loaded.cases)})')
        for cmd in loaded.all_commands:
            if cmd in declared_map:
                errors.append(f'duplicate command declaration {cmd!r} in {declared_map[cmd]} and {rel}')
            else:
                declared_map[cmd] = rel
        loaded_specs.append((rel, loaded))
        total_cases += len(loaded.cases)
        total_pending += len(loaded.pending)

    if not loaded_specs:
        raise spec_module.SpecError(f'no cases files found under {proof_root}')

    # Validate slice5 manifest entries
    slice5_manifest = proof_root / 'slice5.txt'
    if slice5_manifest.is_file():
        for host in SLICE5_HOSTS:
            slice5_files(host, root=proof_root)

    openapi_summary = None
    if openapi_path is not None:
        openapi_doc = json.loads(Path(openapi_path).read_text())
        endpoints = []
        openapi_ops = {}
        for api_path, methods in sorted(openapi_doc.get('paths', {}).items()):
            rx = re.compile('^' + re.sub(r'\{[^}]+\}', r'[^/]+', api_path) + '$')
            for method, details in sorted(methods.items()):
                if method.lower() not in ('get', 'post', 'put', 'patch', 'delete'):
                    continue
                op_id = details.get('operationId', '')
                ep = {
                    'op_id': op_id,
                    'method': method.upper(),
                    'path': api_path,
                    'rx': rx,
                    'exercised_by': set(),
                }
                endpoints.append(ep)
                openapi_ops[op_id] = ep

        for rel, loaded in loaded_specs:
            for case in loaded.cases:
                for sec, items in [('setup', case.setup)] + [
                    ('act', stage.act) for stage in case.stages
                ] + [('expect', stage.expect) for stage in case.stages]:
                    for step in items:
                        if step.name == 'api':
                            method = str(step.args.get('method', 'GET')).upper()
                            raw_path = str(step.args.get('path', ''))
                            norm_path = raw_path if raw_path.startswith('/') else '/api/v1/' + raw_path
                            norm_path = re.sub(r'\$\{[^}]+\}', 'PLACEHOLDER', norm_path.split('?')[0])
                            matched = [ep for ep in endpoints if ep['method'] == method and ep['rx'].match(norm_path)]
                            if not matched:
                                errors.append(f'{rel} case {case.id} ({sec}): unmatched API call {method} {raw_path}')
                            elif sec in ('act', 'expect'):
                                for ep in matched:
                                    ep['exercised_by'].add(rel)
                        elif step.name == 'mcp':
                            tool = step.args.get('tool')
                            if tool:
                                if tool in openapi_ops and sec in ('act', 'expect'):
                                    openapi_ops[tool]['exercised_by'].add(rel)
                            elif 'mcp-tools' in openapi_ops and sec in ('act', 'expect'):
                                openapi_ops['mcp-tools']['exercised_by'].add(rel)
                        elif step.name == 'mcp_list':
                            if 'mcp-tools' in openapi_ops and sec in ('act', 'expect'):
                                openapi_ops['mcp-tools']['exercised_by'].add(rel)

        declared_ids = {cmd.replace(':', '-'): (cmd, rel) for cmd, rel in declared_map.items()}
        unknown_cmds = [
            f'{cmd} ({rel})'
            for op_id, (cmd, rel) in sorted(declared_ids.items())
            if op_id not in openapi_ops and cmd not in OPERATION_PROOF_ALIASES
        ]
        if unknown_cmds:
            errors.append(f'unknown/obsolete declared commands ({len(unknown_cmds)}): {", ".join(unknown_cmds)}')

        missing_declared = sorted(set(openapi_ops) - set(declared_ids))
        if missing_declared:
            errors.append(f'OpenAPI operations missing command declaration ({len(missing_declared)}): {", ".join(missing_declared)}')

        unexercised = sorted(op_id for op_id, ep in openapi_ops.items() if not ep['exercised_by'])
        if unexercised:
            errors.append(f'OpenAPI operations not exercised in act/expect ({len(unexercised)}): {", ".join(unexercised)}')

        openapi_summary = {
            'operations': len(openapi_ops),
            'declared': len(openapi_ops) - len(missing_declared),
            'exercised': len(openapi_ops) - len(unexercised),
        }

    if errors:
        raise spec_module.SpecError('\n'.join(errors))

    return {
        'ok': True,
        'files': len(loaded_specs),
        'commands': len(declared_map),
        'cases': total_cases,
        'pending': total_pending,
        'openapi': openapi_summary,
    }


def command_validate(args):
    openapi = args.openapi
    if openapi is None and not args.no_openapi:
        default_openapi = fleet_module.CHECKOUT / 'docs' / 'openapi.json'
        if default_openapi.is_file():
            openapi = str(default_openapi)
    report = validate_suite(
        proof_root=args.proof_root,
        batches_file=args.batches,
        openapi_path=openapi,
    )
    print(json.dumps(report, indent=2))
    return 0


def command_slice(args):
    families = [f.strip() for f in args.families.split(',') if f.strip()] if args.families else None
    return _run_families(families, args)


def command_family(args):
    return _run_families([args.name], args)


def main(argv=None):
    parser = argparse.ArgumentParser(prog='runner')
    commands = parser.add_subparsers(dest='command', required=True)

    p_plan = commands.add_parser('plan', help='print the ordered batches and cases; no fleet')
    p_plan_target = p_plan.add_mutually_exclusive_group(required=True)
    p_plan_target.add_argument('--file')
    p_plan_target.add_argument('--command', dest='command_name')
    p_plan.add_argument('--batches', default=str(BATCHES))
    p_plan.add_argument('--json', action='store_true')
    p_plan.add_argument('--steps', action='store_true')
    p_plan.add_argument('--lines', action='store_true')
    p_plan.add_argument('--budgets', action='store_true')

    p_validate = commands.add_parser('validate', help='validate all cases files, batches, and OpenAPI operation coverage')
    p_validate.add_argument('--proof-root', default=str(PROOF_ROOT))
    p_validate.add_argument('--batches', default=str(BATCHES))
    p_validate.add_argument('--openapi', default=None, help='path to docs/openapi.json (default: repo docs/openapi.json)')
    p_validate.add_argument('--no-openapi', action='store_true', help='skip OpenAPI coverage check')

    p_case = commands.add_parser('case', help='run one case on the inner fleet')
    p_case.add_argument('id')
    p_case.add_argument('--file', required=True)
    p_case.add_argument('--batches', default=str(BATCHES))
    p_case.add_argument('--negative', action='store_true')
    p_case.add_argument('--control', help='receipt.json of a matched control run; without it the control runs first')
    p_case.add_argument('--evidence')

    p_setup = commands.add_parser('setup', help='run batch setup steps on the inner fleet')
    p_setup.add_argument('batch')
    p_setup.add_argument('--file', required=True)
    p_setup.add_argument('--batches', default=str(BATCHES))
    p_setup.add_argument('--evidence')

    p_batch = commands.add_parser('batch', help='run every case of one batch on the inner fleet')
    p_batch.add_argument('batch')
    p_batch.add_argument('--file', required=True)
    p_batch.add_argument('--batches', default=str(BATCHES))
    p_batch.add_argument('--evidence')
    p_batch.add_argument('--parallel', type=int)
    p_batch.add_argument('--only')

    p_job = commands.add_parser('job', help='standalone proof job for one command on the inner fleet')
    p_job.add_argument('operation', metavar='FAMILY:COMMAND')
    p_job.add_argument('--file')
    p_job.add_argument('--batches', default=str(BATCHES))
    p_job.add_argument('--batch', action='append')
    p_job.add_argument('--case', action='append')
    p_job.add_argument('--snapshot', default='base')
    p_job.add_argument('--no-reset', action='store_true')
    p_job.add_argument('--read-only', action='store_true', help='run read_only cases only without reset or setup')
    p_job.add_argument('--clone', help='fan-out clone name on the host (e.g. orbit-fixture)')
    p_job.add_argument('--evidence')
    p_job.add_argument('--verdict')
    p_job.add_argument('--parallel', type=int)
    p_job.add_argument('--ready-seconds', type=int, default=fleet_module.READY_SECONDS)

    p_slice = commands.add_parser('slice', help='run every cases file for the selected families')
    p_slice.add_argument('--families', help='comma-separated family names (default: all)')
    p_slice.add_argument('--batches', default=str(BATCHES))
    p_slice.add_argument('--snapshot', default='base')
    p_slice.add_argument('--no-reset', action='store_true')
    p_slice.add_argument('--read-only', action='store_true', help='run read_only cases only without reset or setup')
    p_slice.add_argument('--clone', help='fan-out clone name on the host (e.g. orbit-fixture)')
    p_slice.add_argument('--evidence')
    p_slice.add_argument('--verdict')
    p_slice.add_argument('--parallel', type=int)
    p_slice.add_argument('--ready-seconds', type=int, default=fleet_module.READY_SECONDS)

    p_family = commands.add_parser('family', help='run every cases file for one family')
    p_family.add_argument('name', metavar='FAMILY')
    p_family.add_argument('--batches', default=str(BATCHES))
    p_family.add_argument('--snapshot', default='base')
    p_family.add_argument('--no-reset', action='store_true')
    p_family.add_argument('--read-only', action='store_true', help='run read_only cases only without reset or setup')
    p_family.add_argument('--clone', help='fan-out clone name on the host (e.g. orbit-fixture)')
    p_family.add_argument('--evidence')
    p_family.add_argument('--verdict')
    p_family.add_argument('--parallel', type=int)
    p_family.add_argument('--ready-seconds', type=int, default=fleet_module.READY_SECONDS)

    p_slice5 = commands.add_parser('slice5', help='run the Slice 5 suites on a disposable fan-out clone')
    p_slice5.add_argument('--host', choices=SLICE5_HOSTS, required=True)
    p_slice5.add_argument('--suite', action='append', metavar='FAMILY:COMMAND', help='rerun an assigned suite')
    p_slice5.add_argument('--plan', action='store_true', help='list this host’s suites without contacting Incus')
    p_slice5.add_argument('--evidence')
    p_slice5.add_argument('--verdict')
    p_slice5.set_defaults(batches=BATCHES, snapshot='base', no_reset=False, read_only=False,
                          parallel=None, ready_seconds=fleet_module.READY_SECONDS)

    args = parser.parse_args(argv)
    try:
        dispatch = {
            'plan': command_plan,
            'validate': command_validate,
            'case': command_case,
            'setup': command_setup,
            'batch': command_batch,
            'job': command_job,
            'slice': command_slice,
            'slice5': command_slice5,
            'family': command_family,
        }
        return dispatch[args.command](args)
    except spec_module.SpecError as error:
        print(f'cases file refused: {error}', file=sys.stderr)
        return 3


if __name__ == '__main__':
    sys.exit(main())
