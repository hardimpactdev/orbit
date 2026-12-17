"""Pure checker for the Conn relay Swamp proof.

The proof reads the NATS stream after each scenario transition and hands the
new records to a `Ledger`. The ledger checks the exact event identities each
transition added and the set of open requests it leaves behind. Nothing here
does I/O; every function takes plain data and returns problem strings.

An observation is one JSON object (crates/proto/src/conn.rs). Event IDs:

* `input` / `approval`: `{thread}:waiting_for_input:{request_id}`
* `cleared`:            `{thread}:input_resolved:{request_id}`
* `turn_finished`:      `{thread}:turn_finished:{run}`
* `turn_failed`, `work_settled`, `wait_refused`: `{thread}:...`
"""
import copy

OPEN_TYPES = ('input', 'approval')
OTHER_TYPES = ('turn_finished', 'turn_failed', 'work_settled', 'wait_refused')
KNOWN_TYPES = OPEN_TYPES + ('cleared',) + OTHER_TYPES


def _is_int(value):
    return isinstance(value, int) and not isinstance(value, bool)


def _is_text(value):
    return isinstance(value, str) and value != ''


def _event_id_problem(obs):
    """Return why obs['event_id'] does not fit its type, or None."""
    kind = obs['type']
    thread = obs['thread_id']
    event_id = obs['event_id']
    if kind in OPEN_TYPES or kind == 'cleared':
        request_id = obs.get('request_id')
        if not _is_text(request_id):
            return f'{kind} event {event_id!r} has no request_id'
        verb = 'waiting_for_input' if kind in OPEN_TYPES else 'input_resolved'
        want = f'{thread}:{verb}:{request_id}'
        if event_id != want:
            return f'{kind} event_id {event_id!r} should be {want!r}'
        return None
    if kind == 'turn_finished':
        prefix = f'{thread}:turn_finished:'
        if not event_id.startswith(prefix) or len(event_id) == len(prefix):
            return f'turn_finished event_id {event_id!r} should be {prefix}<run>'
        return None
    if not event_id.startswith(f'{thread}:'):
        return f'{kind} event_id {event_id!r} should start with {thread + ":"!r}'
    return None


def _shape_problem(record):
    """Return why a record is malformed, or None."""
    if not isinstance(record, dict):
        return f'record is not an object: {record!r}'
    if not _is_int(record.get('seq')):
        return f'record has no integer seq: {record!r}'
    obs = record.get('observation')
    if not isinstance(obs, dict):
        return f'record seq {record["seq"]} has no observation object'
    if not _is_int(obs.get('instance_id')):
        return f'record seq {record["seq"]} has no integer instance_id'
    for field in ('event_id', 'thread_id'):
        if not _is_text(obs.get(field)):
            return f'record seq {record["seq"]} has no {field}'
    if obs.get('type') not in KNOWN_TYPES:
        return f'record seq {record["seq"]} has unknown type {obs.get("type")!r}'
    return None


