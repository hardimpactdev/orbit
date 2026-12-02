<?php

declare(strict_types=1);

use App\Domain\Engine\Engine;
use App\Domain\Engine\MachineBus;
use App\Domain\Nodes\RoleName;
use App\Domain\Projects\ProjectMaintenanceProjection;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Task;
use Illuminate\Foundation\Testing\DatabaseTruncation;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Queue;

uses(getenv('PROJECT_PROOF_WORKER_SOCKET') === false ? LazilyRefreshDatabase::class : DatabaseTruncation::class);

it('binds a keyed fulfilled weekly routine to its worker and replays the same operation', function (): void {
    Queue::fake();
    $week = now()->utc()->startOfWeek()->toDateString();
    $gateway = Node::withoutEvents(fn () => Node::query()->create([
        'name' => 'gateway', 'status' => 'active', 'platform' => 'linux', 'wireguard_ip' => '10.44.0.2', 'public_ssh_host' => '10.44.0.2', 'user' => 'orbit',
    ]));
    $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    $gateway->roles()->create(['role' => RoleName::Swamp, 'status' => 'active']);
    $project = new Project([
        'name' => 'launch', 'slug' => 'launch', 'repository_url' => 'https://github.com/nckrtl/launch.git',
        'default_branch' => 'main', 'source_access' => 'github_app', 'task_check' => 'composer check', 'maintenance' => true,
    ]);
    $project->forceFill(['id' => 32])->save();
    $group = Task::topLevel()->create([
        'project_id' => $project->id, 'title' => 'Update dependencies', 'brief' => "Legacy instructions.\r\nSwamp schedule: 32-routine-{$week}",
        'status' => 'completed', 'orchestration' => 'external', 'implementer_model' => 'claude-opus-5-5', 'reviewer_model' => 'claude-opus-5-5',
    ]);
    $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.2']);
    $url = '/api/v1/projects/'.$project->id.'/maintenance/routine';
    $this->postJson($url)->assertUnprocessable();

    $socket = getenv('PROJECT_PROOF_WORKER_SOCKET');
    $capture = getenv('PROJECT_PROOF_STOCK_CAPTURE');
    $stock = null;
    if ($capture !== false) {
        $response = $this->postJson($url, [], ['Idempotency-Key' => 'routine-stock'])->assertAccepted();
        $stock = Operation::query()->findOrFail($response->json('data.id'));
        $stock->update(['state' => [...$stock->state, 'swamp_run_id' => 'fixture-stock']]);
        $stock = app(ProjectMaintenanceProjection::class)->apply($stock, [
            'run_id' => 'fixture-stock', 'started_at' => now()->toIso8601String(), 'finished_at' => now()->toIso8601String(),
            'status' => 'succeeded', 'result' => json_decode(file_get_contents($capture), true, flags: JSON_THROW_ON_ERROR),
        ]);
    }

    config(['orbit.rust_engine_socket' => $socket ?: '/fixture/worker.sock', 'orbit.engine.kinds' => ['project.routine']]);
    $bus = Mockery::mock(MachineBus::class);
    $bus->shouldReceive('publishStart')->twice()->with(Mockery::type('int'))->andReturnNull();
    app()->instance(MachineBus::class, $bus);
    $headers = ['Idempotency-Key' => 'routine-worker'];
    $id = $this->postJson($url, [], $headers)->assertAccepted()->json('data.id');
    $this->postJson($url, [], $headers)->assertAccepted()->assertJsonPath('data.id', $id);

    $operation = Operation::query()->findOrFail($id);
    expect($operation->input['groups'][0]['id'])->toBe($group->id)
        ->and($operation->state['engine']['owner'])->toBe('rust')
        ->and($operation->state['engine']['start_pending'])->toBeTrue()
        ->and($operation->state['swamp_run_id'])->toBe('engine-'.$id)
        ->and($operation->state)->not->toHaveKey('swamp_start');
    app(Engine::class)->nudgeIfStalled($operation);

    if ($socket !== false) {
        app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $id]);
        expect($operation->refresh()->status->value)->toBe('succeeded')
            ->and($operation->result)->toEqual($stock->refresh()->result)
            ->and($operation->result['admitted_group_ids'])->toBe([])
            ->and($operation->state['engine']['start_pending'])->toBeFalse()
            ->and($group->fresh()->status->value)->toBe('completed')
            ->and(Task::topLevel()->where('project_id', $project->id)->count())->toBe(1)
            ->and(Operation::count())->toBe(2);
        $sequence = $operation->sequence;
        app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $id]);
        expect($operation->refresh()->sequence)->toBe($sequence);
    }
});
