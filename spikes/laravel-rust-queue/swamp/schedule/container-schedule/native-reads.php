<?php

declare(strict_types=1);

use Basis\Nats\Client;
use Basis\Nats\Configuration;
use Basis\Nats\Message\Payload;

require 'vendor/autoload.php';

$seed = trim(file_get_contents($argv[1].'/nats-worker'));
$client = new Client(new Configuration(host: '127.0.0.1', port: 4222, nkey: $seed, reconnect: false, timeout: 2));
$client->subscribe('_INBOX.>', static function (Payload $payload): void {
    $line = json_decode($payload->body, true);
    if (! is_array($line) || ($line['action'] ?? null) !== 'incus.instance.read'
        || ($line['status'] ?? null) !== 'output' || ! preg_match('/^[1-9][0-9]*:check-running$/D', $line['operation'] ?? '')) {
        return;
    }
    $read = json_decode($line['stdout'], true, flags: JSON_THROW_ON_ERROR);
    echo json_encode(['operation' => $line['operation'], 'action' => $line['action'], 'status' => $line['status'],
        'state' => $read['state'], 'power_state' => $read['status']], JSON_THROW_ON_ERROR)."\n";
});
if (! $client->ping()) {
    exit(1);
}
echo "ready\n";
while (true) {
    $client->process(2, false);
}
