"""Load, check and resolve a cases file and the batch list. No fleet is needed.

Format: docs/reference/verification-cases. `load` returns a Spec whose cases already have their fixtures
inserted, their `"@name"` lists spliced and their static placeholders (`${proto}`, `${sources}`) replaced.
The placeholders that need the fleet (`${port}`, `${gateway.src}`) stay in the steps for the runner.
"""
import copy
import re
from dataclasses import dataclass, field
from pathlib import Path

import yaml

NODES = ('gateway', 'app-dev', 'app-prod')
SECTIONS = ('setup', 'act', 'expect', 'negative')
PLACEHOLDER = re.compile(r'\$\{([^}]+)\}')
NODE_VALUE = re.compile(r'(%s)\.(id|src|src6|wg)$' % '|'.join(NODES))
# Step keys whose value is a Node name, or a list of them.
NODE_KEYS = {'on', 'from', 'to', 'node', 'nodes', 'consumer', 'serving', 'choose'}
NODE_PLACEHOLDER = re.compile(r'\$\{(%s)\.(id|src|src6|wg)\}' % '|'.join(NODES))
# step -> (sections it may stand in, required keys, optional keys)
STEPS = {
    'listener': (('setup',), {'on'}, {'proto', 'family', 'ports', 'block'}),
    'ufw_rule': (('setup',), {'on', 'action', 'proto', 'port'}, {'as', 'from', 'above', 'below', 'family', 'comment'}),
    'fault': (('setup', 'act'), set(), {'on', 'command', 'fail_after', 'phase', 'clear'}),
    'busy_node': (('setup',), {'on'}, {'command', 'seconds'}),
    'ipv6_addresses': (('setup',), {'nodes'}, set()),
    'cli': (('setup', 'act'), {'run'}, {'forms', 'tty', 'expect', 'as', 'save'}),
    'api': (('setup', 'act', 'expect'), {'method', 'path'}, {'body', 'key', 'expect', 'save', 'as'}),
    'mcp': (('act',), {'tool'}, {'arguments', 'expect', 'save', 'is_error'}),
    'events_listen': (('setup',), set(), set()),
    'events': (('expect',), {'has'}, {'none', 'seconds'}),
    'executor_families': (('setup',), {'on', 'without'}, set()),
    'database_facts': (('setup', 'expect'), set(), {'slug', 'server', 'names', 'role_login', 'tables', 'operation', 'transient_recipient', 'expect'}),
    'websocket_facts': (('setup', 'expect'), set(), {'registry', 'app', 'operation', 'serving', 'seconds', 'reverb', 'reverb_key', 'held', 'env', 'within', 'since', 'expect', 'save'}),
    'websocket_hold': (('setup',), {'app', 'as'}, set()),
    'dump_file': (('setup',), {'path'}, {'on', 'content', 'gzip', 'owner', 'kind', 'target', 'save'}),
    'database_plant': (('setup',), set(), {'server', 'database', 'record', 'legacy', 'role', 'alter', 'grant', 'revoke', 'user', 'valkey'}),
    'database_recipient_clear': (('setup',), {'on'}, set()),
    'env_host_fixture': (('setup',), {'name', 'save'}, {'env', 'owner', 'laravel'}),
    'env_prod_fixture': (('setup',), {'save'}, set()),
    'env_values': (('expect',), {'instance'}, {'expect'}),
    'metrics_fixture': (('setup',), {'on'}, {'enabled', 'converge'}),
    'grafana_credential': (('setup',), {'save'}, set()),
    'grafana_login': (('setup', 'expect'), {'on', 'password', 'expect'}, set()),
    'grafana_down': (('setup',), {'on'}, set()),
    'grafana_up': (('act',), {'on'}, set()),
    'prometheus_down': (('setup', 'act'), {'on'}, set()),
    'prometheus_up': (('act',), {'on'}, set()),
    'metrics_scrape': (('setup', 'act', 'expect'), {'on'}, {'save', 'expect'}),
    'analytics_fixture': (('setup',), {'on'}, set()),
    'detect_fixture': (('setup',), set(), {'head', 'releases', 'reset_log', 'credentials'}),
    'detect_plant': (('setup',), set(), {'age', 'app', 'project'}),
    'detect_facts': (('setup', 'expect'), set(), {'project', 'expect', 'save'}),
    'plausible_facts': (('setup', 'expect'), {'on'}, {'expect', 'save'}),
    'plausible_fault': (('setup', 'act', 'expect'), {'on', 'do'}, set()),
    'vault_fixture': (('setup',), set(), set()),
    'vault_credentials': (('setup',), set(), set()),
    'vault_facts': (('setup', 'expect'), set(), {'operation', 'activity', 'wrong', 'expect'}),
    'artisan': (('setup', 'act'), {'run'}, {'expect', 'save'}),
    'agent_key': (('setup', 'expect'), {'on'}, {'expect', 'save', 'seconds'}),
    'agent_plant': (('setup',), {'on', 'kind'}, set()),
    'agent_verifier_plant': (('setup',), {'on'}, set()),
    'caddy_validate_fault': (('setup', 'act'), {'on'}, {'clear'}),
    'file_text': (('setup', 'expect'), {'on', 'path'}, {'has', 'lacks'}),
    'probe': (SECTIONS, {'from', 'to', 'port', 'expect'}, {'id', 'proto', 'family'}),
    'ufw': (('expect',), {'on', 'rows'}, {'family', 'absent'}),
    'record': (('expect',), {'list'}, {'node', 'where', 'count', 'min', 'order', 'args', 'section', 'via'}),
    'service': (('setup', 'act', 'expect'), {'on', 'name', 'state'}, set()),
    # A systemd unit on a Node as process:create leaves it: its loaded, active and boot state, User=, and its file with Orbit's
    # X-Orbit-Process-ID marker; `unit_plant` is an outside change to that file (a labelled case input).
    'unit_facts': (('setup', 'expect'), {'on', 'unit'}, {'expect', 'marker'}),
    'unit_plant': (('setup', 'act'), {'on', 'unit', 'kind'}, set()),
    # process:create's Process containers: `container_facts` reads one by name (labels and environment names only, never a value);
    # `container_plant` replaces it with an unlabelled one (a labelled case input). `path_facts` reads one path's type, mode and owner.
    'container_facts': (('setup', 'expect'), {'on', 'name'}, {'expect', 'env_name'}),
    'container_plant': (('setup', 'act'), {'on', 'name', 'kind'}, set()),
    'path_facts': (('setup', 'expect'), {'on', 'path'}, {'expect'}),
    'package': (('expect',), {'on', 'any'}, set()),
    'ansible_changes': (('expect',), {'operation', 'phases', 'changed'}, set()),
    'doctor': (('expect',), {'node', 'drift'}, set()),
    'unchanged': (('expect',), {'since'}, {'except', 'what', 'request'}),
    'ufw_concurrency': (('expect',), {'on'}, set()),
    'ufw_delete': (('setup', 'negative'), {'on', 'to'}, {'from'}),
    'agent_report': (('setup',), {'node'}, set()),
    'node_down': (('setup',), {'node'}, set()),
    'node_access_remove': (('setup',), {'consumer', 'serving'}, set()),
    'node_fixture': (('setup',), {'kind', 'as'}, {'consumer', 'serving', 'rule'}),
    'recorded_request': (('act',), {'node', 'caller', 'expect'}, {'agent', 'age'}),
    'executor_key': (('setup',), set(), set()),
    'executor_order': (('act', 'expect'), {'on', 'operation', 'expect'}, {'as', 'nonce', 'save'}),
    'executor_publish': (('act', 'expect'), {'on', 'operation', 'expect'}, {'count', 'tamper', 'replay'}),
    'executor_round_trip': (('act', 'expect'), {'on', 'operation'}, {'count'}),
    'executor_power': (('act', 'expect'), {'on', 'instance', 'operation'}, {'action'}),
    'executor_lost_result': (('act', 'expect'), {'on', 'operation'}, set()),
    'clone_fixture': (('setup',), {'repository', 'branch'}, set()),
    # conn:environment:renew: a clone whose create registered its server (names `env`, `instance`), and the facts a renewal changes.
    'renew_fixture': (('setup',), {'repository', 'branch'}, set()),
    'renew_facts': (('setup', 'expect'), set(), {'expect', 'after', 'cleanup_seconds', 'save'}),
    'clone_create': (('act',), {'name', 'via'}, set()),
    'clone_create_failed': (('act',), {'name'}, set()),
    'clone_destroy': (('act',), {'name', 'via', 'sibling'}, {'fault'}),
    'clone_compare': (('expect',), {'engine', 'swamp'}, set()),
    'clone_work': (('act',), {'name', 'quiet'}, set()),
    'clone_work_compose': (('act',), {'name', 'sibling'}, set()),
    'clone_shape': (('act',), {'name', 'shape'}, set()),
    'clone_database': (('act',), {'name'}, set()),
    'clone_work_shapes': (('act',), {'names'}, set()),
    'clone_conn_destroy': (('act',), {'name', 'sibling'}, {'reader'}),
    'clone_hooks_unrun': (('act', 'expect'), {'name'}, set()),
    # instance.fleet on a clone of a nested-fleet default; not built yet: its fixture needs such a default in the proof fleet.
    'clone_fleet': (('act',), {'name', 'sibling', 'answer'}, {'stopped', 'tunnel', 'started'}),
    'clone_cleanup': (('expect',), set(), set()),
    'route_fixture': (('setup',), {'repository', 'branch'}, {'project_type', 'root'}),
    'route_create': (('act',), {'name', 'clone'}, {'web_root'}),
    'route_swamp_merge': (('act',), {'name'}, set()),
    'route_destroy': (('act',), {'name', 'via', 'sibling'}, {'fault'}),
    'route_main_serves': (('act',), {'clone'}, set()),
    'route_clone_destroy': (('act',), {'name', 'via', 'sibling', 'route'}, {'fault', 'kept'}),
    'route_compare': (('expect',), {'engine', 'swamp'}, {'kind'}),
    'access_fixture': (('setup',), {'repository', 'branch', 'laravel_branch'}, set()),
    'host_route': (('act',), {'name', 'via', 'sibling'}, set()),
    'access_compare': (('expect',), {'engine', 'swamp'}, set()),
    'host_refused_site': (('act',), {'name', 'host', 'web_root'}, set()),
    'host_swamp_site': (('act',), {'name', 'host', 'web_root'}, set()),
    'update_fixture': (('setup',), {'repository', 'branch'}, set()),
    'route_create_tld': (('act',), {'name', 'clone'}, set()),
    'route_update': (('act',), {'name', 'to', 'via', 'sibling'}, {'fault', 'dns'}),
    'update_compare': (('expect',), {'engine', 'swamp'}, set()),
    'sync_fixture': (('setup',), {'repository', 'branch'}, set()),
    'sync_copy': (('act',), {'name', 'sibling'}, set()),
    'task_sync': (('act',), {'name', 'via', 'sibling'}, {'fault', 'key', 'work'}),
    'sync_compare': (('expect',), {'engine', 'swamp'}, set()),
    'cancel_fixture': (('setup',), {'repository', 'branch'}, set()),
    'cancel_copy': (('act',), {'name'}, set()),
    'task_cancel': (('act',), {'name', 'fault'}, set()),
    'stale_fixture': (('setup',), {'repository', 'branch'}, set()),
    'stale_copy': (('act',), {'name'}, set()),
    'cancelled_turn': (('act',), {'name'}, set()),
    'stale_run': (('act',), {'name', 'run'}, set()),
    'stale_converge': (('act',), {'name', 'expect'}, set()),
    'process_fixture': (('setup',), set(), set()),
    'host_instance': (('act',), {'name'}, set()),
    'process_create': (('act',), {'name'}, {'runtime', 'start', 'instance', 'node'}),
    'schedule_create': (('act',), {'name', 'calendar'}, {'retained', 'instance'}),
    'process_control': (('act',), {'name', 'via'}, {'sibling', 'on_demand', 'peer'}),
    'process_replay': (('act',), {'name'}, {'parent', 'verb'}),
    'process_mismatch': (('act',), {'name'}, set()),
    'process_retry': (('act',), {'name'}, set()),
    'schedule_enable': (('act',), {'name', 'via'}, {'fault', 'peer'}),
    'process_refused': (('act',), {'name', 'kind'}, set()),
    'process_compare': (('expect',), set(), set()),
    'process_cleanup': (('expect',), set(), set()),
    'production_fixture': (('setup',), set(), set()),
    'prod_executor': (('act',), set(), set()),
    'prod_refused': (('act',), {'name'}, set()),
    'production_release': (('setup', 'act'), {'as'}, {'candidate', 'name', 'preview', 'steps', 'health'}),
    'production_route': (('act', 'expect'), {'release'}, {'health'}),
    'restart_fixture': (('setup',), set(), set()),
    'process_restart': (('act',), {'name', 'via'}, {'sibling', 'on_demand', 'key'}),
    'restart_replay': (('act',), {'name'}, {'sibling'}),
    'restart_retry': (('act',), {'name'}, set()),
    'restart_lost_read': (('act',), {'name'}, {'sibling'}),
    'restart_refused': (('act',), {'name'}, set()),
}
FILE_KEYS = {'command', 'chart', 'target', 'sources', 'baseline', 'vars', 'fixtures', 'uncovered', 'waits', 'cases', 'spread', 'parallel'}
CASE_KEYS = {'id', 'batch', 'covers', 'summary', 'setup', 'act', 'expect', 'stages', 'variants', 'fails_today', 'fails_on_base', 'negative', 'timeout', 'node', 'exclusive', 'read_only', 'waits'}
DEFAULT_PARALLEL = 4
GLOBAL_STEPS = {'access_fixture', 'agent_report', 'analytics_fixture', 'detect_fixture', 'detect_plant', 'cancel_fixture', 'clone_fixture', 'database_plant', 'database_recipient_clear', 'env_host_fixture', 'env_prod_fixture', 'executor_key', 'grafana_down', 'prometheus_down', 'ipv6_addresses', 'metrics_fixture', 'node_access_remove', 'node_down', 'node_fixture', 'plausible_fault', 'process_fixture', 'production_fixture', 'production_release', 'recorded_request', 'renew_fixture', 'restart_fixture', 'route_fixture', 'stale_fixture', 'sync_fixture', 'ufw_concurrency'}
READ_STEPS = {'agent_key', 'database_facts', 'detect_facts', 'doctor', 'env_values', 'file_text', 'package', 'plausible_facts', 'probe', 'production_route', 'record', 'ufw', 'unchanged', 'websocket_facts'}
# Only commands with a known write target can use a scoped no-Operation audit. A read such as firewall:list has no
# Operation kind of its own: audit it without filters so an unexpected write is still seen.
CLI_OPERATIONS = {'firewall:allow': ('firewall.allow', 'node_firewall'), 'firewall:deny': ('firewall.deny', 'node_firewall')}
# Steps that name the Node they work on under `on` or `node`.
NODE_WORK = {'listener', 'ufw_rule', 'ufw_delete', 'ufw', 'record', 'doctor', 'fault', 'busy_node', 'service', 'package', 'executor_families', 'agent_key', 'agent_plant', 'agent_verifier_plant', 'caddy_validate_fault', 'file_text'}
# Step keys whose list value means one step per item.
EXPAND = {'probe': ('from', 'proto', 'port', 'family'), 'ufw_rule': ('proto', 'family')}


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
    node: str | None = None   # the Node that plays the target of the file; set by `load`
    lock: str = 'node'        # `all` holds the fleet, `node` writes its Node, `read` shares its Node with readers
    exclusive: bool = False   # the case asked to run alone
    fails_on_base: bool = False
    read_only: bool = False   # the case changes nothing; checked by `check_read_only`
    waits: str | None = None  # the reason of the file's `waits` map that keeps the case from running; set by `load`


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
    # The cases that wait for a named reason of the file's `waits` map, by id; they never run (docs/reference/verification-cases).
    waiting: dict = field(default_factory=dict)

    def case(self, case_id):
        for case in self.cases:
            if case.id == case_id:
                return case
        raise SpecError('unknown case: ' + case_id)


