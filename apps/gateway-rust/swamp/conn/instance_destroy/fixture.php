<?php

declare(strict_types=1);

use App\Actions\Instances\ProjectDirectInstanceDestroyAction;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\AgentView\WebSocketClient;
use App\Infrastructure\AgentView\WebSocketEndpoint;
use App\Infrastructure\AgentView\WebSocketException;
use App\Infrastructure\Swamp\StartSwampRun;
use App\Models\Cluster;
use App\Models\DatabaseConnection;
use App\Models\DatabaseConnectionTarget;
use App\Models\DatabaseServer;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Route;
use App\Models\Schedule;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\Crypt;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Str;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

$mode = $argv[1];
$file = $argv[2];

$switch = static fn () => DB::table('settings')->where('scope_type', 'gateway')->where('scope_id', 0)->where('key', 'extension.conn.enabled');

if (in_array($mode, ['fence', 'unfence', 'project'], true)) {
    $fixture = json_decode((string) file_get_contents($file), true, flags: JSON_THROW_ON_ERROR);
    $leg = $argv[3];
    $instance = Instance::query()->findOrFail($fixture['standalone'][$leg]['instance_id']);
    if ($mode === 'fence') {
        Operation::withoutEvents(static fn () => Operation::query()->create([
            'kind' => 'tasks.sync', 'operation_version' => 1, 'child_versions' => [],
            'target_type' => 'instance', 'target_id' => $instance->id, 'node_id' => $instance->node_id,
            'lock_key' => 'instance:'.$instance->id, 'status' => 'running', 'sequence' => 1, 'attempts' => 1,
            'input' => ['instance_id' => $instance->id], 'state' => [],
        ]));
        Schedule::withoutEvents(static fn () => Schedule::query()->create([
            'id' => (string) Str::uuid(), 'target_type' => 'instance', 'target_id' => $instance->id, 'host_node_id' => $instance->node_id,
            'name' => 'nightly', 'calendar' => '*-*-* 03:00:00', 'command' => 'true', 'timeout_seconds' => 60,
            'desired_timer_state' => 'enabled', 'status' => 'active', 'trigger' => 'swamp', 'swamp_workflow_id' => (string) Str::uuid(),
        ]));
        $pred = $fixture['clustered'][$leg]['pred_id'];
        DB::table('route_publication_holds')->insert(['node_id' => $fixture['clustered']['dev_node_id'],
            'operation_id' => $pred, 'created_at' => now(), 'lease_until' => null]);
    } elseif ($mode === 'unfence') {
        Operation::query()->where('kind', 'tasks.sync')->where('lock_key', 'instance:'.$instance->id)->delete();
        Schedule::query()->where('target_type', 'instance')->where('target_id', $instance->id)
            ->update(['target_id' => $fixture['standalone']['pred_'.$leg]['instance_id']]);
    } else {
        $op = Operation::query()->where('kind', 'instance.destroy')->where('target_type', 'instance')
            ->where('target_id', $instance->id)->sole();
        app(ProjectDirectInstanceDestroyAction::class)->execute($op->input, []);
        $op->update(['status' => 'succeeded', 'finished_at' => now(), 'lock_key' => null]);
    }

    return;
}

