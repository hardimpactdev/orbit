<?php

declare(strict_types=1);

use App\Actions\Nodes\AllocateInstanceBridgeAction;
use App\Domain\Instances\ContainerServer;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Instances\InstanceDevPorts;
use App\Domain\Instances\InstanceEgress;
use App\Domain\Instances\InstanceFolderPlan;
use App\Domain\Instances\InstanceHostIntent;
use App\Domain\Instances\InstanceImage;
use App\Domain\Instances\InstanceNotes;
use App\Domain\Instances\InstanceRuntimePowerState;
use App\Domain\Instances\NestedFleetLayout;
use App\Domain\Nodes\NativeNodeRoleRuntimeInput;
use App\Domain\Nodes\NodeBridges;
use App\Domain\Nodes\NodeRoleRuntimeInput;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStatus;
use App\Domain\Projects\ProjectType;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tasks\TaskGroupStatus;
use App\Infrastructure\Firewall\NodeFirewallDesiredRules;
use App\Infrastructure\Firewall\NodeFirewallRuleCatalog;
use App\Infrastructure\MachineSoftware\ArtifactPin;
use App\Infrastructure\MachineSoftware\CurrentRecipe;
use App\Infrastructure\MachineSoftware\FolderPin;
use App\Infrastructure\MachineSoftware\InstanceFolders;
use App\Infrastructure\MachineSoftware\StaticPhpBuild;
use App\Infrastructure\MachineSoftware\VitePlusHome;
use App\Infrastructure\MachineSoftware\VitePlusRuntimeLock;
use App\Infrastructure\WireGuard\PeerDnsPolicy;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Node;
use App\Models\NodeFact;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Task;
use Illuminate\Database\Events\QueryExecuted;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;
use Tests\Support\InstancePool;

uses(LazilyRefreshDatabase::class);

function instanceHostNode(string $name = 'shark', string $ip = '10.44.0.11', bool $appDev = true): Node
{
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => $name, 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'wireguard_ip' => $ip, 'public_ssh_host' => $ip, 'user' => 'orbit',
    ]));
    if ($appDev) {
        $node->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
        InstancePool::give($node);
    }

    return $node;
}

/** @return array<string, FolderPin> */
function instanceFolderPins(string $version = '1.0'): array
{
    return ['tool' => new FolderPin($version, new ArtifactPin("https://example.test/tool-{$version}.tar.gz", 'sha256', str_repeat('a', 64)), ['tool' => "tool-{$version}/tool"])];
}

