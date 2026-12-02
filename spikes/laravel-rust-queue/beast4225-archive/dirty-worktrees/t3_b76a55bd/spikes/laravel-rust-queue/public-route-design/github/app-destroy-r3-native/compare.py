import json
from pathlib import Path
import sys

root = Path(sys.argv[1])
keys = ['github.app', 'github.app.private_key', 'github.app.registration', 'github.app.installations']
expected = {
    'status': 'registered', 'name': 'Fixture App', 'slug': 'fixture-app', 'app_id': 42,
    'owner': 'fixture owner', 'url': 'https://github.com/apps/fixture-app',
    'settings_url': 'https://github.com/organizations/fixture%20owner/settings/apps/fixture-app',
    'installations': [], 'installations_status': 'unknown', 'observed_at': None,
}


def require(condition, label):
    if not condition:
        raise ValueError(label)


def compare(owner):
    directory = root / owner

    def read(name):
        return json.loads((directory / f'{name}.json').read_text())

    def rows(name, phase):
        path = directory / f'{name}.jsonl'
        return [row for line in path.read_text().splitlines() if (row := json.loads(line))['phase'] == phase] if path.exists() else []

    before, after, shown = (read(phase) for phase in ('before', 'after-destroy', 'after-show'))
    old = {row['key']: row for row in before['settings']}
    require(set(old) == {*keys, 'github.app.sentinel'}, f'{owner} initial settings')
    require(after['settings'] == shown['settings'] == [old['github.app.sentinel']], f'{owner} exact four-key removal')
    require(all(sum(snapshot['counts'].values()) == 0 for snapshot in (before, after, shown)), f'{owner} zero dispatch rows')
    identity = (before['device'], before['inode'])
    require(all((snapshot['device'], snapshot['inode']) == identity for snapshot in (after, shown)), f'{owner} retained file')
    php = json.loads((directory / 'opened-php.jsonl').read_text().splitlines()[0])
    require((php['device'], php['inode']) == identity, f'{owner} PHP opened the fixture')
    if owner == 'rust':
        require((directory / 'opened-rust').read_text().strip() == ':'.join(map(str, identity)), 'Rust retained the fixture file')

    destroy, = rows('wire', 'destroy')
    show, = rows('wire', 'show')
    request_id = destroy['header_request_id']
    require(destroy['status'] == 200 and destroy['peer'] == '10.45.0.2', f'{owner} ordinary authorized DELETE')
    require(destroy['body'] == {'data': expected, 'meta': {'request_id': request_id}}, f'{owner} public former App identity')
    require((directory / 'cli.exit').read_text().strip() == '0', f'{owner} successful CLI')
    require(read('cli') == {**expected, 'request_id': request_id}, f'{owner} CLI matches the HTTP response')
    require(show['status'] == 404 and show['body']['error']['code'] == 'github.app_missing' and show['peer'] == '10.45.0.2', f'{owner} independent Show 404')
    show_id = show['header_request_id']
    raw_headers, raw_body = (directory / 'show.http').read_bytes().split(b'\r\n\r\n', 1)
    lines = raw_headers.decode().split('\r\n')
    headers = dict(line.lower().split(': ', 1) for line in lines[1:] if ': ' in line)
    require(lines[0].split()[1] == '404' and json.loads(raw_body) == show['body'], f'{owner} Show on the wire')
    require(show_id and headers['x-orbit-request-id'] == show_id.lower() and show_id != request_id, f'{owner} independent Show request ID')
    require(shown['activity'] == [
        {'command': 'github:app:destroy', 'request_id': request_id, 'status': 'succeeded'},
        {'command': 'github:app:show', 'request_id': show_id, 'status': 'failed'},
    ], f'{owner} ordinary Activity')
    require(not rows('dispatch', 'destroy') and not rows('dispatch', 'show'), f'{owner} zero job dispatch')
    require(not rows('transport', 'show'), f'{owner} stock Show without private or provider requests')

    settings = rows('settings', 'destroy')
    selected = [key for row in settings if row['sql'].startswith('select') for key in row['keys']]
    deleted = [key for row in settings if row['sql'].startswith('delete') for key in row['keys']]
    require(selected == keys[:2] and len(rows('decrypt', 'destroy')) == 1, f'{owner} two custody reads and one decrypt')
    require(deleted == (keys if owner == 'stock' else []), f'{owner} PHP delete counts')
    require([key for row in rows('settings', 'show') for key in row['keys']] == [*keys[:2], keys[2]], f'{owner} Show reads counted independently')
    pdo = [row['event'] for row in rows('pdo', 'destroy')]
    require(pdo == (['begin', 'commit'] if owner == 'stock' else ['probe_main']), f'{owner} PHP PDO action controls')
    transport = rows('transport', 'destroy')
    require(transport == ([] if owner == 'stock' else [
        {'phase': 'destroy', 'method': 'POST', 'url': 'http://127.0.0.1/api/v1/private/github/app/destroy'},
    ]), f'{owner} only the selected private exchange')
    rust_events = []
    if owner == 'rust':
        rust_events = [line.removeprefix('github-app-destroy ') for line in (directory / 'rust.log').read_text().splitlines()
                       if line.startswith('github-app-destroy ')]
        require(rust_events == ['private_exchange', 'immediate_transaction_entered', 'metadata_select_completed', 'set_delete_completed', 'commit_confirmed'], 'Rust guard and set deletion in the qualified transaction')
    return {
        'former_app': destroy['body']['data'], 'request_ids': [request_id, show_id], 'file_identity': identity,
        'php_pdo_events': pdo, 'php_settings_selects': selected, 'php_settings_deletes': deleted,
        'php_decrypts': len(rows('decrypt', 'destroy')), 'private_exchanges': len(transport),
        'rust_events': rust_events, 'show_status': show['status'],
        'activity_notices': [{'type': row['type'], 'channel': row['channel']} for row in rows('notices', 'destroy')],
    }


stock, rust = compare('stock'), compare('rust')
require(stock['file_identity'] != rust['file_identity'], 'one independently opened store per leg')
require(stock['former_app'] == rust['former_app'] and stock['activity_notices'] == rust['activity_notices'], 'former identity and notice parity')
print(json.dumps({'stock': stock, 'rust': rust, 'result': 'passed'}, sort_keys=True))