if ($mode === 'schedule-timeout') {
    $fixture = json_decode((string) file_get_contents($file), true, flags: JSON_THROW_ON_ERROR);
    $target = $fixture['standalone']['pred_'.$argv[3]]['instance_id'];
    $operation = Operation::query()->where('kind', 'instance.destroy')->where('target_id', $target)->sole();
    // The test socket acknowledges trigger removal, then times out on the workflow deletion.
    $socket = new class implements WebSocketClient
    {
        public array $calls = [];

        private array $last = [];

        public function connect(WebSocketEndpoint $endpoint, float $timeoutSeconds): void {}

        public function send(array $message): void
        {
            $this->last = $message;
            $this->calls[] = $message['type'];
        }

        public function receive(float $timeoutSeconds): array
        {
            if ($this->last['type'] === 'workflow.trigger.remove') {
                return [['type' => $this->last['type'], 'id' => $this->last['id'], 'payload' => ['data' => []]]];
            }
            throw new WebSocketException('Schedule reply timed out.');
        }

        public function close(): void {}

        public function isConnected(): bool
        {
            return true;
        }
    };
    $app->instance(WebSocketClient::class, $socket);
    try {
        app(StartSwampRun::class)->start($operation);
    } catch (ResourceOperationException $error) {
        if ($error->errorCode !== 'swamp.schedule_publish_unavailable') {
            throw $error;
        }
    }
    if ($socket->calls !== ['workflow.trigger.remove', 'workflow.delete']
        || $operation->refresh()->error_code !== 'swamp.schedule_publish_unavailable'
        || $operation->status->value !== 'failed'
        || Instance::query()->findOrFail($target)->status->value !== 'removing') {
        throw new RuntimeException('Partial Schedule removal did not fail the committed destroy before workflow submission.');
    }

    return;
}

if ($mode === 'clear-holds') {
    $fixture = json_decode((string) file_get_contents($file), true, flags: JSON_THROW_ON_ERROR);
    $projectIds = [$fixture['standalone']['project_id'], $fixture['clustered']['project_id']];
    $instanceIds = Instance::query()->whereIn('project_id', $projectIds)->pluck('id')->all();
    $opIds = Operation::query()->where('target_type', 'instance')->whereIn('target_id', $instanceIds)->pluck('id')->all();
    if ($opIds !== []) {
        DB::table('route_publication_holds')->whereIn('operation_id', $opIds)->delete();
        DB::table('route_withdrawal_holds')->whereIn('operation_id', $opIds)->delete();
        Operation::query()->whereIn('id', $opIds)->where('status', 'waiting')->update(['status' => 'queued']);
    }
    // Activate the Rust-leg routes now so the Rust leg sees the exact same active route count
    // and fleet topology that the PHP leg saw before retiring the PHP-leg routes.
    $rustRouteIds = [
        $fixture['standalone']['rust']['route_id'],
        $fixture['standalone']['pred_rust']['route_id'],
        $fixture['clustered']['rust']['route_id'],
    ];
    DB::table('routes')->whereIn('id', $rustRouteIds)->where('status', 'pending')->update(['status' => 'active', 'sites_published' => true]);

    return;
}

