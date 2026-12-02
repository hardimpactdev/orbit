<?php

declare(strict_types=1);

use App\Domain\WebSocket\WebSocketCredentialManager;
use App\Infrastructure\Nodes\NodeAgentSshExecutor;
use App\Infrastructure\WebSocket\WebSocketDnsTarget;
use App\Infrastructure\WebSocket\WebSocketEnvironmentRenderer;
use App\Infrastructure\WebSocket\WebSocketServiceUnitRenderer;
use App\Models\DatabaseConnection;
use App\Models\Node;
use Illuminate\Contracts\Console\Kernel;

umask(0o077);
$source = $argv[1];
require $source.'/apps/gateway/vendor/autoload.php';
$app = require $source.'/apps/gateway/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
$input = json_decode(stream_get_contents(STDIN), true, flags: JSON_THROW_ON_ERROR);

$node = static function (string $name, string $address, string $fingerprint): Node {
    return Node::withoutEvents(static fn (): Node => Node::query()->create([
        'name' => $name, 'platform' => 'linux', 'architecture' => 'x86_64',
        'status' => 'active', 'wireguard_ip' => $address, 'public_ssh_host' => $address,
        'user' => 'orbit', 'ssh_host_fingerprint' => $fingerprint,
    ]));
};
$gateway = $node('gateway', '10.247.45.1', $input['gateway_fingerprint']);
$target = $node('app-dev', '10.247.45.2', $input['target_fingerprint']);
$target->forceFill(['agent_secret_hash' => $input['target_verifier']])->saveQuietly();
$gateway->roles()->create(['role' => 'gateway', 'status' => 'active']);
$gateway->roles()->create(['role' => 'websocket', 'status' => 'active']);
$target->roles()->create(['role' => 'app-dev', 'status' => 'active']);
DatabaseConnection::query()->create([
    'slug' => 'proof-queue', 'driver' => 'redis', 'node_id' => $gateway->id,
    'host' => '127.0.0.1', 'port' => 6379,
]);

$credentials = app(WebSocketCredentialManager::class)->ensure($gateway);
app(WebSocketDnsTarget::class)->markServing($gateway->id);
$reverb = '/home/orbit/reverb';
file_put_contents($reverb.'/.env', app(WebSocketEnvironmentRenderer::class)->render($credentials, 8790));
file_put_contents('/home/orbit/reverb.unit', app(WebSocketServiceUnitRenderer::class)->render($reverb, 'orbit', 'orbit', 8790));
$agent = app(NodeAgentSshExecutor::class)->configurationForRoot($target, null);
file_put_contents('/home/orbit/agent.toml', $agent['configuration']);
file_put_contents('/home/orbit/agent.unit', $agent['unit']);
echo json_encode(['node' => $target->id], JSON_THROW_ON_ERROR)."\n";
