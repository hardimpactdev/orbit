<?php

declare(strict_types=1);

use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\RoutePublicationHolds;
use App\Domain\Operations\RouteWriteNodes;
use App\Domain\Routes\RouteDestroyEngineFlow;
use App\Domain\Routes\RouteUpdateEngineFlow;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Queue;

uses(LazilyRefreshDatabase::class);

beforeEach(fn () => Queue::fake());

/** A Route write of `$kind` with `$input`, open; `$engine` binds it to the Gateway engine. */
function routeWriter(string $kind, array $input, bool $engine = false): Operation
{
    $root = Node::query()->where('name', 'root')->first() ?? Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'root', 'status' => 'active',
        'platform' => 'linux', 'architecture' => 'x86_64', 'public_ssh_host' => '10.44.0.2', 'wireguard_ip' => '10.44.0.2', 'user' => 'orbit']));
    $operation = Operation::query()->create(['kind' => $kind, 'target_type' => 'route', 'target_id' => $kind === 'route.update' ? 1 : 5, 'node_id' => $root->id,
        'input' => $input, 'status' => $engine ? OperationStatus::Running : OperationStatus::Queued, 'state' => [], 'sequence' => 1, 'attempts' => 0]);
    if ($engine) {
        $operation->forceFill(['state' => ['swamp_run_id' => 'engine-'.$operation->id]])->save();
    }

    return $operation->refresh();
}

/** An engine update's plan that writes Node `$node` in one shape. */
function engineUpdateInput(string $shape, int $node): array
{
    $plan = ['publish' => ['site_nodes' => []], 'retire' => ['site_nodes' => []], 'edge_nodes' => [], 'retire_nodes' => [], 'dns' => [], 'cleanup' => []];
    match ($shape) {
        'serving' => $plan['publish']['site_nodes'] = [$node],
        'edge' => $plan['edge_nodes'] = [$node],
        'retire' => $plan['retire_nodes'] = [$node],
        'dns' => $plan['dns'] = [['node_id' => $node, 'records' => "address=/new.example/10.44.0.2\n", 'catalog' => "{}\n"]],
    };

    return ['route_update' => ['route_id' => 1, 'result_route_id' => 2, 'plan' => $plan]];
}

/** A Swamp Route writer that writes Node `$node` in the same shape, as its own kind's plan carries it. */
function swampWriter(string $shape, int $node): Operation
{
    return match ($shape) {
        'serving' => routeWriter('route.create', ['route_lifecycle' => ['route_mutations' => ['forward' => ['publications' => [['node_id' => $node, 'serves_routes' => true]]]]]]),
        'edge' => routeWriter('route.update', ['route_update' => ['route_id' => 3, 'result_route_id' => 4, 'plan' => ['edge_nodes' => [$node]]]]),
        'retire' => routeWriter('route.target_set', ['route_target' => ['plan' => ['retire_nodes' => [$node]]]]),
        'dns' => routeWriter('route.destroy', ['route_removal' => ['dns_node_ids' => [$node]]]),
    };
}

$shapes = ['a serving Node' => ['serving'], 'an edge Node' => ['edge'], 'a retired Node' => ['retire'], 'a DNS-only VPN Node' => ['dns']];

it('reads every Node a write changes from its plans', function (): void {
    expect(RouteWriteNodes::of(['route_update' => ['plan' => ['publish' => ['site_nodes' => [3]], 'edge_nodes' => [6], 'retire_nodes' => [4],
        'dns' => [['node_id' => 1]]]], 'route_lifecycle' => ['publications' => [['node_id' => 5, 'serves_routes' => true], ['node_id' => 9, 'serves_routes' => false]]],
        'route_removal' => ['dns_node_ids' => [2]]]))->toBe([1, 2, 3, 4, 5, 6]);
});

