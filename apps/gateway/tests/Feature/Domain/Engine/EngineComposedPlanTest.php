<?php

declare(strict_types=1);

use App\Domain\Engine\EngineKinds;
use App\Domain\Engine\MachineBus;
use App\Domain\Engine\StepSpec;
use App\Domain\Executor\ExecutorOrderSigner;
use App\Domain\Instances\InstanceCompleteEngineFlow;
use App\Domain\Instances\InstanceCreateEngineFlow;
use App\Domain\Instances\InstanceFinalizeEngineFlow;
use App\Domain\Instances\InstanceRuntimePowerState;
use App\Domain\Instances\InstanceSeedFact;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

require_once __DIR__.'/../Instances/ContainerInstanceHelpers.php';

/** A Project's default, with its seed fact, and one clone of it. */
function composedClone(string $slug, ?bool $seedComposable = true): Instance
{
    $node = Node::query()->firstWhere('name', 'beast') ?? containerDefaultNode();
    $project = Project::query()->create(['name' => $slug, 'slug' => $slug, 'repository_url' => "https://github.com/example/{$slug}.git", 'default_branch' => 'main', 'root' => 'public']);
    $runtime = static fn (Instance $instance, array $more = []): InstanceRuntime => InstanceRuntime::query()->create(['instance_id' => $instance->id, 'node_id' => $node->id,
        'incus_project' => 'orbit-instances', 'container_name' => 'instance-'.$instance->id, 'bridge_address' => '10.253.0.'.(10 + $instance->id),
        'runtime_version' => 'r', 'agent_version' => 'a', 'power_state' => InstanceRuntimePowerState::Running, ...$more]);
    $default = Instance::query()->create(['project_id' => $project->id, 'node_id' => $node->id, 'name' => 'default', 'checkout_path' => "/srv/{$slug}/default", 'status' => 'active']);
    $runtime($default, ['seed_commit' => str_repeat('d', 40), 'seed_taken_at' => now(), 'seed_composable' => $seedComposable]);
    $clone = Instance::query()->create(['project_id' => $project->id, 'node_id' => $node->id, 'name' => 'task-1', 'checkout_path' => "/srv/{$slug}/task-1", 'status' => 'source_resolved']);
    $runtime($clone);

    return $clone;
}

/** The kind's Operation on the clone, as admission sees it: the create from the engine clone fixture. */
function composedOperation(string $kind, Instance $clone, array $input = []): Operation
{
    $input = match ($kind) {
        'instance.create' => json_decode((string) file_get_contents(base_path('tests/Fixtures/instance-create-engine-clone.json')), true, flags: JSON_THROW_ON_ERROR)['input'],
        'instance.finalize' => ['branch' => ['mode' => 'rename', 'from' => 'task-1', 'to' => 'task-2']],
        default => [],
    } + $input;

    return (new Operation)->forceFill(['kind' => $kind, 'target_type' => 'instance', 'target_id' => $clone->id, 'node_id' => $clone->node_id, 'input' => $input]);
}

/** A completion with nothing left on its Node, after a create whose seed held the services part. */
function composedCompletion(Instance $clone, array $provisioning = []): Operation
{
    $create = Operation::query()->forceCreate(['kind' => 'instance.create', 'target_type' => 'instance', 'target_id' => $clone->id, 'node_id' => $clone->node_id,
        'status' => 'succeeded', 'input' => [], 'result' => ['services' => 'seed']]);

    return composedOperation('instance.complete', $clone, ['create_operation_id' => $create->id, 'direct_provisioning' => ['container' => [], ...$provisioning]]);
}

/** The Node's report: every action, or all but one. */
function composedNode(array $without = []): void
{
    $bus = Mockery::mock(MachineBus::class);
    $bus->shouldReceive('nodeActions')->andReturn(array_values(array_diff(ExecutorOrderSigner::Actions, $without)));
    $bus->shouldReceive('nodeFeatures')->andReturn([]);
    $bus->shouldReceive('nodeTargetActions')->andReturn([]);
    app()->instance(MachineBus::class, $bus);
}