describe('the container branch of the app-dev converge', function (): void {
    it('gives a Node without app-dev nothing and leaves its bridge unallocated', function (): void {
        $node = instanceHostNode(appDev: false);

        expect(app(InstanceHostIntent::class)->for($node))->toBeNull()
            ->and($node->refresh()->instance_bridge)->toBeNull();
    });

    it('reads the bridge only: an app-dev Node without one is refused, and only the admission allocates it', function (): void {
        $node = instanceHostNode();

        expect(fn () => app(InstanceHostIntent::class)->for($node))
            ->toThrow(fn (ResourceOperationException $exception) => expect($exception->errorCode)->toBe('instance.host_unavailable'))
            ->and($node->refresh()->instance_bridge)->toBeNull();

        $assignment = $node->roles()->where('role', RoleName::AppDev)->firstOrFail();
        app(NodeRoleRuntimeInput::class)->prepare($node, $assignment);

        expect($node->refresh()->instance_bridge)->toBe('10.253.0.0/24');
    });

    // docs/reference/development-containers.md#instance-host-in-the-fleet: only nested-app-dev of an Instance fleet installs Incus and a pool first.
    it('sends fleet_node only for the Instance fleet Node, and leaves a real app-dev intent as it was under the fleet marker', function (): void {
        $marker = sys_get_temp_dir().'/orbit-instance-fleet-intent-'.getmypid();
        file_put_contents($environment = $marker.'-environment', "HTTPS_PROXY=\"http://10.253.0.1:3128\"\n");
        config(['instances.fleet_marker' => $marker, 'instances.fleet_environment' => $environment]);
        $real = instanceHostNode();
        $fleet = instanceHostNode('app-dev', NestedFleetLayout::Layout['app-dev']['address']);
        app(InstanceHostIntent::class)->prepare($real);
        app(InstanceHostIntent::class)->prepare($fleet);
        $intent = static fn (Node $node): array => array_diff_key(app(InstanceHostIntent::class)->for($node->refresh()), ['bridge_admitted_at' => true]);
        [$realBefore, $fleetBefore] = [$intent($real), $intent($fleet)];
        touch($marker);
        $folders = app(CurrentRecipe::class)->currentRecipe()->instances;
        try {
            expect($intent($real))->toBe($realBefore)
                ->and($realBefore)->not->toHaveKey('fleet_node')
                ->and($fleetBefore)->not->toHaveKey('fleet_node')
                ->and($fleetBefore['folders'])->toBe(InstanceFolderPlan::for($folders))
                // The fleet Node also mounts the shared folders unshifted, so its folder plans say so, and its egress proxy goes out through the fleet's.
                ->and(array_diff_key($intent($fleet), ['fleet_node' => true, 'folders' => true, 'egress' => true]))->toBe(array_diff_key($fleetBefore, ['folders' => true, 'egress' => true]))
                ->and($intent($fleet)['egress'])->toBe(InstanceEgress::for(InstanceHostIntent::Network, explode('/', $fleetBefore['address'])[0],
                    $fleetBefore['cidr'], app(PeerDnsPolicy::class)->domains(), ['host' => '10.253.0.1', 'port' => 3128]))
                ->and($intent($fleet)['egress']['parent'])->toBe(['host' => '10.253.0.1', 'port' => 3128])
                ->and($fleetBefore['egress'])->not->toHaveKey('parent')
                ->and($intent($fleet)['folders'])->toBe(InstanceFolderPlan::for($folders, false))
                ->and(array_column($intent($fleet)['folders'], 'shift'))->toBe(['false', 'false'])
                ->and($intent($fleet)['fleet_node'])->toBeTrue();
        } finally {
            unlink($marker);
            unlink($environment);
        }
    });

    // docs/reference/development-containers.md#instance-host-in-the-fleet: the fleet Node's proxy never goes direct.
    it('refuses the Instance fleet Node\'s intent when the nested Gateway reads no egress proxy, and leaves a real Node as it was', function (): void {
        $marker = sys_get_temp_dir().'/orbit-instance-fleet-refusal-'.getmypid();
        file_put_contents($environment = $marker.'-environment', "PATH=\"/usr/bin\"\n");
        config(['instances.fleet_marker' => $marker, 'instances.fleet_environment' => $environment]);
        $real = instanceHostNode();
        $fleet = instanceHostNode('app-dev', NestedFleetLayout::Layout['app-dev']['address']);
        app(InstanceHostIntent::class)->prepare($real);
        app(InstanceHostIntent::class)->prepare($fleet);
        touch($marker);
        try {
            expect(fn () => app(InstanceHostIntent::class)->for($fleet->refresh()))
                ->toThrow(fn (ResourceOperationException $exception) => expect([$exception->errorCode, $exception->status])->toBe(['instance.fleet_egress_unavailable', 409]))
                ->and(app(InstanceHostIntent::class)->digest($fleet))->toBeNull()
                ->and(app(InstanceHostIntent::class)->for($real->refresh())['egress'])->not->toHaveKey('parent');
        } finally {
            unlink($marker);
            unlink($environment);
        }
    });

    // docs/reference/development-containers.md#shared-folders: an unshifted folder says so, and is another version of the same content.
    it('marks each folder plan of unshifted mounts with shift false, under another version, and leaves the idmapped plans as they were', function (): void {
        $folders = app(CurrentRecipe::class)->currentRecipe()->instances;
        $shifted = InstanceFolderPlan::for($folders);
        $unshifted = InstanceFolderPlan::for($folders, false);
        foreach (['runtime', 'agent'] as $name) {
            expect($shifted[$name])->not->toHaveKey('shift')
                ->and($unshifted[$name]['shift'])->toBe('false')
                ->and($unshifted[$name]['version'])->not->toBe($shifted[$name]['version'])
                ->and(array_diff_key($unshifted[$name], ['shift' => true, 'version' => true]))->toBe(array_diff_key($shifted[$name], ['version' => true]));
        }
        expect(InstanceFolderPlan::for($folders, true))->toBe($shifted);
        $production = InstanceFolderPlan::for($folders, false, '/opt/orbit-production-runtime');
        expect($production['agent'])->toBe($unshifted['agent'])
            ->and($production['runtime']['version'])->not->toBe($unshifted['runtime']['version'])
            ->and($production['runtime']['vite_plus']['home'])->toBe('/opt/orbit-production-runtime/vite-plus/'.basename($unshifted['runtime']['vite_plus']['home']))
            ->and($unshifted['runtime']['vite_plus']['home'])->toStartWith('/opt/orbit-runtime/vite-plus/');
    });

    // docs/reference/development-containers.md#instance-host-in-the-fleet: the refresh rebuilds the host when this digest moves.
    it('digests the whole branch intent but its admission time, the image definition included, and none before the bridge', function (): void {
        $node = instanceHostNode();
        expect(app(InstanceHostIntent::class)->digest($node))->toBeNull();
        app(InstanceHostIntent::class)->prepare($node);
        $intent = app(InstanceHostIntent::class)->for($node->refresh());
        $digest = app(InstanceHostIntent::class)->digest($node);
        expect($digest)->toBe(hash('sha256', json_encode(array_diff_key($intent, ['bridge_admitted_at' => true]), JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES)))
            ->and(array_keys($intent))->toContain('image', 'folders', 'incus');
        // Another admission time is the same digest; another image definition is another.
        $this->travel(5)->seconds();
        expect(app(InstanceHostIntent::class)->digest($node))->toBe($digest)
            ->and(hash('sha256', json_encode(array_diff_key([...$intent, 'image' => [...$intent['image'], 'packages' => ['git']]], ['bridge_admitted_at' => true]),
                JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES)))->not->toBe($digest);
    });

    it('names the project, pool, image and folders of a prepared Node', function (): void {
        $node = instanceHostNode();
        $recipe = app(CurrentRecipe::class)->currentRecipe();
        app(InstanceHostIntent::class)->prepare($node);

        $intent = app(InstanceHostIntent::class)->for($node);

        expect(array_diff_key($intent, array_flip(['incus', 'image', 'folders', 'egress', 'ingress', 'profile_config', 'dev_ports', 'own_site', 'bridge_admitted_at'])))->toBe([
            'project' => 'orbit-instances', 'network' => 'orbitinst0', 'nic_acl' => 'orbitinst0-proxy', 'pool' => 'orbit-instances', 'cidr' => '10.253.0.0/24',
            'address' => '10.253.0.1/24', 'build_address' => '10.253.0.254', 'dhcp_range' => '10.253.0.2-10.253.0.253', 'stock' => 'ubuntu-26.04-instance-stock',
            'forwarder_port' => 8319, 'bridge_endpoints' => [], 'ids' => 201 * 65536,
            // A Node without Instance runtimes names no container's machine name (InstanceMachineName::forNode).
            'machine_names' => [],
            // ... and no container's T3 unit drop-ins.
            't3_files' => [],
        ])
            ->and($intent['incus'])->toBe($recipe->incus('amd64'))
            ->and($intent['image'])->toBe(InstanceImage::for('10.253.0.1'))
            ->and($intent['folders'])->toBe(InstanceFolderPlan::for($recipe->instances))
            ->and($intent['egress'])->toBe(InstanceEgress::for('orbitinst0', '10.253.0.1', '10.253.0.0/24', app(PeerDnsPolicy::class)->domains()))
            // `incus exec` sessions, which neither systemd nor a login shell starts, get the container environment from the profile.
            ->and($intent['profile_config'])->toMatchArray(['environment.PATH' => '/opt/orbit-runtime/current/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin',
                'environment.VP_HOME' => '/var/lib/orbit/vite-plus-home', 'environment.VP_NO_UPDATE_CHECK' => '1',
                'environment.HTTPS_PROXY' => 'http://10.253.0.1:3128', 'environment.no_proxy' => 'localhost,127.0.0.1,::1,10.253.0.1'])
            ->and($intent['profile_config'])->toHaveCount(count(InstanceImage::environment('10.253.0.1')) + 1);
    });

    // docs/reference/development-containers.md#existing-containers: the converge rewrites a changed drop-in in every container with a T3,
    // and asks that container's program for open turns before it restarts T3 there.
    it('hands the converge the unit drop-ins of each container with a T3, as a clone\'s create writes them, and none of a default', function (): void {
        $node = instanceHostNode();
        app(InstanceHostIntent::class)->prepare($node);
        $project = Project::query()->create(['name' => 'tool', 'slug' => 'tool', 'type' => ProjectType::NodePackage, 'repository_url' => 'https://github.com/nckrtl/tool.git',
            'default_branch' => 'main', 'root' => '.', 'is_laravel' => false]);
        $runtime = static function (string $name, ?ContainerServer $server, string $incus = 'orbit-instances') use ($node, $project): InstanceRuntime {
            $instance = Instance::query()->create(['project_id' => $project->id, 'node_id' => $node->id, 'name' => $name, 'checkout_path' => '/srv/'.$name, 'status' => 'active']);

            return InstanceRuntime::query()->create(['instance_id' => $instance->id, 'node_id' => $node->id, 'incus_project' => $incus,
                'container_name' => 'instance-'.$instance->id, 'bridge_address' => '10.253.0.'.($instance->id + 1), 'runtime_version' => 'r', 'agent_version' => 'a',
                't3_port' => $server === null ? null : 3800 + $instance->id, 'container_server' => $server, 'power_state' => InstanceRuntimePowerState::Running,
                ...($incus === 'orbit-instances' ? [] : ['idmap_size' => InstanceHostIntent::NestedIdMapSize])]);
        };
        $runtime('default', null);
        $t3 = $runtime('feature', ContainerServer::T3);
        $conn = $runtime('trial', ContainerServer::Conn, 'orbit-instances-nested');
        $boot = "# Managed by Orbit.\n[Unit]\nDefaultDependencies=no\nAfter=nftables.service local-fs.target systemd-journald.socket systemd-sysctl.service\nConflicts=shutdown.target\nBefore=shutdown.target\n";
        $serve = ' serve --host=0.0.0.0 --port=3773 --no-browser';

        $files = app(InstanceHostIntent::class)->for($node->refresh())['t3_files'];

        expect($files)->toBe([
            ['project' => 'orbit-instances', 'container' => $t3->container_name, 'program' => '/opt/orbit-agent/current/agent/bin/t3', 'abandoned' => [], 'files' => [
                ['path' => InstanceContainer::T3BootDropIn, 'mode' => '0644', 'content' => $boot],
                ['path' => InstanceContainer::ServerDropIn, 'mode' => '0644',
                    'content' => "# Managed by Orbit.\n[Service]\nExecStart=\nExecStart=/opt/orbit-agent/current/agent/bin/t3{$serve}\n"],
            ]],
            // A Conn container's server drop-in carries the preview browser of the recipe's agent folder, and Antigravity's updater off.
            ['project' => 'orbit-instances-nested', 'container' => $conn->container_name, 'program' => '/opt/orbit-agent/current/agent/bin/conn-server', 'abandoned' => [], 'files' => [
                ['path' => InstanceContainer::T3BootDropIn, 'mode' => '0644', 'content' => $boot],
                ['path' => InstanceContainer::ServerDropIn, 'mode' => '0644',
                    'content' => "# Managed by Orbit.\n[Service]\nExecStart=\nExecStart=/opt/orbit-agent/current/agent/bin/conn-server{$serve}\n"
                        ."Environment=CONN_SERVER_BROWSER_PATH=/opt/orbit-agent/current/agent/chrome-headless-shell/chrome-headless-shell-linux64/chrome-headless-shell\n"
                        ."Environment=T3CODE_SERVER_BROWSER_SANDBOX=0\nEnvironment=AGY_CLI_DISABLE_AUTO_UPDATE=true\n"],
            ]],
        ])
            // The same texts a clone's create writes before its first start.
            ->and($files[1]['files'])->toBe(InstanceContainer::t3DropIns($conn, app(CurrentRecipe::class)->currentRecipe()->instances ?? throw new LogicException('no folders')));
    });

    // docs/reference/development-containers.md#idle-task-copies: the converge ignores only the runs that ended copy turns left, by identity.
    it('names the runs a cancelled, timed-out or parked copy\'s ended turns left, by thread and recorded run, and none of a turn that runs, ended, recorded no run or still has its Swamp run', function (): void {
        $node = instanceHostNode();
        app(InstanceHostIntent::class)->prepare($node);
        $project = Project::query()->create(['name' => 'tool', 'slug' => 'tool', 'type' => ProjectType::NodePackage, 'repository_url' => 'https://github.com/nckrtl/tool.git',
            'default_branch' => 'main', 'root' => '.', 'is_laravel' => false]);
        $sequence = 0;
        $copy = static function (string $name, TaskGroupStatus $status = TaskGroupStatus::Running, bool $grouped = true) use ($node, $project): array {
            $task = $grouped ? Task::query()->create(['project_id' => $project->id, 'title' => $name, 'brief' => 'Brief', 'status' => $status]) : null;
            $instance = Instance::query()->create(['project_id' => $project->id, 'node_id' => $node->id, 'name' => $name, 'checkout_path' => '/srv/'.$name, 'status' => 'active',
                'task_workspace_owner_id' => $task?->id]);
            InstanceRuntime::query()->create(['instance_id' => $instance->id, 'node_id' => $node->id, 'incus_project' => 'orbit-instances',
                'container_name' => 'instance-'.$instance->id, 'bridge_address' => '10.253.0.'.($instance->id + 1), 'runtime_version' => 'r', 'agent_version' => 'a',
                't3_port' => 3800 + $instance->id, 'container_server' => ContainerServer::Conn, 'power_state' => InstanceRuntimePowerState::Running]);
            $task?->update(['taskable_type' => $instance->getMorphClass(), 'taskable_id' => $instance->id]);

            return [$task, 'instance-'.$instance->id];
        };
        // One copy turn of the group on T3 thread `$thread`, with its Swamp run and the outcome given.
        $turn = static function (?Task $group, string $thread, OperationStatus $status, array $result = [], ?string $error = null, array $state = []) use ($node, &$sequence): void {
            Operation::query()->create(['kind' => OperationKinds::TasksCopyTurn, 'target_type' => OperationKinds::TaskGroupTarget, 'target_id' => $group?->id,
                'node_id' => $node->id, 'status' => $status, 'sequence' => ++$sequence, 'attempts' => 1, 'error_code' => $error,
                'state' => ['swamp_run_id' => 'swamp-'.$sequence, ...$state], 'result' => $result === [] ? null : $result,
                'finished_at' => $status->terminal() ? now() : null,
                'input' => ['subtask' => 1, 'thread_id' => 1, 'candidate' => null, 'turn' => ['title' => 'Orbit task 1 thread '.$sequence,
                    'prompt' => 'Prompt of '.$thread, 't3_thread_id' => $thread, 'admission' => 'confirmed', 'message_id' => 'message-'.$sequence]]]);
        };
        [$cancelled, $cancelledName] = $copy('cancelled');
        $turn($cancelled, 'thread-b', OperationStatus::Cancelled, ['run_id' => 'run-b']);
        $turn($cancelled, 'thread-a', OperationStatus::Succeeded, ['state' => 'done', 'ended' => true, 'run_id' => 'run-ended']);
        $turn($cancelled, 'thread-a', OperationStatus::Cancelled, ['run_id' => 'run-a']);
        // A turn cut before it recorded its run: no identity ties a run in the copy to it, so it names none and its run defers.
        $turn($cancelled, 'thread-c', OperationStatus::Cancelled);
        [$timedOut, $timedOutName] = $copy('timed-out');
        $turn($timedOut, 'thread-t', OperationStatus::Failed, ['run_id' => 'run-t'], 'operation.timed_out', ['native_timeout' => ['native_terminal_status' => 'cancelled']]);
        // A timed-out turn whose Swamp run has no recorded end may still drive its run: it is no one's yet.
        $turn($timedOut, 'thread-u', OperationStatus::Failed, ['run_id' => 'run-u'], 'operation.timed_out');
        [$parked, $parkedName] = $copy('parked', TaskGroupStatus::WaitingForReview);
        $turn($parked, 'thread-p', OperationStatus::Failed, ['run_id' => 'run-p'], 'tasks.copy_turn_failed');
        [$running, $runningName] = $copy('running');
        $turn($running, 'thread-r', OperationStatus::Running);
        [, $cloneName] = $copy('clone', grouped: false);

        $abandoned = array_column(app(InstanceHostIntent::class)->for($node->refresh())['t3_files'], 'abandoned', 'container');

        expect($abandoned)->toBe([
            // Sorted by thread, not by when the turn ended.
            $cancelledName => [['thread' => 'thread-a', 'run' => 'run-a'], ['thread' => 'thread-b', 'run' => 'run-b']],
            $timedOutName => [['thread' => 'thread-t', 'run' => 'run-t']],
            $parkedName => [['thread' => 'thread-p', 'run' => 'run-p']],
            $runningName => [], $cloneName => [],
        ])
            // It holds no time: the Instance host's digest, which the fleet refresh compares, is the same on every read.
            ->and(app(InstanceHostIntent::class)->digest($node))->toBe(app(InstanceHostIntent::class)->digest($node));
    });

    it('lets the bridge ACL admit what a container\'s ACL may admit: the Node to FrankenPHP and the development ports, and T3\'s clients', function (): void {
        $node = instanceHostNode();
        app(InstanceHostIntent::class)->prepare($node);

        $ingress = app(InstanceHostIntent::class)->for($node)['ingress'];

        // Incus rejects everything else that the Node sends or forwards to the bridge, before a container's own ACL sees it.
        expect($ingress)->toBe([
            ['action' => 'allow', 'source' => '10.253.0.1/32', 'protocol' => 'tcp', 'destination_port' => '1024-65535', 'state' => 'enabled'],
            ['action' => 'allow', 'protocol' => 'tcp', 'destination_port' => '3773', 'state' => 'enabled'],
        ])
            // One range rule is enough only while FrankenPHP's port lies in the range of the development ports.
            ->and(InstanceContainer::WebPort)->toBeGreaterThanOrEqual(InstanceDevPorts::First)->toBeLessThanOrEqual(InstanceDevPorts::Last)
            ->and($ingress[0]['destination_port'])->toBe(InstanceDevPorts::First.'-'.InstanceDevPorts::Last)
            ->and($ingress[1]['destination_port'])->toBe((string) InstanceHostIntent::T3Port);
    });

    it('reserves no Instance bridge range for a task_vms key in a Node\'s settings', function (): void {
        $node = Node::withoutEvents(fn (): Node => Node::query()->create([
            'name' => 'beast', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64', 'wireguard_ip' => '10.44.0.7',
            'public_ssh_host' => '10.44.0.7', 'user' => 'orbit', 'settings' => ['task_vms' => ['cidr' => '10.253.0.0/24', 'task_places' => 4, 'ci_places' => 2]],
        ]));
        $node->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
        InstancePool::give($node);
        app(InstanceHostIntent::class)->prepare($node);

        $intent = app(InstanceHostIntent::class)->for($node);

        // Nothing reads the key, so the Instance bridge takes the first /24 of the range; no task VM term changes the IDs.
        expect($intent)->toMatchArray(['project' => 'orbit-instances', 'network' => 'orbitinst0', 'nic_acl' => 'orbitinst0-proxy', 'pool' => 'orbit-instances',
            'cidr' => '10.253.0.0/24', 'ids' => 201 * 65536])
            ->and($intent)->not->toHaveKey('arc');
    });

    it('adds the branch to every app-dev runtime without changing the other roles', function (): void {
        $listed = instanceHostNode(appDev: false);
        $other = instanceHostNode('beast', '10.44.0.7');
        $capture = function (Node $node, RoleName $role): array {
            $assignment = $node->roles()->firstOrCreate(['role' => $role], ['status' => 'active']);

            return app(NativeNodeRoleRuntimeInput::class)->capture($node, $assignment, [], new Operation)['intent'];
        };
        $beforeCi = $capture($listed, RoleName::CiRunner);
        $listed->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
        InstancePool::give($listed);
        app(InstanceHostIntent::class)->prepare($listed);
        app(InstanceHostIntent::class)->prepare($other);

        $after = $capture($listed, RoleName::AppDev);
        expect($capture($other, RoleName::AppDev)['instances']['cidr'])->toBe('10.253.1.0/24')
            ->and($capture($listed, RoleName::CiRunner))->toBe($beforeCi)
            ->and($after['instances']['cidr'])->toBe('10.253.0.0/24')
            ->and($other->refresh()->instance_bridge)->toBe('10.253.1.0/24');
    });

    it('gives an app-dev Node without the Instance pool no branch, no bridge and no Instance input rules, and releases a stray bridge', function (): void {
        $services = instanceHostNode('services', '10.44.0.17');
        NodeFact::query()->where('node_id', $services->id)->delete();
        $services->roles()->create(['role' => RoleName::Database, 'status' => 'active']);
        // An earlier admission gave it a bridge, as release 2158 did on the live services Node.
        Node::query()->whereKey($services->id)->update(['instance_bridge' => '10.253.4.0/24']);
        $services->refresh();
        $beast = instanceHostNode('beast', '10.44.0.7');
        app(InstanceHostIntent::class)->prepare($beast);

        expect(app(InstanceHostIntent::class)->role($services))->toBeNull()
            ->and(app(InstanceHostIntent::class)->for($services))->toBeNull()
            ->and(app(NodeFirewallRuleCatalog::class)->instanceHostInput($services))->toBe([])
            ->and(array_intersect(array_map(static fn ($row): string => $row->shape->comment, app(NodeFirewallDesiredRules::class)->forNode($services)),
                NodeFirewallRuleCatalog::InstanceInputComments))->toBe([]);

        app(InstanceHostIntent::class)->prepare($services);

        expect($services->refresh()->instance_bridge)->toBeNull()
            ->and(app(NativeNodeRoleRuntimeInput::class)->capture($services, $services->roles()->where('role', RoleName::AppDev)->firstOrFail(), [], new Operation)['intent'])
            ->not->toHaveKey('instances')
            // The Instance host beside it keeps its branch and its bridge.
            ->and(app(InstanceHostIntent::class)->role($beast))->toBe(RoleName::AppDev)
            ->and($beast->refresh()->instance_bridge)->toBe('10.253.0.0/24')
            ->and(array_map(static fn ($rule): string => $rule->shape->comment, app(NodeFirewallRuleCatalog::class)->instanceHostInput($beast)))
            ->toBe(NodeFirewallRuleCatalog::InstanceInputComments);
    });

    it('keeps the release bridge of an app-prod Node, and an Instance host\'s bridge, when a converge selects none of their host roles', function (): void {
        $prod = instanceHostNode('prod', '10.44.0.12', appDev: false);
        $prod->roles()->create(['role' => RoleName::AppProd, 'status' => 'active']);
        app(InstanceHostIntent::class)->prepare($prod, [RoleName::AppProd->value]);
        $host = instanceHostNode();
        app(InstanceHostIntent::class)->prepare($host);
        [$release, $bridge] = [$prod->refresh()->instance_bridge, $host->refresh()->instance_bridge];

        app(InstanceHostIntent::class)->prepare($prod, [RoleName::Database->value]);
        app(InstanceHostIntent::class)->prepare($host, [RoleName::Metrics->value]);

        expect($release)->not->toBeNull()->and($bridge)->not->toBeNull()
            ->and($prod->refresh()->instance_bridge)->toBe($release)
            ->and($host->refresh()->instance_bridge)->toBe($bridge);
    });

    it('gives an app-prod Node the runtime folder with its headless Chrome and the browser files of its preparation containers', function (): void {
        $prod = instanceHostNode('prod-browser', '10.44.0.13', appDev: false);
        $assignment = $prod->roles()->create(['role' => RoleName::AppProd, 'status' => 'active']);
        app(InstanceHostIntent::class)->prepare($prod, [RoleName::AppProd->value]);

        $releases = app(NativeNodeRoleRuntimeInput::class)->capture($prod->refresh(), $assignment, [], new Operation)['intent']['production_releases'];
        expect($releases['browser_files'])->toBe(InstanceImage::browser())
            ->and(array_column($releases['browser_files'], 'path'))->toBe(['/etc/ld.so.conf.d/zz-orbit-browser.conf', '/etc/fonts/fonts.conf'])
            ->and(array_column($releases['folder']['parts'], 'name'))->toContain('chrome-headless-shell')
            ->and(array_column(InstanceImage::shared(), 'content', 'path'))->toMatchArray(array_column(InstanceImage::browser(), 'content', 'path'));
    });

    it('leaves the dev_only parts, their programs and laravel-lsp-root out of an app-prod Node\'s runtime folder, and keeps them for app-dev', function (): void {
        $prod = instanceHostNode('prod-dev-only', '10.44.0.14', appDev: false);
        $assignment = $prod->roles()->create(['role' => RoleName::AppProd, 'status' => 'active']);
        app(InstanceHostIntent::class)->prepare($prod, [RoleName::AppProd->value]);
        $devOnly = ['laravel-lsp', 'phpactor', 'rust', 'cargo-nextest'];
        $devOnlyPrograms = ['laravel-lsp', 'phpactor', 'cargo', 'rustc', 'rustdoc', 'rustfmt', 'cargo-fmt', 'cargo-clippy', 'clippy-driver', 'cargo-nextest'];

        $production = app(NativeNodeRoleRuntimeInput::class)->capture($prod->refresh(), $assignment, [], new Operation)['intent']['production_releases']['folder'];
        $programs = static fn (array $folder): array => array_merge(...array_map(static fn (array $part): array => $part['bin'], $folder['parts']));
        expect(array_intersect(array_column($production['parts'], 'name'), $devOnly))->toBe([])
            ->and(array_intersect(array_keys($programs($production)), $devOnlyPrograms))->toBe([])
            ->and($production['scripts'])->not->toHaveKey('laravel-lsp-root')
            // The production folder keeps every other part, such as headless Chrome and Composer.
            ->and(array_column($production['parts'], 'name'))->toContain('chrome-headless-shell', 'composer');

        $development = InstanceFolderPlan::for(app(CurrentRecipe::class)->currentRecipe()->instances)['runtime'];
        expect(array_column($development['parts'], 'name'))->toContain(...$devOnly)
            ->and($programs($development))->toMatchArray(['laravel-lsp' => 'laravel-lsp', 'phpactor' => 'phpactor.phar', 'cargo' => 'rust/bin/cargo', 'clippy-driver' => 'rust/bin/clippy-driver', 'cargo-nextest' => 'cargo-nextest'])
            ->and($development['scripts'])->toHaveKey('laravel-lsp-root')
            ->and($production['version'])->not->toBe($development['version']);
    });

    it('makes a new app-dev Node with the instance_host opt-in and no runtime or bridge health a host, with its bridge and input rules', function (): void {
        $node = instanceHostNode('fresh', '10.44.0.21');
        NodeFact::query()->where('node_id', $node->id)->delete();
        expect(app(InstanceHostIntent::class)->role($node))->toBeNull();

        Node::query()->whereKey($node->id)->update(['settings' => ['instance_host' => true]]);
        $node->refresh();
        app(InstanceHostIntent::class)->prepare($node, [RoleName::AppDev->value]);

        expect(app(InstanceHostIntent::class)->role($node))->toBe(RoleName::AppDev)
            ->and($node->refresh()->instance_bridge)->toBe('10.253.0.0/24')
            ->and(app(InstanceHostIntent::class)->for($node))->toMatchArray(['pool' => 'orbit-instances', 'cidr' => '10.253.0.0/24'])
            ->and(array_map(static fn ($rule): string => $rule->shape->comment, app(NodeFirewallRuleCatalog::class)->instanceHostInput($node)))
            ->toBe(NodeFirewallRuleCatalog::InstanceInputComments);
    });

    it('takes an Instance runtime on an app-dev Node as its pool, and never releases a bridge in use', function (): void {
        $node = instanceHostNode();
        app(InstanceHostIntent::class)->prepare($node);
        NodeFact::query()->where('node_id', $node->id)->delete();
        expect(app(InstanceHostIntent::class)->role($node))->toBeNull();
        $project = Project::query()->create(['name' => 'tool', 'slug' => 'tool', 'type' => ProjectType::NodePackage, 'repository_url' => 'https://github.com/nckrtl/tool.git',
            'default_branch' => 'main', 'root' => '.', 'is_laravel' => false]);
        $instance = Instance::query()->create(['project_id' => $project->id, 'node_id' => $node->id, 'name' => 'default', 'checkout_path' => '/srv/default', 'status' => 'active']);
        InstanceRuntime::query()->create(['instance_id' => $instance->id, 'node_id' => $node->id, 'incus_project' => 'orbit-instances',
            'container_name' => 'instance-'.$instance->id, 'bridge_address' => '10.253.0.2', 'runtime_version' => 'r', 'agent_version' => 'a',
            'power_state' => InstanceRuntimePowerState::Running]);
        app(InstanceHostIntent::class)->prepare($node);

        expect(app(InstanceHostIntent::class)->role($node))->toBe(RoleName::AppDev)
            ->and($node->refresh()->instance_bridge)->toBe('10.253.0.0/24');
        NodeBridges::releaseUnused($node->id);
        expect($node->refresh()->instance_bridge)->toBe('10.253.0.0/24');
    });

    it('lists the bridge\'s DHCP and egress proxy input rules, and no DNS, for an app-dev Node with a bridge', function (): void {
        $node = instanceHostNode();
        expect(app(NodeFirewallRuleCatalog::class)->instanceHostInput($node))->toBe([]);
        app(AllocateInstanceBridgeAction::class)->execute($node);

        $rules = app(NodeFirewallRuleCatalog::class)->instanceHostInput($node->refresh());

        expect(array_map(static fn ($rule): string => $rule->shape->comment, $rules))->toBe(NodeFirewallRuleCatalog::InstanceInputComments)
            ->and($rules[0]->arguments)->toBe(['sudo', 'ufw', 'allow', 'in', 'on', 'orbitinst0', 'proto', 'udp', 'from', 'any', 'port', '68', 'to', 'any', 'port', '67', 'comment', 'orbit:instances-dhcp'])
            ->and($rules[1]->arguments)->toBe(['sudo', 'ufw', 'allow', 'in', 'on', 'orbitinst0', 'proto', 'tcp', 'from', 'any', 'to', '10.253.0.1', 'port', '3128', 'comment', 'orbit:instances-egress'])
            ->and(array_filter($rules, static fn ($rule): bool => $rule->shape->port === '53'))->toBe([])
            ->and(array_map(static fn ($row): string => $row->shape->comment, app(NodeFirewallDesiredRules::class)->forNode($node)))
            ->toContain(...NodeFirewallRuleCatalog::InstanceInputComments);
    });
});

