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
        $gateway = $node('destroy-gateway', '10.232.0.1');
        $gateway->roles()->create(['role' => 'gateway', 'status' => 'active']);
        $peer = $node('destroy-reverb', '10.232.0.2');
        $peer->roles()->create(['role' => 'websocket', 'status' => 'active']);
        $peer->accessibleNodes()->attach($gateway->id);
        app(WebSocketDnsTarget::class)->markServing($peer->id);
        DatabaseConnection::query()->create(['slug' => 'fixture', 'driver' => 'redis', 'host' => '127.0.0.1', 'port' => 16379]);
        $runtime = app(NativeWebSocketCredentialManager::class)->ensure($peer);
        $apps = [];
        foreach (['target', 'control'] as $role) {
            $app = app(WebSocketAppIssuer::class)->issue(basename($d).'-'.$role);
            $apps[$role] = ['id' => $app->id, 'name' => $app->name, 'app_id' => $app->app_id, 'key' => $app->key, 'secret' => $app->secret];
        }
        file_put_contents("$d/app.json", json_encode([
            ...$apps,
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
            $apps = WebSocketApp::query()->whereIn('name', [basename($d).'-target', basename($d).'-control'])->get();
            foreach ($apps as $app) {
                if ($app->targets()->exists()) {
                    throw new RuntimeException('Unexpected fixture app attachment');
                }
                $app->delete();
            }

            return $apps->isEmpty() ? $registry->version() : $registry->advance();
        });
        if (WebSocketApp::query()->pluck('name')->all() !== [WebSocketApp::GatewayName]) {
            throw new RuntimeException('Fixture registry app baseline differs');
        }
        echo $version['revision'];
        break;
    default:
        exit(2);
}
