<?php

declare(strict_types=1);

use App\Domain\Certificates\LeafCertificateSigner;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\RoutePublicationHolds;
use App\Domain\Routes\NativeRouteAdmission;
use App\Domain\Shared\LifecycleStatus;
use App\Infrastructure\Caddy\Build\CaddyListenerRule;
use App\Infrastructure\Caddy\Build\CaddySite;
use App\Infrastructure\Caddy\Build\ContributedCaddySiteSource;
use App\Models\Instance;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Route;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;
use Illuminate\Testing\TestResponse;

uses(LazilyRefreshDatabase::class);

const HOLD_RUN = 'ea55ab37-bcbe-4459-81dc-cbb397e7d870';

function hold_node(string $name, string $ip): Node
{
    return Node::withoutEvents(fn (): Node => Node::query()->create(['name' => $name, 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'public_ssh_host' => $ip, 'wireguard_ip' => $ip, 'user' => 'orbit']));
}

/** @return array{0:Node,1:Node} The Swamp Node that calls, and the root Node of the Operations. */
function hold_nodes(): array
{
    $swamp = hold_node('swamp', '10.44.0.15');
    NodeRole::query()->create(['node_id' => $swamp->id, 'role' => RoleName::Swamp, 'status' => LifecycleStatus::Active]);

    return [$swamp, hold_node('shark', '10.44.0.11')];
}

function hold_operation(Node $root, string $kind, array $serving, string $run = HOLD_RUN): Operation
{
    $entries = array_map(static fn (int $id): array => ['node_id' => $id, 'serves_routes' => true], $serving);

    return Operation::query()->create(['kind' => $kind, 'target_type' => 'task_group', 'target_id' => 1, 'node_id' => $root->id,
        'input' => ['route' => ['route_lifecycle' => ['route_mutations' => ['forward' => ['publications' => $entries]]]]],
        'status' => OperationStatus::Running, 'state' => ['swamp_run_id' => $run], 'sequence' => 1, 'attempts' => 1]);
}

function hold_call(Node $caller, Operation $operation, string $action, string $run = HOLD_RUN): TestResponse
{
    return test()->withServerVariables(['REMOTE_ADDR' => $caller->wireguard_ip])
        ->postJson("/api/v1/direct-operations/{$operation->id}/route-{$action}", ['run_id' => $run]);
}

beforeEach(fn () => config(['operations.route_hold_wait_seconds' => 0]));

it('holds the Nodes of a provision for the Swamp Node and gives them back on release', function (): void {
    [$swamp, $root] = hold_nodes();
    $operation = hold_operation($root, 'instance.register', [5, 6]);

    hold_call($swamp, $operation, 'hold')->assertOk()->assertJsonPath('data.held', [5, 6]);
    expect(DB::table('route_publication_holds')->where('operation_id', $operation->id)->count())->toBe(2);

    hold_call($swamp, $operation, 'release')->assertOk()->assertJsonPath('data.released', true);
    expect(DB::table('route_publication_holds')->count())->toBe(0);
});

it('answers 423 route_hold.busy while another Operation holds a Node of the step', function (): void {
    [$swamp, $root] = hold_nodes();
    [$first, $second] = [hold_operation($root, 'instance.register', [5]), hold_operation($root, 'cluster.router_set', [5, 6])];

    hold_call($swamp, $first, 'hold')->assertOk();
    hold_call($swamp, $second, 'hold')->assertStatus(423)->assertJsonPath('error.code', 'route_hold.busy');
    expect(DB::table('route_publication_holds')->where('operation_id', $second->id)->count())->toBe(0);
});

it('refuses a kind that holds per Operation, a stranger Node and a run that is not the bound one', function (): void {
    [$swamp, $root] = hold_nodes();
    $stranger = hold_node('stranger', '10.44.0.99');

    hold_call($swamp, hold_operation($root, 'route.create', [5]), 'hold')->assertForbidden()->assertJsonPath('error.code', 'operation.route_hold_forbidden');
    hold_call($stranger, hold_operation($root, 'instance.register', [5]), 'hold')->assertForbidden();
    hold_call($swamp, hold_operation($root, 'instance.register', [5]), 'hold', 'aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee')->assertStatus(409);
});

it('refuses a hold for an Operation that has ended', function (): void {
    [$swamp, $root] = hold_nodes();
    $operation = hold_operation($root, 'cluster.router_unset', [5]);
    $operation->forceFill(['status' => OperationStatus::Succeeded, 'finished_at' => now()])->save();

    hold_call($swamp, $operation, 'hold')->assertStatus(409)->assertJsonPath('error.code', 'operation.finished');
    expect(DB::table('route_publication_holds')->count())->toBe(0);
});

