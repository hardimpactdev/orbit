<?php
declare(strict_types=1);

use App\Models\Node;
use Illuminate\Contracts\Console\Kernel;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
if ($argv[1] === 'reconcile') {
    $app->call([new App\Jobs\Operations\ReconcileSwampOperations(), 'handle']);
    exit;
}
$create = static fn ($name, $ip) => Node::withoutEvents(static fn () => Node::query()->create([
    'name' => $name, 'wireguard_ip' => $ip, 'status' => 'active', 'platform' => 'linux',
    'architecture' => 'x86_64', 'public_ssh_host' => $ip, 'user' => 'orbit',
]));
$worker = $create('worker', '127.0.0.1');
$target = $create('target', '127.0.0.3');
foreach (['gateway', 'vpn', 'swamp'] as $role) {
    $worker->roles()->create(['role' => $role, 'status' => 'active']);
}
$update = trim(file_get_contents($argv[2].'/proof')) === 'update';
if ($update) {
    $worker->roles()->create(['role' => 'app-dev', 'status' => 'active']);
    $worker->forceFill(['settings' => ['apps' => ['path' => '/mnt/previous-apps'], 'instance_host' => true]])->saveQuietly();
}
$pin = explode(' ', trim(file_get_contents($argv[2].($update ? '/host.pub' : '/worker-host.pub'))));
$worker->forceFill([
    'ssh_host_key_type' => $pin[0],
    'ssh_host_key' => $pin[1],
    'ssh_host_fingerprint' => 'SHA256:'.rtrim(base64_encode(hash('sha256', base64_decode($pin[1], true), true)), '='),
])->saveQuietly();
assert($worker->id === 1 && $target->id === 2);
