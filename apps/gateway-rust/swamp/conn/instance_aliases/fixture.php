<?php

declare(strict_types=1);

use App\Jobs\Instances\RefreshDefaultAgentInstructions;
use App\Models\Cluster;
use App\Models\DatabaseConnection;
use App\Models\DatabaseConnectionTarget;
use App\Models\DatabaseServer;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Route;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\Crypt;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Str;
use Orbit\Extensions\Conn\Models\ConnEnvironment;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

$mode = $argv[1];
$file = $argv[2];

$switch = static fn () => DB::table('settings')->where('scope_type', 'gateway')->where('scope_id', 0)->where('key', 'extension.conn.enabled');

if ($mode === 'set-vpn') {
    $fixture = json_decode((string) file_get_contents($file), true, flags: JSON_THROW_ON_ERROR);
    $status = $argv[3];
    DB::table('node_roles')->where('id', $fixture['vpn_role_id'])->update(['status' => $status]);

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
        // Move our paused fixture operations out of waiting so they don't block the next leg's waiter_first check
        Operation::query()->whereIn('id', $opIds)->where('status', 'waiting')->update(['status' => 'queued']);
    }

    return;
}

if ($mode === 'cleanup') {
    $fixture = json_decode((string) file_get_contents($file), true, flags: JSON_THROW_ON_ERROR);
    DB::transaction(static function () use ($fixture, $switch): void {
        if ($fixture['vpn_role_id'] !== null && $fixture['vpn_role_status'] !== null) {
            DB::table('node_roles')->where('id', $fixture['vpn_role_id'])->update(['status' => $fixture['vpn_role_status']]);
        }

        $projectIds = [$fixture['standalone']['project_id'], $fixture['clustered']['project_id']];
        $instanceIds = Instance::query()->whereIn('project_id', $projectIds)->pluck('id')->all();

        $opIds = Operation::query()
            ->where('target_type', 'instance')
            ->whereIn('target_id', $instanceIds)
            ->pluck('id')
            ->all();
        if ($opIds !== []) {
            DB::table('route_publication_holds')->whereIn('operation_id', $opIds)->delete();
            DB::table('route_withdrawal_holds')->whereIn('operation_id', $opIds)->delete();
            DB::table('rust_firewall_starts')->whereIn('operation_id', $opIds)->delete();
            DB::table('operation_engine_steps')->whereIn('operation_id', $opIds)->delete();
            Operation::query()->whereIn('id', $opIds)->delete();
        }
        Operation::query()->whereKey($fixture['guard_operation'])->delete();

        if ($instanceIds !== []) {
            ConnEnvironment::query()->whereIn('instance_id', $instanceIds)->delete();
            DB::table('processes')->whereIn('owner_type', ['instance', Instance::class])->whereIn('owner_id', $instanceIds)->delete();
            DB::table('instance_environment_values')->whereIn('instance_id', $instanceIds)->delete();
            DB::table('database_connection_targets')->whereIn('instance_id', $instanceIds)->delete();
            $routeIds = DB::table('route_targets')->whereIn('instance_id', $instanceIds)->pluck('route_id')->unique()->all();
            DB::table('route_targets')->whereIn('instance_id', $instanceIds)->delete();
            if ($routeIds !== []) {
                Route::query()->whereIn('id', $routeIds)->delete();
            }
            $ownedConnIds = DB::table('database_connections')->whereIn('owner_instance_id', $instanceIds)->pluck('id')->all();
            if ($ownedConnIds !== []) {
                DB::table('database_execution_intents')->whereIn('database_connection_id', $ownedConnIds)->delete();
                DB::table('database_users')->whereIn('database_connection_id', $ownedConnIds)->delete();
                DB::table('database_connection_targets')->whereIn('database_connection_id', $ownedConnIds)->delete();
                DB::table('database_connections')->whereIn('id', $ownedConnIds)->delete();
            }
            DB::table('instance_runtimes')->whereIn('instance_id', $instanceIds)->whereNotNull('clone_source_instance_id')->delete();
            DB::table('instance_runtimes')->whereIn('instance_id', $instanceIds)->delete();
            Instance::query()->whereIn('id', $instanceIds)->delete();
        }

        foreach ($fixture['database_connections'] as $connId) {
            DB::table('database_execution_intents')->where('database_connection_id', $connId)->delete();
            DB::table('database_users')->whereIn('database_connection_id', [$connId])->delete();
            DB::table('database_connection_targets')->where('database_connection_id', $connId)->delete();
            DB::table('database_connections')->where('id', $connId)->delete();
        }
        foreach ($fixture['database_servers'] as $serverId) {
            DB::table('database_execution_intents')->where('database_server_id', $serverId)->delete();
            DB::table('database_servers')->where('id', $serverId)->delete();
        }
        if (($fixture['server_processes'] ?? []) !== []) {
            DB::table('processes')->whereIn('id', $fixture['server_processes'])->delete();
        }
        DB::table('project_environment_templates')->whereIn('project_id', $projectIds)->delete();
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

        DB::table('settings')->where('scope_type', 'gateway')->where('scope_id', 0)
            ->whereIn('key', ['ai_router.enabled', 'ai_router.node_id'])->delete();
        if ($fixture['old_model_settings'] !== []) {
            DB::table('settings')->insert($fixture['old_model_settings']);
        }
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
    $vpnRole = DB::table('node_roles')->where('role', 'vpn')->where('status', 'active')->orderBy('id')->first();
    $nonce = bin2hex(random_bytes(4));

    // Model router ready + guard present
    $modelSettings = DB::table('settings')->where('scope_type', 'gateway')->where('scope_id', 0)
        ->whereIn('key', ['ai_router.enabled', 'ai_router.node_id']);
    $oldModelSettings = $modelSettings->get()->map(static fn ($row): array => (array) $row)->all();
    $modelSettings->delete();
    foreach (['ai_router.enabled' => '1', 'ai_router.node_id' => (string) $appDev->id] as $key => $value) {
        DB::table('settings')->insert([
            'scope_type' => 'gateway', 'scope_id' => 0, 'key' => $key, 'value' => $value, 'is_secret' => false,
        ]);
    }
    $guard = Operation::withoutEvents(static fn () => Operation::query()->create([
        'kind' => 'ai_router.task_guard', 'target_type' => 'node', 'target_id' => $appDev->id, 'node_id' => $appDev->id,
        'status' => 'succeeded', 'sequence' => 1, 'attempts' => 1, 'input' => ['intent' => ['state' => 'present']],
    ]));

    // Unauthorized active peer (no node_access edges)
    $unauthNode = Node::withoutEvents(static fn () => Node::query()->create([
        'name' => 'proof-unauth-'.$nonce, 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'wireguard_ip' => '10.45.0.241', 'public_ssh_host' => '10.45.0.241', 'user' => 'orbit',
    ]));

    // Helper to create a source_resolved clone with an unpublished Route and terminal instance.create
    $makeCompleteClone = static function (Project $project, Node $node, Instance $default, string $name, string $bridgeIp, int $t3Port, ?int $clusterId) use ($caller, $nonce): array {
        $clone = Instance::withoutEvents(static fn () => Instance::query()->create([
            'project_id' => $project->id, 'node_id' => $node->id, 'name' => $name,
            'source_layout' => 'checkout', 'checkout_path' => '/var/lib/incus/storage-pools/orbit-instances/containers/orbit-instances_instance-tmp-'.$name.'/rootfs/srv/workspace',
            'source_prepare_id' => (string) Str::uuid(), 'status' => 'source_resolved',
            'starting_commit' => str_repeat('b', 40), 'first_setup_pending' => true,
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
            'domain' => $domain, 'provenance' => 'generated', 'publication' => 'private',
            'status' => 'pending', 'sites_published' => false,
        ]));
        DB::table('route_targets')->insert([
            'route_id' => $route->id, 'instance_id' => $clone->id, 'position' => 0,
            'created_at' => now(), 'updated_at' => now(),
        ]);
        $env = ConnEnvironment::query()->create([
            'environment_id' => 'env-comp-'.$nonce.'-'.$name, 'label' => $name, 'url' => 'https://'.$domain,
            'node_id' => $node->id, 'admin_session' => bin2hex(random_bytes(16)), 'admin_session_expires_at' => now()->addHour(),
            'registered_at' => now(),
        ]);
        $env->forceFill(['instance_id' => $clone->id])->save();
        $ssh = [
            'control_node_id' => $caller->id,
            'identity_file' => '/etc/orbit/swamp-role-worker/ssh-identity',
            'public_key' => 'ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIProofKeyOnly',
            'target' => [
                'name' => 'target', 'node_id' => $node->id, 'host' => $node->wireguard_ip,
                'user' => $node->user, 'port' => 22,
                'host_keys' => [$node->ssh_host_key_type.' '.$node->ssh_host_key],
            ],
        ];
        Operation::withoutEvents(static fn () => Operation::query()->create([
            'kind' => 'instance.create', 'operation_version' => 1, 'child_versions' => [],
            'target_type' => 'instance', 'target_id' => $clone->id, 'node_id' => $node->id,
            'triggered_by' => 'node:'.$caller->id, 'status' => 'succeeded', 'sequence' => 2, 'attempts' => 1,
            'input' => [
                'instance_id' => $clone->id, 'project_id' => $project->id, 'node_id' => $node->id,
                'name' => $clone->name, 'route_id' => $route->id, 'ssh_execution' => $ssh,
                'direct_provisioning' => [
                    'database' => null, 'server_database' => null, 'server_valkey' => null,
                    'container' => ['project' => 'orbit-instances', 'name' => 'instance-'.$clone->id, 'processes' => []],
                ],
            ],
            'state' => [], 'finished_at' => now(),
        ]));

        return ['instance_id' => $clone->id, 'route_id' => $route->id, 'name' => $name];
    };

    // 1. Standalone Laravel project with PgSQL + Valkey + shared DB attachment
    $saProject = Project::withoutEvents(static fn () => Project::query()->create([
        'name' => 'Alias SA '.$nonce, 'code' => 'ASA', 'slug' => 'alias-sa-'.$nonce,
        'type' => 'laravel-app', 'is_laravel' => true, 'php_version' => '8.5',
        'root' => 'public', 'default_branch' => 'main', 'repository_url' => 'https://github.com/example/alias-sa',
        'container_server' => 'conn', 'source_facts_captured_at' => now(),
    ]));
    $saDigest = RefreshDefaultAgentInstructions::wanted($saProject);
    $saDefault = Instance::withoutEvents(static fn () => Instance::query()->create([
        'project_id' => $saProject->id, 'node_id' => $appDev->id, 'name' => 'default',
        'source_layout' => 'checkout', 'checkout_path' => '/var/lib/incus/storage-pools/orbit-instances/containers/orbit-instances_proof-def-sa-'.$nonce.'/rootfs/srv/workspace',
        'status' => 'active', 'first_setup_pending' => false, 'selected_php_version' => '8.5', 'source_is_laravel' => true,
    ]));
    DB::table('instance_runtimes')->insert([
        'instance_id' => $saDefault->id, 'node_id' => $appDev->id, 'incus_project' => 'orbit-instances',
        'container_name' => 'proof-def-sa-'.$nonce, 'bridge_address' => '10.253.1.201',
        'runtime_version' => 'proof-rt', 'agent_version' => 'proof-ag',
        'power_state' => 'running', 'seed_commit' => str_repeat('a', 40),
        'seed_agent_digest' => $saDigest ?? 'proof-digest',
        'created_at' => now(), 'updated_at' => now(),
    ]);
    DB::table('project_environment_templates')->insert([
        'project_id' => $saProject->id,
        'source_path' => '.env.example',
        'source_commit' => str_repeat('a', 40),
        'checked_head' => str_repeat('a', 40),
        'entries' => json_encode([
            ['key' => 'APP_NAME', 'value' => 'AliasSA', 'removed' => false],
            ['key' => 'MAIL_MAILER', 'value' => 'log', 'removed' => false],
            ['key' => 'CUSTOM_PROOF', 'value' => 'yes', 'removed' => false],
        ], JSON_THROW_ON_ERROR),
        'created_at' => now(), 'updated_at' => now(),
    ]);
    DB::table('instance_environment_values')->insert([
        'instance_id' => $saDefault->id, 'env_key' => 'APP_KEY',
        'env_value' => Crypt::encryptString('base64:'.base64_encode(str_repeat('k', 32))),
        'created_at' => now(), 'updated_at' => now(),
    ]);

    $pgProcId = DB::table('processes')->insertGetId([
        'owner_type' => Node::class, 'owner_id' => $appDev->id, 'name' => 'db-pg-proof-'.$nonce,
        'runtime' => 'docker', 'runtime_config' => json_encode(['image' => 'postgres:17'], JSON_THROW_ON_ERROR),
        'desired_state' => 'running', 'status' => 'active', 'created_at' => now(), 'updated_at' => now(),
    ]);
    $vkProcId = DB::table('processes')->insertGetId([
        'owner_type' => Node::class, 'owner_id' => $appDev->id, 'name' => 'db-vk-proof-'.$nonce,
        'runtime' => 'docker', 'runtime_config' => json_encode(['image' => 'valkey/valkey:8'], JSON_THROW_ON_ERROR),
        'desired_state' => 'running', 'status' => 'active', 'created_at' => now(), 'updated_at' => now(),
    ]);
    $pgServer = DatabaseServer::query()->create([
        'slug' => 'pg-proof-'.$nonce, 'node_id' => $appDev->id, 'process_id' => $pgProcId, 'driver' => 'pgsql', 'tag' => '17',
        'port' => 5432, 'root_password' => Crypt::encryptString('root-secret-'.$nonce), 'status' => 'active',
    ]);
    $vkServer = DatabaseServer::query()->create([
        'slug' => 'vk-proof-'.$nonce, 'node_id' => $appDev->id, 'process_id' => $vkProcId, 'driver' => 'redis', 'tag' => '8',
        'port' => 6379, 'root_password' => Crypt::encryptString('vk-root-'.$nonce), 'status' => 'active',
    ]);
    $pgConn = DatabaseConnection::query()->create([
        'slug' => 'pg-def-'.$nonce, 'driver' => 'pgsql', 'node_id' => $appDev->id,
        'database_server_id' => $pgServer->id, 'owner_instance_id' => $saDefault->id,
        'host' => $appDev->wireguard_ip, 'port' => 5432, 'database' => 'app_def_'.$nonce,
        'username' => 'app_owner_'.$nonce, 'password' => Crypt::encryptString('db-pass-'.$nonce),
    ]);
    $vkConn = DatabaseConnection::query()->create([
        'slug' => 'vk-def-'.$nonce, 'driver' => 'redis', 'node_id' => $appDev->id,
        'database_server_id' => $vkServer->id, 'owner_instance_id' => $saDefault->id,
        'host' => $appDev->wireguard_ip, 'port' => 6379, 'database' => '0',
        'username' => 'vk_owner_'.$nonce, 'password' => Crypt::encryptString('vk-pass-'.$nonce),
    ]);
    DB::table('database_users')->insert([
        'database_connection_id' => $vkConn->id, 'username' => $vkConn->username,
        'privileges' => '+@read +@write ~app_'.$nonce.':*',
        'created_at' => now(), 'updated_at' => now(),
    ]);
    $sharedConn = DatabaseConnection::query()->create([
        'slug' => 'pg-shared-'.$nonce, 'driver' => 'pgsql', 'node_id' => $appDev->id,
        'database_server_id' => $pgServer->id, 'host' => $appDev->wireguard_ip, 'port' => 5432,
        'database' => 'shared_'.$nonce, 'username' => 'shared_user', 'password' => Crypt::encryptString('shared-pass-'.$nonce),
    ]);
    DatabaseConnectionTarget::query()->create(['instance_id' => $saDefault->id, 'database_connection_id' => $pgConn->id, 'prefix' => 'DB', 'network' => 'wireguard', 'shared' => false]);
    DatabaseConnectionTarget::query()->create(['instance_id' => $saDefault->id, 'database_connection_id' => $vkConn->id, 'prefix' => 'REDIS', 'network' => 'wireguard', 'shared' => false]);
    DatabaseConnectionTarget::query()->create(['instance_id' => $saDefault->id, 'database_connection_id' => $sharedConn->id, 'prefix' => 'ANALYTICS', 'network' => 'wireguard', 'shared' => true]);

    $saComplete = [
        'php' => $makeCompleteClone($saProject, $appDev, $saDefault, 'sa-comp-php', '10.253.1.202', 3951, null),
        'rust' => $makeCompleteClone($saProject, $appDev, $saDefault, 'sa-comp-rust', '10.253.1.203', 3952, null),
    ];

    // 2. Clustered topology (active cluster + router + app-dev with LAN IPs)
    $cluster = Cluster::query()->create(['name' => 'proof-cluster-'.$nonce, 'state' => 'active', 'tld' => 'orbit']);
    $routerNode = Node::withoutEvents(static function () use ($nonce, $cluster, $appDev): Node {
        $n = new Node;
        $n->forceFill([
            'name' => 'proof-router-'.$nonce, 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
            'wireguard_ip' => '10.45.0.221', 'lan_ip' => '192.0.2.21', 'public_ssh_host' => '10.45.0.221', 'user' => 'orbit',
            'cluster_id' => $cluster->id, 'ssh_host_key_type' => $appDev->ssh_host_key_type, 'ssh_host_key' => $appDev->ssh_host_key,
        ])->save();

        return $n;
    });
    $clDevNode = Node::withoutEvents(static function () use ($nonce, $cluster, $appDev): Node {
        $n = new Node;
        $n->forceFill([
            'name' => 'proof-cldev-'.$nonce, 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
            'wireguard_ip' => '10.45.0.222', 'lan_ip' => '192.0.2.22', 'public_ssh_host' => '10.45.0.222', 'user' => 'orbit',
            'instance_bridge' => '10.253.92.0/24', 'cluster_id' => $cluster->id,
            'ssh_host_key_type' => $appDev->ssh_host_key_type, 'ssh_host_key' => $appDev->ssh_host_key,
        ])->save();

        return $n;
    });
    DB::table('node_roles')->insert([
        ['node_id' => $routerNode->id, 'cluster_id' => $cluster->id, 'role' => 'router', 'status' => 'active', 'created_at' => now(), 'updated_at' => now()],
        ['node_id' => $clDevNode->id, 'cluster_id' => null, 'role' => 'app-dev', 'status' => 'active', 'created_at' => now(), 'updated_at' => now()],
    ]);

    $clProject = Project::withoutEvents(static fn () => Project::query()->create([
        'name' => 'Alias CL '.$nonce, 'code' => 'ACL', 'slug' => 'alias-cl-'.$nonce,
        'type' => 'laravel-app', 'is_laravel' => true, 'php_version' => '8.5',
        'root' => 'public', 'default_branch' => 'main', 'repository_url' => 'https://github.com/example/alias-cl',
        'container_server' => 'conn', 'source_facts_captured_at' => now(),
    ]));
    $clDigest = RefreshDefaultAgentInstructions::wanted($clProject);
    $clDefault = Instance::withoutEvents(static fn () => Instance::query()->create([
        'project_id' => $clProject->id, 'node_id' => $clDevNode->id, 'name' => 'default',
        'source_layout' => 'checkout', 'checkout_path' => '/var/lib/incus/storage-pools/orbit-instances/containers/orbit-instances_proof-def-cl-'.$nonce.'/rootfs/srv/workspace',
        'status' => 'active', 'first_setup_pending' => false, 'selected_php_version' => '8.5', 'source_is_laravel' => true,
    ]));
    DB::table('instance_runtimes')->insert([
        'instance_id' => $clDefault->id, 'node_id' => $clDevNode->id, 'incus_project' => 'orbit-instances',
        'container_name' => 'proof-def-cl-'.$nonce, 'bridge_address' => '10.253.92.201',
        'runtime_version' => 'proof-rt', 'agent_version' => 'proof-ag',
        'power_state' => 'running', 'seed_commit' => str_repeat('c', 40),
        'seed_agent_digest' => $clDigest ?? 'proof-digest',
        'created_at' => now(), 'updated_at' => now(),
    ]);
    DB::table('instance_environment_values')->insert([
        'instance_id' => $clDefault->id, 'env_key' => 'APP_KEY',
        'env_value' => Crypt::encryptString('base64:'.base64_encode(str_repeat('m', 32))),
        'created_at' => now(), 'updated_at' => now(),
    ]);

    $clCompleteVpn = [
        'php' => $makeCompleteClone($clProject, $clDevNode, $clDefault, 'cl-vpn-comp-php', '10.253.92.202', 3951, $cluster->id),
        'rust' => $makeCompleteClone($clProject, $clDevNode, $clDefault, 'cl-vpn-comp-rust', '10.253.92.203', 3952, $cluster->id),
    ];
    $clCompleteNoVpn = [
        'php' => $makeCompleteClone($clProject, $clDevNode, $clDefault, 'cl-novpn-comp-php', '10.253.92.204', 3953, $cluster->id),
        'rust' => $makeCompleteClone($clProject, $clDevNode, $clDefault, 'cl-novpn-comp-rust', '10.253.92.205', 3954, $cluster->id),
    ];

    return [
        'nonce' => $nonce,
        'caller_id' => $caller->id,
        'unauth_node_id' => $unauthNode->id,
        'unauth_ip' => '10.45.0.241',
        'unknown_ip' => '10.45.0.242',
        'vpn_role_id' => $vpnRole?->id,
        'vpn_role_status' => $vpnRole?->status,
        'switch' => $oldSetting ? (array) $oldSetting : null,
        'old_model_settings' => $oldModelSettings,
        'guard_operation' => $guard->id,
        'database_servers' => [$pgServer->id, $vkServer->id],
        'server_processes' => [$pgProcId, $vkProcId],
        'database_connections' => [$pgConn->id, $vkConn->id, $sharedConn->id],
        'standalone' => [
            'project_id' => $saProject->id,
            'project_slug' => $saProject->slug,
            'default_node_id' => $appDev->id,
            'complete' => $saComplete,
        ],
        'clustered' => [
            'cluster_id' => $cluster->id,
            'router_node_id' => $routerNode->id,
            'dev_node_id' => $clDevNode->id,
            'project_id' => $clProject->id,
            'project_slug' => $clProject->slug,
            'complete_vpn' => $clCompleteVpn,
            'complete_novpn' => $clCompleteNoVpn,
        ],
    ];
});

file_put_contents($file, json_encode($fixture, JSON_THROW_ON_ERROR), LOCK_EX);
