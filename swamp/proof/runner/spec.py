"""Load, check and resolve a cases file and the batch list. No fleet is needed.

Validates declarative Orbit Swamp proof specs for HTTP API and MCP operations on the Gateway -> NATS -> agent fleet.
"""
import copy
import re
from dataclasses import dataclass, field
from pathlib import Path

import fleet as fleet_module
import registry
import steps as steps_module
import yaml

NODES = ('gateway', 'app-dev', 'app-prod')
SECTIONS = ('setup', 'act', 'expect', 'negative')
PLACEHOLDER = re.compile(r'\$\{([^}]+)\}')
NODE_VALUE = re.compile(r'(%s)\.(ip|name|domain_suffix)$' % '|'.join(NODES))
NODE_KEYS = {'on', 'from', 'to', 'node', 'nodes', 'sources', 'consumer', 'serving', 'as'}
NODE_PLACEHOLDER = re.compile(r'\$\{(%s)\.(ip|name|domain_suffix)\}' % '|'.join(NODES))
FILE_KEYS = {'command', 'commands', 'chart', 'target', 'sources', 'baseline', 'vars', 'fixtures', 'uncovered', 'waits', 'cases', 'spread', 'parallel', 'batches'}
CASE_KEYS = {'id', 'batch', 'covers', 'summary', 'setup', 'act', 'expect', 'stages', 'variants', 'fails_today', 'fails_on_base', 'negative', 'timeout', 'node', 'exclusive', 'read_only', 'waits', 'pending'}
DEFAULT_PARALLEL = 2
BATCH_START_SECONDS = 300
DEFAULT_BATCH_BUDGET = BATCH_START_SECONDS + 1800


class SpecError(Exception):
    pass


@dataclass
class Step:
    name: str
    args: dict
    where: str = ''


@dataclass
class Stage:
    act: list
    expect: list


@dataclass
class Case:
    id: str
    batch: str
    covers: list
    summary: str
    setup: list
    stages: list
    negative: dict | None
    timeout: int
    fails_today: str | None = None
    node: str | None = None
    lock: str = 'node'
    exclusive: bool = False
    fails_on_base: bool = False
    read_only: bool = False
    waits: str | None = None
    pending: str | None = None


@dataclass
class Spec:
    command: str
    chart: str
    target: str
    sources: list
    baseline: list
    cases: list
    batches: dict = field(default_factory=dict)
    spread: list = field(default_factory=list)
    parallel: int = DEFAULT_PARALLEL
    waiting: dict = field(default_factory=dict)
    pending: dict = field(default_factory=dict)
    commands: list = field(default_factory=list)

    @property
    def all_commands(self):
        return [self.command, *self.commands]

    def case(self, case_id):
        for case in self.cases:
            if case.id == case_id:
                return case
        raise SpecError('unknown case: ' + case_id)


class Loader(yaml.SafeLoader):
    """YAML 1.2 booleans: only true and false. Plain `on` is a key of the steps, not a boolean."""


Loader.yaml_implicit_resolvers = {
    key: [(tag, regexp) for tag, regexp in resolvers if tag != 'tag:yaml.org,2002:bool']
    for key, resolvers in yaml.SafeLoader.yaml_implicit_resolvers.items()
}
Loader.add_implicit_resolver('tag:yaml.org,2002:bool', re.compile(r'^(?:true|false)$'), list('tf'))


def read_yaml(path):
    try:
        text = Path(path).read_text()
    except OSError as error:
        raise SpecError(f'{path}: {error}') from error
    return _parse_yaml(path, text)


def _parse_yaml(path, text):
    try:
        data = yaml.load(text, Loader=Loader)
    except yaml.YAMLError as error:
        raise SpecError(f'{path}: {error}') from error
    if not isinstance(data, dict):
        raise SpecError(f'{path}: not a mapping')
    return data


class Each(list):
    """The results of one placeholder that holds a list: the row or step that uses it stands once per item."""


