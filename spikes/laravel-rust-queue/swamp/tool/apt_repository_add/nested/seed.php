<?php

declare(strict_types=1);

use App\Models\AptRepository;
use App\Models\Cluster;
use App\Models\Node;
use Illuminate\Contracts\Console\Kernel;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
[$script, $action, $base] = $argv;
if ($action === 'reconcile') {
    $app->call([new App\Jobs\Operations\ReconcileSwampOperations(), 'handle']);
    exit;
}
$config = json_decode(file_get_contents("$base/config.json"), true, flags: JSON_THROW_ON_ERROR);
$cluster = Cluster::query()->create(['name' => 'proof']);
$node = Node::withoutEvents(static fn () => Node::query()->create([
    'name' => 'proof', 'wireguard_ip' => '127.0.0.1', 'status' => 'active', 'platform' => 'linux',
    'architecture' => 'x86_64', 'public_ssh_host' => '127.0.0.1', 'user' => 'orbit',
    'cluster_id' => $cluster->id,
]));
foreach (['gateway', 'swamp', $config['case'] === 'cluster.router_set' ? 'app-dev' : 'vpn'] as $role) {
    $node->roles()->create(['role' => $role, 'status' => 'active']);
}
$pin = explode(' ', trim(file_get_contents("$base/host.pub")));
$node->forceFill([
    'ssh_host_key_type' => $pin[0],
    'ssh_host_key' => $pin[1],
    'ssh_host_fingerprint' => 'SHA256:'.rtrim(base64_encode(hash('sha256', base64_decode($pin[1], true), true)), '='),
])->saveQuietly();
if ($node->id !== $config['node_id'] || $cluster->id !== $config['cluster_id']) {
    throw new RuntimeException('Unexpected fixture IDs.');
}
if ($config['case'] === 'tool.apt_repository_remove') {
    $repository = AptRepository::query()->create([
        'node_id' => $node->id, 'name' => $config['name'],
        'definition' => ['name' => $config['name'], ...$config['definition']], 'status' => 'ready',
    ]);
    if ($repository->id !== $config['repository_id']) {
        throw new RuntimeException('Unexpected fixture repository ID.');
    }
}