describe('the Instance image', function (): void {
    it('lets only agent reach the model forwarder and only root and agent reach T3', function (): void {
        expect(InstanceImage::firewall('10.253.0.1'))->toContain(
            'ip daddr 10.253.0.1 tcp dport 8319 meta skuid != 2750 reject with tcp reset',
            'tcp dport 3773 meta skuid != { 0, 2750 } reject with tcp reset',
        );
    });

    it('runs T3 as agent from the agent folder, only in a named Instance, with the Claude updater off', function (): void {
        $unit = InstanceImage::t3Unit();

        expect($unit)->toContain(
            "User=agent\n", "UMask=0007\n", "Requires=nftables.service\n", "ConditionPathExists=/etc/orbit/instance\n",
            "Environment=PATH=/opt/orbit-agent/current/agent/bin:/opt/orbit-runtime/current/bin:/usr/local/bin:/usr/bin:/bin\n",
            "Environment=DISABLE_AUTOUPDATER=1\n", 'ExecStart=/opt/orbit-agent/current/agent/bin/t3 serve --host=0.0.0.0 --port=3773 --no-browser',
        );
    });

    it('puts the runtime folder and /usr/local/bin, where the Project\'s php is, on the PATH of every unit and login shell, runs Vite+ from its writable home', function (): void {
        $files = array_column(InstanceImage::for('10.253.0.1')['files'], null, 'path');
        // `composer` is in the runtime folder's bin; the container phase links the Project's `php` into /usr/local/bin.
        $path = '/opt/orbit-runtime/current/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin';

        expect($files['/etc/systemd/system.conf.d/90-orbit-runtime.conf']['content'])
            ->toStartWith("# Managed by Orbit.\n[Manager]\nDefaultEnvironment=PATH={$path} VP_HOME=/var/lib/orbit/vite-plus-home VP_NO_UPDATE_CHECK=1 ")
            // A login shell keeps what it inherits, such as the agent folder from T3's unit.
            ->and($files['/etc/profile.d/90-orbit-runtime.sh']['content'])
            ->toStartWith("# Managed by Orbit.\nexport PATH=/opt/orbit-runtime/current/bin:/usr/local/bin:\$PATH VP_HOME=/var/lib/orbit/vite-plus-home VP_NO_UPDATE_CHECK=1 ")
            ->and($files['/etc/profile.d/90-orbit-runtime.sh']['mode'])->toBe('0644');
    });

    it('writes the egress proxy of its own Node into every existing container, and names no other Node\'s address', function (): void {
        // A container copied from another Node's seed names that Node's proxy (the incident of 3 December 2026): the converge writes the
        // right files over them, in running, stopped and frozen containers alike. The mark leaves the image's name as it was.
        $beast = InstanceImage::for('10.253.0.1');
        $shark = InstanceImage::for('10.253.4.1');
        $proxy = static fn (array $image): array => array_column(array_filter($image['files'], static fn (array $file): bool => in_array($file['path'], InstanceImage::ProxyPaths, true)), null, 'path');

        expect(array_keys($proxy($shark)))->toEqualCanonicalizing(InstanceImage::ProxyPaths);
        foreach (InstanceImage::proxyFiles('10.253.4.1') as $file) {
            $written = $proxy($shark)[$file['path']];
            expect($written)->toBe([...$file, 'existing' => true])
                ->and($written['content'])->toContain('10.253.4.1:3128')->not->toContain('10.253.0.1')
                ->and($proxy($beast)[$file['path']]['content'])->toContain('10.253.0.1:3128')->not->toContain('10.253.4.1');
        }
        // The alias still follows the definition alone: the same files, marked or not, name the same image.
        expect($shark['alias'])->not->toBe($beast['alias'])->and(InstanceImage::for('10.253.4.1')['alias'])->toBe($shark['alias']);
    });

    it('installs each published static PHP build as php/<version>, checked against its extensions, and no unpublished one', function (): void {
        $recipe = app(CurrentRecipe::class)->currentRecipe()->instances;
        $build = $recipe->php['8.5'];
        $published = new StaticPhpBuild('8.5', $build->phpVersion, $build->frankenphp, $build->extensions, $build->cliExtensions, $build->build, $build->url,
            new ArtifactPin($build->url, 'sha256', str_repeat('d', 64), $build->phpVersion));
        $pending = new StaticPhpBuild('8.5', $build->phpVersion, $build->frankenphp, $build->extensions, $build->cliExtensions, $build->build, $build->url, null);
        $part = static fn (StaticPhpBuild $php): array => array_values(array_filter(
            InstanceFolderPlan::for(new InstanceFolders($recipe->runtime, $recipe->agent, ['8.5' => $php], $recipe->vitePlus))['runtime']['parts'],
            static fn (array $part): bool => str_starts_with($part['name'], 'php/'),
        ));

        expect($part($published))->toBe([['name' => 'php/8.5', 'version' => $build->phpVersion, 'url' => $build->url, 'archive' => 'tar',
            'sha256' => str_repeat('d', 64), 'bin' => [], 'static_php' => ['php_version' => $build->phpVersion, 'extensions' => $build->extensions,
                'cli_extensions' => ['pcov']]]])
            ->and($part($pending))->toBe([]);
    });

    it('sets up the users, the workspace and agent\'s sudo alone, and turns the Codex update check off', function (): void {
        $image = InstanceImage::for('10.253.0.1');
        $files = array_column($image['files'], null, 'path');

        expect($image['prepare'])->toContain(
            "touch /etc/cloud/cloud-init.disabled\n", 'useradd --uid 2750 --gid agent', "usermod --append --groups www-data agent\n",
            "install -d -o www-data -g www-data -m 0750 /var/www\n", 'passwd --lock agent',
            "find /etc/sudoers.d -mindepth 1 ! -name README -delete\n", 'install -d -o agent -g www-data -m 2770 /srv/workspace',
            'setfacl -m g:www-data:rwX -m d:u::rwX,d:g::rwX,d:g:www-data:rwX,d:o::--- /srv/workspace', 'hidepid=invisible',
        )
            // ADR 0268, second amendment: the app account is the stock `www-data`; the normal image makes no `orbit`, `work` or gid 1000.
            ->and($image['prepare'])->not->toMatch('/(?:\s|g:)(?:orbit|work)(?::|\s|$)|--gid 1000\b/m')
            ->and($image['packages'])->toBe(['acl', 'git', 'nftables', 'sudo', 'bind9-dnsutils', 'gcc', 'libc6-dev', 'binutils'])
            // ADR 0268, amendment: the stock grants go, and `agent`'s one grant is the only sudo path; `www-data` has none.
            ->and($files[InstanceImage::SudoGrant])->toBe(['path' => '/etc/sudoers.d/orbit-agent', 'content' => "agent ALL=(ALL:ALL) NOPASSWD: ALL\n", 'uid' => 0, 'gid' => 0, 'mode' => '0440', 'existing' => true])
            ->and(array_values(array_filter(array_keys($files), static fn (string $path): bool => str_starts_with($path, '/etc/sudoers'))))->toBe([InstanceImage::SudoGrant])
            ->and($image['prepare'])->not->toContain('incus-admin')
            ->and($files['/etc/systemd/system/t3.service']['mode'])->toBe('0640')
            ->and($files['/home/agent/.codex/config.toml'])->toMatchArray(['content' => "check_for_update_on_startup = false\n", 'uid' => 2750, 'mode' => '0600'])
            ->and($files)->not->toHaveKey('/var/www/.gitconfig')
            ->and($files['/etc/gitconfig']['content'])->toBe("# Managed by Orbit.\n[safe]\n\tdirectory = /srv/workspace\n");
    });

    it('gives every container, also one from an older image, the linker, font and Git files, and rebuilds the linker cache at first start', function (): void {
        $image = InstanceImage::for('10.253.0.1');
        // The egress proxy's files are marked too, and each Node's own (the next test); these are the ones that do not depend on the Node.
        $shared = array_column(array_filter($image['files'], static fn (array $file): bool => ($file['existing'] ?? false) === true
            && ! in_array($file['path'], InstanceImage::ProxyPaths, true)), null, 'path');

        expect(array_keys($shared))->toBe(['/etc/ld.so.conf.d/zz-orbit-browser.conf', '/etc/fonts/fonts.conf', '/etc/gitconfig', '/etc/sudoers.d/orbit-agent', InstanceImage::AppUserSwap,
            InstanceImage::GitHubToken, '/etc/systemd/system/orbit-github-token.service', '/etc/systemd/system/orbit-github-token.timer',
            '/etc/systemd/system/timers.target.d/90-orbit-github-token.conf'])
            ->and($shared)->toBe(array_column(InstanceImage::shared(), null, 'path'))
            ->and($shared['/etc/ld.so.conf.d/zz-orbit-browser.conf']['content'])->toBe("# Managed by Orbit.\n/opt/orbit-runtime/current/lib\n")
            // ldconfig reads the configuration files in name order, and a system library of the same name wins only when its folder
            // comes first: the stock `x86_64-linux-gnu.conf` must sort before Orbit's file.
            ->and(strcmp('zz-orbit-browser.conf', 'x86_64-linux-gnu.conf'))->toBeGreaterThan(0)
            ->and($shared['/etc/fonts/fonts.conf']['content'])->toContain('<dir>/opt/orbit-runtime/current/fonts</dir>', '<cachedir prefix="xdg">fontconfig</cachedir>',
                '<family>sans-serif</family>', '<family>serif</family>', '<family>monospace</family>', 'Noto Color Emoji')
            // sudo reads only a grant that is not writable by others; the converge and the clone push it with this mode, root-owned.
            ->and(array_column($shared, 'mode', 'path'))->toBe(['/etc/ld.so.conf.d/zz-orbit-browser.conf' => '0644', '/etc/fonts/fonts.conf' => '0644', '/etc/gitconfig' => '0644', '/etc/sudoers.d/orbit-agent' => '0440', InstanceImage::AppUserSwap => '0755',
                InstanceImage::GitHubToken => '0755', '/etc/systemd/system/orbit-github-token.service' => '0644', '/etc/systemd/system/orbit-github-token.timer' => '0644',
                '/etc/systemd/system/timers.target.d/90-orbit-github-token.conf' => '0644'])
            // Root's refresher of the public GitHub read token is the one shipped file, and a drop-in of timers.target starts its timer at each boot.
            ->and($shared[InstanceImage::GitHubToken]['content'])->toBe(file_get_contents(base_path('../../swamp/ansible/files/instance-github-token.py')))
            ->and($shared['/etc/systemd/system/orbit-github-token.timer']['content'])->toBe("# Managed by Orbit.\n[Unit]\nDescription=Refresh Orbit's public GitHub read token\n\n[Timer]\nOnBootSec=5s\nOnUnitActiveSec=40min\n")
            // `agent` runs the refresher: the container admits only `agent` to the forwarder, and it writes only `agent`'s own Composer auth.
            ->and($shared['/etc/systemd/system/orbit-github-token.service']['content'])->toContain("[Service]\nType=oneshot\nUser=agent\nGroup=agent\nExecStart=/usr/bin/python3 -I /usr/local/libexec/orbit-github-token\n")
            // The unit passes no Composer setting of its own: a COMPOSER_AUTH there would outrank agent's auth.json and hide agent's own.
            ->and($shared['/etc/systemd/system/orbit-github-token.service']['content'])->not->toContain('COMPOSER')
            ->and($shared['/etc/systemd/system/timers.target.d/90-orbit-github-token.conf']['content'])->toContain("Wants=orbit-github-token.timer\n")
            // Root runs the app account's swap file; its content is the one shipped file (swamp/ansible/files/instance-app-user.sh).
            ->and($shared[InstanceImage::AppUserSwap]['content'])->toBe(str_replace('@nested-app-guard@', InstanceImage::NestedAppGuard, file_get_contents(base_path('../../swamp/ansible/files/instance-app-user.sh'))))
            ->and($image['finish'])->toContain(['rm', '-f', '/etc/ld.so.cache'])
            ->and(array_key_last($image['finish']))->toBe(array_search(['rm', '-f', '/etc/ld.so.cache'], $image['finish'], true))
            ->and(InstanceImage::for('10.253.0.1', app(CurrentRecipe::class)->currentRecipe()->incus('amd64'))['files'])->toContain(...InstanceImage::shared());
    });

    it('gives Vite+ a shared writable home for package managers while linking the pinned runtime', function (): void {
        $script = InstanceImage::for('10.253.0.1')['prepare'];
        $home = InstanceImage::RuntimeEnvironment['VP_HOME'];

        expect($script)->toContain(
            "install -d -o agent -g www-data -m 2770 {$home}\n",
            "d:g:www-data:rwX,d:o::--- {$home}\n",
            "install -d -o agent -g www-data -m 2770 {$home}/cache\n",
            'for part in bin js_runtime node_modules recipe config.json; do',
            'ln -s /opt/orbit-runtime/current/vite-plus-home/$part '.$home.'/$part',
        );
    });

    it('removes cloud-init\'s group lxd, which holds gid 1000, before it gives agent the group www-data', function (): void {
        $script = InstanceImage::for('10.253.0.1')['prepare'];

        // On the stock image `lxd` took gid 1000 at first boot, and `ubuntu` got gid 1001. A container has no group 1000.
        expect($script)->toContain("if getent group lxd >/dev/null 2>&1; then groupdel lxd; fi\n")
            // The user goes first: `groupdel` refuses a group that is still a user's.
            ->and(strpos($script, 'userdel --remove ubuntu'))->toBeLessThan(strpos($script, 'groupdel lxd'))
            ->and(strpos($script, 'groupdel lxd'))->toBeLessThan(strpos($script, 'usermod --append --groups www-data agent'))
            // The normal image makes no group of its own beside `agent`'s, and none takes gid 1000.
            ->and($script)->not->toContain('groupadd --gid 1000', 'groupadd --gid 2760');
    });

    it('publishes the image with an empty machine-id, so each container writes its own at its first start', function (): void {
        $finish = InstanceImage::for('10.253.0.1')['finish'];

        // The file stays: a missing file would make the first start a systemd first boot, which resets the units to their presets.
        expect($finish)->toContain(['truncate', '--size', '0', '/etc/machine-id'])
            ->and(array_filter($finish, static fn (array $command): bool => in_array('/etc/machine-id', $command, true) && in_array($command[0], ['rm', 'unlink'], true)))->toBe([])
            ->and(array_search(['truncate', '--size', '0', '/etc/machine-id'], $finish, true))
            ->toBeGreaterThan(array_search(['systemctl', 'enable', 'nftables.service', 't3.service'], $finish, true));
    });

    it('gives every unit, login shell and apt the egress proxy, and takes no DNS server', function (): void {
        $files = array_column(InstanceImage::for('10.253.0.1')['files'], 'content', 'path');

        expect($files['/etc/systemd/system.conf.d/90-orbit-runtime.conf'])->toContain(
            ' HTTPS_PROXY=http://10.253.0.1:3128 ', ' https_proxy=http://10.253.0.1:3128 ', ' NO_PROXY=localhost,127.0.0.1,::1,10.253.0.1 ', " NODE_USE_ENV_PROXY=1\n",
        )
            ->and($files['/etc/profile.d/90-orbit-runtime.sh'])->toContain(' HTTP_PROXY=http://10.253.0.1:3128 ', ' no_proxy=localhost,127.0.0.1,::1,10.253.0.1 ')
            ->and($files['/etc/apt/apt.conf.d/90orbit-egress'])->toContain("Acquire::https::Proxy \"http://10.253.0.1:3128\";\n")
            ->and($files['/etc/netplan/90-orbit-no-dns.yaml'])->toContain("use-dns: false\n")
            ->and($files['/etc/systemd/resolved.conf.d/90-orbit-no-dns.conf'])->toContain("DNS=\nFallbackDNS=\n");
    });

    it('names each definition by its digest, so a change builds a new image', function (): void {
        $alias = InstanceImage::for('10.253.0.1')['alias'];

        expect($alias)->toMatch('/^orbit-instance-[0-9a-f]{12}$/')
            ->and(InstanceImage::for('10.253.0.1')['alias'])->toBe($alias)
            ->and(InstanceImage::for('10.253.1.1')['alias'])->not->toBe($alias);
    });
});

