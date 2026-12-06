"""Public diagnostics for fleet preparation. Ansible results and command payloads can contain credentials."""
import json
import re

GUESTS = r'localhost|nested-(?:gateway|app-dev|app-prod)'
RECAP = re.compile(rf'^({GUESTS})\s*:\s*((?:[a-z]+=\d+\s*)+)$')
TASK = re.compile(r'^(TASK|RUNNING HANDLER) \[(.+)\] \*+$')
HOST_ERROR = re.compile(rf'^(?:fatal|failed): \[({GUESTS})\].*? (FAILED|UNREACHABLE)!')
HOST_RESULT = re.compile(rf'^(ok|changed|skipping): \[({GUESTS})\]')
ERROR_START = re.compile(r'^(?:\[ERROR\]:|ERROR!|Error:|fatal:|error:)', re.IGNORECASE)
TASK_NAME = re.compile(r'^\s*-\s+name:\s+([^{}\r\n]+)$', re.MULTILINE)
ANSI = re.compile(r'\x1b\[[0-9;]*m')
# Copy only these fixed phrases, never the surrounding text, arguments, or module result.
CAUSES = (
    'database is locked', 'permission denied', 'operation not permitted', 'no space left on device',
    'read-only file system', 'connection refused', 'connection reset by peer', 'broken pipe',
    'connection timed out', 'context deadline exceeded', 'i/o timeout', 'timed out',
    'temporary failure in name resolution', 'no route to host', 'network is unreachable',
    'no such file or directory', 'failed to connect to the bus', 'could not acquire lock',
    'resource temporarily unavailable', 'checksum mismatch', 'failed to download',
    'non-zero return code', 'module result deserialization failed', 'failed to execute',
    'a worker was found in a dead state', 'the instance is not running', 'no hosts matched',
    'missing required collection', 'could not resolve module/action', 'failed to parse',
    'job for orbit-agent.service canceled', 'timeout when waiting for',
)


def lines(output):
    # TimeoutExpired uses bytes even when subprocess.run requested text.
    if isinstance(output, bytes):
        output = output.decode(errors='replace')
    return ANSI.sub('', output or '').splitlines()


def causes(text):
    lower = text.lower()
    return [phrase for phrase in CAUSES if phrase in lower]


def command_tail(stdout, stderr):
    """Keep useful, fixed system error phrases from the tail of each stream."""
    tail = '\n'.join(line for stream in (stderr, stdout) for line in lines(stream)[-12:])
    return ', '.join(causes(tail))


def ansible_output(stdout, stderr, ansible_dir):
    """Keep the first failures, last task/hosts, and every recap row. Drop arbitrary result text."""
    # Task labels are safe only if they are static labels from the checked-out plays, rather than rendered variables.
    task_names = {name.strip().strip("'\"") for path in (*ansible_dir.glob('proof-*.yml'), *(ansible_dir / 'tasks').glob('*.yml'))
                  for name in TASK_NAME.findall(path.read_text(encoding='utf-8'))}
    task = None
    results, errors, recap = [], [], []
    failure = None
    for line in [*lines(stdout), *lines(stderr)]:
        if match := RECAP.fullmatch(line):
            recap.append(f'{match[1]} : {match[2].strip()}')
        if match := TASK.fullmatch(line):
            task = f'{match[1]} [{match[2]}]' if match[2] in task_names else 'Ansible task'
            results = []
            failure = None
        if match := HOST_RESULT.match(line):
            results.append(f'{match[1]}: [{match[2]}]')
        if match := HOST_ERROR.match(line):
            failure = [f'{task}: {match[2]} [{match[1]}]' if task else f'{match[2]} [{match[1]}]']
            errors.append(failure)
        elif ERROR_START.match(line):
            failure = ['Ansible error']
            errors.append(failure)
        if failure is not None:
            failure.extend(cause for cause in causes(line) if cause not in failure)
            if match := re.match(r'^\s+rc:\s*(-?\d+)\s*$', line):
                failure.append(f'task exit {match[1]}')
    details = [', '.join(error) for error in errors[:5]]
    if task:
        details.append('Last task: ' + ', '.join([task, *results]))
    if recap:
        details.extend(['PLAY RECAP', *dict.fromkeys(recap)])
    return '\n'.join(details)


def events(stderr):
    """Read only the child runner's diagnostic records, leaving ordinary stderr private."""
    found = {}
    for line in lines(stderr):
        if line.startswith('orbit-proof: '):
            try:
                event = json.loads(line.removeprefix('orbit-proof: '))
            except ValueError:
                continue
            if isinstance(event, dict):
                found.update({key: value for key, value in event.items()
                              if key in ('step', 'failure', 'unexpected', 'base_miss') and isinstance(value, str)})
    return found
