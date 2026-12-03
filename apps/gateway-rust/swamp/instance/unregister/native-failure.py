"""Extract diagnostics from a failed private run without printing fixture credentials."""
import json
import os
from pathlib import Path
import re
import sys

state = Path(sys.argv[1])
history = json.loads((state / 'data/native-history.json').read_text())
secrets = [os.environ.get(name, '') for name in ('APP_KEY', 'ORBIT_SWAMP_RUN_TOKEN', 'ORBIT_SWAMP_READ_TOKEN')]
secret_files = [
    state / f'keys/{name}' for name in ('enroll-token', 'access-token', 'tls.key', 'ca.key', 'worker', 'vpn-wg')
]
secret_files.append(Path(os.environ['SWAMP_API_KEY_FILE']))
for path in secret_files:
    if path.is_file():
        value = path.read_text().strip()
        secrets.extend((value, *value.splitlines()))
secrets = sorted({secret for secret in secrets if len(secret) > 12}, key=len, reverse=True)


def safe(message):
    for secret in secrets:
        message = message.replace(secret, '[credential]')
    message = re.sub(r'(?i)bearer\s+\S+', 'Bearer [credential]', message)
    message = re.sub(r'(?:sk|swamp|swk)[-_][A-Za-z0-9._-]{16,}', '[credential]', message)
    message = re.sub(r'[\x00-\x1f\x7f]+', ' ', message)
    return message[:500]


def diagnostics(data):
    if isinstance(data, dict):
        for key, value in data.items():
            if key.lower() in {'error', 'stderr', 'message', 'reason', 'detail', 'code'} and isinstance(value, str) and value:
                yield f'{key}: {safe(value)}'
            elif isinstance(value, (list, dict)):
                yield from diagnostics(value)
    elif isinstance(data, list):
        for item in data:
            yield from diagnostics(item)


for job in history['jobs']:
    for step in job['steps']:
        print(f'{step["name"]}: {step["status"]}')
        if step['status'] != 'failed':
            continue
        for line in diagnostics(step):
            print(line)
        for artifact in step.get('dataArtifacts', []):
            if artifact.get('name') in {'result', 'log'}:
                print(f'artifact: {artifact["name"]} {artifact["tags"].get("modelName", "")}')

for path in sorted((state / 'data').glob('artifact-*.json')):
    for line in diagnostics(json.loads(path.read_text())):
        print(line)