if ($mode === 'cleanup') {
    $fixture = json_decode((string) file_get_contents($file), true, flags: JSON_THROW_ON_ERROR);
    DB::transaction(static function () use ($fixture, $switch): void {
        $projectIds = [$fixture['standalone']['project_id'], $fixture['clustered']['project_id']];
        $instanceIds = Instance::query()->whereIn('project_id', $projectIds)->pluck('id')->all();
        $instanceIds = array_unique([...$instanceIds, $fixture['standalone']['php']['instance_id'], $fixture['standalone']['rust']['instance_id']]);
        $opIds = Operation::query()->where('target_type', 'instance')->whereIn('target_id', $instanceIds)->pluck('id')->all();
        Schedule::query()->where('target_type', 'instance')->whereIn('target_id', $instanceIds)->delete();
        if ($opIds !== []) {
            DB::table('route_publication_holds')->whereIn('operation_id', $opIds)->delete();
            DB::table('route_withdrawal_holds')->whereIn('operation_id', $opIds)->delete();
            DB::table('rust_firewall_starts')->whereIn('operation_id', $opIds)->delete();
            DB::table('operation_engine_steps')->whereIn('operation_id', $opIds)->delete();
            Operation::query()->whereIn('id', $opIds)->delete();
        }
        if ($instanceIds !== []) {
            $removalIds = DB::table('instance_removals')->whereIn('requested_instance_id', $instanceIds)->whereIn('status', ['removing', 'failed'])->pluck('id')->all();
            if ($removalIds !== []) {
                DB::table('instance_removals')->whereIn('id', $removalIds)->where('status', 'removing')->update([
                    'status' => 'failed',
                    'failed_step' => DB::raw('current_step'),
                    'error_code' => 'proof.cleanup',
                ]);
                DB::table('instance_removal_members')->whereIn('instance_removal_id', $removalIds)->whereNull('abandoned_at')->update(['abandoned_at' => now()]);
                DB::table('instance_removals')->whereIn('id', $removalIds)->where('status', 'failed')->update([
                    'status' => 'abandoned',
                    'current_step' => null,
                    'failed_step' => null,
                    'error_code' => null,
                ]);
            }
            DB::table('database_execution_intents')->where('target_type', 'instance')->whereIn('target_id', $instanceIds)->delete();
            DB::table('processes')->whereIn('owner_type', ['instance', Instance::class])->whereIn('owner_id', $instanceIds)->delete();
            DB::table('database_connection_targets')->whereIn('instance_id', $instanceIds)->delete();
            $routeIds = DB::table('route_targets')->whereIn('instance_id', $instanceIds)->pluck('route_id')->unique()->all();
            $ownedConnIds = DB::table('database_connections')->whereIn('owner_instance_id', $instanceIds)->pluck('id')->all();
            if ($ownedConnIds !== []) {
                DB::table('database_users')->whereIn('database_connection_id', $ownedConnIds)->delete();
                DB::table('database_connection_targets')->whereIn('database_connection_id', $ownedConnIds)->delete();
                DB::table('database_connections')->whereIn('id', $ownedConnIds)->delete();
            }
            DB::table('instance_runtimes')->whereIn('instance_id', $instanceIds)->whereNotNull('clone_source_instance_id')->delete();
            DB::table('instance_runtimes')->whereIn('instance_id', $instanceIds)->delete();
            // Clear routes before deleting instances (setting active routes to pending first, then deleting instances cascades route_targets)
            if ($routeIds !== []) {
                DB::table('routes')->whereIn('id', $routeIds)->update(['status' => 'pending', 'sites_published' => false]);
            }
            DB::table('instances')->whereIn('id', $instanceIds)->delete();
            if ($routeIds !== []) {
                DB::table('routes')->whereIn('id', $routeIds)->delete();
            }
        }
        foreach ($fixture['database_servers'] as $serverId) {
            DB::table('database_servers')->where('id', $serverId)->delete();
        }
        if (($fixture['server_processes'] ?? []) !== []) {
            DB::table('processes')->whereIn('id', $fixture['server_processes'])->delete();
        }
        Project::query()->whereIn('id', $projectIds)->delete();
        $nodeIds = array_filter([
            $fixture['unauth_node_id'],
            $fixture['clustered']['router_node_id'],
            $fixture['clustered']['dev_node_id'],
        ]);
        if ($nodeIds !== []) {
            DB::table('node_access')->whereIn('consumer_node_id', $nodeIds)->orWhereIn('serving_node_id', $nodeIds)->delete();
            DB::table('node_roles')->whereIn('node_id', $nodeIds)->delete();
            Node::query()->whereIn('id', $nodeIds)->delete();
        }
        Cluster::query()->whereKey($fixture['clustered']['cluster_id'])->delete();
        $switch()->delete();
        if ($fixture['switch'] !== null) {
            DB::table('settings')->insert($fixture['switch']);
        }
    });

    return;
}