class Loader(yaml.SafeLoader):
    """YAML 1.2 booleans: only true and false. Plain `on` is a key of the steps, not a boolean."""


Loader.yaml_implicit_resolvers = {key: [(tag, regexp) for tag, regexp in resolvers if tag != 'tag:yaml.org,2002:bool']
                                  for key, resolvers in yaml.SafeLoader.yaml_implicit_resolvers.items()}
Loader.add_implicit_resolver('tag:yaml.org,2002:bool', re.compile(r'^(?:true|false)$'), list('tf'))


def read_yaml(path):
    try:
        data = yaml.load(Path(path).read_text(), Loader=Loader)
    except (OSError, yaml.YAMLError) as error:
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
    if name not in STEPS:
        raise SpecError(f'{where}: unknown step {name}')
    allowed, required, optional = STEPS[name]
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
    if name == 'record' and not {'count', 'min', 'order'} & set(args):
        raise SpecError(f'{where}: step record needs count, min or order')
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
            if name == 'cli':
                if not isinstance(item['run'], list):
                    raise SpecError(f'{label}: cli run is a list')
                item['run'] = splice(item['run'], file_vars, label)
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


# The names `vault_credentials` binds (steps.py): the Vault fixture account a case sends.
VAULT_NAMES = tuple(f'vault_{key}' for key in ('url', 'client_id', 'client_secret', 'master_password', 'organization', 'collection'))