describe('the shared folders', function (): void {
    it('versions a folder by its whole content, notes included', function (): void {
        $plan = InstanceFolderPlan::for(new InstanceFolders(instanceFolderPins(), instanceFolderPins()));

        expect($plan['runtime']['version'])->toMatch('/^[0-9a-f]{12}$/')
            ->and($plan['runtime']['path'])->toBe('/opt/orbit-runtime')
            ->and($plan['agent']['path'])->toBe('/opt/orbit-agent')
            ->and($plan['runtime']['parts'])->toBe([['name' => 'tool', 'version' => '1.0', 'url' => 'https://example.test/tool-1.0.tar.gz',
                'archive' => 'tar', 'sha256' => str_repeat('a', 64), 'bin' => ['tool' => 'tool-1.0/tool']]])
            ->and($plan['agent']['notes'])->toBe(InstanceNotes::all())
            // The agent folder holds the notes too, so the same pins give it another version.
            ->and($plan['agent']['version'])->not->toBe($plan['runtime']['version'])
            ->and(InstanceFolderPlan::for(new InstanceFolders(instanceFolderPins('1.1'), instanceFolderPins()))['runtime']['version'])
            ->not->toBe($plan['runtime']['version'])
            ->and(InstanceFolderPlan::for(new InstanceFolders(instanceFolderPins('1.1'), instanceFolderPins()))['agent']['version'])
            ->toBe($plan['agent']['version']);
    });

    it('installs the recipe\'s runtime and agent programs from their pinned artifacts', function (): void {
        $plan = InstanceFolderPlan::for(app(CurrentRecipe::class)->currentRecipe()->instances);
        $programs = static fn (array $folder): array => array_merge(...array_map(static fn (array $part): array => $part['bin'], $folder['parts']));

        $archives = array_column($plan['runtime']['parts'], 'archive', 'name');
        $browser = array_filter($archives, static fn (string $name): bool => str_starts_with($name, 'browser-'), ARRAY_FILTER_USE_KEY);

        // `vp` is no program of its part: the folder links it from the Vite+ home. PHP Data Bridge has no program: PHP reads its files.
        // `bunx` is Bun itself, which acts as `bunx` by the name it runs under. The browser's Debian packages give no program either.
        expect(array_keys($programs($plan['runtime'])))->toBe(['node', 'npm', 'npx', 'bun', 'bunx', 'deno', 'composer', 'rg', 'laravel-lsp', 'phpactor',
            'cargo', 'rustc', 'rustdoc', 'rustfmt', 'cargo-fmt', 'cargo-clippy', 'clippy-driver', 'cargo-nextest', 'chrome-headless-shell'])
            ->and($programs($plan['runtime'])['bunx'])->toBe($programs($plan['runtime'])['bun'])
            ->and(array_keys($programs($plan['agent'])))->toBe(['t3', 'claude', 'codex', 'agy', 'conn-server', 'chrome-headless-shell', 'agent-browser'])
            ->and(array_diff_key($archives, $browser))->toBe(['node' => 'tar', 'bun' => 'zip', 'deno' => 'zip', 'composer' => 'file', 'ripgrep' => 'tar', 'laravel-lsp' => 'file', 'phpactor' => 'file', 'rust' => 'tar', 'cargo-nextest' => 'tar', 'php-data-bridge' => 'tar', 'vite-plus' => 'tar', 'chrome-headless-shell' => 'zip', 'php/8.5' => 'tar'])
            ->and(array_unique(array_values($browser)))->toBe(['deb'])
            ->and(array_column($plan['agent']['parts'], 'archive', 'name'))->toBe(['t3' => 'tar', 'claude-code' => 'tar', 'codex' => 'tar', 'antigravity' => 'tar', 'conn-server' => 'tar', 'chrome-headless-shell' => 'zip', 'agent-browser' => 'file'])
            ->and(array_column($plan['runtime']['parts'], 'bin', 'name')['php-data-bridge'])->toBe([]);
    });

    it('builds one Vite+ home from the recipe\'s vp release, runtime lock and Node, at a path named by what goes into it', function (): void {
        $recipe = app(CurrentRecipe::class)->currentRecipe();
        $plan = InstanceFolderPlan::for($recipe->instances)['runtime'];
        $vitePlus = $plan['vite_plus'];

        expect(array_diff_key($vitePlus, ['home' => true, 'lock' => true]))->toBe([
            'part' => 'vite-plus', 'binary' => 'vp', 'version' => $recipe->tools['vp']->version, 'node' => $recipe->tools['node']->version,
        ])
            ->and($vitePlus['home'])->toMatch('~^/opt/orbit-runtime/vite-plus/[0-9a-f]{12}$~')
            ->and($vitePlus['lock'])->toBe(VitePlusRuntimeLock::read($recipe->tools['vp']))
            ->and(array_column($plan['parts'], 'bin', 'name')['vite-plus'])->toBe([]);

        // Another composer leaves the home alone; another Node builds a new one.
        $composer = $recipe->instances->runtime['composer'];
        $runtime = [...$recipe->instances->runtime, 'composer' => new FolderPin('9.9.9', new ArtifactPin('https://example.test/9.9.9/composer.phar', 'sha256', str_repeat('e', 64)), $composer->bin)];
        $node = $recipe->instances->vitePlus;
        $otherNode = new VitePlusHome($node->part, $node->binary, $node->vp, '24.99.0');
        $home = static fn (array $runtime, VitePlusHome $vitePlus): string => InstanceFolderPlan::for(new InstanceFolders($runtime, $recipe->instances->agent, [], $vitePlus))['runtime']['vite_plus']['home'];

        expect($home($runtime, $node))->toBe($vitePlus['home'])
            ->and($home($recipe->instances->runtime, $otherNode))->not->toBe($vitePlus['home']);
    });

    it('links each kind of Project to its environment note', function (ProjectType $type, string $note): void {
        expect(InstanceNotes::for($type))->toBe($note)
            ->and(InstanceNotes::all())->toHaveKey($note);
    })->with([
        [ProjectType::LaravelApp, 'web-app'], [ProjectType::SymfonyApp, 'web-app'], [ProjectType::Monorepo, 'monorepo'],
        [ProjectType::LaravelPackage, 'package'], [ProjectType::NodePackage, 'package'],
    ]);

    it('states facts only: the users, the workspace, the Instance file, agent\'s sudo and no internet', function (string $note): void {
        expect(InstanceNotes::all()[$note])->toContain('`agent`', '`www-data`', '`/srv/workspace`', '`/etc/orbit/instance`', '`agent` has passwordless sudo', '`www-data` has no sudo.', 'no direct internet')
            // ADR 0268, second amendment: the app account is the stock `www-data` and `orbit` is no container user.
            ->and(InstanceNotes::all()[$note])->not->toContain('run as `orbit`', 'group `work`')
            ->and(InstanceNotes::all()[$note])->not->toContain('There is no sudo.')
            // The pinned static PHP build and Composer are in the runtime folder, and the note says where.
            ->and(InstanceNotes::all()[$note])->toContain('Composer', '`/opt/orbit-runtime/current/php/<version>/bin`', '`php` and `frankenphp`', '`php` on `PATH`', 'so `composer` works')
            ->and(InstanceNotes::all()[$note])->not->toContain('No `php` is on `PATH`');
    })->with(['web-app', 'monorepo', 'package']);
});

