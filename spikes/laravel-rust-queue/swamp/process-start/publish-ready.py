"""Publish the exact shared server/worker release after the locked build has succeeded."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

revision, gateway_tree, sdk_tree, build_directory, binary_path = sys.argv[1:]
root, binary = Path(build_directory), Path(binary_path).resolve(strict=True)


def sha256(path):
    with Path(path).open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


executor_path = '/home/orbit/fw-proof/bundles/int-78bce7ff1212/artifacts/orbit-agent'
executor_revision = '78bce7ff12126d5fce1b2d4ff2fdbcbf836558c9'
executor_hash = '6f2d7870e20b8d1292c512b3b4ea4bf762ecf50b051c51884f744594027150ca'
observed = subprocess.check_output(['incus', 'exec', 'nested-gateway', '--', 'sha256sum', executor_path], text=True).split()[0]
if observed != executor_hash:
    raise ValueError(f'Executor artifact SHA256 differs from the pin: {observed}')
archive = root / f'source-{revision}.tar.gz'
build_log = root / 'release-build.log'
php_log = root / 'php-focused-final.log'
rust_log = root / 'rust-focused.log'
php = json.loads(php_log.read_text().splitlines()[-1])
if php['result'] != 'passed' or '81 passed; 0 failed' not in rust_log.read_text():
    raise ValueError('Focused checks have not passed')
if not os.access(binary, os.X_OK) or 'Finished \x60release\x60 profile' not in build_log.read_text():
    raise ValueError('The release build has not finished')

release_hash = sha256(binary)
manifest = {
    'instance': 4225, 'instance_name': 'gateway-rust-spike', 'host': 'beast',
    'source': revision, 'source_commit': revision, 'parent_apex': '93d2fd3d9c4c73e0dfea48a8f6c538faf63f726f',
    'php_reference': '0517c52bf0120bfbaa7bc8259ae76aa00abf86a4',
    'route_bridge_reference': '50e40d378b93f172dcbde2e973e5898fa862db93',
    'gateway_tree': gateway_tree, 'sdk_tree': sdk_tree,
    'binary_path': str(binary), 'binary_sha256': release_hash,
    'release': {'binary': str(binary), 'sha256': release_hash, 'build_command': 'cargo build --offline --locked --release --bin orbit-gateway-laravel-rust-queue',
                'log': str(build_log), 'toolchain_log': str(root / 'toolchain.log')},
    'source_archive': {'path': str(archive), 'sha256': sha256(archive)},
    'charts': {
        'process.start': {'commit': 'a6006f02d605aa894d0f46bebf1cca05e9a19612', 'blob': '1bedbaab12442277ca664e27ab420a83e8d5973c'},
        'process.stop': {'commit': 'd644118599e7b8cf8caee96a3c4e60af07ae3d92', 'blob': 'fed46097a114af122104ae94377b56fc1fdb6ad0'},
    },
    'executor': {'path_on_nested_gateway': executor_path, 'source_commit': executor_revision, 'sha256': executor_hash},
    'staging': {'command': f'git archive {revision} apps/gateway packages/php-sdk',
                'dependency_source': '/home/orbit/fw-proof/routing-normal/php/apps/gateway/vendor',
                'dependency_guard': 'Compare the staged Gateway composer.lock to the dependency source before copying vendor.',
                'runtime_source': '<release>/php/apps/gateway', 'sdk_source': '<release>/php/packages/php-sdk'},
    'launch': {
        'gateway_database': '$D/gateway.sqlite', 'rust_native_database': '$D/native.sqlite',
        'socket_directory': '$D/private (0700)',
        'process_socket': '$D/private/process.sock', 'worker_socket': '$D/private/engine.sock',
        'shared_environment': {'DB_DATABASE': '$D/gateway.sqlite', 'SPIKE_NATIVE_DB': '$D/native.sqlite',
                               'SPIKE_NATS_URL': 'nats://10.231.0.1:14222', 'SPIKE_NATS_SEED_FILE': '$D/keys/user',
                               'ORBIT_EXECUTOR_SIGNING_KEY': 'Provided by the disposable fixture environment',
                               'ORBIT_ENGINE_KINDS': 'process.start,process.stop'},
        'php_environment': {'ORBIT_RUST_FAMILIES': 'process', 'ORBIT_RUST_SOCKET': '$D/private/process.sock', 'ORBIT_RUST_ENGINE_SOCKET': '$D/private/engine.sock'},
        'server': {'args': ['serve'], 'environment': {'SPIKE_PROCESS_SOCKET': '$D/private/process.sock', 'SPIKE_TRACE_FAMILY_INGRESS': '1'}},
        'worker': {'args': ['engine:worker'], 'environment': {'ORBIT_RUST_ENGINE_SOCKET': '$D/private/engine.sock', 'SPIKE_TRACE_ENGINE_DELIVERIES': '1'}},
        'php_subscriber': ['php', 'artisan', 'orbit:engine-consume'],
        'php_queue': ['php', 'artisan', 'queue:work', 'database', '--queue=operation-starts', '--sleep=1', '--tries=1', '--timeout=120'],
    },
    'tests': {'php': {'passed': php['passed'], 'assertions': php['assertions'], 'log': str(php_log)},
              'rust': {'passed': 81, 'log': str(rust_log)}},
}
with tempfile.NamedTemporaryFile('w', prefix='.ready-', dir=root, delete=False) as out:
    json.dump(manifest, out, indent=2)
    out.write('\n')
    out.flush()
    os.fsync(out.fileno())
    pending = out.name
os.replace(pending, root / 'ready.json')