def subst(value, context):
    """Replace `${name}` for the names in `context`. A string that is one placeholder takes the value as it is."""
    if isinstance(value, str):
        whole = PLACEHOLDER.fullmatch(value)
        if whole:
            return copy.deepcopy(context[whole[1]]) if whole[1] in context else value
        lists = {name for name in PLACEHOLDER.findall(value) if isinstance(context.get(name), list)}
        if len(lists) > 1:
            raise SpecError(f'one list placeholder per string: {value}')
        if lists:
            name = lists.pop()
            return Each(subst(value.replace('${' + name + '}', str(item)), context) for item in context[name])
        return PLACEHOLDER.sub(lambda match: str(context[match[1]]) if match[1] in context else match[0], value)
    if isinstance(value, dict):
        items = {key: subst(item, context) for key, item in value.items()}
        results = [{}]
        for key, item in items.items():
            results = [{**result, key: choice} for result in results for choice in (item if isinstance(item, Each) else [item])]
        return Each(results) if any(isinstance(item, Each) for item in items.values()) else items
    if isinstance(value, list):
        results = []
        for item in value:
            found = subst(item, context)
            results.extend(found if isinstance(found, Each) else [found])
        return results
    return value


def splice(items, variables, where, seen=()):
    """Replace each `"@name"` item by the list `vars` holds under that name."""
    result = []
    for item in items:
        if isinstance(item, str) and item.startswith('@'):
            name = item[1:]
            if name not in variables:
                raise SpecError(f'{where}: unknown var @{name}')
            if name in seen:
                raise SpecError(f'{where}: var @{name} refers to itself')
            result.extend(splice(variables[name], variables, where, seen + (name,)))
        else:
            result.append(item)
    return result


def parse_step(raw, section, where):
    if not isinstance(raw, dict) or len(raw) != 1:
        raise SpecError(f'{where}: a step is a mapping with one key')
    name, args = next(iter(raw.items()))
    if name == 'use':
        return name, args
    steps_table = registry.table()
    if name not in steps_table:
        raise SpecError(f'{where}: unknown step {name}')
    declared = steps_table[name]
    allowed, required, optional = declared.phases, declared.required, declared.optional
    if section not in allowed:
        raise SpecError(f'{where}: step {name} is not allowed in {section}')
    if not isinstance(args, dict):
        raise SpecError(f'{where}: step {name} takes a mapping')
    missing = required - set(args)
    if missing:
        raise SpecError(f'{where}: step {name} lacks {sorted(missing)}')
    extra = set(args) - required - optional
    if extra:
        raise SpecError(f'{where}: step {name} has unknown keys {sorted(extra)}')
    return name, args


def expand_steps(raw_steps, section, where, file_vars, fixtures, static, depth=0):
    if not isinstance(raw_steps, list):
        raise SpecError(f'{where}: must be a list of steps')
    steps = []
    for index, raw in enumerate(raw_steps):
        label = f'{where}[{index}]'
        name, args = parse_step(raw, section, label)
        if name == 'use':
            steps.extend(use_fixture(args, section, label, file_vars, fixtures, static, depth))
            continue
        replaced = subst(args, static)
        for item in replaced if isinstance(replaced, Each) else [replaced]:
            steps.append(Step(name, item, label))
    return steps


def use_fixture(args, section, label, file_vars, fixtures, static, depth):
    if depth > 3:
        raise SpecError(f'{label}: fixtures nest too deep')
    params = {'fixture': args} if isinstance(args, str) else subst(dict(args or {}), static)
    name = params.pop('fixture', None)
    if name not in fixtures:
        raise SpecError(f'{label}: unknown fixture {name}')
    fixture = fixtures[name]
    declared = fixture.get('params') or {}
    unknown = set(params) - set(declared)
    if unknown:
        raise SpecError(f'{label}: fixture {name} has no params {sorted(unknown)}')
    context = {**static, **declared, **params}
    return expand_steps(subst(fixture.get('steps') or [], context), section, f'{label}:{name}', file_vars, fixtures, context, depth + 1)


def placeholders(value):
    if isinstance(value, str):
        return set(PLACEHOLDER.findall(value))
    if isinstance(value, dict):
        return set().union(*(placeholders(item) for item in value.values())) if value else set()
    if isinstance(value, list):
        return set().union(*(placeholders(item) for item in value)) if value else set()
    return set()


def bound_names(steps, extra):
    """Names bound by steps via `binds` or `save`."""
    names = set(extra)
    definitions = registry.table()
    for step in steps:
        definition = definitions.get(step.name)
        if definition is not None and definition.binds is not None:
            names.update(definition.binds(step.args))
        saved = step.args.get('save')
        if isinstance(saved, dict):
            names.update(saved.values())
        elif isinstance(saved, str):
            names.add(saved)
    return names


