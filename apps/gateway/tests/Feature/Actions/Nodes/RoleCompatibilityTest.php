<?php

declare(strict_types=1);

use App\Actions\Nodes\AddNodeRoleAction;
use App\Actions\Nodes\AssignRoleAction;
use App\Domain\Nodes\RoleAssignmentException;
use App\Domain\Nodes\RoleName;
use App\Infrastructure\Logging\GatewayExceptionStatus;
use App\Infrastructure\Swamp\SwampDispatch;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Http;
use Tests\Support\SwampNodeFixture;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    Http::preventStrayRequests();
    SwampNodeFixture::ensure();
    config(['instances.fleet_marker' => sys_get_temp_dir().'/orbit-no-instance-fleet-'.getmypid()]);
    $this->make = static fn (string $name, string $ip): Node => Node::withoutEvents(static fn (): Node => Node::query()->create([
        'name' => $name, 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'wireguard_ip' => $ip, 'public_ssh_host' => $ip, 'user' => 'orbit',
        'ssh_host_fingerprint' => 'SHA256:fixture', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture-public-key',
    ]));
});

/** The role:add and relocate preflights on a Node that holds `$held`, and the node:add preflight that requests both roles at once. */
function roleCompatibilityEntryPoints(Node $node, RoleName $held, RoleName $role): array
{
    return [
        'node:role:add' => static fn () => app(AssignRoleAction::class)->preflight($node, $role),
        'node:role:relocate' => static fn () => app(AssignRoleAction::class)->preflightTransfer($node, $role),
        'node:add --role' => static fn () => app(AddNodeRoleAction::class)->preflightDuringProvisioning(new Node, $role, [$held, $role]),
    ];
}

it('admits app-prod beside database and database beside app-prod at every entry point', function (RoleName $held, RoleName $role): void {
    $node = ($this->make)('services', '10.44.0.2');
    $node->roles()->create(['role' => $held, 'status' => 'active']);

    foreach (roleCompatibilityEntryPoints($node, $held, $role) as $preflight) {
        $preflight();
    }

    expect($node->roles()->pluck('role')->all())->toBe([$held]);
    Http::assertNothingSent();
})->with([
    'app-prod on a database Node' => [RoleName::Database, RoleName::AppProd],
    'database on an app-prod Node' => [RoleName::AppProd, RoleName::Database],
]);

it('still refuses app-prod beside app-dev and gateway with node.role_conflict at every entry point', function (RoleName $held, RoleName $role): void {
    $node = ($this->make)('shared', '10.44.0.2');
    $node->roles()->create(['role' => $held, 'status' => 'active']);

    foreach (roleCompatibilityEntryPoints($node, $held, $role) as $entry => $preflight) {
        expect($preflight)->toThrow(function (RoleAssignmentException $error) use ($entry): void {
            expect($error->apiErrorCode())->toBe('node.role_conflict', $entry)
                ->and(GatewayExceptionStatus::for($error))->toBe(422);
        });
    }
    Http::assertNothingSent();
})->with([
    'app-prod on an app-dev Node' => [RoleName::AppDev, RoleName::AppProd],
    'app-dev on an app-prod Node' => [RoleName::AppProd, RoleName::AppDev],
    'app-prod on the Gateway Node' => [RoleName::Gateway, RoleName::AppProd],
    'gateway on an app-prod Node' => [RoleName::AppProd, RoleName::Gateway],
]);

describe('node:role:add over the API', function (): void {
    beforeEach(function (): void {
        app()->instance(SwampDispatch::class, new class
        {
            public function start(Operation $operation): void {}
        });
        $gateway = ($this->make)('gateway', '10.44.0.1');
        $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
        $this->caller = ($this->make)('operator', '10.44.0.9');
        $this->caller->roles()->create(['role' => RoleName::Swamp, 'status' => 'active']);
        $this->withServerVariables(['REMOTE_ADDR' => $this->caller->wireguard_ip]);
    });

    it('admits each of app-prod and database on a Node with the other one active', function (RoleName $held, RoleName $role): void {
        $node = ($this->make)('services', '10.44.0.2');
        $node->roles()->create(['role' => $held, 'status' => 'active']);
        $this->caller->accessibleNodes()->attach($node);

        $this->postJson('/api/v1/nodes/'.$node->id.'/roles', ['role' => $role->value])->assertAccepted();

        expect(Operation::query()->sole()->kind)->toBe('node.role_add')
            ->and($node->roles()->pluck('role')->map->value->sort()->values()->all())->toBe(['app-prod', 'database']);
    })->with([
        'app-prod on a database Node' => [RoleName::Database, RoleName::AppProd],
        'database on an app-prod Node' => [RoleName::AppProd, RoleName::Database],
    ]);

    it('refuses app-prod on an app-dev Node with validation.failed as before', function (): void {
        $node = ($this->make)('development', '10.44.0.2');
        $node->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
        $this->caller->accessibleNodes()->attach($node);

        $this->postJson('/api/v1/nodes/'.$node->id.'/roles', ['role' => 'app-prod'])
            ->assertUnprocessable()->assertJsonPath('error.code', 'validation.failed');

        expect(Operation::query()->count())->toBe(0)
            ->and(NodeRole::query()->where('node_id', $node->id)->pluck('role')->map->value->all())->toBe(['app-dev']);
    });
});
