"""Canonical case definitions and change detection, using the proof runner's loader and expansion.

Ported from hardimpactdev/orbit (feat/gateway-rust-migration) swamp/proof/runner/selection.py.
"""
import json
import tempfile
from dataclasses import fields, is_dataclass
from pathlib import Path

import spec

VERSION = 1


def canonical(value):
    if is_dataclass(value):
        return {field.name: canonical(getattr(value, field.name)) for field in fields(value)
                if not isinstance(value, spec.Step) or field.name != 'where'}
    if isinstance(value, dict):
        return {key: canonical(item) for key, item in value.items()}
    if isinstance(value, list):
        return [canonical(item) for item in value]
    return value


def encoded(value):
    return json.dumps(canonical(value), sort_keys=True, separators=(',', ':'), allow_nan=False)


def definitions(cases_text, batches_text):
    with tempfile.TemporaryDirectory() as directory:
        cases, batches = Path(directory) / 'cases.yaml', Path(directory) / 'batches.yaml'
        cases.write_text(cases_text)
        batches.write_text(batches_text)
        loaded = spec.load(cases, batches)
        raw = spec.read_yaml(cases)
    if not loaded.cases and not loaded.pending and not loaded.waiting:
        raise spec.SpecError('Selected command has no cases')
    for fixture in (raw.get('fixtures') or {}).values():
        if not isinstance(fixture, dict) or set(fixture) - {'summary', 'params', 'steps'}:
            raise spec.SpecError('Unknown fixture construct')
    settings = {key: canonical(getattr(loaded, key)) for key in ('command', 'target', 'sources', 'baseline', 'spread', 'parallel')}
    result = {}
    for case in loaded.cases:
        batch = loaded.batches[case.batch]
        if set(batch) - {'summary', 'setup', 'budget_seconds'}:
            raise spec.SpecError('Unknown batch construct')
        setup = spec.expand_steps(batch.get('setup') or [], 'setup', 'batch setup', {}, {}, {})
        result[case.id] = {'case': canonical(case), 'settings': settings, 'setup': canonical(setup)}
    return result, raw