def check_names(case_id, steps, variant_keys):
    bound = bound_names(steps, variant_keys)
    for step in steps:
        for name in placeholders(step.args):
            if name not in bound and not NODE_VALUE.match(name):
                raise SpecError(f'case {case_id} {step.where}: unknown placeholder ${{{name}}}')


def build_cases(raw, file_vars, fixtures, static, batches):
    variants = raw.get('variants') if isinstance(raw, dict) else None
    if variants is None:
        return [build_case(raw, file_vars, fixtures, static, batches)]
    if not (isinstance(variants, list) and variants and all(isinstance(item, dict) and 'name' in item for item in variants)):
        raise SpecError(f"case {raw.get('id')}: variants is a list of mappings that each have a name")
    cases = []
    for variant in variants:
        values = {key: item for key, item in variant.items() if key != 'name'}
        case = build_case({key: item for key, item in raw.items() if key != 'variants'}, {**file_vars, **values}, fixtures, {**static, **values}, batches)
        case.id = f"{case.id}[{variant['name']}]"
        cases.append(case)
    return cases


def build_case(raw, file_vars, fixtures, static, batches):
    if not isinstance(raw, dict):
        raise SpecError('a case is a mapping')
    case_id = raw.get('id')
    where = f'case {case_id}'
    unknown = set(raw) - CASE_KEYS
    if unknown:
        raise SpecError(f'{where}: unknown keys {sorted(unknown)}')
    for key in ('id', 'batch', 'covers', 'summary'):
        if key not in raw:
            raise SpecError(f'{where}: missing {key}')
    if raw['batch'] not in batches:
        raise SpecError(f"{where}: unknown batch {raw['batch']}")
    if not isinstance(raw['covers'], list):
        raise SpecError(f'{where}: covers is a list')
    setup = expand_steps(raw.get('setup') or [], 'setup', f'{where} setup', file_vars, fixtures, static)
    if 'stages' in raw:
        if 'act' in raw or 'expect' in raw:
            raise SpecError(f'{where}: stages replaces act and expect')
        pairs = raw['stages']
        if not isinstance(pairs, list) or not pairs:
            raise SpecError(f'{where}: stages is a list')
    elif 'act' in raw and 'expect' in raw:
        pairs = [{'act': raw['act'], 'expect': raw['expect']}]
    else:
        raise SpecError(f'{where}: needs act and expect, or stages')
    stages = []
    for number, pair in enumerate(pairs):
        label = f'{where} stage {number}' if 'stages' in raw else where
        if not isinstance(pair, dict) or set(pair) - {'act', 'expect'} or 'act' not in pair:
            raise SpecError(f'{label}: a stage has act and expect')
        stages.append(Stage(expand_steps(pair['act'], 'act', f'{label} act', file_vars, fixtures, static),
                            expand_steps(pair.get('expect') or [], 'expect', f'{label} expect', file_vars, fixtures, static)))
    negative = raw.get('negative')
    if negative is not None:
        if not isinstance(negative, dict) or set(negative) - {'after', 'do', 'must_fail'}:
            raise SpecError(f'{where}: negative has after, do and must_fail')
        negative = dict(negative, do=expand_steps(negative.get('do') or [], 'negative', f'{where} negative', file_vars, fixtures, static))
    all_steps = setup + [step for stage in stages for step in stage.act + stage.expect] + (negative['do'] if negative else [])
    check_names(case_id, all_steps, set())
    for step in all_steps:
        for problem in steps_module.step_assertion_problems(step.name, step.args):
            raise SpecError(f'case {case_id} {step.where} {step.name}: {problem}')
    if raw.get('node') is not None and raw['node'] not in NODES:
        raise SpecError(f"{where}: node is one of {NODES}")
    for flag in ('exclusive', 'fails_on_base', 'read_only'):
        if not isinstance(raw.get(flag, False), bool):
            raise SpecError(f'{where}: {flag} is true or false')
    read_only = raw.get('read_only', False)
    if read_only:
        check_read_only(where, setup, stages, negative)
    return Case(
        case_id, raw['batch'], raw['covers'], raw['summary'], setup, stages, negative,
        int(raw.get('timeout', 180)), raw.get('fails_today'), raw.get('node'),
        exclusive=raw.get('exclusive', False), fails_on_base=raw.get('fails_on_base', False),
        read_only=read_only,
    )


