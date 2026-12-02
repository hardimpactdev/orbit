<?php

declare(strict_types=1);

use App\Domain\Broadcasting\RecordEventType;
use App\Domain\Extensions\ExtensionStore;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Models\Node;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\Artisan;
use Orbit\Extensions\Conn\Actions\Managed\EnrolConnManagedTargetAction;
use Orbit\Extensions\Conn\Models\ConnEnvironment;

// ORBIT_GATEWAY_ROOT boots another checkout, such as the previous release's, to write its configuration.
$gateway = getenv('ORBIT_GATEWAY_ROOT') ?: dirname(__DIR__, 5).'/gateway';
require $gateway.'/vendor/autoload.php';
$app = require $gateway.'/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
$dir = getenv('NATS_TEST_DIR');

if ($argv[1] === 'prepare') {
    Artisan::call('migrate', ['--force' => true]);
    $node = Node::withoutEvents(fn () => Node::create(['name' => 'gateway', 'platform' => 'linux', 'wireguard_ip' => '127.0.0.1',
        'public_ssh_host' => '127.0.0.1', 'user' => 'orbit', 'status' => 'active']));
    $node->roles()->create(['role' => 'gateway', 'status' => 'active']);
    app(ExtensionStore::class)->set('conn', true);
    foreach (['a' => 1, 'a.1' => 2, str_repeat('é', 255) => 3] as $environment => $generation) {
        ConnEnvironment::create(['environment_id' => $environment, 'label' => $environment, 'url' => 'https://127.0.0.1', 'node_id' => $node->id,
            'admin_session' => 'fixture', 'admin_session_expires_at' => now()->addDay(), 'registered_at' => now()]);
        for ($i = 0; $i < $generation; $i++) {
            app(EnrolConnManagedTargetAction::class)->execute($environment, "$dir/$generation.token");
        }
    }
    file_put_contents("$dir/seed", NatsCredentials::newSeed());
}
config(['orbit.engine.nats.seed' => file_get_contents("$dir/seed")]);
$bus = app(EngineBus::class);
switch ($argv[1]) {
    case 'prepare':
    case 'config':
        // Every configuration shares one JetStream store, as a restart on the Gateway host does.
        file_put_contents("$dir/".($argv[2] ?? 'candidate.conf'), str_replace('/var/lib/nats', "$dir/store", GatewayBus::config()));
        break;
    case 'publish':
        // Normal client requests use these same inboxes. Any reply crossing back into a
        // storage account would be retained by that account's independent witness stream.
        foreach ([EngineBus::connect(), EngineBus::connect(realtime: true)] as $connection) {
            $connection->api('STREAM.CREATE.INBOX_WITNESS', ['name' => 'INBOX_WITNESS', 'subjects' => ['_INBOX.*._INBOX.>']]);
        }
        $bus->publishEvent(RecordEventType::NodeUpdated, 7, '2026-01-01T00:00:00Z', []);
        $bus->publishTargetRevocation(str_repeat('é', 255), 3, 9, [33]);
        $bus->publishTargetRevocation('a.1', 2, 8, [22]);
        $bus->publishTargetRevocation('a', 1, 7, [11]);
        break;
    case 'audit':
        $accounts = [
            [EngineBus::connect(), ['ENGINE' => 0, 'INBOX_WITNESS' => 0, 'KV_CONTENT' => 0, 'KV_NODES' => 0, 'ORDERS' => 0, 'RECEIPTS' => 0]],
            [EngineBus::connect(realtime: true), ['EVENTS' => 1, 'INBOX_WITNESS' => 0, 'TARGET_NOTICES' => 3]],
        ];
        foreach ($accounts as [$connection, $expected]) {
            $observed = [];
            foreach ($connection->getApi()->getStreamNames() as $name) {
                $state = $connection->getApi()->getStream($name)->info()->state;
                if ($state->last_seq !== $state->messages) {
                    throw new LogicException("Unexpected consumed or expired messages in {$name}");
                }
                $observed[$name] = $state->messages;
            }
            ksort($observed);
            if ($observed !== $expected) {
                throw new LogicException('Unexpected stream inventory: '.json_encode($observed, JSON_THROW_ON_ERROR));
            }
        }
        break;
}
