<?php

declare(strict_types=1);

use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\Operation;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

[$script, $base, $action] = $argv;
if (preg_match('~\A/home/orbit/mig-complete-worker-[a-f0-9]{24}\z~', $base) !== 1
    || realpath($base.'/gateway.sqlite') !== $base.'/gateway.sqlite'
    || getenv('DB_DATABASE') !== $base.'/gateway.sqlite') {
    exit(2);
}
require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
if (DB::connection()->getDatabaseName() !== $base.'/gateway.sqlite') {
    exit(2);
}

if ($action === 'seed') {
    [$hostType, $hostKey] = explode(' ', trim(file_get_contents($base.'/host.pub')), 3);
    $target = (int) trim(file_get_contents($base.'/high-id'));
    if ($hostType !== 'ssh-ed25519' || $target < 1100000000 || $target > 1636870910 || DB::table('nodes')->exists()) {
        exit(2);
    }

    foreach ([[1, 'gateway', '127.0.0.1'], [2, 'app-dev', '127.0.0.2']] as [$id, $role, $address]) {
        DB::table('nodes')->insert(['id' => $id, 'name' => 'complete-proof-'.$role, 'status' => 'active',
            'platform' => 'linux', 'architecture' => 'x86_64', 'wireguard_ip' => $address, 'public_ssh_host' => $address,
            'user' => 'orbit', 'ssh_host_key_type' => $hostType, 'ssh_host_key' => $hostKey,
            'instance_bridge' => $id === 2 ? '10.253.1.0/24' : null,
            'settings' => json_encode(['apps' => ['path' => '/home/orbit/apps']], JSON_THROW_ON_ERROR)]);
        DB::table('node_roles')->insert(['node_id' => $id, 'role' => $role, 'status' => 'active']);
    }
    DB::table('node_roles')->insert(['node_id' => 1, 'role' => 'swamp', 'status' => 'active']);

    // The existing app-dev guest uses the first bridge address. Record that allocation in the fixture DB only.
    DB::table('projects')->insert(['id' => 1, 'name' => 'Occupied bridge address', 'slug' => 'occupied-address',
        'code' => 'OCC', 'type' => 'generic']);
    DB::table('instances')->insert(['id' => 2, 'project_id' => 1, 'node_id' => 2, 'name' => 'occupied-address',
        'status' => 'active', 'checkout_path' => '/unavailable']);
    DB::table('instance_runtimes')->insert(['instance_id' => 2, 'node_id' => 2, 'incus_project' => 'orbit-instances',
        'container_name' => 'instance-2', 'bridge_address' => '10.253.1.2', 'power_state' => 'running',
        'runtime_version' => 'occupied', 'agent_version' => 'occupied']);
    DB::table('sqlite_sequence')->where('name', 'instances')->update(['seq' => $target - 1]);
    exit;
}

if ($action === 'settle') {
    $app->call([new ReconcileSwampOperations, 'handle']);
    exit;
}

if ($action === 'state') {
    $operation = Operation::query()->findOrFail((int) $argv[3]);
    echo json_encode(['status' => $operation->status->value, 'error_code' => $operation->error_code,
        'run_id' => $operation->state['swamp_run_id'] ?? null, 'failed_step' => $operation->failed_step], JSON_THROW_ON_ERROR);
    exit;
}

exit(2);