it('refuses a Swamp Route write while an open engine update writes one of its Nodes, before it holds or dispatches', function (string $shape): void {
    routeWriter('route.update', engineUpdateInput($shape, 8), engine: true);
    $swamp = swampWriter($shape, 8);

    expect(fn () => RouteWriteNodes::refuseBesideEngine($swamp))
        ->toThrow(fn (ResourceOperationException $exception) => expect($exception->errorCode)->toBe('route.publication_held'))
        ->and($swamp->refresh()->status)->toBe(OperationStatus::Failed)
        ->and(DB::table('route_publication_holds')->count())->toBe(0);
})->with($shapes);

it('refuses an engine update\'s start while an open Swamp Route write writes one of its Nodes', function (string $shape): void {
    swampWriter($shape, 8);
    $engine = routeWriter('route.update', engineUpdateInput($shape, 8));

    expect(fn () => RouteUpdateEngineFlow::holdNodes($engine))
        ->toThrow(fn (ResourceOperationException $exception) => expect($exception->errorCode)->toBe('route.publication_held'));
})->with($shapes);

it('lets writes on other Nodes through on both sides', function (string $shape): void {
    routeWriter('route.update', engineUpdateInput($shape, 8), engine: true);
    RouteWriteNodes::refuseBesideEngine(swampWriter($shape, 9));
    RouteUpdateEngineFlow::holdNodes(routeWriter('route.update', engineUpdateInput($shape, 7)));
})->with($shapes)->throwsNoExceptions();

it('keeps a Swamp phase writer out of the Node holds, as on main, so it is never queued behind another write', function (): void {
    expect(RoutePublicationHolds::nodes(swampWriter('edge', 8)))->toBe([])
        ->and(RoutePublicationHolds::nodes(swampWriter('retire', 8)))->toBe([]);
});

it('refuses an engine update\'s start while an Ingress relocation is open anywhere, as its Nodes are known only at its step', function (): void {
    routeWriter('node.role_relocate', ['_relocate' => ['role' => 'ingress']]);

    expect(fn () => RouteUpdateEngineFlow::holdNodes(routeWriter('route.update', engineUpdateInput('serving', 8))))
        ->toThrow(fn (ResourceOperationException $exception) => expect($exception->errorCode)->toBe('route.publication_held'));
});

it('refuses an Ingress relocation or a Router change while any engine update is open', function (string $kind): void {
    routeWriter('route.update', engineUpdateInput('dns', 8), engine: true);
    $late = routeWriter($kind, []);

    expect(fn () => RouteWriteNodes::refuseBesideEngine($late))
        ->toThrow(fn (ResourceOperationException $exception) => expect($exception->errorCode)->toBe('route.publication_held'))
        ->and($late->refresh()->status)->toBe(OperationStatus::Failed);
})->with(['an Ingress relocation' => ['node.role_relocate'], 'a Router change' => ['cluster.router_set']]);

it('treats a timed-out Swamp update whose run is not proven stopped as still writing its Nodes', function (string $shape): void {
    $expired = swampWriter($shape === 'serving' ? 'serving' : 'dns', 8);
    $expired->forceFill(['status' => OperationStatus::Failed, 'error_code' => 'operation.timed_out', 'finished_at' => now(),
        'state' => ['native_timeout' => ['budget_seconds' => 60, 'deadline' => now()->toISOString()]]])->save();
    $engine = routeWriter('route.update', engineUpdateInput($shape, 8));

    expect(fn () => RouteUpdateEngineFlow::holdNodes($engine))
        ->toThrow(fn (ResourceOperationException $exception) => expect($exception->errorCode)->toBe('route.publication_held'));

    $expired->forceFill(['state' => [...$expired->state, 'native_cancel_confirmed_at' => now()->toISOString()]])->save();
    RouteUpdateEngineFlow::holdNodes($engine);
})->with(['a serving Node' => ['serving'], 'a VPN-only Node' => ['dns']]);

