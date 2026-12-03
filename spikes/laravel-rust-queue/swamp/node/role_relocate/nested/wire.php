<?php

// Observe signed operations without acknowledging their deliveries.
declare(strict_types=1);

use Basis\Nats\NKeys\SecretKey;

require getcwd().'/vendor/autoload.php';
$dir = $argv[1];
$key = SecretKey::fromSeed(trim(file_get_contents($dir.'/keys/user')));
$bus = stream_socket_client('tcp://10.77.0.1:14222', $errno, $errstr, 5);
if (! $bus) {
    throw new RuntimeException('fixture bus unavailable');
}
stream_set_timeout($bus, 5);
$info = json_decode(substr((string) fgets($bus), 5), true, flags: JSON_THROW_ON_ERROR);
$sig = rtrim(strtr(base64_encode(sodium_crypto_sign_detached($info['nonce'], $key->value)), '+/', '-_'), '=');
$connect = json_encode(['name' => 'relocation-observer', 'verbose' => false, 'headers' => true,
    'nkey' => $key->getPublicKey(), 'sig' => $sig], JSON_THROW_ON_ERROR);
fwrite($bus, "CONNECT $connect\r\nSUB orbit.gw.receipts 2\r\nSUB orbit.node.*.orders 3\r\nSUB orbit.node.*.reads 4\r\nPING\r\n");
$initialized = false;
while (! feof($bus)) {
    $line = fgets($bus);
    if ($line === false) {
        if (! $initialized) {
            throw new RuntimeException('fixture bus did not initialize');
        }
        continue;
    }
    $parts = explode(' ', trim($line));
    switch ($parts[0]) {
        case 'PING':
            fwrite($bus, "PONG\r\n");
            break;
        case 'PONG':
            if (! $initialized) {
                echo "ready\n";
                $initialized = true;
            }
            break;
        case '-ERR':
            throw new RuntimeException('fixture observer rejected');
        case 'MSG':
        case 'HMSG':
            $headers = $parts[0] === 'HMSG';
            $bytes = (int) end($parts);
            $frame = stream_get_contents($bus, $bytes + 2);
            if (strlen($frame) !== $bytes + 2) {
                throw new RuntimeException('incomplete fixture bus frame');
            }
            $headerBytes = $headers ? (int) $parts[count($parts) - 2] : 0;
            $body = substr($frame, $headerBytes, $bytes - $headerBytes);
            $entry = ['sid' => (int) $parts[2], 'subject' => $parts[1], 'at_ms' => (int) (microtime(true) * 1000)];
            if (in_array($entry['sid'], [3, 4], true)) {
                [$payload, $signature] = explode('.', $body, 2);
                $raw = base64_decode($payload, true);
                $entry['signature_verified'] = sodium_crypto_sign_verify_detached(base64_decode($signature, true), $raw, base64_decode(trim(file_get_contents($dir.'/keys/gateway.pub')), true));
                $payload = json_decode($raw, true, flags: JSON_THROW_ON_ERROR);
                $entry['body'] = array_intersect_key($payload, array_flip(['action', 'operation', 'node', 'target', 'nonce']));
            } else {
                $entry['headers'] = trim(substr($frame, 0, $headerBytes));
                $receipt = json_decode($body, true, flags: JSON_THROW_ON_ERROR);
                $entry['body'] = ['node' => $receipt['node'], 'line' => array_intersect_key(
                    $receipt['line'], array_flip(['action', 'operation', 'target', 'status', 'repeat']),
                )];
            }
            echo json_encode($entry, JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES)."\n";
            break;
    }
}
