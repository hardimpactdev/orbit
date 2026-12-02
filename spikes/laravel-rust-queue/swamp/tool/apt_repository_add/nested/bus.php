<?php
declare(strict_types=1);

use App\Domain\Engine\NodeBusAccess;
use App\Domain\Executor\ExecutorOrderSigner;
use App\Domain\Nodes\NodeExecutorInput;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Models\Node;
use Illuminate\Contracts\Console\Kernel;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
[$script,$action,$base]=$argv;
switch ($action) {
case 'keys':
    $key = sodium_crypto_sign_keypair();
    file_put_contents("$base/signing.key", base64_encode(sodium_crypto_sign_secretkey($key)));
    file_put_contents("$base/keys/gateway.pub", base64_encode(sodium_crypto_sign_publickey($key))."\n");
    $seed = NatsCredentials::newSeed();
    file_put_contents("$base/keys/account", $seed);
    file_put_contents("$base/keys/user", NatsCredentials::userSeed($seed, 'gateway'));
    break;
case 'configuration':
    $intent = NodeExecutorInput::for(Node::findOrFail(1));
    if ($intent === null || $intent['skip'] !== null || $intent['plan_error'] !== null || $intent['bus_url'] === null || $intent['bus_guard'] === null
        || !str_contains($intent['enabled'], "host\n") || !str_contains($intent['gateway_keys'], trim(file_get_contents("$base/keys/gateway.pub")))) {
        throw new RuntimeException('fixture executor plan unqualified');
    }
    file_put_contents("$base/executor/node", $intent['node']);
    file_put_contents("$base/executor/enabled", $intent['enabled']);
    file_put_contents("$base/executor/restore-threads", $intent['restore_threads']);
    file_put_contents("$base/executor/gateway.pub", $intent['gateway_keys']);
    file_put_contents("$base/executor/nats.json", json_encode(['url'=>$intent['bus_url']], JSON_THROW_ON_ERROR));
    file_put_contents("$base/executor/bus-guard.nft", $intent['bus_guard']);
    file_put_contents("$base/nats.conf", str_replace('/var/lib/nats', "$base/jetstream", GatewayBus::config()));
    break;
case 'oversized-plan':
    $order = ExecutorOrderSigner::fromConfig()->signRead(1, 'apt.plan', '1',
        ['package' => 'orbit-proof-fixture', 'state' => 'absent']);
    [$reply] = app(EngineBus::class)->readAll(1, [$order], hrtime(true) / 1e9 + 4);
    if (($reply['operation'] ?? null) !== $order->operation || ($reply['action'] ?? null) !== 'apt.plan'
        || ($reply['target'] ?? null) !== '1' || ($reply['status'] ?? null) !== 'failed'
        || ($reply['code'] ?? null) !== 'apt.plan_too_large') {
        throw new RuntimeException('Unexpected fixture APT plan outcome.');
    }
    echo '{"code":"apt.plan_too_large"}';
    break;
case 'ready':
    $bus=app(EngineBus::class);
    $bus->ensureNode(1);
    $deadline=hrtime(true)+15_000_000_000;
    do {
        if (!array_diff(['file.read'], $bus->nodeActions(1))
            && !array_diff(['file.read'], $bus->nodeTargetActions(1))) {
            exit(0);
        }
        usleep(200_000);
    } while (hrtime(true)<$deadline);
    exit(1);
}
