"""Check the admitted revisions against the signed publication trace and live file."""
import hashlib
import json
import sqlite3
import sys
from pathlib import Path

directory = Path(sys.argv[1])
operation = json.loads((directory / 'accepted.json').read_text())['id']
with sqlite3.connect(directory / 'gateway.sqlite') as database:
    stored, = database.execute('select input from operations where id=?', (operation,)).fetchone()
    plan = json.loads(stored)['route_update']['plan']
    rows = dict(database.execute(
        'select name, done_ms from operation_engine_steps where operation_id=? and status=?',
        (operation, 'done'),
    ))

def digest(content):
    return hashlib.sha256(content.encode()).hexdigest()

before = hashlib.sha256((directory / 'catalog-prior.caddy').read_bytes()).hexdigest()
prepared = plan['publish']['caddy'][0]['content']
lasting = plan['retire']['caddy'][0]['content']
assert before == plan['r3']['prior_sha256']
assert 'old.ru.test' in prepared and 'new.ru.test' in prepared
assert 'old.ru.test' not in lasting and 'new.ru.test' in lasting
revisions = {
    'site-2-caddy': (before, digest(prepared)),
    'final-2-caddy': (digest(prepared), digest(lasting)),
    'withdraw-2-caddy': (digest(lasting), digest(lasting)),
}
orders, receipts = {}, set()
for line in (directory / 'tap.log').read_text().splitlines():
    if not line.startswith('{'):
        continue
    event = json.loads(line)
    if event['via'] != 'core':
        continue
    if event['subject'] == 'orbit.node.2.orders':
        payload = event['body']['payload']
        identifier, _, step = payload['operation'].partition(':')
        if identifier == str(operation) and step in revisions:
            publication = payload['input']['caddy_publication']
            assert orders.setdefault(step, publication) == publication, step
    elif event['subject'] == 'orbit.receipts.2':
        receipt = event['body']['line']
        identifier, _, step = receipt.get('operation', '').partition(':')
        if identifier == str(operation) and step in revisions and receipt['status'] == 'applied':
            receipts.add(step)
assert orders.keys() == revisions.keys() == receipts
for step, (guard, desired) in revisions.items():
    sent = orders[step]
    assert sent['guard'] == {'state': 'present', 'type': 'file', 'sha256': guard}, step
    assert sent['content']['blob']['sha256'] == desired, step
    assert sent['validator_user'] == 'caddy' and sent['replace'] == 'if_different', step
    assert sent['owner'] == {'user': 'root', 'group': 'caddy', 'mode': '0640'}, step
sequence = ['site-2-guard-caddy','csr-0','site-2-caddy','probe-0','cutover',
            'final-2-read-caddy','final-2-caddy','withdraw-2-caddy','withdraw-2-check','sibling-2']
times = [rows[name] for name in sequence]
assert times == sorted(times)
assert (directory / 'last.sha256').read_text().split()[0] == digest(lasting)
assert (directory / 'last.metadata').read_text().strip() == 'regular file root caddy 640'
print(json.dumps({'r3_publication': True, 'revisions': revisions, 'completed_ms': dict(zip(sequence, times))}))
