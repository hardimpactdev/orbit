#!/usr/bin/env python3
"""Verify the frozen observations without starting a Gateway or issuing a request."""

from datetime import datetime
import hashlib
import json
from pathlib import Path
import sys

BASE = Path(__file__).resolve().parents[1]
FIELDS = ('full', 'compact', 'tracking_view', 'notices', 'id', 'before', 'after')
ORIGINAL = 'analytics-disable-native'


def load(path):
    return json.loads(path.read_text())


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def verify(fixture, run_id):
    root = BASE / 'attempts' / fixture
    proof = BASE / 'parity-inputs'
    history = load(proof / 'history.json')
    assert history['id'] == run_id and history['workflowName'] == ORIGINAL
    assert history['inputs'] == {'fixture': fixture}
    jobs = {job['name']: job for job in history['jobs']}
    assert jobs['setup']['status'] == jobs['stock']['status'] == jobs['rust']['status'] == jobs['cleanup']['status'] == 'succeeded'
    assert jobs['parity']['status'] == 'failed'
    assert datetime.fromisoformat(jobs['stock']['completedAt']) <= datetime.fromisoformat(jobs['rust']['startedAt'])

    artifact_ids = {}
    observations = {}
    build = load(BASE / 'artifact/build.json')
    for owner in ('stock', 'rust'):
        data = load(root / owner / 'observation.json')
        assert data['owner'] == owner
        release = BASE / 'releases' / owner
        assert data['source'] == load(release / 'source.json')
        assert data['source_manifest_sha256'] == digest(release / 'source.sha256')
        front = release / 'apps/gateway/public/index.php'
        assert data['actual_front'] == {'path': str(front), 'sha256': digest(front)}
        assert data['namespace'] == (root / owner / 'namespace').read_text().strip()
        assert not (root / owner / 'runtime').exists()
        assert data['product_audit']['outbound_ip_calls'] == 0
        assert data['product_audit']['private_socket_calls'] == (owner == 'rust')
        assert all(amount == 0 for amount in data['product_audit']['remaining_rows'].values())
        for name, checksum in data['traces'].items():
            assert digest(root / owner / f'{name}.trace') == checksum
        assert data['sqlite_receipt'][1] == ('rust' if owner == 'rust' else None)

        admit, assertion = jobs[owner]['steps']
        assert admit['name'] == 'admit' and admit['status'] == 'succeeded'
        assert assertion['name'] == f'{owner}-receipt-and-effects' and assertion['assertResult']['passed']
        artifact = load(proof / f'{owner}-admit.json')
        native_artifact = next(item for item in admit['dataArtifacts'] if item['name'] == 'result')
        assert artifact['id'] == native_artifact['dataId']
        assert artifact['workflowRunId'] == run_id and artifact['version'] == native_artifact['version']
        assert artifact['content']['exitCode'] == 0
        assert artifact['content']['stdout'] == admit['outputs']['stdout']
        artifact_ids[owner] = {'id': artifact['id'], 'version': artifact['version'], 'model_id': artifact['modelId']}
        observations[owner] = data

    stock, rust = observations['stock'], observations['rust']
    assert rust['source']['commit'] == build['source']
    assert rust['executables']['rust']['sha256'] == build['sha256']
    assert stock['actual_front']['path'] != rust['actual_front']['path']
    assert stock['http'][0]['request_id'] != rust['http'][0]['request_id']
    assert all(stock[field] == rust[field] for field in FIELDS)
    cleanup = (root / 'cleanup').read_text().strip()
    assert cleanup == f'cleanup={fixture} runtime_absent=yes scopes_absent=yes namespaces_absent=yes'
    assert jobs['cleanup']['steps'][-1]['assertResult']['passed']

    report = {'original_native_run': run_id, 'build': build, 'paired_fields': list(FIELDS), 'leg_artifacts': artifact_ids,
              'leg_windows': {owner: {k: jobs[owner][k] for k in ('startedAt', 'completedAt')} for owner in observations},
              'namespace_kernel_inode_reused': stock['namespace'] == rust['namespace'], 'cleanup': cleanup,
              'stock': stock, 'rust': rust}
    (root / 'comparison.json').write_text(json.dumps(report, indent=2, sort_keys=True) + '\n')
    print('full_202_parity=yes authorized_compact_parity=yes notices_parity=yes independent_sqlite_parity=yes '
          'exact_execution_owners=yes separate_fixture_lifetimes=yes no_additional_requests=yes')


if __name__ == '__main__':
    verify(*sys.argv[1:])