def bound_names(steps, extra):
    """Names the listener steps bind, plus the names the case brings."""
    names = set(extra)
    for step in steps:
        if step.name == 'node_fixture':
            names.update(f"{step.args['as']}.{part}" for part in ('id', 'name', 'cluster_name', 'tld'))
        if step.name in ('cli', 'api', 'mcp', 'websocket_facts', 'artisan', 'agent_key'):
            names.update((step.args.get('save') or {}).values())
        if step.name in ('env_host_fixture', 'env_prod_fixture'):
            names.add(step.args['save'])
        if step.name == 'renew_fixture':
            names.update(('env', 'instance'))
        if step.name == 'renew_facts':
            names.update((step.args.get('save') or {}).values())
        if step.name == 'dump_file' and step.args.get('save'):
            names.add(step.args['save'])
        if step.name == 'production_release':
            names.update(f"{step.args['as']}.{part}" for part in ('instance', 'domain', 'release', 'commit', 'home'))
        if step.name == 'detect_fixture':
            names.add('project')
        if step.name == 'detect_facts':
            names.update((step.args.get('save') or {}).values())
        if step.name == 'analytics_fixture':
            names.update(('plausible', 'analytics_node', 'analytics_health'))
        if step.name == 'plausible_facts':
            names.update((step.args.get('save') or {}).values())
        if step.name == 'vault_credentials':
            names.update(VAULT_NAMES)
        if step.name == 'listener':
            names.update(step.args.get('ports') or [])
            if step.args.get('block'):
                names.update(f"{step.args['block']['as']}.{part}" for part in ('lo', 'mid', 'hi', 'spec'))
    return names