describe('the bridge check and write', function (): void {
    /** @return list<array{sql: string, level: int}> */
    function bridgeQueries(Closure $run): array
    {
        $queries = [];
        DB::listen(static function (QueryExecuted $query) use (&$queries): void {
            $queries[] = ['sql' => $query->sql, 'level' => DB::transactionLevel()];
        });
        $run();

        return $queries;
    }

    it('begins every transaction IMMEDIATE, so a transaction that reads the bridges holds the writer lock from its start', function (): void {
        expect(config('database.connections.'.config('database.default').'.transaction_mode'))->toBe('IMMEDIATE');
    });

    it('allocates a bridge in one transaction with the read of the recorded bridges', function (): void {
        $node = instanceHostNode();
        $base = DB::transactionLevel();

        $queries = bridgeQueries(fn () => app(AllocateInstanceBridgeAction::class)->execute($node));
        $read = array_find(array_reverse($queries), static fn (array $q): bool => str_contains($q['sql'], 'select "instance_bridge", "ci_bridge" from "nodes"'));
        $write = array_find($queries, static fn (array $q): bool => str_starts_with($q['sql'], 'update "nodes" set "instance_bridge"'));

        expect($read['level'])->toBeGreaterThan($base)->and($write['level'])->toBe($read['level']);
    });

});
