<?php

declare(strict_types=1);

use App\Domain\Instances\RustInstanceTransferArchive;
use App\Domain\Instances\RustInstanceTransferEnvironment;
use App\Domain\Instances\RustInstanceTransferProcesses;
use App\Domain\Instances\RustInstanceTransferPublication;
use App\Models\Operation;

function transferArchiveOperation(): Operation
{
    $connection = static fn (int $node, string $address): array => ['target' => [
        'node_id' => $node, 'host' => $address, 'port' => 22, 'user' => 'app',
        'host_keys' => ['ssh-ed25519 fixture-public-pin'],
    ]];

    return (new Operation)->forceFill(['id' => 90, 'node_id' => 12, 'input' => [
        'common_repository_path' => '/apps/common/.git',
        'direct_transfer' => [
            'source_node_id' => 12, 'destination_node_id' => 15,
            'source' => ['source' => '/apps/source', 'layout' => 'worktree', 'environment_relative' => 'app/.env',
                'ssh_execution' => $connection(12, '192.0.2.12')],
            'destination' => ['destination' => '/apps/destination', 'environment' => '/apps/destination/app/.env', 'user' => 'app',
                'ssh_execution' => $connection(15, '192.0.2.15')],
        ],
    ]]);
}

it('gives the relay and cleanup scoped names for the admitted transfer', function (): void {
    $steps = RustInstanceTransferArchive::steps(transferArchiveOperation(), 'app');

    expect(array_keys($steps))->toBe([
        'read-checkout', 'stage-source-archive', 'stage-destination-archive', 'pack-checkout',
        'relay-archive', 'unpack-checkout', 'drop-source-archive-stage', 'drop-destination-archive-stage',
    ])->and($steps['read-checkout']['input'])->toBe([
        'source' => '/apps/source', 'common_dir' => '/apps/common/.git',
    ])->and($steps['pack-checkout']['input']['checkout'])->toBe(['environment' => 'app/.env'])
        ->and($steps['relay-archive']['input']['source']['archive'])->toBe($steps['pack-checkout']['input']['archive'])
        ->and($steps['relay-archive']['input']['destination']['archive'])->toBe('/var/tmp/instance-transfer-90-destination/checkout.tar')
        ->and($steps['unpack-checkout']['input']['owner'])->toBe(['user' => 'app', 'group' => 'app', 'mode' => '0750'])
        ->and($steps['drop-source-archive-stage']['identity_from'])->toBe('stage-source-archive')
        ->and($steps['drop-destination-archive-stage']['cleanup_after'])->toBe('stage-destination-archive');
});

it('refuses a transport pin attached to another Node', function (): void {
    $operation = transferArchiveOperation();
    $input = $operation->input;
    $input['direct_transfer']['destination']['ssh_execution']['target']['node_id'] = 99;
    $operation->input = $input;

    expect(fn () => RustInstanceTransferArchive::steps($operation, 'app'))
        ->toThrow(RuntimeException::class, 'instance.transfer_archive_endpoint_invalid');
});

it('gives only the destination Node the protected environment digest and path', function (): void {
    $digest = str_repeat('b', 64);
    $operation = transferArchiveOperation();
    $steps = RustInstanceTransferEnvironment::steps($operation, $digest);

    expect(array_column($steps, 'node'))->toBe([15, 15, 15, 15])
        ->and($steps['read-unpacked-checkout']['transfer'])->toBe('destination')
        ->and($steps['write-environment']['input'])->toBe([
            'path' => '/apps/destination/app/.env',
            'content' => ['blob' => ['sha256' => $digest]],
            'owner' => ['user' => 'app', 'group' => 'orbit-env', 'mode' => '0640'],
        ])->and($steps['read-environment']['expect']['sha256'])->toBe($digest);

    $input = $operation->input;
    $input['direct_transfer']['destination']['environment'] = '/apps/other/.env';
    $operation->input = $input;
    expect(fn () => RustInstanceTransferEnvironment::steps($operation, $digest))
        ->toThrow(RuntimeException::class, 'instance.transfer_environment_binding_invalid');
});

it('guards each Caddy participant and reverses the order of its successful publications', function (): void {
    $steps = RustInstanceTransferPublication::caddySteps([
        12 => ['before' => 'source-prior', 'after' => 'source-candidate'],
        15 => ['before' => 'destination-prior', 'after' => 'destination-candidate'],
    ], RustInstanceTransferPublication::Cutover);

    expect(array_keys($steps['preflight']))->toBe(['observe-caddy-12', 'observe-caddy-15'])
        ->and(array_keys($steps['forward']))->toBe(['publish-caddy-12', 'verify-caddy-12', 'publish-caddy-15', 'verify-caddy-15', RustInstanceTransferPublication::Cutover])
        ->and(array_keys($steps['reverse']))->toBe(['restore-caddy-15', 'restore-caddy-12'])
        ->and($steps['preflight']['observe-caddy-15']['expect']['sha256'])->toBe(hash('sha256', 'destination-prior'))
        ->and($steps['forward']['publish-caddy-15']['input'])->toBe([
            'content' => 'destination-candidate', 'prior_sha256' => hash('sha256', 'destination-prior'),
        ])->and($steps['reverse']['restore-caddy-15']['input'])->toBe([
            'content' => 'destination-prior', 'prior_sha256' => hash('sha256', 'destination-candidate'),
        ])->and($steps['reverse']['restore-caddy-15']['cleanup_after'])->toBe('publish-caddy-15')
        ->and($steps['reverse']['restore-caddy-15']['before_cutover'])->toBe(RustInstanceTransferPublication::Cutover);
});

it('keeps Process unit text out of the signed plan and restores the source only before cutover', function (): void {
    $member = ['id' => 7, 'name' => 'orbit-process-7-service.service', 'mounts' => [], 'on_demand' => true];
    $phases = RustInstanceTransferProcesses::steps([
        'source' => [[...$member, 'node' => 12, 'unit' => 'source unit']],
        'destination' => [[...$member, 'node' => 15, 'unit' => 'destination unit']],
    ], 'check-destination');

    expect($phases['quiesce']['stop-source-unit-7']['input']['final_stop'])->toBeTrue()
        ->and($phases['install']['read-destination-mount-7-0']['input']['path'])->toBe('/')
        ->and($phases['install']['write-destination-unit-7']['input']['content'])->toBe([
            'blob' => ['sha256' => hash('sha256', 'destination unit')],
        ])->and($phases['remove']['remove-source-unit-7']['input']['sha256'])->toBe(hash('sha256', 'source unit'))
        ->and($phases['install']['start-destination-unit-7']['input']['enabled'])->toBeFalse()
        ->and($phases['recovery']['restart-source-unit-7']['before_cutover'])->toBe('check-destination')
        ->and($phases['recovery']['remove-destination-unit-7']['cleanup_after'])->toBe('write-destination-unit-7');
});
