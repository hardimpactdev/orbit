<?php

declare(strict_types=1);

use App\Models\DatabaseConnection;
use App\Models\DatabaseServer;
use App\Models\Node;
use App\Models\Process;
use Illuminate\Contracts\Console\Kernel;

$gateway = $argv[1];
require $gateway.'/vendor/autoload.php';
$app = require $gateway.'/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

foreach (['127.0.0.1' => 'active', '127.0.0.2' => 'failed', '127.0.0.3' => 'active'] as $ip => $status) {
    $node = Node::withoutEvents(fn () => Node::query()->create([
        'name' => 'proof-'.str_replace('.', '-', $ip), 'status' => $status, 'platform' => 'linux',
        'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => $argv[2] === 'missing-host-key' ? null : 'fixture-host-key',
        'wireguard_ip' => $ip, 'public_ssh_host' => $ip, 'user' => 'orbit',
    ]));
    if ($ip === '127.0.0.1') {
        $node->roles()->create(['role' => 'gateway', 'status' => 'active']);
        $node->roles()->create(['role' => 'swamp', 'status' => 'active']);
        $gatewayNode = $node;
    }
}
foreach (['mysql' => 3307, 'pgsql' => 5433] as $driver => $port) {
    $process = Process::query()->create([
        'owner_type' => Node::class, 'owner_id' => $gatewayNode->id, 'name' => 'proof-'.$driver,
        'runtime' => 'docker', 'runtime_config' => [], 'status' => 'active', 'desired_state' => 'running',
    ]);
    $server = DatabaseServer::query()->create([
        'slug' => 'proof-'.$driver, 'driver' => $driver, 'node_id' => $gatewayNode->id,
        'tag' => 'test', 'port' => $port, 'status' => 'active', 'process_id' => $process->id,
        'root_password' => bin2hex(random_bytes(16)),
    ]);
    DatabaseConnection::query()->create([
        'slug' => 'shop-'.$driver, 'driver' => $driver, 'node_id' => $gatewayNode->id, 'host' => '127.0.0.1',
        'port' => $port, 'database' => 'shop', 'username' => 'shop_owner',
        'password' => bin2hex(random_bytes(16)), 'database_server_id' => $server->id,
    ]);
}

DatabaseServer::query()->create([
    'slug' => 'proof-valkey', 'driver' => 'redis', 'node_id' => $gatewayNode->id,
    'tag' => '8.1', 'port' => 6388, 'status' => 'active', 'default_open' => false,
    'root_password' => bin2hex(random_bytes(16)),
]);

DatabaseServer::query()->create([
    'slug' => 'proof-unused', 'driver' => 'redis', 'node_id' => $gatewayNode->id,
    'tag' => '8.1', 'port' => 6389, 'status' => 'active', 'default_open' => false,
    'root_password' => bin2hex(random_bytes(16)),
]);

DatabaseConnection::query()->create([
    'slug' => 'proof-external', 'driver' => 'pgsql', 'host' => 'legacy.orbit',
    'port' => 5432, 'database' => 'shop', 'username' => 'shop_owner',
    'password' => bin2hex(random_bytes(16)),
]);

echo "Database user seed ready\n";
