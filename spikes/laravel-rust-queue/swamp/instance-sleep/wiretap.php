<?php

declare(strict_types=1);

use App\Infrastructure\Engine\EngineBus;
use Basis\Nats\Message\Payload;
use Illuminate\Contracts\Console\Kernel;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
$dir = $argv[1];
$key = base64_decode(trim(file_get_contents("$dir/public")), true);
$bus = EngineBus::connect();
$bus->subscribe('orbit.node.2.orders', static function (Payload $payload) use ($key): void {
    [$encoded, $signature] = explode('.', $payload->body, 2);
    $bytes = base64_decode($encoded, true);
    echo json_encode(['order' => json_decode($bytes, true, flags: JSON_THROW_ON_ERROR),
        'signature_verified' => sodium_crypto_sign_verify_detached(base64_decode($signature, true), $bytes, $key),
        'message_id' => $payload->getHeader('Nats-Msg-Id')], JSON_THROW_ON_ERROR)."\n";
});
$bus->subscribe('orbit.receipts.2', static function (Payload $payload): void {
    echo json_encode(['receipt' => EngineBus::receipt($payload)], JSON_THROW_ON_ERROR)."\n";
});
$bus->subscribe('orbit.engine.start', static function (Payload $payload): void {
    echo json_encode(['start' => json_decode($payload->body, true, flags: JSON_THROW_ON_ERROR)], JSON_THROW_ON_ERROR)."\n";
});
$bus->ping();
file_put_contents("$dir/tap.ready", "ready\n");
while (true) {
    $bus->process(1);
}