def check_names(case_id, steps, variant_keys):
    bound = bound_names(steps, variant_keys)
    for step in steps:
        for name in placeholders(step.args):
            if name not in bound and not NODE_VALUE.match(name):
                raise SpecError(f'case {case_id} {step.where}: unknown placeholder ${{{name}}}')


def build_cases(raw, file_vars, fixtures, static, batches):
    """One case, or one case for each variant: the keys of a variant are static placeholders and `@name` lists."""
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
    if raw.get('node') is not None and raw['node'] not in NODES:
        raise SpecError(f"{where}: node is one of {NODES}")
    if not isinstance(raw.get('exclusive', False), bool):
        raise SpecError(f'{where}: exclusive is true or false')
    if not isinstance(raw.get('fails_on_base', False), bool):
        raise SpecError(f'{where}: fails_on_base is true or false')
    read_only = raw.get('read_only', False)
    if not isinstance(read_only, bool):
        raise SpecError(f'{where}: read_only is true or false')
    if read_only:
        check_read_only(where, setup, stages, negative)
    return Case(case_id, raw['batch'], raw['covers'], raw['summary'], setup, stages, negative, int(raw.get('timeout', 180)), raw.get('fails_today'),
                raw.get('node'), exclusive=raw.get('exclusive', False), fails_on_base=raw.get('fails_on_base', False), read_only=read_only)


