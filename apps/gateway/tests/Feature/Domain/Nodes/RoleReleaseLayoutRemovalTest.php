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

/** @param array<string,mixed> $plan
 * @return list<array{host:string,command:string,only_if:string}>
 */
function releaseLayoutCommands(array $plan): array
{
    return array_values(array_map(static fn (array $action): array => ['host' => $action['ssh']['target']['host'],
        'command' => $action['command'], 'only_if' => $action['only_if']],
        array_filter($plan['commands'], static fn (array $action): bool => str_contains($action['only_if'], '/opt/orbit/'))));
}

/** @return array{installed:bool,status:int,removed:bool} */
function runInstallRemoval(string $path): array
{
    $installed = static fn (): bool => is_link($path) || file_exists($path);
    $before = $installed();
    $status = 0;
    if ($before) {
        exec('sh -c '.escapeshellarg(NativeNodeRoleRemovalInput::installRemoval($path)).' 2>/dev/null', result_code: $status);
    }

    return ['installed' => $before, 'status' => $status, 'removed' => ! $installed()];
}

function releaseLayoutScratch(): string
{
    $root = sys_get_temp_dir().'/orbit-release-layout-'.bin2hex(random_bytes(6));
    mkdir($root);

    return $root;
}

describe('the release layout of a removed role', function (): void {
    it('removes the current link, the releases folder and the install lock on every websocket removal', function (bool $purge): void {
        $node = releaseLayoutNode('ws', '10.44.0.7');
        $role = $node->roles()->create(['role' => RoleName::WebSocket, 'status' => LifecycleStatus::Removing]);
        $capture = app(NativeNodeRoleRemovalInput::class);

        $plan = $capture->capture($node, $role, $capture->publications($node, RoleName::WebSocket), purgeData: $purge);

        expect(releaseLayoutPaths($plan, 'files'))->toBe([['host' => '10.44.0.7', 'path' => '/opt/orbit/websocket.install.lock']])
            ->and(releaseLayoutPaths($plan, 'directories'))->toBe([['host' => '10.44.0.7', 'path' => '/opt/orbit/websocket.releases']])
            ->and(releaseLayoutCommands($plan))->toBe([['host' => '10.44.0.7',
                'command' => 'timeout 60 sh -c '.escapeshellarg(NativeNodeRoleRemovalInput::installRemoval('/opt/orbit/websocket')),
                'only_if' => "test -L '/opt/orbit/websocket' || test -e '/opt/orbit/websocket'"]])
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

        expect(releaseLayoutPaths($plan, 'files'))->toBe([['host' => '10.44.0.7', 'path' => '/opt/orbit/websocket.install.lock']])
            ->and(releaseLayoutPaths($plan, 'directories'))->toBe([['host' => '10.44.0.7', 'path' => '/opt/orbit/websocket.releases']])
            ->and(array_column(releaseLayoutCommands($plan), 'host'))->toBe(['10.44.0.7']);
    });

    it('leaves the release layout alone for a role without one', function (): void {
        $node = releaseLayoutNode('ci', '10.44.0.7');
        $role = $node->roles()->create(['role' => RoleName::CiRunner, 'status' => LifecycleStatus::Removing]);
        $capture = app(NativeNodeRoleRemovalInput::class);

        $plan = $capture->capture($node, $role, $capture->publications($node, RoleName::CiRunner), purgeData: true);

        expect(releaseLayoutPaths($plan, 'files'))->toBe([])->and(releaseLayoutPaths($plan, 'directories'))->toBe([])
            ->and(releaseLayoutCommands($plan))->toBe([]);
    });

    it('refuses an install path that is not a role folder directly under /opt/orbit, before any step exists', function (string $path): void {
        config(['orbit.websocket.install_path' => $path]);
        $node = releaseLayoutNode('ws', '10.44.0.7');
        $role = $node->roles()->create(['role' => RoleName::WebSocket, 'status' => LifecycleStatus::Removing]);
        $capture = app(NativeNodeRoleRemovalInput::class);

        expect(fn () => $capture->capture($node, $role, $capture->publications($node, RoleName::WebSocket)))
            ->toThrow(ResourceOperationException::class, 'The role install path must be a role folder directly under /opt/orbit.');
    })->with(['root' => ['/'], 'one folder' => ['/opt'], 'the release root' => ['/opt/orbit'], 'relative' => ['opt/orbit/websocket'],
        'outside /opt/orbit' => ['/etc/passwd'], 'a sibling of /opt/orbit' => ['/opt/orbit-websocket'], 'another tree' => ['/srv/orbit/websocket'],
        'traversal' => ['/opt/orbit/../../etc/passwd'], 'traversal segment' => ['/opt/orbit/..'], 'dot dot inside' => ['/opt/orbit/websocket/../../etc'],
        'nested' => ['/opt/orbit/bun/websocket'], 'hidden' => ['/opt/orbit/.websocket'], 'blank segment' => ['/opt/orbit//websocket'],
        'trailing slash' => ['/opt/orbit/websocket/']]);
});

describe('the install path removal on the host', function (): void {
    it('removes the current link as a link, live or dangling once the releases folder is gone, and is idempotent', function (bool $dangling): void {
        $root = releaseLayoutScratch();
        $install = $root.'/websocket';
        mkdir($install.'.releases/release.a/vendor', recursive: true);
        touch($install.'.releases/release.a/artisan');
        symlink($install.'.releases/release.a', $install);
        if ($dangling) {
            exec('rm -rf -- '.escapeshellarg($install.'.releases'));
        }

        expect(runInstallRemoval($install))->toBe(['installed' => true, 'status' => 0, 'removed' => true])
            ->and(is_dir($install.'.releases/release.a'))->toBe(! $dangling)
            ->and(runInstallRemoval($install))->toBe(['installed' => false, 'status' => 0, 'removed' => true]);
        exec('rm -rf -- '.escapeshellarg($root));
    })->with(['live link' => [false], 'dangling link' => [true]]);

    it('removes the checkout directory of an earlier layout, with or without a releases folder, and is idempotent', function (bool $releases): void {
        $root = releaseLayoutScratch();
        $install = $root.'/websocket';
        mkdir($install.'/vendor/laravel', recursive: true);
        touch($install.'/artisan');
        touch($install.'/.env');
        if ($releases) {
            mkdir($install.'.releases');
        }

        expect(runInstallRemoval($install))->toBe(['installed' => true, 'status' => 0, 'removed' => true])
            ->and(runInstallRemoval($install))->toBe(['installed' => false, 'status' => 0, 'removed' => true]);
        exec('rm -rf -- '.escapeshellarg($root));
    })->with(['releases folder gone' => [false], 'releases folder present' => [true]]);

    it('refuses anything else at the install path and deletes nothing', function (string $shape): void {
        $root = releaseLayoutScratch();
        $install = $root.'/websocket';
        if ($shape === 'file') {
            file_put_contents($install, 'unrelated');
        } elseif ($shape === 'directory') {
            mkdir($install.'/data', recursive: true);
        } else {
            mkdir($install);
            touch($root.'/artisan');
            symlink($root.'/artisan', $install.'/artisan');
        }

        expect(runInstallRemoval($install))->toBe(['installed' => true, 'status' => 1, 'removed' => false]);
        exec('rm -rf -- '.escapeshellarg($root));
    })->with(['file', 'directory', 'linked artisan']);
});
