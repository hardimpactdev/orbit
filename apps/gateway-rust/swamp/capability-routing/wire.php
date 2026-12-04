<?php

declare(strict_types=1);

use App\Infrastructure\Engine\EngineBus;
use Basis\Nats\Message\Payload;
use Illuminate\Contracts\Console\Kernel;

require getcwd().'/vendor/autoload.php';
$app = require getcwd().'/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
$client = EngineBus::connect();
if ($argv[1] === 'report') {
    $reply = $client->dispatch('$JS.API.DIRECT.GET.KV_NODES.$KV.NODES.n2', '');
    echo json_encode(['headers' => $reply->headers, 'report' => json_decode($reply->body, true, flags: JSON_THROW_ON_ERROR)], JSON_THROW_ON_ERROR);
    exit;
}
$directory = $argv[2];
$key = base64_decode(trim(file_get_contents($directory.'/keys/gateway.pub')), true);
$client->subscribe('orbit.node.2.orders', static function (Payload $message) use ($key): void {
    [$payload, $signature] = explode('.', $message->body, 2);
    $bytes = base64_decode($payload, true);
    $sig = base64_decode($signature, true);
    echo json_encode(['subject' => $message->subject, 'message_id' => $message->headers['Nats-Msg-Id'] ?? null,
        'payload_b64' => $payload, 'signature_b64' => $signature, 'pinned_key_b64' => base64_encode($key),
        'verified' => sodium_crypto_sign_verify_detached($sig, $bytes, $key),
        'changed_payload_rejected' => ! sodium_crypto_sign_verify_detached($sig, $bytes.' ', $key),
        'wire_sha256' => hash('sha256', $message->body)], JSON_THROW_ON_ERROR)."\n";
    flush();
});
if (! $client->ping()) {
    throw new RuntimeException('Order observer did not connect');
}
touch($directory.'/wire.ready');
while (true) {
    $client->process(1, false);
}