def check_read_only(where, setup, stages, negative):
    """A case marked `read_only` changes nothing, so the proof runs it in a batch without a reset of its own (docs/cli/proof/run.mmd).
    It has no setup and no negative run, each CLI call proves that it created no Operation, and every other step is a read."""
    if setup or negative:
        raise SpecError(f'{where}: a read_only case has no setup and no negative')
    for step in (step for stage in stages for step in stage.act + stage.expect):
        if step.name == 'cli' and (step.args.get('expect') or {}).get('request') == 'none':
            continue
        if step.name not in READ_STEPS:
            raise SpecError(f'{where}: a read_only case can change the fleet with its {step.name} step; '
                            'each cli call expects request: none and every other step is a read')


def case_steps(case):
    return case.setup + [step for stage in case.stages for step in stage.act + stage.expect] + (case.negative['do'] if case.negative else [])


def cli_scope(args, nodes=None):
    """The Operation kind, target type and Node named by this call, or no scope when any part is unknown.
    Before placement only the `${role.id}` placeholders are known; during an audit the fleet resolves numeric IDs too.
    A bare role name is not a Node ID the CLI accepts, so it has no scope."""
    argv = [str(word) for word in args['run']]
    operation = CLI_OPERATIONS.get(argv[0]) if argv else None
    selectors = [word.partition('=')[2] if word.startswith('--node=') else (argv[i + 1] if i + 1 < len(argv) else '')
                 for i, word in enumerate(argv) if word == '--node' or word.startswith('--node=')]
    if operation is None or len(selectors) != 1 or '--' in argv:
        return None
    value = selectors[0]
    node = next((role for role in NODES if value == '${' + role + '.id}'
                 or (nodes is not None and value == str(nodes[role]['node_id']))), None)
    return (*operation, node) if node else None


