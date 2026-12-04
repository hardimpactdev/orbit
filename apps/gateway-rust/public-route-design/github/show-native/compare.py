import json
from collections import Counter
from pathlib import Path
import sys

root = Path(sys.argv[1])
clock = '2026-12-02T12:05:00.123000+00:00'
literal = '2026-12-02T12:00:00.123Z'
app = {'name': 'Synthetic Show', 'slug': 'show-r3', 'app_id': 741, 'owner': 'example owner',
       'url': 'https://example.invalid/apps/show', 'settings_url': 'https://github.com/organizations/example%20owner/settings/apps/show-r3'}
expected = {'status': 'registered', **app, 'installations': [], 'installations_status': 'stale', 'observed_at': literal}
instant = {'seconds': 1796212800, 'microseconds': 123000}
metadata_key = 'github.app'
private_key = 'github.app.private_key'
base_selects = [metadata_key, private_key, 'github.app.installations']
comparison = {}


def lines(directory, name):
    path = directory / (name + '.jsonl')
    return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []


for owner in ('stock', 'rust'):
    directory = root / owner
    request_id = (directory / 'request-id').read_text().strip()
    headers, raw = (directory / 'response.http').read_bytes().split(b'\r\n\r\n', 1)
    header_lines = headers.decode().split('\r\n')
    assert header_lines[0].split()[1] == '200'
    assert [line.split(':', 1)[1].strip() for line in header_lines[1:] if line.lower().startswith('x-orbit-request-id:')] == [request_id]
    assert b'synthetic-app-show-r3-key' not in raw
    reply = json.loads(raw)
    assert reply == {'data': expected, 'meta': {'request_id': request_id}}
    assert list(reply['data']) == list(expected)
    assert lines(directory, 'ingress') == [{'method': 'GET', 'peer': '10.45.0.2',
        'front': (directory / 'front.sha256').read_text().strip(), 'time': clock}]

    keys = [row['key'] for row in lines(directory, 'app-settings')]
    decryptions = lines(directory, 'decryptions')
    assert keys == base_selects + ([metadata_key, private_key] * 2 if owner == 'stock' else [])
    assert decryptions == [{'synthetic_app_key': True}] * (3 if owner == 'stock' else 1)
    outgoing = lines(directory, 'outbound')
    replies = lines(directory, 'private-reply')
    if owner == 'stock':
        assert outgoing == replies == []
    else:
        assert outgoing == [{'method': 'POST', 'path': '/api/v1/github/app/show', 'peer': ['10.45.0.2'], 'request_id': [request_id],
            'payload': {'app': app, 'installations': [], 'time': {'literal': literal, 'observed': instant, 'cutoff': instant}}}]
        assert replies == [{'status': 200}]
        rust_ingress = [json.loads(line.removeprefix('family-ingress ')) for line in (directory / 'rust.log').read_text().splitlines()
                        if line.startswith('family-ingress ')]
        assert rust_ingress == [['POST', '/api/v1/github/app/show', '10.45.0.2', 200]]
    assert lines(directory, 'external-attempts') == lines(directory, 'dispatch-services') == []
    before = json.loads((directory / 'before.json').read_text())
    after = json.loads((directory / 'after.json').read_text())
    assert before['activity'] == []
    assert after['activity'] == [{'request_id': request_id, 'caller_node_id': 2, 'command': 'github:app:show', 'status': 'succeeded', 'error_code': None}]
    assert before['settings_sha256'] == after['settings_sha256']
    assert all(before[key] == after[key] == 0 for key in ('operations', 'engine_steps', 'jobs'))
    comparison[owner] = {'request_id': request_id, 'duration_ms': float((directory / 'duration').read_text().strip()) * 1_000,
        'settings_selects': len(keys), 'ordered_settings_keys': keys, 'key_decryptions': len(decryptions),
        'private_exchanges': len(replies), 'other_sql': dict(Counter(row['kind'] for row in lines(directory, 'other-sql'))),
        'activity': after['activity'], 'settings_unchanged': True, 'external_attempts': 0, 'dispatch_services': 0, 'public': reply['data']}

print(json.dumps(comparison, indent=2))