$fixture = DB::transaction(static function () use ($argv, $switch): array {
    $oldSetting = $switch()->first();
    if ($oldSetting === null) {
        DB::table('settings')->insert([
            'scope_type' => 'gateway', 'scope_id' => 0, 'key' => 'extension.conn.enabled',
            'value' => '1', 'is_secret' => false,
        ]);
    } else {
        $switch()->update(['value' => '1', 'is_secret' => false]);
    }

    $caller = Node::query()->where('wireguard_ip', $argv[3])->firstOrFail();
    $appDev = Node::query()->whereHas('roles', static fn ($q) => $q->where('role', 'app-dev')->where('status', 'active'))->firstOrFail();
    $nonce = bin2hex(random_bytes(4));

    // Unauthorized active peer
    $unauthNode = Node::withoutEvents(static fn () => Node::query()->create([
        'name' => 'proof-destroy-unauth-'.$nonce, 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'wireguard_ip' => '10.45.0.241', 'public_ssh_host' => '10.45.0.241', 'user' => 'orbit',
    ]));

    // Valkey server on app-dev for owned database drop parity (no PgSQL SSH needed)
    $valkeyProcId = DB::table('processes')->insertGetId([
        'owner_type' => Node::class, 'owner_id' => $appDev->id, 'name' => 'destroy-valkey-'.$nonce,
        'runtime' => 'docker', 'status' => 'active', 'desired_state' => 'running',
        'runtime_config' => json_encode(['image' => 'valkey/valkey:8'], JSON_THROW_ON_ERROR),
        'created_at' => now(), 'updated_at' => now(),
    ]);
    $valkeyServer = DatabaseServer::withoutEvents(static fn () => DatabaseServer::query()->create([
        'node_id' => $appDev->id, 'process_id' => $valkeyProcId, 'slug' => 'destroy-vk-'.$nonce, 'driver' => 'redis',
        'tag' => '8', 'port' => 6389, 'status' => 'active', 'root_password' => 'proof-vk-root-'.$nonce, 'default_open' => false,
    ]));

    // 1. Standalone project
    $saProject = Project::withoutEvents(static function () use ($nonce): Project {
        $p = new Project;
        $p->forceFill([
            'name' => 'Destroy SA '.$nonce, 'slug' => 'destroy-sa-'.$nonce, 'code' => 'DSA', 'type' => 'laravel-app',
            'php_version' => '8.5', 'root' => 'public', 'default_branch' => 'main',
            'repository_url' => 'https://github.com/example/destroy-sa-'.$nonce.'.git',
            'repository_identity' => 'github.com/example/destroy-sa-'.$nonce,
        ])->save();

        return $p;
    });
    $saDefault = Instance::withoutEvents(static fn () => Instance::query()->create([
        'project_id' => $saProject->id, 'node_id' => $appDev->id, 'name' => 'default',
        'source_layout' => 'checkout', 'checkout_path' => '/var/lib/incus/storage-pools/orbit-instances/containers/orbit-instances_destroy-sa-def-'.$nonce.'/rootfs/srv/workspace',
        'status' => 'active', 'branch' => 'main', 'starting_commit' => str_repeat('a', 40),
        'first_setup_pending' => false, 'selected_php_version' => '8.5', 'source_is_laravel' => true,
    ]));
    DB::table('instance_runtimes')->insert([
        'instance_id' => $saDefault->id, 'node_id' => $appDev->id, 'incus_project' => 'orbit-instances',
        'container_name' => 'instance-'.$saDefault->id, 'bridge_address' => '10.253.1.80', 't3_port' => null,
        'runtime_version' => 'proof-rt', 'agent_version' => 'proof-ag',
        'seed_commit' => str_repeat('a', 40), 'power_state' => 'running', 'container_server' => null,
        'created_at' => now(), 'updated_at' => now(),
    ]);

    // Non-container instance for instance.not_container refusal check
    $nonContainer = Instance::withoutEvents(static fn () => Instance::query()->create([
        'project_id' => $saProject->id, 'node_id' => $appDev->id, 'name' => 'plain-'.$nonce,
        'source_layout' => 'checkout', 'checkout_path' => '/home/orbit/sites/plain-'.$nonce,
        'status' => 'active', 'branch' => 'main', 'starting_commit' => str_repeat('a', 40),
        'first_setup_pending' => false,
    ]));

    $makeClone = static function (Project $project, Node $node, Instance $default, string $name, string $bridgeIp, int $t3Port, ?int $clusterId, ?DatabaseServer $valkey, bool $withPred, bool $activateRoute = true) use ($nonce): array {
        $clone = Instance::withoutEvents(static fn () => Instance::query()->create([
            'project_id' => $project->id, 'node_id' => $node->id, 'name' => $name,
            'source_layout' => 'checkout', 'checkout_path' => '/var/lib/incus/storage-pools/orbit-instances/containers/orbit-instances_tmp-'.$name.'-'.$nonce.'/rootfs/srv/workspace',
            'source_prepare_id' => (string) Str::uuid(), 'status' => 'active',
            'branch' => 'main', 'starting_commit' => str_repeat('b', 40), 'first_setup_pending' => false,
            'selected_php_version' => '8.5', 'source_is_laravel' => true,
        ]));
        $clone->update(['checkout_path' => '/var/lib/incus/storage-pools/orbit-instances/containers/orbit-instances_instance-'.$clone->id.'/rootfs/srv/workspace']);
        DB::table('instance_runtimes')->insert([
            'instance_id' => $clone->id, 'node_id' => $node->id, 'incus_project' => 'orbit-instances',
            'container_name' => 'instance-'.$clone->id, 'bridge_address' => $bridgeIp, 't3_port' => $t3Port,
            'runtime_version' => 'proof-rt', 'agent_version' => 'proof-ag',
            'clone_source_instance_id' => $default->id, 'power_state' => 'running', 'container_server' => 'conn',
            'created_at' => now(), 'updated_at' => now(),
        ]);
        $domain = $name.'.'.$project->slug.'.orbit';
        $route = Route::withoutEvents(static fn () => Route::query()->create([
            'kind' => 'app', 'project_id' => $project->id,
            'node_id' => $clusterId === null ? $node->id : null,
            'cluster_id' => $clusterId,
            'generation_basis_node_id' => $node->id,
            'domain' => $domain, 'publication' => 'private', 'provenance' => 'generated',
            'status' => 'pending', 'sites_published' => false,
        ]));
        DB::table('route_targets')->insert([
            'route_id' => $route->id, 'instance_id' => $clone->id, 'position' => 0,
            'created_at' => now(), 'updated_at' => now(),
        ]);
        if ($activateRoute) {
            DB::table('routes')->where('id', $route->id)->update(['status' => 'active', 'sites_published' => true]);
        }
        DB::table('processes')->insert([
            'owner_type' => 'instance', 'owner_id' => $clone->id, 'name' => 'horizon',
            'runtime' => 'container', 'status' => 'active', 'desired_state' => 'running',
            'runtime_config' => json_encode(['command' => 'php artisan horizon'], JSON_THROW_ON_ERROR),
            'created_at' => now(), 'updated_at' => now(),
        ]);
        if ($valkey !== null) {
            $vkConn = DatabaseConnection::withoutEvents(static fn () => DatabaseConnection::query()->create([
                'slug' => 'vk-'.$name.'-'.$nonce, 'driver' => 'redis', 'database_server_id' => $valkey->id,
                'node_id' => $node->id, 'owner_instance_id' => $clone->id,
                'host' => $node->wireguard_ip, 'port' => $valkey->port,
                'username' => 'vk_'.$clone->id.'_'.$nonce,
                'password' => Crypt::encryptString('proof-vk-pass-'.$clone->id),
            ]));
            DB::table('database_users')->insert([
                'database_connection_id' => $vkConn->id, 'username' => 'vk_'.$clone->id.'_'.$nonce,
                'password' => Crypt::encryptString('proof-vk-pass-'.$clone->id),
                'privileges' => '+@read +@write ~vk_'.$clone->id.':*',
                'created_at' => now(), 'updated_at' => now(),
            ]);
            DatabaseConnectionTarget::query()->create([
                'database_connection_id' => $vkConn->id, 'instance_id' => $clone->id,
                'role' => 'secondary', 'prefix' => 'REDIS',
            ]);
        }
        $predId = null;
        if ($withPred) {
            $pred = Operation::withoutEvents(static fn () => Operation::query()->create([
                'kind' => 'instance.complete', 'operation_version' => 1, 'child_versions' => [],
                'target_type' => 'instance', 'target_id' => $clone->id, 'node_id' => $node->id,
                'lock_key' => 'instance:'.$clone->id, 'status' => 'queued', 'sequence' => 1, 'attempts' => 0,
                'input' => ['instance_id' => $clone->id], 'state' => [],
            ]));
            $predId = $pred->id;
        }

        return ['instance_id' => $clone->id, 'route_id' => $route->id, 'domain' => $domain, 'pred_id' => $predId];
    };

    $saPhp = $makeClone($saProject, $appDev, $saDefault, 'sa-dest-php', '10.253.1.81', 3921, null, $valkeyServer, false, true);
    $saRust = $makeClone($saProject, $appDev, $saDefault, 'sa-dest-rust', '10.253.1.82', 3922, null, $valkeyServer, false, false);
    $saPredPhp = $makeClone($saProject, $appDev, $saDefault, 'sa-pred-php', '10.253.1.83', 3923, null, null, true, true);
    $saPredRust = $makeClone($saProject, $appDev, $saDefault, 'sa-pred-rust', '10.253.1.84', 3924, null, null, true, false);
    $saSwitchback = $makeClone($saProject, $appDev, $saDefault, 'sa-dest-sb', '10.253.1.85', 3925, null, null, false, true);

    // 2. Clustered project (router + clustered app-dev)
    $cluster = Cluster::withoutEvents(static fn () => Cluster::query()->create([
        'name' => 'destroy-cl-'.$nonce, 'slug' => 'destroy-cl-'.$nonce, 'state' => 'active', 'tld' => 'orbit',
    ]));
    $routerNode = Node::withoutEvents(static function () use ($nonce, $cluster, $appDev): Node {
        $n = new Node;
        $n->forceFill([
            'name' => 'destroy-router-'.$nonce, 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
            'wireguard_ip' => '10.45.0.223', 'lan_ip' => '192.0.2.31', 'public_ssh_host' => '10.45.0.223',
            'public_ssh_port' => 22, 'user' => 'orbit', 'cluster_id' => $cluster->id,
            'ssh_host_key_type' => $appDev->ssh_host_key_type, 'ssh_host_key' => $appDev->ssh_host_key,
        ])->save();

        return $n;
    });
    $clDevNode = Node::withoutEvents(static function () use ($nonce, $cluster, $appDev): Node {
        $n = new Node;
        $n->forceFill([
            'name' => 'destroy-cldev-'.$nonce, 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
            'wireguard_ip' => '10.45.0.224', 'lan_ip' => '192.0.2.32', 'public_ssh_host' => '10.45.0.224',
            'public_ssh_port' => 22, 'user' => 'orbit', 'cluster_id' => $cluster->id, 'tld' => 'orbit',
            'instance_bridge' => '10.253.93.0/24',
            'ssh_host_key_type' => $appDev->ssh_host_key_type, 'ssh_host_key' => $appDev->ssh_host_key,
        ])->save();

        return $n;
    });
    DB::table('node_roles')->insert([
        ['node_id' => $routerNode->id, 'cluster_id' => $cluster->id, 'role' => 'router', 'status' => 'active', 'created_at' => now(), 'updated_at' => now()],
        ['node_id' => $clDevNode->id, 'cluster_id' => null, 'role' => 'app-dev', 'status' => 'active', 'created_at' => now(), 'updated_at' => now()],
    ]);
    DB::table('node_access')->insert([
        'consumer_node_id' => $caller->id, 'serving_node_id' => $clDevNode->id, 'created_at' => now(), 'updated_at' => now(),
    ]);

    $clProject = Project::withoutEvents(static function () use ($nonce): Project {
        $p = new Project;
        $p->forceFill([
            'name' => 'Destroy CL '.$nonce, 'slug' => 'destroy-cl-'.$nonce, 'code' => 'DCL', 'type' => 'laravel-app',
            'php_version' => '8.5', 'root' => 'public', 'default_branch' => 'main',
            'repository_url' => 'https://github.com/example/destroy-cl-'.$nonce.'.git',
            'repository_identity' => 'github.com/example/destroy-cl-'.$nonce,
        ])->save();

        return $p;
    });
    $clDefault = Instance::withoutEvents(static fn () => Instance::query()->create([
        'project_id' => $clProject->id, 'node_id' => $clDevNode->id, 'name' => 'default',
        'source_layout' => 'checkout', 'checkout_path' => '/var/lib/incus/storage-pools/orbit-instances/containers/orbit-instances_destroy-cl-def-'.$nonce.'/rootfs/srv/workspace',
        'status' => 'active', 'branch' => 'main', 'starting_commit' => str_repeat('a', 40),
        'first_setup_pending' => false, 'selected_php_version' => '8.5', 'source_is_laravel' => true,
    ]));
    DB::table('instance_runtimes')->insert([
        'instance_id' => $clDefault->id, 'node_id' => $clDevNode->id, 'incus_project' => 'orbit-instances',
        'container_name' => 'instance-'.$clDefault->id, 'bridge_address' => '10.253.93.10', 't3_port' => null,
        'runtime_version' => 'proof-rt', 'agent_version' => 'proof-ag',
        'seed_commit' => str_repeat('a', 40), 'power_state' => 'running', 'container_server' => null,
        'created_at' => now(), 'updated_at' => now(),
    ]);

    $clPhp = $makeClone($clProject, $clDevNode, $clDefault, 'cl-dest-php', '10.253.93.21', 3931, $cluster->id, null, true, true);
    $clRust = $makeClone($clProject, $clDevNode, $clDefault, 'cl-dest-rust', '10.253.93.22', 3932, $cluster->id, null, true, false);
    // The start marker must protect the handoff even before the first attempt is counted.
    Operation::query()->whereKey([$clPhp['pred_id'], $clRust['pred_id']])->update([
        'status' => 'running', 'started_at' => now(),
        'state' => json_encode(['swamp_start' => ['workflow' => 'operation-instance-complete']], JSON_THROW_ON_ERROR),
    ]);

    return [
        'nonce' => $nonce,
        'switch' => $oldSetting === null ? null : (array) $oldSetting,
        'caller_node_id' => $caller->id,
        'unauth_node_id' => $unauthNode->id,
        'database_servers' => [$valkeyServer->id],
        'server_processes' => [$valkeyProcId],
        'standalone' => [
            'project_id' => $saProject->id,
            'project_slug' => $saProject->slug,
            'default_instance_id' => $saDefault->id,
            'non_container_instance_id' => $nonContainer->id,
            'php' => $saPhp,
            'rust' => $saRust,
            'pred_php' => $saPredPhp,
            'pred_rust' => $saPredRust,
            'switchback' => $saSwitchback,
        ],
        'clustered' => [
            'cluster_id' => $cluster->id,
            'router_node_id' => $routerNode->id,
            'dev_node_id' => $clDevNode->id,
            'project_id' => $clProject->id,
            'project_slug' => $clProject->slug,
            'php' => $clPhp,
            'rust' => $clRust,
        ],
    ];
});

file_put_contents($file, json_encode($fixture, JSON_THROW_ON_ERROR | JSON_PRETTY_PRINT));