def lock_of(case, target):
    """Hold the whole fleet for shared changes, one Node for a writer, or share a Node with other readers.
    The lock covers setup, every stage and cleanup; a refusal with a mutating setup is still a writer."""
    steps = case_steps(case)
    names = {step.name for step in steps}
    reads_every_node = any(step.name == 'record' and 'node' not in step.args for step in steps)
    other_node = any(step.args.get(key) not in (None, target) for step in steps if step.name in NODE_WORK for key in ('on', 'node'))
    cli_scopes = [cli_scope(step.args) for step in steps if step.name == 'cli']
    unscoped_cli = any(scope is None or scope[2] != target for scope in cli_scopes)
    if case.exclusive or names & GLOBAL_STEPS or reads_every_node or other_node or unscoped_cli:
        return 'all'
    if all(step.name in READ_STEPS or (step.name == 'cli' and (step.args.get('expect') or {}).get('request') == 'none') for step in steps):
        return 'read'
    return 'node'


def swap_roles(value, first, second, key=None):
    """Exchange two Node roles in resolved step arguments: a value under a key that names a Node (`NODE_KEYS`), and the `${role.id}`,
    `${role.src}` and `${role.src6}` placeholders in any string. Names a case binds (`as`, `ports`, `id`) stay."""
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
    """The steps with the two roles traded. `as` names a Node only in `cli`; in `ufw_rule` and `listener` it names what the step binds."""
    def args_of(step):
        if step.name != 'cli':
            return swap_roles(step.args, first, second)
        return {name: swap_roles(item, first, second, 'node' if name == 'as' else name) for name, item in step.args.items()}
    return [Step(step.name, args_of(step), step.where) for step in items]