it('fences an engine route.destroy against every other Route write on its serving and VPN Nodes, both ways', function (string $shape): void {
    $removal = ['route_removal' => ['dns_node_ids' => $shape === 'dns' ? [8] : []],
        'route_lifecycle' => ['plan' => ['retire_nodes' => $shape === 'dns' ? [] : [8], 'dns' => []]]];
    routeWriter('route.destroy', $removal, engine: true);
    $swamp = routeWriter('route.update', engineUpdateInput($shape === 'dns' ? 'dns' : 'retire', 8));

    expect(fn () => RouteWriteNodes::refuseBesideEngine($swamp))
        ->toThrow(fn (ResourceOperationException $exception) => expect($exception->errorCode)->toBe('route.publication_held'))
        ->and(fn () => RouteDestroyEngineFlow::holdNodes(routeWriter('route.destroy', $removal)))
        ->toThrow(fn (ResourceOperationException $exception) => expect($exception->errorCode)->toBe('route.publication_held'));
})->with(['a serving Node' => ['retire'], 'a DNS-only VPN Node' => ['dns']]);

it('refuses an engine update\'s start beside a timed-out writer that still holds its target lock, but not one that ended unconfirmed long ago', function (): void {
    $expired = swampWriter('serving', 8);
    $expired->forceFill(['status' => OperationStatus::Failed, 'error_code' => 'operation.timed_out', 'finished_at' => now()->subMinutes(16),
        'state' => ['native_timeout' => ['budget_seconds' => 60, 'deadline' => now()->toISOString()]]])->save();
    $engine = routeWriter('route.update', engineUpdateInput('serving', 8));
    RouteUpdateEngineFlow::holdNodes($engine);

    $expired->forceFill(['lock_key' => 'route:5'])->save();
    expect(fn () => RouteUpdateEngineFlow::holdNodes($engine))
        ->toThrow(fn (ResourceOperationException $exception) => expect($exception->details['operation_id'] ?? null)->toBe($expired->id));
});

it('refuses an engine update\'s start beside an open update whose resumed cutover owner writes one of its Nodes', function (): void {
    $owner = routeWriter('route.update', engineUpdateInput('serving', 8), engine: true);
    $owner->forceFill(['status' => OperationStatus::Failed, 'finished_at' => now()->subHour()])->save();
    $retry = routeWriter('route.update', engineUpdateInput('serving', 9));
    $engine = routeWriter('route.update', ['route_update' => ['route_id' => 3, 'result_route_id' => 4, 'plan' => ['publish' => ['site_nodes' => [8]]]]]);
    $engine->forceFill(['target_id' => 3])->save();
    RouteUpdateEngineFlow::holdNodes($engine);

    OperationEngineStep::query()->forceCreate(['operation_id' => $owner->id, 'name' => 'cutover', 'node_id' => 0, 'action' => 'route.cutover', 'target' => 'gateway',
        'after' => [], 'budget_ms' => 30_000, 'resend_ms' => 60_000, 'status' => 'done', 'output' => 'cutover 1 to 2']);
    expect(fn () => RouteUpdateEngineFlow::holdNodes($engine))
        ->toThrow(fn (ResourceOperationException $exception) => expect($exception->details['operation_id'] ?? null)->toBe($retry->id));
});

it('never refuses an engine update\'s start beside an open Operation of a kind that writes no Route', function (): void {
    routeWriter('tasks.cancel', ['plan' => ['site_nodes' => [8]]]);

    RouteUpdateEngineFlow::holdNodes(routeWriter('route.update', engineUpdateInput('serving', 8)));
})->throwsNoExceptions();

it('keeps a Route write\'s Nodes beside its input on every save, and none for a kind that writes no Route', function (): void {
    $writer = swampWriter('dns', 7);
    expect($writer->write_nodes)->toBe([7]);

    $writer->update(['input' => ['route_removal' => ['dns_node_ids' => [9, 7]]]]);
    expect($writer->refresh()->write_nodes)->toBe([7, 9])
        ->and(routeWriter('tasks.cancel', ['plan' => ['site_nodes' => [8]]])->write_nodes)->toBeNull();
});