def is_read_step(step):
    """Whether a step cannot change the fleet. The api step sends its request before it checks `expect`, so
    `expect.request: none` only reports a write after the fact: the method and path alone decide, and the step must
    also assert that no Operation started."""
    if step.name == 'api':
        return (fleet_module.is_read_request(step.args['method'], step.args['path'])
                and (step.args.get('expect') or {}).get('request') == 'none')
    return step.name in registry.locked('read')


def check_read_only(where, setup, stages, negative):
    if setup or negative:
        raise SpecError(f'{where}: a read_only case has no setup and no negative')
    for stage in stages:
        for step in stage.act + stage.expect:
            if not is_read_step(step):
                raise SpecError(f'{where}: read_only refuses {step.where} {step.name}; use a read step, or a GET, HEAD, '
                                'or OPTIONS of a path that changes nothing with expect.request: none')


def case_steps(case):
    return case.setup + [step for stage in case.stages for step in stage.act + stage.expect] + (case.negative['do'] if case.negative else [])


def lock_of(case, target):
    steps = case_steps(case)
    names = {step.name for step in steps}
    other_node = any(step.args.get(key) not in (None, target) for step in steps if step.name in registry.naming_node() for key in ('on', 'node'))
    if case.exclusive or names & registry.locked('global') or other_node:
        return 'all'
    if all(is_read_step(step) for step in steps):
        return 'read'
    return 'node'


def swap_roles(value, first, second, key=None):
    pair = {first: second, second: first}
    if isinstance(value, str):
        value = pair.get(value) if key in NODE_KEYS and value in pair else value
        return NODE_PLACEHOLDER.sub(lambda found: '${%s.%s}' % (pair.get(found[1], found[1]), found[2]), value)
    if isinstance(value, dict):
        return {name: swap_roles(item, first, second, name) for name, item in value.items()}
    if isinstance(value, list):
        return [swap_roles(item, first, second, key) for item in value]
    return value


def exchange(items, first, second):
    return [Step(step.name, swap_roles(step.args, first, second), step.where) for step in items]


def place(cases, target, spread):
    turn = 0
    for case in cases:
        case.lock = lock_of(case, target)
        if case.node is None:
            case.node = target
            if case.lock != 'all' and spread:
                case.node = spread[turn % len(spread)]
                turn += 1
        if case.node != target:
            case.setup = exchange(case.setup, target, case.node)
            case.stages = [Stage(exchange(stage.act, target, case.node), exchange(stage.expect, target, case.node)) for stage in case.stages]
            if case.negative:
                case.negative = dict(case.negative, do=exchange(case.negative['do'], target, case.node))


def batch_budget(definition):
    return (definition or {}).get('budget_seconds', DEFAULT_BATCH_BUDGET)


def check_batches(where, batches):
    for name, definition in batches.items():
        budget = batch_budget(definition)
        if type(budget) is not int or budget <= BATCH_START_SECONDS:
            raise SpecError(f'{where}: batch {name}: budget_seconds must be a whole number above {BATCH_START_SECONDS}')


def check_unbuilt(case, pending_reason):
    """A step declared without a function cannot run: only a `pending` case that names it may use it."""
    table = registry.table()
    unbuilt = sorted({step.name for step in case_steps(case) if table[step.name].function is None})
    if not unbuilt:
        return
    if pending_reason is None:
        raise SpecError(f'case {case.id}: steps {unbuilt} are not built yet; mark the case pending')
    missing = [name for name in unbuilt if name not in pending_reason]
    if missing:
        raise SpecError(f'case {case.id}: pending reason must name the missing fixtures {missing}')


def file_batches(cases_file, data, shared):
    own = data.get('batches') or {}
    if not isinstance(own, dict):
        raise SpecError(f'{cases_file}: batches maps a batch name to its definition')
    clash = sorted(set(own) & set(shared))
    if clash:
        raise SpecError(f'{cases_file}: batches {clash} are already shared batches')
    check_batches(cases_file, own)
    return {**shared, **own}


_BATCHES_CACHE = {}


def _shared_batches(path):
    try:
        raw = Path(path).read_bytes()
        key = (Path(path).resolve(), raw)
    except OSError as error:
        raise SpecError(f'{path}: {error}') from error
    batches = _BATCHES_CACHE.get(key)
    if batches is None:
        batches = _parse_yaml(path, raw.decode()).get('batches')
        if not isinstance(batches, dict) or not batches:
            raise SpecError(f'{path}: no batches')
        check_batches(path, batches)
    return key, batches


