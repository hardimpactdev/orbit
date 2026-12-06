<?php

declare(strict_types=1);

use App\Domain\InstanceMigration\RustInstanceMigrateCheckout;
use App\Domain\InstanceMigration\RustInstanceMigrateRuntime;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Instances\InstanceImage;
use App\Models\Operation;

it('plans local image resolution, a guarded checkout copy, and a private archive discard', function (): void {
    $operation = (new Operation)->forceFill(['id' => 51, 'node_id' => 2, 'input' => [
        'migrate' => ['checkout' => '/apps/checkout', 'branch' => 'main', 'default' => true, 'retire' => [['path' => '/apps/checkout']]],
        'container' => [
            'project' => 'copies', 'name' => 'copy-1', 'workspace' => '/srv/workspace',
            'image' => 'base', 'root_disk_pool' => 'pool', 'root_disk_size' => '8GiB',
            'network' => 'net', 'address' => '192.0.2.1', 'nic_acl' => 'shared', 'acl' => 'copy-1',
            'acl_rules' => ['description' => 'fixture', 'ingress' => [], 'egress' => []],
            'config' => ['limits.cpu' => '2', 'security.idmap.isolated' => 'true'],
        ],
    ]]);
    $phases = RustInstanceMigrateCheckout::phases($operation, '/apps/checkout.orbit-retained', true, 2750, 33, 1000, 1000);
    $launch = $phases['prepare']['launch-fresh-guest'];
    $unpack = $phases['archive']['unpack-guest-checkout'];

    expect($phases['prepare']['read-local-image']['input']['alias'])->toBe('base')
        ->and($launch['input']['root']['size'])->toBeNull()
        ->and($phases['prepare']['admit-guest-network']['input']['project'])->toBe('default')
        ->and($phases['boot']['start-migration-guest']['input']['state'])->toBe('running')
        ->and($launch['input']['config'])->toBe(['limits.cpu' => '2'])
        ->and($unpack['input']['at'])->toBe(['instance' => ['project' => 'copies', 'name' => 'copy-1']])
        ->and($unpack['input']['replace_empty'])->toBeTrue()
        ->and($unpack['input']['owner']['mode'])->toBe('2770')
        ->and($unpack['input']['archive'])->toBe($phases['archive']['pack-host-checkout']['input']['archive'])
        ->and(array_keys($phases['retire']))->toBe(['read-retirement-parent', 'prepare-retained-checkout', 'write-retention-receipt', 'recheck-host-checkout', 'retire-host-checkout'])
        ->and($phases['retire']['retire-host-checkout']['input']['destination'])->toBe('/apps/checkout.orbit-retained/'.hash('sha256', '/apps/checkout'))
        ->and($phases['cleanup']['drop-checkout-archive']['cleanup_after'])->toBe('stage-checkout-archive');

    expect(fn () => RustInstanceMigrateCheckout::phases($operation, '/another/checkout', true, 2750, 33, 1000, 1000))
        ->toThrow(RuntimeException::class, 'instance.migrate_checkout_binding_invalid');
});

it('plans the fresh app account, a private Node store, and the seed manifest separately from the checkout', function (): void {
    $operation = (new Operation)->forceFill(['id' => 51, 'node_id' => 2, 'input' => [
        'container' => [
            'project' => 'copies', 'name' => 'copy-1',
            'machine_name' => ['hostname' => 'default.fixture', 'pretty' => 'default.fixture'],
            'app_account' => ['path' => InstanceImage::AppUserSwap, 'content' => 'fixture'],
            'seed_files' => [['file' => ['path' => '/etc/orbit/fixture', 'content' => 'seed fixture', 'uid' => 0, 'gid' => 0]]],
        ],
    ]]);
    $source = '/opt/orbit-runtime/vite-plus/abcdef123456/js_runtime';
    $runtime = RustInstanceMigrateRuntime::steps($operation, '', $source);

    expect($runtime['stopped']['mask-migration-network-wait']['input'])->toMatchArray([
        'state' => 'link', 'path' => '/etc/systemd/system/systemd-networkd-wait-online.service', 'target' => '/dev/null',
    ])
        ->and($runtime['stopped']['write-migration-app-account']['input']['owner']['mode'])->toBe('0755')
        ->and($runtime['running']['read-migration-app-account']['expect']['uid'])->toBe(33)
        ->and($runtime['running']['pack-migration-runtime']['input']['source'])->toBe($source)
        ->and($runtime['running']['unlink-migration-runtime']['input']['path'])->toBe('/var/lib/orbit/vite-plus-home/js_runtime')
        ->and($runtime['seed']['write-first-seed-manifest']['manifest']['files']['/etc/orbit/fixture']['sha256'])
        ->toBe(hash('sha256', 'seed fixture'))
        ->and($runtime['seed']['write-first-seed-manifest']['input']['path'])->toBe('/etc/orbit/seed-manifest.json');
});