/** The admitted Operation, queued for its start. */
function composedQueued(Operation $draft): Operation
{
    return Operation::query()->forceCreate([...$draft->only(['kind', 'target_type', 'target_id', 'node_id', 'input']), 'status' => 'queued']);
}

dataset('composable kinds', [
    'instance.create' => [InstanceCreateEngineFlow::class, 'instance.create'],
    'instance.complete' => [InstanceCompleteEngineFlow::class, 'instance.complete'],
    'instance.finalize' => [InstanceFinalizeEngineFlow::class, 'instance.finalize'],
]);

function composedOf(string $kind, Instance $clone): Operation
{
    return $kind === 'instance.complete' ? composedCompletion($clone) : composedOperation($kind, $clone);
}

it('gathers the composable kinds from their flows', function (): void {
    expect(EngineKinds::Composable)->toBe(['instance.create', 'instance.complete', 'instance.finalize']);
});

it('keeps every kind of a dark Project on the predating plan, though the Node reports every primitive', function (string $flow, string $kind): void {
    composedNode();
    $clone = composedClone('dark');

    expect($clone->project->engine_composed)->toBe([])
        ->and(EngineKinds::composes(composedOf($kind, $clone)))->toBeFalse()
        ->and(app($flow)->plan(composedOf($kind, $clone)))->toBe(EngineKinds::Predating);
})->with('composable kinds');

it('chooses the composed plan for an enabled Project on a Node that reports the composed steps', function (string $flow, string $kind): void {
    composedNode();
    $clone = composedClone('lit');
    $clone->project->update(['engine_composed' => [$kind]]);

    expect(app($flow)->plan(composedOf($kind, $clone)))->toBe(EngineKinds::Composed);
})->with('composable kinds');

it('enables one kind for one Project only: other kinds and other Projects stay predating', function (): void {
    composedNode();
    $lit = composedClone('lit');
    $dark = composedClone('dark');
    $lit->project->update(['engine_composed' => ['instance.create']]);

    expect(app(InstanceCreateEngineFlow::class)->plan(composedOperation('instance.create', $lit)))->toBe(EngineKinds::Composed)
        ->and(app(InstanceCreateEngineFlow::class)->plan(composedOperation('instance.create', $dark)))->toBe(EngineKinds::Predating)
        ->and(app(InstanceFinalizeEngineFlow::class)->plan(composedOperation('instance.finalize', $lit)))->toBe(EngineKinds::Predating)
        // The kind is the Operation's own, not the kind it follows: instance.fleet follows instance.create and is no composable kind.
        ->and(EngineKinds::composes(composedOperation('instance.fleet', $lit)))->toBeFalse();
});

it('keeps the predating plan on a Node that lacks one action of the composed steps', function (string $flow, string $kind, string $missing): void {
    composedNode([$missing]);
    $clone = composedClone('lit');
    $clone->project->update(['engine_composed' => [$kind]]);

    expect(app($flow)->plan(composedOperation($kind, $clone)))->toBe(EngineKinds::Predating);
})->with([
    'instance.create' => [InstanceCreateEngineFlow::class, 'instance.create', 'instance.t3'],
    'instance.finalize' => [InstanceFinalizeEngineFlow::class, 'instance.finalize', 'instance.names'],
]);

it('keeps a create predating while its default\'s seed is not composable or has no fact yet', function (?bool $seed): void {
    composedNode();
    $clone = composedClone('lit', $seed);
    $clone->project->update(['engine_composed' => ['instance.create']]);

    expect(app(InstanceCreateEngineFlow::class)->plan(composedOperation('instance.create', $clone)))->toBe(EngineKinds::Predating);
})->with(['not composable' => [false], 'no fact' => [null]]);

it('sends an enabled Project\'s completion with a database or Valkey to Swamp', function (string $member): void {
    composedNode();
    config(['orbit.engine.kinds' => ['instance.create']]);
    $clone = composedClone('lit');
    $clone->project->update(['engine_composed' => ['instance.complete']]);
    $completion = composedCompletion($clone, [$member => ['name' => 'app']]);

    expect(app(InstanceCompleteEngineFlow::class)->plan($completion))->toBe(EngineKinds::Predating)
        ->and(app(EngineKinds::class)->routes($completion))->toBeFalse();
})->with(['database', 'server_database', 'server_valkey']);