it('refreshes the registration Caddyfile with the sites published during setup after taking the hold', function (): void {
    [$swamp, $node] = hold_nodes();
    foreach ([$swamp, $node] as $host) {
        Node::withoutEvents(fn () => $host->update(['ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture-public-key']));
    }
    $node->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
    $this->mock(LeafCertificateSigner::class)->shouldReceive('rootCertificate')->andReturn('fixture-root-certificate');
    $project = Project::query()->create(['name' => 'bench', 'slug' => 'bench', 'type' => 'node-package',
        'repository_url' => 'https://github.com/example/bench.git', 'default_branch' => 'main', 'root' => 'public']);
    $create = function (string $name, bool $published) use ($project, $node): Route {
        $instance = Instance::query()->create(['project_id' => $project->id, 'node_id' => $node->id, 'name' => $name,
            'checkout_path' => '/apps/bench/'.$name, 'status' => $published ? 'active' : 'reserved', 'root' => 'public']);
        $route = Route::query()->create(['project_id' => $project->id, 'node_id' => $node->id, 'domain' => $name.'.bench.test',
            'kind' => 'app', 'provenance' => 'explicit', 'publication' => 'private', 'status' => 'pending']);
        $route->targets()->create(['instance_id' => $instance->id, 'position' => 0]);
        if ($published) {
            $route->update(['status' => 'active', 'sites_published' => true]);
        }

        return $route;
    };
    $route = $create('registration', false);
    $input = app(NativeRouteAdmission::class)->capture('route.create', $route, ['mode' => 'converge'], $node->id,
        preserveEnvironment: true, preparedWorkloads: true);
    $operation = hold_operation($node, 'instance.register', [$node->id]);
    $operation->update(['input' => ['route_id' => $route->id, ...$input]]);
    $admitted = $input['route_create'];
    expect($admitted['caddy'][0]['content'])->toContain('registration.bench.test')->not->toContain('sibling.bench.test', 'extension.test');

    $nextRoute = $create('next', false);
    $nextInput = app(NativeRouteAdmission::class)->capture('route.create', $nextRoute, ['mode' => 'converge'], $node->id,
        preserveEnvironment: true, preparedWorkloads: true);
    $next = hold_operation($node, 'instance.register', [$node->id]);
    $next->update(['input' => ['route_id' => $nextRoute->id, ...$nextInput]]);
    $create('sibling', true);
    $extension = Mockery::mock(ContributedCaddySiteSource::class);
    app()->instance('test.caddy.extension', $extension);
    app()->tag('test.caddy.extension', ContributedCaddySiteSource::class);
    $extension->shouldReceive('order')->andReturn(100);
    $owners = [$operation->id, $next->id];
    $extension->shouldReceive('sites')->twice()->andReturnUsing(function (Node $held) use (&$owners): array {
        expect(DB::table('route_publication_holds')->where('node_id', $held->id)->value('operation_id'))->toBe(array_shift($owners));

        return [new CaddySite('extension', 'extension.test', CaddyListenerRule::Shared, ['extension.test'], 443, 'extension.test { respond 204 }')];
    });

    $other = hold_operation($node, 'cluster.router_set', [$node->id]);
    hold_call($swamp, $other, 'hold')->assertOk();
    hold_call($swamp, $operation, 'hold')->assertStatus(423)->assertJsonMissingPath('data.route');
    hold_call($swamp, $other, 'release')->assertOk();

    $fresh = hold_call($swamp, $operation, 'hold')->assertOk()->json('data.route');
    expect($fresh['caddy'][0]['content'])->toContain('registration.bench.test', 'sibling.bench.test', 'extension.test');
    $expected = $operation->fresh()->input['route_create'];
    $expected['caddy'][0]['content'] = $fresh['caddy'][0]['content'];
    expect($fresh)->toBe($expected);

    $this->travel(301)->seconds();
    app(RoutePublicationHolds::class)->sweep();
    hold_call($swamp, $next, 'hold')->assertStatus(423);

    $route->targets()->firstOrFail()->instance->update(['status' => 'active']);
    $route->update(['status' => 'active', 'sites_published' => true]);
    $operation->update(['status' => OperationStatus::Succeeded, 'finished_at' => now()]);
    app(RoutePublicationHolds::class)->sweep();
    $nextPlan = hold_call($swamp, $next, 'hold')->assertOk()->json('data.route');
    expect($nextPlan['caddy'][0]['content'])->toContain('registration.bench.test', 'next.bench.test');
});