it('ties first seed and guarded private publication to the prepared guest and the host Process', function (): void {
    $name = 'orbit-process-proof.service';
    $operation = (new Operation)->forceFill(['id' => 51, 'node_id' => 2, 'input' => [
        'migrate' => ['processes' => [['name' => $name, 'desired' => 'running', 'path' => '/etc/systemd/system/'.$name]]],
        'container' => [
            'project' => 'copies', 'name' => 'copy-1', 'acl' => 'copy-1',
            'processes' => [['name' => $name, 'desired' => 'running', 'content' => 'fixture', 'environment' => null]],
            'units' => [['name' => InstanceContainer::FrankenPhpUnit, 'content' => 'fixture web unit']],
            'web_config' => ['path' => InstanceContainer::FrankenPhpConfig, 'content' => 'fixture web config'],
        ],
    ]]);
    $workload = RustInstanceMigrateCheckout::workload($operation);
    $route = RustInstanceMigrateCheckout::publication($operation, '192.0.2.1', 'fixture.orbit', 'before', 'after');

    expect($workload['quiesce']['stop-migration-host-process']['input']['state'])->toBe('stopped')
        ->and($workload['guest']['start-migrated-guest-web']['input']['at']['instance']['name'])->toBe('copy-1')
        ->and(array_keys($workload['seed']))->toBe([
            'stop-web-for-first-seed', 'stop-process-for-first-seed', 'create-first-seed',
            'read-first-seed', 'restart-web-after-first-seed', 'restart-process-after-first-seed', 'verify-migrated-guest-process',
            'read-migrated-guest-web-restarts', 'read-migrated-guest-process-restarts', 'verify-migrated-guest-web-stable',
            'verify-migrated-guest-process-stable',
        ])
        ->and($workload['seed']['read-migrated-guest-process-restarts'])->toBe(['node' => 2, 'action' => 'systemd.unit.read',
            'input' => ['unit' => $name, 'budget_ms' => 20_000, 'at' => ['instance' => ['project' => 'copies', 'name' => 'copy-1']],
                'stability' => true], 'expect' => ['active_state' => 'active'], 'capture' => true])
        ->and($workload['seed']['verify-migrated-guest-process-stable'])->toMatchArray(['delay_after' => 'read-migrated-guest-process-restarts',
            'delay_ms' => 10_000, 'expect_from' => ['step' => 'read-migrated-guest-process-restarts', 'field' => 'n_restarts']])
        ->and($workload['recovery']['verify-restored-host-process-stable']['input'])->toBe(['unit' => $name, 'budget_ms' => 20_000, 'stability' => true])
        ->and($workload['recovery']['verify-restored-host-process-stable']['cleanup_after'])->toBe('read-restored-host-process-restarts')
        ->and($workload['recovery']['restart-migration-host-process']['before_cutover'])->toBe('retire-host-checkout')
        ->and($route['forward']['probe-migrated-route']['input']['resolve'])->toBe('fixture.orbit:443:192.0.2.1')
        ->and($route['restore_route']['restore-caddy-2']['before_cutover'])->toBe('retire-host-checkout')
        ->and($route['restore_guest']['authorize-migration-guest-removal']['identity'])->toBe('checkout-migration-51')
        ->and($route['restore_guest']['verify-migration-restored']['target'])->toBe('gateway');
});
