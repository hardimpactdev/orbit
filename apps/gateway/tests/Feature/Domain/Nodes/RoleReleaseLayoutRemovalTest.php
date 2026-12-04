<?php

declare(strict_types=1);

use App\Domain\Nodes\NativeNodeRoleRemovalInput;
use App\Domain\Nodes\RoleName;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Node;
use App\Models\NodeRole;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Tests\Support\SwampNodeFixture;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    SwampNodeFixture::ensure();
    config(['swamp.ssh_public_key' => 'ssh-ed25519 '.base64_encode(pack('N', 11).'ssh-ed25519'.pack('N', 32).str_repeat('k', 32)).' control',
        'orbit.websocket.install_path' => '/opt/orbit/websocket']);
});

function releaseLayoutNode(string $name, string $address): Node
{
    return Node::withoutEvents(static fn (): Node => Node::query()->create(['name' => $name, 'public_ssh_host' => $address, 'wireguard_ip' => $address,
        'ssh_host_fingerprint' => 'SHA256:fixture', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture-public-key',
        'user' => 'orbit', 'status' => LifecycleStatus::Active, 'platform' => 'linux', 'architecture' => 'x86_64']));
}

/** @param array<string,mixed> $plan
 * @return list<array{host:string,path:string}>
 */
function releaseLayoutPaths(array $plan, string $field): array
{
    return array_values(array_map(static fn (array $action): array => ['host' => $action['ssh']['target']['host'], 'path' => $action['path']],
        array_filter($plan[$field], static fn (array $action): bool => str_starts_with($action['path'], '/opt/orbit/'))));
}

describe('the release layout of a removed role', function (): void {
    it('removes the current link, the releases folder and the install lock on every websocket removal', function (bool $purge): void {
        $node = releaseLayoutNode('ws', '10.44.0.7');
        $role = $node->roles()->create(['role' => RoleName::WebSocket, 'status' => LifecycleStatus::Removing]);
        $capture = app(NativeNodeRoleRemovalInput::class);

        $plan = $capture->capture($node, $role, $capture->publications($node, RoleName::WebSocket), purgeData: $purge);

        expect(releaseLayoutPaths($plan, 'files'))->toBe([['host' => '10.44.0.7', 'path' => '/opt/orbit/websocket'],
            ['host' => '10.44.0.7', 'path' => '/opt/orbit/websocket.install.lock']])
            ->and(releaseLayoutPaths($plan, 'directories'))->toBe([['host' => '10.44.0.7', 'path' => '/opt/orbit/websocket.releases']])
            ->and(array_column(array_column($plan['remove_units'], 'input'), 'unit'))->toBe(['orbit-websocket.service']);
    })->with(['keep data' => [false], 'purge' => [true]]);

    it('removes them from the source of a relocation and never from the Node that now holds the role', function (): void {
        $source = releaseLayoutNode('source', '10.44.0.7');
        $target = releaseLayoutNode('target', '10.44.0.8');
        // The move as node:role:relocate leaves it: the assignment names the target, and the source removes a ghost of it.
        $assignment = $target->roles()->create(['role' => RoleName::WebSocket, 'status' => LifecycleStatus::Active]);
        $ghost = new NodeRole(['node_id' => $source->id, 'role' => RoleName::WebSocket, 'status' => LifecycleStatus::Removing]);
        $ghost->setAttribute('id', $assignment->id);
        $ghost->setRelation('node', $source);
        $capture = app(NativeNodeRoleRemovalInput::class);

        $plan = $capture->capture($source, $ghost, $capture->publications($source, RoleName::WebSocket), desiredAssignment: $assignment);

        expect(releaseLayoutPaths($plan, 'files'))->toBe([['host' => '10.44.0.7', 'path' => '/opt/orbit/websocket'],
            ['host' => '10.44.0.7', 'path' => '/opt/orbit/websocket.install.lock']])
            ->and(releaseLayoutPaths($plan, 'directories'))->toBe([['host' => '10.44.0.7', 'path' => '/opt/orbit/websocket.releases']]);
    });

    it('leaves the release layout alone for a role without one', function (): void {
        $node = releaseLayoutNode('ci', '10.44.0.7');
        $role = $node->roles()->create(['role' => RoleName::CiRunner, 'status' => LifecycleStatus::Removing]);
        $capture = app(NativeNodeRoleRemovalInput::class);

        $plan = $capture->capture($node, $role, $capture->publications($node, RoleName::CiRunner), purgeData: true);

        expect(releaseLayoutPaths($plan, 'files'))->toBe([])->and(releaseLayoutPaths($plan, 'directories'))->toBe([]);
    });

    it('refuses an install path that could reach beyond the role', function (string $path): void {
        config(['orbit.websocket.install_path' => $path]);
        $node = releaseLayoutNode('ws', '10.44.0.7');
        $role = $node->roles()->create(['role' => RoleName::WebSocket, 'status' => LifecycleStatus::Removing]);
        $capture = app(NativeNodeRoleRemovalInput::class);

        expect(fn () => $capture->capture($node, $role, $capture->publications($node, RoleName::WebSocket)))
            ->toThrow(ResourceOperationException::class, 'The role install path must be absolute and at least two folders deep.');
    })->with(['root' => ['/'], 'one folder' => ['/opt'], 'relative' => ['opt/orbit/websocket'], 'parent' => ['/opt/../websocket'],
        'blank segment' => ['/opt//websocket'], 'trailing slash' => ['/opt/orbit/websocket/']]);
});