def load(cases_file, batches_file):
    return load_with_raw(cases_file, batches_file)[0]


def load_with_raw(cases_file, batches_file):
    cache_key, shared = _shared_batches(batches_file)
    data = read_yaml(cases_file)
    unknown = set(data) - FILE_KEYS
    if unknown:
        raise SpecError(f'{cases_file}: unknown keys {sorted(unknown)}')
    batches = file_batches(cases_file, data, copy.deepcopy(shared))
    for name, definition in batches.items():
        expand_steps((definition or {}).get('setup') or [], 'setup', f'batch {name} setup', {}, {}, {})
    for key in ('command', 'chart', 'target', 'sources', 'cases'):
        if key not in data:
            raise SpecError(f'{cases_file}: missing {key}')
    if data['target'] not in NODES or not set(data['sources']) <= set(NODES):
        raise SpecError(f'{cases_file}: target and sources must be of {NODES}')
    file_vars = data.get('vars') or {}
    fixtures = data.get('fixtures') or {}
    static = {'sources': list(data['sources'])}
    waits = data.get('waits') or {}
    if not isinstance(waits, dict) or not all(isinstance(reason, str) and reason.strip() for reason in waits.values()):
        raise SpecError(f'{cases_file}: waits maps a name to its reason')
    cases, seen, waiting, pending_map = [], set(), {}, {}
    for raw in data['cases']:
        wait = raw.get('waits') if isinstance(raw, dict) else None
        if wait is not None and wait not in waits:
            raise SpecError(f"case {raw.get('id')}: waits names no reason of the file's waits")
        pending_reason = raw.get('pending') if isinstance(raw, dict) else None
        if pending_reason is not None and (not isinstance(pending_reason, str) or not pending_reason.strip()):
            raise SpecError(f"case {raw.get('id')}: pending must be a non-empty reason string")
        cleaned = {key: item for key, item in raw.items() if key not in ('waits', 'pending')} if (wait is not None or pending_reason is not None) else raw
        for case in build_cases(cleaned, file_vars, fixtures, static, batches):
            check_unbuilt(case, pending_reason)
            if case.id in seen:
                raise SpecError(f'case {case.id} appears twice')
            seen.add(case.id)
            if pending_reason is not None:
                case.pending = pending_reason.strip()
                pending_map[case.id] = case
            elif wait is not None:
                case.waits = waits[wait]
                waiting[case.id] = case
            else:
                cases.append(case)
    extra_commands = data.get('commands') or []
    if (
        not isinstance(extra_commands, list)
        or not all(isinstance(item, str) and item.strip() for item in extra_commands)
        or len(extra_commands) != len(set(extra_commands))
        or data['command'] in extra_commands
    ):
        raise SpecError(f'{cases_file}: commands must be a list of unique non-empty command names distinct from command')
    spread = data.get('spread') or []
    if not isinstance(spread, list) or not set(spread) <= set(NODES):
        raise SpecError(f'{cases_file}: spread is a list of {NODES}')
    parallel = data.get('parallel', DEFAULT_PARALLEL)
    if type(parallel) is not int or not 1 <= parallel <= 16:
        raise SpecError(f'{cases_file}: parallel is a whole number from 1 to 16')
    place(cases, data['target'], spread)
    loaded = Spec(data['command'], data['chart'], data['target'], list(data['sources']), data.get('baseline') or [], cases, batches, spread, parallel, waiting, pending_map, list(extra_commands))
    if cache_key not in _BATCHES_CACHE:
        # Keep only the current suite's file, after validation succeeds.
        _BATCHES_CACHE.clear()
        _BATCHES_CACHE[cache_key] = shared
    return loaded, data


def plan(spec):
    return [
        {'batch': name, 'summary': definition.get('summary', ''), 'budget_seconds': batch_budget(definition),
         'cases': [case.id for case in spec.cases if case.batch == name]}
        for name, definition in spec.batches.items() if any(case.batch == name for case in spec.cases)
    ]


def expand_args(name, args):
    results = [dict(args)]
    for key in (registry.table()[name].expand if name in registry.table() else ()):
        if any(isinstance(result.get(key), list) for result in results):
            results = [{**result, key: item} for result in results for item in (result[key] if isinstance(result[key], list) else [result.get(key)])]
    return results