it('binds beside live-sized Operation history without reading any Operation input inside its transaction', function (): void {
    $root = routeWriter('route.create', [])->node_id;
    // About live's history: 111 open or timed-out Operations holding 16 MB of input, most of it in Route writes' plans.
    $blob = ['plan' => ['site_nodes' => [9]], 'log' => str_repeat('x', 150_000)];
    $row = static fn (string $kind, OperationStatus $status, array $input, array $more = []): array => [...['kind' => $kind, 'target_type' => 'route',
        'target_id' => 1, 'node_id' => $root, 'input' => json_encode($input), 'write_nodes' => json_encode(RoutePublicationHolds::tracks($kind) ? RouteWriteNodes::of($input) : null),
        'status' => $status->value, 'state' => '{}', 'sequence' => 1, 'attempts' => 0, 'created_at' => now(), 'updated_at' => now(), 'error_code' => null,
        'finished_at' => null, 'lock_key' => null], ...$more];
    $kinds = ['route.create', 'route.target_set', 'route.destroy', 'tasks.start', 'instance.wake', 'node.update'];
    foreach (range(1, 95) as $index) {
        DB::table('operations')->insert($row($kinds[$index % 6], OperationStatus::Running, $blob));
    }
    foreach (range(1, 16) as $index) {
        DB::table('operations')->insert($row($kinds[$index % 6], OperationStatus::Failed, $blob, ['error_code' => 'operation.timed_out', 'finished_at' => now(),
            'lock_key' => "route:{$index}", 'state' => json_encode(['native_timeout' => ['budget_seconds' => 60]])]));
    }
    // Earlier attempts of the same update: the cutover-owner lookup reads them, also without their input.
    $owner = routeWriter('route.update', [...engineUpdateInput('serving', 9), 'log' => str_repeat('x', 150_000)], engine: true);
    $owner->forceFill(['status' => OperationStatus::Failed, 'finished_at' => now()->subHour()])->save();
    OperationEngineStep::query()->forceCreate(['operation_id' => $owner->id, 'name' => 'cutover', 'node_id' => 0, 'action' => 'route.cutover', 'target' => 'gateway',
        'after' => [], 'budget_ms' => 30_000, 'resend_ms' => 60_000, 'status' => 'done', 'output' => 'cutover 1 to 2']);
    $engine = routeWriter('route.update', engineUpdateInput('serving', 8));
    expect(DB::table('operations')->sum(DB::raw('length(input)')))->toBeGreaterThan(16_000_000);
    $reads = [];
    DB::listen(static function ($query) use (&$reads): void {
        $reads[] = $query->sql;
    });

    $started = hrtime(true);
    $refused = null;
    try {
        DB::transaction(fn () => RouteUpdateEngineFlow::holdNodes($engine));
    } catch (ResourceOperationException $exception) {
        $refused = $exception;
    }
    $held = (hrtime(true) - $started) / 1e6;

    // Node 9 is written by the open writers and by the resumed cutover's plan, so the bind refuses; it never selects a whole row
    // or an input, only the replacement Route an update names.
    $inputs = array_values(array_filter($reads, static fn (string $sql): bool => str_contains($sql, 'from "operations"')
        && (preg_match('/select \*|"operations"\.\*/', $sql) === 1 || str_contains(str_replace('json_extract("input", \'$."route_update"."result_route_id"\')', '', $sql), '"input"'))));
    expect($refused?->errorCode)->toBe('route.publication_held')
        ->and($inputs)->toBe([])
        ->and($held)->toBeLessThan(100);
});

