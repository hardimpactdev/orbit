<?php

declare(strict_types=1);

use App\Actions\Nodes\AdmitNodeRoleOperationAction;
use App\Data\Nodes\ProvisionNodeData;
use App\Domain\Nodes\NodeEnrollmentPolicy;
use App\Domain\Nodes\NodeRoleValidationException;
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
        'wireguard_ip' => $ip, 'public_ssh_host' => $ip, 'user' => 'orbit', 'tld' => $name.'.test',
        'ssh_host_fingerprint' => 'SHA256:fixture', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture-public-key',
    ]));
});

/** node:add --role through the enrollment policy: a new Node that requests both roles, and the enrolled Node that holds `$held`. An app-dev Node needs a TLD, so both have one. */
function roleCompatibilityEnrollments(Node $node, RoleName $held, RoleName $role): array
{
    $policy = app(NodeEnrollmentPolicy::class);

    return [
        'new Node' => static fn () => $policy->prepare(new Node(['name' => 'joining']), new ProvisionNodeData(name: 'joining',
            publicSshHost: '192.0.2.9', roles: [$held, $role], wireguardIp: '10.44.0.30', expectedSshHostFingerprint: 'SHA256:joining', tld: 'joining.test')),
        'enrolled Node' => static fn () => $policy->prepare($node, new ProvisionNodeData(name: $node->name,
            publicSshHost: $node->public_ssh_host, roles: [$role])),
    ];
}

it('admits node:add --role with app-prod and database together', function (RoleName $held, RoleName $role): void {
    $node = ($this->make)('services', '10.44.0.2');
    $node->roles()->create(['role' => $held, 'status' => 'active']);

    foreach (roleCompatibilityEnrollments($node, $held, $role) as $entry => $enroll) {
        expect($enroll()['mode'])->toBe('linux', $entry);
    }
    expect($node->roles()->pluck('role')->all())->toBe([$held]);
    Http::assertNothingSent();
})->with([
    'app-prod with database' => [RoleName::Database, RoleName::AppProd],
    'database with app-prod' => [RoleName::AppProd, RoleName::Database],
]);

it('still refuses node:add --role with app-prod beside app-dev or gateway with node.role_conflict', function (RoleName $held, RoleName $role): void {
    $node = ($this->make)('shared', '10.44.0.2');
    $node->roles()->create(['role' => $held, 'status' => 'active']);

    foreach (roleCompatibilityEnrollments($node, $held, $role) as $entry => $enroll) {
        expect($enroll)->toThrow(function (RoleAssignmentException $error) use ($entry): void {
            expect($error->apiErrorCode())->toBe('node.role_conflict', $entry)
                ->and(GatewayExceptionStatus::for($error))->toBe(422);
        });
    }
    Http::assertNothingSent();
})->with([
    'app-prod with app-dev' => [RoleName::AppDev, RoleName::AppProd],
    'app-dev with app-prod' => [RoleName::AppProd, RoleName::AppDev],
    'app-prod with gateway' => [RoleName::Gateway, RoleName::AppProd],
    'gateway with app-prod' => [RoleName::AppProd, RoleName::Gateway],
]);

// Compatible placement is not permission to move: neither role is relocatable, so relocation refuses before any conflict check.
it('keeps node:role:relocate refusing app-prod and database as roles that cannot move', function (RoleName $held, RoleName $role): void {
    $source = ($this->make)('source', '10.44.0.3');
    $source->roles()->create(['role' => $role, 'status' => 'active']);
    $target = ($this->make)('services', '10.44.0.2');
    $target->roles()->create(['role' => $held, 'status' => 'active']);

    expect(fn () => app(AdmitNodeRoleOperationAction::class)->relocate($target, $role, true))
        ->toThrow(function (NodeRoleValidationException $error) use ($role): void {
            expect($error->apiErrorCode())->toBe('validation.failed')
                ->and($error->getMessage())->toBe("Role [{$role->value}] cannot be relocated.");
        });

    expect(Operation::query()->count())->toBe(0)
        ->and($source->roles()->pluck('role')->all())->toBe([$role])
        ->and($target->roles()->pluck('role')->all())->toBe([$held]);
    Http::assertNothingSent();
})->with([
    'app-prod onto a database Node' => [RoleName::Database, RoleName::AppProd],
    'database onto an app-prod Node' => [RoleName::AppProd, RoleName::Database],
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