it('starts on Swamp whatever the Project says while instance.create is not an engine kind', function (): void {
    composedNode();
    config(['orbit.engine.kinds' => []]);
    $clone = composedClone('lit');
    $clone->project->update(['engine_composed' => ['instance.create']]);

    expect(app(EngineKinds::class)->routes(composedOperation('instance.create', $clone)))->toBeFalse();
});

it('binds the plan routing checked, and a stored plan outlives a Project toggle and a Node report change', function (): void {
    composedNode();
    config(['orbit.engine.kinds' => ['instance.create']]);
    $clone = composedClone('lit');
    $clone->project->update(['engine_composed' => ['instance.create']]);
    $operation = composedQueued(composedOperation('instance.create', $clone));

    expect(app(EngineKinds::class)->routes($operation))->toBeTrue();
    app(EngineKinds::class)->bindPlan($operation);
    expect($operation->refresh()->input['plan'])->toBe(EngineKinds::Composed);

    // After admission: the Project goes dark and the Node loses a primitive. The bound plan stays.
    $clone->project->update(['engine_composed' => []]);
    composedNode(['instance.t3']);
    app(EngineKinds::class)->bindPlan($operation->refresh());
    expect($operation->refresh()->input['plan'])->toBe(EngineKinds::Composed)
        ->and(EngineKinds::planOf($operation))->toBe(EngineKinds::Composed)
        ->and(app(InstanceCreateEngineFlow::class)->plan($operation))->toBe(EngineKinds::Predating);
});

it('binds the predating plan for a dark Project, and runs main\'s steps under it', function (): void {
    composedNode();
    config(['orbit.engine.kinds' => ['instance.create']]);
    $clone = composedClone('dark');
    $operation = composedQueued(composedOperation('instance.create', $clone));

    expect(app(EngineKinds::class)->routes($operation))->toBeTrue();
    app(EngineKinds::class)->bindPlan($operation);

    expect($operation->refresh()->input['plan'])->toBe(EngineKinds::Predating)
        ->and(array_column(array_map(static fn ($step): array => (array) $step, app(InstanceCreateEngineFlow::class)->steps($operation)), 'action'))
        ->toBe(['instance.clone', 'instance.fetch_branch', 'instance.prepare', 'instance.start', 'instance.checkout', 'instance.t3', 'instance.stop']);
});

it('records a seed as composable only when the seed writer reports its manifest and a converted app account', function (array $result, ?bool $fact): void {
    expect(InstanceSeedFact::composable($result))->toBe($fact);
})->with([
    'both' => [['seed_manifest' => true, 'app_account_converted' => true], true],
    'no manifest' => [['seed_manifest' => false, 'app_account_converted' => true], false],
    'an unconverted account' => [['seed_manifest' => true, 'app_account_converted' => false], false],
    'no report' => [[], null],
]);

it('keeps the predating plan on a Node that reports a composed step\'s action but not one of its features', function (array $features, string $plan): void {
    $bus = Mockery::mock(MachineBus::class);
    $bus->shouldReceive('nodeActions')->andReturn(['instance.names']);
    $bus->shouldReceive('nodeFeatures')->andReturn($features);
    app()->instance(MachineBus::class, $bus);
    $clone = composedClone('lit');
    $clone->project->update(['engine_composed' => ['instance.finalize']]);
    $operation = composedOperation('instance.finalize', $clone);
    // A composed step as a composition declares it: its action and the features its input needs.
    $composed = static fn (): array => [new StepSpec('names', $clone->node_id, 'instance.names', (string) $clone->id, features: ['instance.names.reload', 'instance.names.label'])];

    expect(app(EngineKinds::class)->plan($operation, static fn (): bool => true, $composed))->toBe($plan);
})->with([
    'one feature missing' => [['instance.names.reload'], EngineKinds::Predating],
    'every feature' => [['instance.names.reload', 'instance.names.label'], EngineKinds::Composed],
]);