it('fences only the cutover owner\'s Nodes once a resumed update runs the owner\'s plan, never a Node on its own plan alone', function (): void {
    $owner = routeWriter('route.update', engineUpdateInput('serving', 8), engine: true);
    $owner->forceFill(['status' => OperationStatus::Failed, 'finished_at' => now()->subHour()])->save();
    // The open engine retry was admitted with a plan on Node 9, which the owner's plan lacks.
    $retry = routeWriter('route.update', engineUpdateInput('serving', 9), engine: true);
    $writer = static fn (int $node): Operation => swampWriter('serving', $node);

    // Before the cutover commits, the retry runs its own plan: Node 9 is fenced.
    expect(RouteWriteNodes::written($retry))->toBe([9])
        ->and(fn () => RouteWriteNodes::refuseBesideEngine($writer(9)))->toThrow(fn (ResourceOperationException $exception) => expect($exception->details['operation_id'] ?? null)->toBe($retry->id));

    OperationEngineStep::query()->forceCreate(['operation_id' => $owner->id, 'name' => 'cutover', 'node_id' => 0, 'action' => 'route.cutover', 'target' => 'gateway',
        'after' => [], 'budget_ms' => 30_000, 'resend_ms' => 60_000, 'status' => 'done', 'output' => 'cutover 1 to 2']);

    // After it, only the owner's plan runs: Node 9 is free for another Route write, Node 8 stays fenced.
    $free = $writer(9);
    RouteWriteNodes::refuseBesideEngine($free);
    expect(RouteWriteNodes::written($retry))->toBe([8])
        ->and($free->refresh()->status)->not->toBe(OperationStatus::Failed)
        ->and(fn () => RouteWriteNodes::refuseBesideEngine($writer(8)))->toThrow(fn (ResourceOperationException $exception) => expect($exception->details['operation_id'] ?? null)->toBe($retry->id));
});

it('holds the cutover owner\'s Nodes at admission once a resumed update runs the owner\'s plan, and its own before the cutover', function (): void {
    $holds = app(RoutePublicationHolds::class);
    $owner = routeWriter('route.update', engineUpdateInput('serving', 8), engine: true);
    $owner->forceFill(['status' => OperationStatus::Failed, 'finished_at' => now()->subHour()])->save();
    $held = static fn (Operation $operation): array => DB::table('route_publication_holds')->where('operation_id', $operation->id)->orderBy('node_id')->pluck('node_id')->all();

    // Before the cutover commits, a retry admitted with a plan on Node 9 holds Node 9, and a write there waits behind it.
    $before = routeWriter('route.update', engineUpdateInput('serving', 9));
    expect(RoutePublicationHolds::nodes($before))->toBe([9])
        ->and($holds->admit($before))->toBeTrue()->and($held($before))->toBe([9])
        ->and($holds->admit($waiting = swampWriter('serving', 9)))->toBeFalse()
        ->and($waiting->refresh()->status)->toBe(OperationStatus::Waiting);
    DB::table('route_publication_holds')->delete();
    Operation::query()->whereKey([$before->id, $waiting->id])->update(['status' => OperationStatus::Cancelled->value, 'finished_at' => now()]);

    OperationEngineStep::query()->forceCreate(['operation_id' => $owner->id, 'name' => 'cutover', 'node_id' => 0, 'action' => 'route.cutover', 'target' => 'gateway',
        'after' => [], 'budget_ms' => 30_000, 'resend_ms' => 60_000, 'status' => 'done', 'output' => 'cutover 1 to 2']);

    // After it, the same retry holds the owner's Node 8 alone: a write on Node 9 starts, a write on Node 8 waits.
    $after = routeWriter('route.update', engineUpdateInput('serving', 9));
    expect(RoutePublicationHolds::nodes($after))->toBe([8])
        ->and($holds->admit($after))->toBeTrue()->and($held($after))->toBe([8])
        ->and($holds->admit(swampWriter('serving', 9)))->toBeTrue()
        ->and($holds->admit($fenced = swampWriter('serving', 8)))->toBeFalse()
        ->and($fenced->refresh()->status)->toBe(OperationStatus::Waiting);
});
