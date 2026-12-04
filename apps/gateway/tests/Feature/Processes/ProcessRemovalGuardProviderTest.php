<?php

declare(strict_types=1);

use App\Domain\Extensions\ExtensionStore;
use App\Models\Node;
use App\Models\Process;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Artisan;
use Illuminate\Support\Facades\DB;
use Orbit\Extensions\AiRouter\Domain\AiRouterProcess;
use Orbit\Extensions\AiRouter\Domain\AiRouterState;

uses(LazilyRefreshDatabase::class);

it('returns the installed collector guard denial without an extra Activity and allows it after disable', function (): void {
    app(ExtensionStore::class)->set('ai-router', true);
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'collector-node', 'status' => 'active', 'platform' => 'linux',
        'wireguard_ip' => '10.44.0.9', 'public_ssh_host' => '10.44.0.9', 'user' => 'orbit',
    ]));
    $node->accessibleNodes()->attach($node);
    $process = Process::query()->create([
        'owner_type' => Node::class, 'owner_id' => $node->id, 'name' => AiRouterProcess::NAME,
        'runtime' => 'systemd', 'runtime_config' => [], 'desired_state' => 'running', 'status' => 'active',
    ]);
    $state = app(AiRouterState::class);
    $state->enable($node->id, 'cache', 'https://router.example.test', 'fixture-key', 'fixture-read', 'fixture-control');

    $http = $this->withServerVariables(['REMOTE_ADDR' => $node->wireguard_ip])
        ->deleteJson('/api/v1/processes/'.$process->id)
        ->assertConflict()
        ->assertJsonPath('error.code', 'process.required_by_ai_router');

    $activities = DB::table('activity_log')->where('command', 'process:destroy');
    expect($activities->count())->toBe(1);
    expect(Artisan::call('orbit:engine-process-removal-guard', ['process' => (string) $process->id]))->toBe(0);
    expect(json_decode(Artisan::output(), true, flags: JSON_THROW_ON_ERROR))->toBe([
        'allowed' => false,
        'status' => $http->getStatusCode(),
        'body' => $http->json(),
    ]);

    $state->disable();
    expect(Artisan::call('orbit:engine-process-removal-guard', ['process' => (string) $process->id]))->toBe(0);
    expect(json_decode(Artisan::output(), true, flags: JSON_THROW_ON_ERROR))->toBe(['allowed' => true]);
    expect($activities->count())->toBe(1);
    $this->assertDatabaseCount('operations', 0);
});
