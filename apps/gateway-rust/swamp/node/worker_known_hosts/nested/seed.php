<?php

declare(strict_types=1);

use App\Domain\WireGuard\VpnSettings;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\Node;
use Illuminate\Contracts\Console\Kernel;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
if ($argv[1] === 'reconcile') {
    $app->call([new ReconcileSwampOperations, 'handle']);
    exit;
}
if ($argv[1] === 'compare-agent-verifier') {
    $expected = hash('sha256', stream_get_contents(STDIN));
    exit(hash_equals(Node::findOrFail(1)->agent_secret_hash ?? '', $expected) ? 0 : 1);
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
$proof = trim(file_get_contents($argv[2].'/proof'));
if ($proof === 'ssh_access_converge') {
    $create('inactive-fixture', '127.0.0.8')->forceFill(['status' => 'provisioning'])->saveQuietly();
}
$update = $proof === 'update';
if ($update) {
    $worker->roles()->create(['role' => 'app-dev', 'status' => 'active']);
    $worker->forceFill(['settings' => ['apps' => ['path' => '/mnt/previous-apps'], 'instance_host' => true]])->saveQuietly();
}
$pin = explode(' ', trim(file_get_contents($argv[2].($update || in_array($proof, ['remove', 'ssh_access_converge', 'agent_rekey', 'converge'], true) ? '/host.pub' : '/worker-host.pub'))));
$worker->forceFill([
    'ssh_host_key_type' => $pin[0],
    'ssh_host_key' => $pin[1],
    'ssh_host_fingerprint' => 'SHA256:'.rtrim(base64_encode(hash('sha256', base64_decode($pin[1], true), true)), '='),
])->saveQuietly();
assert($worker->id === 1 && $target->id === 2);

if ($proof === 'remove') {
    require "$argv[2]/hub.php";
}

if ($proof === 'add') {
    $target->deleteQuietly();
    app(VpnSettings::class)->configure('127.0.0.0/24');
}

if ($proof === 'base_inventory') {
    $target->deleteQuietly();
    $pin = explode(' ', trim(file_get_contents($argv[2].'/host.pub')));
    $services = Node::withoutEvents(static fn () => Node::query()->forceCreate([
        'id' => 17, 'name' => 'services-fixture', 'wireguard_ip' => '127.0.0.3', 'status' => 'active',
        'platform' => 'linux', 'architecture' => 'x86_64', 'public_ssh_host' => '127.0.0.3', 'user' => 'orbit',
        'ssh_host_key_type' => $pin[0], 'ssh_host_key' => $pin[1],
        'ssh_host_fingerprint' => 'SHA256:'.rtrim(base64_encode(hash('sha256', base64_decode($pin[1], true), true)), '='),
        'agent_secret_hash' => hash_file('sha256', $argv[2].'/fact-token'),
    ]));
    $worker->accessibleNodes()->attach($services);
}

if (in_array($proof, ['agent_rekey', 'converge'], true)) {
    $worker->forceFill(['agent_secret_hash' => hash_file('sha256', $argv[2].'/old-secret')])->saveQuietly();
}

if ($proof === 'converge') {
    // CI runners carry the managed CLI pin even when convergence selects only the base.
    $worker->roles()->create(['role' => 'ci-runner', 'status' => 'active']);
}
