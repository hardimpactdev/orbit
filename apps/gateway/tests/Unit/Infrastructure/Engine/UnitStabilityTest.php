<?php

declare(strict_types=1);

use App\Domain\Instances\RustInstanceTransferProcesses;
use App\Infrastructure\Engine\UnitStability;

it('pairs a captured read with a later read pinned to its restart count', function (): void {
    $guest = ['unit' => 'web.service', 'budget_ms' => 20_000, 'at' => ['instance' => ['project' => 'copies', 'name' => 'copy-1']]];
    $first = UnitStability::first($guest, ['node' => 3]);
    $second = UnitStability::second('read-web', $guest, ['node' => 3]);

    expect($first)->toBe(['node' => 3, 'action' => 'systemd.unit.read', 'input' => [...$guest, 'stability' => true],
        'expect' => ['active_state' => 'active'], 'capture' => true])
        ->and($second)->toBe(['node' => 3, 'action' => 'systemd.unit.read', 'input' => [...$guest, 'stability' => true],
            'expect' => ['active_state' => 'active'], 'delay_after' => 'read-web', 'delay_ms' => 10_000,
            'expect_from' => ['step' => 'read-web', 'field' => 'n_restarts']])
        ->and(UnitStability::features($first))->toBe(['systemd.unit.read_stability_at'])
        ->and(UnitStability::features(UnitStability::first(['unit' => 'web.service', 'budget_ms' => 20_000])))->toBe(['systemd.unit.read_stability'])
        ->and(UnitStability::features(['action' => 'systemd.unit.read', 'input' => ['unit' => 'web.service']]))->toBe([])
        ->and(UnitStability::features(['action' => 'file.read', 'input' => ['stability' => true]]))->toBe([]);
});

it('reads every started destination unit again after all of them have started', function (): void {
    $member = static fn (int $id, bool $onDemand): array => ['id' => $id, 'name' => "orbit-process-{$id}-web.service", 'node' => 7,
        'mounts' => [], 'on_demand' => $onDemand, 'unit' => "unit {$id}"];
    $steps = RustInstanceTransferProcesses::steps(['source' => [], 'destination' => [$member(4, false), $member(5, true)]], 'cutover');
    $install = $steps['install'];

    expect(array_keys($install))->toBe([
        'read-destination-mount-4-0', 'write-destination-unit-4', 'load-destination-unit-4', 'start-destination-unit-4', 'verify-destination-unit-4',
        'read-destination-unit-restarts-4',
        'read-destination-mount-5-0', 'write-destination-unit-5', 'load-destination-unit-5', 'start-destination-unit-5', 'verify-destination-unit-5',
        'read-destination-unit-restarts-5',
        'verify-destination-unit-stable-4', 'verify-destination-unit-stable-5',
    ])
        ->and($install['verify-destination-unit-5']['expect']['unit_file_state'])->toBe('disabled')
        ->and($install['read-destination-unit-restarts-5'])->toBe(UnitStability::first(
            ['unit' => 'orbit-process-5-web.service', 'budget_ms' => 20_000], ['node' => 7]))
        ->and($install['verify-destination-unit-stable-4'])->toBe(UnitStability::second('read-destination-unit-restarts-4',
            ['unit' => 'orbit-process-4-web.service', 'budget_ms' => 20_000], ['node' => 7]));
});
