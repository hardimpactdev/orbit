<?php

declare(strict_types=1);

use App\Domain\WebSocket\WebSocketAppIssuer;
use App\Domain\WebSocket\WebSocketRegistry;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Infrastructure\WebSocket\NativeWebSocketCredentialManager;
use App\Infrastructure\WebSocket\WebSocketDnsTarget;
use App\Models\DatabaseConnection;
use App\Models\Node;
use App\Models\WebSocketApp;
use Illuminate\Contracts\Console\Kernel;

require getcwd().'/vendor/autoload.php';
$app = require getcwd().'/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

$d = $argv[2];
$registry = app(WebSocketRegistry::class);
switch ($argv[1]) {
    case 'seed':
        $node = static fn (string $name, string $address): Node => Node::withoutEvents(fn (): Node => Node::query()->create([
            'name' => $name, 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
            'wireguard_ip' => $address, 'public_ssh_host' => $address, 'user' => 'orbit',
        ]));
        $gateway = $node('sync-gateway', '10.232.0.1');
        $gateway->roles()->create(['role' => 'gateway', 'status' => 'active']);
        $peer = $node('sync-reverb', '10.232.0.2');
        $peer->roles()->create(['role' => 'websocket', 'status' => 'active']);
        $peer->accessibleNodes()->attach($gateway->id);
        app(WebSocketDnsTarget::class)->markServing($peer->id);
        DatabaseConnection::query()->create(['slug' => 'fixture', 'driver' => 'redis', 'host' => '127.0.0.1', 'port' => 16379]);
        $runtime = app(NativeWebSocketCredentialManager::class)->ensure($peer);
        $fixture = app(WebSocketAppIssuer::class)->issue(basename($d));
        file_put_contents("$d/app.json", json_encode([
            'app_id' => $fixture->app_id, 'key' => $fixture->key, 'secret' => $fixture->secret,
            'runtime' => $runtime->processId, 'token' => $runtime->registryToken, 'reverb_app_key' => $runtime->laravelAppKey,
            'actor' => $peer->id, 'gateway' => $gateway->id,
        ], JSON_THROW_ON_ERROR));
        file_put_contents("$d/nats-seed", NatsCredentials::newSeed());
        break;
    case 'bus':
        echo str_replace('/var/lib/nats', "$d/nats", GatewayBus::config());
        break;
    case 'remove':
        $version = $registry->write(function () use ($d, $registry): array {
            $fixture = WebSocketApp::query()->where('name', basename($d))->first();
            if ($fixture === null) {
                return $registry->version();
            }
            if ($fixture->targets()->exists()) {
                throw new RuntimeException('Unexpected fixture app attachment');
            }
            $fixture->delete();

            return $registry->advance();
        });
        if (WebSocketApp::query()->pluck('name')->all() !== [WebSocketApp::GatewayName]) {
            throw new RuntimeException('Fixture registry app baseline differs');
        }
        echo $version['revision'];
        break;
    default:
        exit(2);
}
