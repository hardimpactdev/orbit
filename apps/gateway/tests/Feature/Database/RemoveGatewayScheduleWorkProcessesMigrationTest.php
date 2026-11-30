<?php

declare(strict_types=1);

use App\Domain\Shared\LifecycleStatus;
use App\Models\Node;
use App\Models\Process;
use Illuminate\Foundation\Testing\RefreshDatabase;

uses(RefreshDatabase::class);

it('removes the Node Process that ran the Gateway schedule:work and keeps every other Process', function (): void {
    $node = Node::withoutEvents(static fn (): Node => Node::query()->create(['name' => 'gateway', 'public_ssh_host' => '192.0.2.2', 'wireguard_ip' => '10.44.0.2',
        'user' => 'orbit', 'status' => LifecycleStatus::Active, 'platform' => 'linux', 'architecture' => 'x86_64']));
    $process = static fn (string $name, array $command): Process => Process::query()->create(['owner_type' => Node::class, 'owner_id' => $node->id,
        'name' => $name, 'runtime' => 'systemd', 'desired_state' => 'running', 'working_directory' => '/home/orbit/orbit/apps/gateway',
        'runtime_config' => ['command' => $command]]);
    $scheduler = $process('schedule-work', ['/usr/bin/php8.5', 'artisan', 'schedule:work']);
    $horizon = $process('horizon', ['/usr/bin/php8.5', 'artisan', 'horizon']);
    $named = $process('schedule-work-copy', ['/usr/bin/php8.5', 'artisan', 'schedule:work']);
    $process('worker', ['true']);

    $migration = require database_path('migrations/2027_04_01_000000_remove_gateway_schedule_work_processes.php');
    $migration->up();
    $migration->up();

    expect(Process::query()->whereKey($scheduler->id)->exists())->toBeFalse()
        ->and(Process::query()->whereKey([$horizon->id, $named->id])->count())->toBe(2)
        ->and(Process::query()->count())->toBe(3);
});
