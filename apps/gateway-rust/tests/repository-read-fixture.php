<?php

declare(strict_types=1);

use Basis\Nats\Client;
use Basis\Nats\Configuration;
use Basis\Nats\Message\Payload;

require __DIR__.'/../../gateway/vendor/autoload.php';

[, $root, $publicKey] = $argv;
preg_match('/listen: 127\.0\.0\.1:(\d+)/', file_get_contents("$root/nats.conf"), $match);
$bus = new Client(new Configuration(host: '127.0.0.1', port: (int) $match[1], nkey: file_get_contents("$root/nats.seed")));
$actions = ['file.read', 'file.delete_if_digest'];
$bus->subscribe('$JS.API.DIRECT.GET.KV_NODES.$KV.NODES.n2', static fn () => json_encode([
    'actions' => $actions, 'node_targets' => $actions, 'features' => ['file.read_content'],
], JSON_THROW_ON_ERROR));
$paths = [];
$bus->subscribe('orbit.node.2.reads', static function (Payload $request) use (&$paths, $publicKey): string {
    [$payload, $signature] = array_map('base64_decode', explode('.', (string) $request));
    if (! sodium_crypto_sign_verify_detached($signature, $payload, base64_decode($publicKey))) {
        throw new RuntimeException('Unexpected read signer');
    }
    $order = json_decode($payload, true, flags: JSON_THROW_ON_ERROR);
    $path = $order['input']['path'];
    $paths[$path] = true;
    $output = $path === '/etc/apt/sources.list.d/orbit-vendor.sources'
        ? ['state' => 'present', 'type' => 'file', 'uid' => 0, 'gid' => 0, 'mode' => '0644', 'sha256' => hash('sha256', 'edited')]
        : ['state' => 'absent'];

    return json_encode(['status' => 'output', 'stdout' => json_encode($output, JSON_THROW_ON_ERROR),
        ...array_intersect_key($order, array_flip(['operation', 'target', 'action']))], JSON_THROW_ON_ERROR);
});
$bus->ping();
touch("$root/reads-ready");
while (count($paths) < 4) {
    $bus->process(1);
}
$bus->ping();