class Ledger:
    def __init__(self, instance_id, thread_id=None):
        self.instance_id = instance_id
        self.thread_id = thread_id
        self._seen = []
        self._seen_at = {}  # event_id -> seq
        self._open = {}  # request_id -> kind
        self._last_seq = None
        self._transitions = []

    def open_requests(self):
        return dict(self._open)

    def seen(self):
        return list(self._seen)

    def summary(self):
        return {
            'transitions': [dict(t) for t in self._transitions],
            'events': len(self._seen),
        }

    def advance(self, transition, records, expect_new, expect_open):
        problems = []
        new_ids = []
        try:
            self._apply(transition, records, problems, new_ids)
        except Exception as exc:  # the checker must report bad data, not raise
            problems.append(f'{transition}: checker could not read records: {exc!r}')
        try:
            self._check_new(transition, new_ids, list(expect_new), problems)
            self._check_open(transition, dict(expect_open), problems)
        except Exception as exc:
            problems.append(f'{transition}: checker could not read expectations: {exc!r}')
        self._transitions.append({
            'name': transition,
            'new': list(new_ids),
            'open': dict(self._open),
            'problems': list(problems),
        })
        return problems

    def _apply(self, transition, records, problems, new_ids):
        if not isinstance(records, list):
            problems.append(f'{transition}: records is not a list')
            return
        for record in records:
            bad = _shape_problem(record)
            if bad:
                problems.append(f'{transition}: malformed record: {bad}')
                continue
            seq = record['seq']
            obs = record['observation']
            event_id = obs['event_id']
            if obs['instance_id'] != self.instance_id:
                problems.append(
                    f'{transition}: event {event_id} (seq {seq}) has instance_id '
                    f'{obs["instance_id"]}, expected {self.instance_id}')
                continue
            if self.thread_id is not None and obs['thread_id'] != self.thread_id:
                problems.append(
                    f'{transition}: event {event_id} (seq {seq}) has thread_id '
                    f'{obs["thread_id"]!r}, expected {self.thread_id!r}')
                continue
            if self._last_seq is not None and seq <= self._last_seq:
                problems.append(
                    f'{transition}: seq {seq} of event {event_id} is not greater '
                    f'than previous seq {self._last_seq}')
            else:
                self._last_seq = seq
            bad = _event_id_problem(obs)
            if bad:
                problems.append(f'{transition}: bad event id: {bad}')
                continue
            if event_id in self._seen_at:
                problems.append(
                    f'{transition}: event {event_id} duplicated (seq {seq}, '
                    f'first seen at seq {self._seen_at[event_id]})')
                continue
            self._seen.append(event_id)
            self._seen_at[event_id] = seq
            new_ids.append(event_id)
            self._account(transition, obs, problems)

    def _account(self, transition, obs, problems):
        kind = obs['type']
        if kind in OPEN_TYPES:
            request_id = obs['request_id']
            if request_id in self._open:
                problems.append(
                    f'{transition}: request {request_id} opened twice '
                    f'(already open as {self._open[request_id]})')
            else:
                self._open[request_id] = kind
        elif kind == 'cleared':
            request_id = obs['request_id']
            if request_id in self._open:
                del self._open[request_id]
            elif any(request_id == s.rsplit(':', 1)[-1] and ':waiting_for_input:' in s
                     for s in self._seen):
                problems.append(f'{transition}: request {request_id} resolved twice')
            else:
                problems.append(f'{transition}: request {request_id} resolved unknown '
                                '(it was never opened)')

    @staticmethod
    def _check_new(transition, got, want, problems):
        missing = [e for e in want if e not in got]
        extra = [e for e in got if e not in want]
        for event_id in missing:
            problems.append(f'{transition}: event {event_id} dropped/missing '
                            '(expected in this transition, not in the stream)')
        for event_id in extra:
            problems.append(f'{transition}: unexpected event {event_id} '
                            '(not expected in this transition)')
        if not missing and not extra and got != want:
            problems.append(f'{transition}: events out of order: expected {want}, got {got}')

    def _check_open(self, transition, want, problems):
        for request_id in sorted(want):
            if request_id not in self._open:
                problems.append(f'{transition}: request {request_id} expected open '
                                f'as {want[request_id]} but is not open')
            elif self._open[request_id] != want[request_id]:
                problems.append(f'{transition}: request {request_id} is open as '
                                f'{self._open[request_id]}, expected {want[request_id]}')
        for request_id in sorted(self._open):
            if request_id not in want:
                problems.append(f'{transition}: request {request_id} is still open '
                                f'as {self._open[request_id]} but should not be')


def wire_once(wire_records, event_ids):
    counts = {}
    for obs in wire_records:
        if isinstance(obs, dict) and isinstance(obs.get('event_id'), str):
            counts[obs['event_id']] = counts.get(obs['event_id'], 0) + 1
    problems = []
    for event_id in event_ids:
        n = counts.get(event_id, 0)
        if n != 1:
            problems.append(f'wire: event {event_id} appeared {n} times, expected exactly once')
    return problems


def mutate(records, how, event_id):
    if how not in ('drop', 'duplicate'):
        raise ValueError(f'unknown mutation {how!r}')
    out = []
    found = False
    for record in records:
        obs = record.get('observation') if isinstance(record, dict) else None
        hit = isinstance(obs, dict) and obs.get('event_id') == event_id
        if not hit:
            out.append(copy.deepcopy(record))
        elif how == 'duplicate':
            found = True
            out.append(copy.deepcopy(record))
            clone = copy.deepcopy(record)
            clone['seq'] = record['seq'] + 1
            out.append(clone)
        else:
            found = True
    if not found:
        raise ValueError(f'event {event_id} not in records')
    if how == 'duplicate':
        out = _shift_after_duplicate(out)
    return out


def _shift_after_duplicate(records):
    """Keep seqs strictly increasing after a duplicate was inserted."""
    out = []
    last = None
    for record in records:
        record = copy.deepcopy(record)
        if last is not None and record['seq'] <= last:
            record['seq'] = last + 1
        last = record['seq']
        out.append(record)
    return out