def place(cases, target, spread):
    """Give each case its Node and its lock. A case that names a Node keeps it. Cases that run alone stay on the file's target; the others
    take the Nodes of `spread` in turn, in file order. A case placed on another Node than the target plays the same story there: the
    two roles trade places in every step."""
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


# A batch's own deadline, counted from its start (swamp/proof/batches.yaml): the fleet reset and the setup may take up to
# BATCH_START_SECONDS of it, and the runner step gets the rest.
BATCH_START_SECONDS = 600 + 480
DEFAULT_BATCH_BUDGET = BATCH_START_SECONDS + 3600


def batch_budget(definition):
    return (definition or {}).get('budget_seconds', DEFAULT_BATCH_BUDGET)


def load(cases_file, batches_file):
    batches = read_yaml(batches_file).get('batches')
    if not isinstance(batches, dict) or not batches:
        raise SpecError(f'{batches_file}: no batches')
    for name, definition in batches.items():
        budget = batch_budget(definition)
        if type(budget) is not int or budget <= BATCH_START_SECONDS:
            raise SpecError(f'{batches_file}: batch {name}: budget_seconds must be a whole number above {BATCH_START_SECONDS}')
    data = read_yaml(cases_file)
    unknown = set(data) - FILE_KEYS
    if unknown:
        raise SpecError(f'{cases_file}: unknown keys {sorted(unknown)}')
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
    cases, seen, waiting = [], set(), {}
    for raw in data['cases']:
        wait = raw.get('waits') if isinstance(raw, dict) else None
        if wait is not None and wait not in waits:
            raise SpecError(f"case {raw.get('id')}: waits names no reason of the file's waits")
        for case in build_cases({key: item for key, item in raw.items() if key != 'waits'} if wait is not None else raw, file_vars, fixtures, static, batches):
            if case.id in seen:
                raise SpecError(f'case {case.id} appears twice')
            seen.add(case.id)
            if wait is not None:
                case.waits = waits[wait]
                waiting[case.id] = case
            else:
                cases.append(case)
    spread = data.get('spread') or []
    if not isinstance(spread, list) or not set(spread) <= set(NODES):
        raise SpecError(f'{cases_file}: spread is a list of {NODES}')
    parallel = data.get('parallel', DEFAULT_PARALLEL)
    if type(parallel) is not int or not 1 <= parallel <= 16:
        raise SpecError(f'{cases_file}: parallel is a whole number from 1 to 16')
    place(cases, data['target'], spread)
    return Spec(data['command'], data['chart'], data['target'], list(data['sources']), data.get('baseline') or [], cases, batches, spread, parallel, waiting)


def plan(spec):
    """The batches that hold cases, in the order of the batch file, with their cases in file order."""
    return [{'batch': name, 'summary': definition.get('summary', ''), 'budget_seconds': batch_budget(definition),
             'cases': [case.id for case in spec.cases if case.batch == name]}
            for name, definition in spec.batches.items() if any(case.batch == name for case in spec.cases)]


def expand_args(name, args):
    """One argument set for each combination of the list values of the step's expandable keys."""
    results = [dict(args)]
    for key in EXPAND.get(name, ()):
        if any(isinstance(result.get(key), list) for result in results):
            results = [{**result, key: item} for result in results for item in (result[key] if isinstance(result.get(key), list) else [result.get(key)])]
    return results
