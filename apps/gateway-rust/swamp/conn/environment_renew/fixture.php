<?php

declare(strict_types=1);

use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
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

if ($mode === 'cleanup') {
    $fixture = json_decode((string) file_get_contents($file), true, flags: JSON_THROW_ON_ERROR);
    DB::transaction(static function () use ($fixture, $switch): void {
        $envIds = $fixture['env_db_ids'];
        $instanceIds = $fixture['instance_ids'];
        $opIds = Operation::query()->where('target_type', 'conn_environment')->whereIn('target_id', $envIds)->pluck('id')->all();
        if ($opIds !== []) {
            DB::table('rust_firewall_starts')->whereIn('operation_id', $opIds)->delete();
            DB::table('operation_engine_steps')->whereIn('operation_id', $opIds)->delete();
            Operation::query()->whereIn('id', $opIds)->delete();
        }
        DB::table('conn_environments')->whereIn('id', $envIds)->delete();
        DB::table('instance_runtimes')->whereIn('instance_id', $instanceIds)->whereNotNull('clone_source_instance_id')->delete();
        DB::table('instance_runtimes')->whereIn('instance_id', $instanceIds)->delete();
        DB::table('instances')->whereIn('id', $instanceIds)->delete();
        Project::query()->whereKey($fixture['project_id'])->delete();
        if (($fixture['unauth_node_id'] ?? null) !== null) {
            DB::table('node_access')->where('consumer_node_id', $fixture['unauth_node_id'])->orWhere('serving_node_id', $fixture['unauth_node_id'])->delete();
            DB::table('node_roles')->where('node_id', $fixture['unauth_node_id'])->delete();
            Node::query()->whereKey($fixture['unauth_node_id'])->delete();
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
    $nonce = bin2hex(random_bytes(4));

    $unauthNode = Node::withoutEvents(static fn () => Node::query()->create([
        'name' => 'proof-renew-unauth-'.$nonce, 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'wireguard_ip' => '10.45.0.241', 'public_ssh_host' => '10.45.0.241', 'user' => 'orbit',
    ]));

    $project = Project::withoutEvents(static function () use ($nonce): Project {
        $p = new Project;
        $p->forceFill([
            'name' => 'Renew Proof '.$nonce, 'slug' => 'renew-proof-'.$nonce, 'code' => 'RNP', 'type' => 'laravel-app',
            'php_version' => '8.5', 'root' => 'public', 'default_branch' => 'main',
            'repository_url' => 'https://github.com/example/renew-proof-'.$nonce.'.git',
            'repository_identity' => 'github.com/example/renew-proof-'.$nonce,
        ])->save();

        return $p;
    });

    $default = Instance::withoutEvents(static fn () => Instance::query()->create([
        'project_id' => $project->id, 'node_id' => $appDev->id, 'name' => 'default',
        'source_layout' => 'checkout', 'checkout_path' => '/var/lib/incus/storage-pools/orbit-instances/containers/orbit-instances_renew-def-'.$nonce.'/rootfs/srv/workspace',
        'status' => 'active', 'branch' => 'main', 'starting_commit' => str_repeat('a', 40),
        'first_setup_pending' => false, 'selected_php_version' => '8.5', 'source_is_laravel' => true,
    ]));
    DB::table('instance_runtimes')->insert([
        'instance_id' => $default->id, 'node_id' => $appDev->id, 'incus_project' => 'orbit-instances',
        'container_name' => 'instance-'.$default->id, 'bridge_address' => '10.253.1.90', 't3_port' => null,
        'runtime_version' => 'proof-rt', 'agent_version' => 'proof-ag',
        'seed_commit' => str_repeat('a', 40), 'power_state' => 'running', 'container_server' => null,
        'created_at' => now(), 'updated_at' => now(),
    ]);

    $instanceIds = [$default->id];
    $envDbIds = [];

    $makeCloneEnv = static function (string $name, string $bridgeIp, int $t3Port, string $server, string $status = 'active') use ($project, $appDev, $default, $nonce, &$instanceIds, &$envDbIds): array {
        $inst = Instance::withoutEvents(static fn () => Instance::query()->create([
            'project_id' => $project->id, 'node_id' => $appDev->id, 'name' => $name,
            'source_layout' => 'checkout', 'checkout_path' => '/var/lib/incus/storage-pools/orbit-instances/containers/orbit-instances_tmp-'.$name.'-'.$nonce.'/rootfs/srv/workspace',
            'source_prepare_id' => (string) Str::uuid(), 'status' => $status,
            'branch' => 'main', 'starting_commit' => str_repeat('b', 40), 'first_setup_pending' => false,
            'selected_php_version' => '8.5', 'source_is_laravel' => true,
        ]));
        $inst->update(['checkout_path' => '/var/lib/incus/storage-pools/orbit-instances/containers/orbit-instances_instance-'.$inst->id.'/rootfs/srv/workspace']);
        $instanceIds[] = $inst->id;
        DB::table('instance_runtimes')->insert([
            'instance_id' => $inst->id, 'node_id' => $appDev->id, 'incus_project' => 'orbit-instances',
            'container_name' => 'instance-'.$inst->id, 'bridge_address' => $bridgeIp, 't3_port' => $t3Port,
            'runtime_version' => 'proof-rt', 'agent_version' => 'proof-ag',
            'clone_source_instance_id' => $default->id, 'power_state' => 'running', 'container_server' => $server,
            'created_at' => now(), 'updated_at' => now(),
        ]);
        $envUuid = 'env-'.$name.'-'.$nonce;
        $envId = DB::table('conn_environments')->insertGetId([
            'environment_id' => $envUuid, 'label' => $name.'.'.$project->slug,
            'url' => 'https://'.$appDev->wireguard_ip.':'.$t3Port,
            'node_id' => $appDev->id, 'instance_id' => $inst->id,
            'server_version' => '0.1.0',
            'admin_session' => Crypt::encryptString('proof-admin-'.$name.'-'.$nonce),
            'admin_session_expires_at' => now()->addDays(7),
            'registered_at' => now(), 'cleanup_version' => 1, 'cleanup_completed_version' => 1,
            'created_at' => now(), 'updated_at' => now(),
        ]);
        $envDbIds[] = $envId;

        return ['env_db_id' => $envId, 'environment_id' => $envUuid, 'instance_id' => $inst->id];
    };

    $phpHttp = $makeCloneEnv('rn-http-php', '10.253.1.91', 3941, 'conn');
    $rustHttp = $makeCloneEnv('rn-http-rust', '10.253.1.92', 3942, 'conn');
    $phpMcp = $makeCloneEnv('rn-mcp-php', '10.253.1.93', 3943, 't3');
    $rustMcp = $makeCloneEnv('rn-mcp-rust', '10.253.1.94', 3944, 't3');
    $switchback = $makeCloneEnv('rn-sb', '10.253.1.95', 3945, 'conn');
    $inactive = $makeCloneEnv('rn-inactive', '10.253.1.96', 3946, 'conn', 'reserved');

    $hostEnvUuid = 'env-host-'.$nonce;
    $hostEnvId = DB::table('conn_environments')->insertGetId([
        'environment_id' => $hostEnvUuid, 'label' => 'host-'.$nonce,
        'url' => 'https://'.$appDev->wireguard_ip.':3773',
        'node_id' => $appDev->id, 'instance_id' => null,
        'server_version' => '0.1.0',
        'admin_session' => Crypt::encryptString('proof-admin-host-'.$nonce),
        'admin_session_expires_at' => now()->addDays(7),
        'registered_at' => now(), 'cleanup_version' => 1, 'cleanup_completed_version' => 1,
        'created_at' => now(), 'updated_at' => now(),
    ]);
    $envDbIds[] = $hostEnvId;

    return [
        'nonce' => $nonce,
        'switch' => $oldSetting === null ? null : (array) $oldSetting,
        'caller_node_id' => $caller->id,
        'unauth_node_id' => $unauthNode->id,
        'project_id' => $project->id,
        'instance_ids' => $instanceIds,
        'env_db_ids' => $envDbIds,
        'php_http' => $phpHttp,
        'rust_http' => $rustHttp,
        'php_mcp' => $phpMcp,
        'rust_mcp' => $rustMcp,
        'switchback' => $switchback,
        'inactive' => $inactive,
        'host_env' => ['env_db_id' => $hostEnvId, 'environment_id' => $hostEnvUuid],
    ];
});

file_put_contents($file, json_encode($fixture, JSON_PRETTY_PRINT | JSON_THROW_ON_ERROR));
