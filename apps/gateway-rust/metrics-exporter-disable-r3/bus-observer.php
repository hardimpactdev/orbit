<?php

declare(strict_types=1);

use Basis\Nats\NKeys\SecretKey;

require getcwd().'/vendor/autoload.php';
$key = SecretKey::fromSeed(trim(file_get_contents($argv[1].'/user')));
$bus = stream_socket_client('tcp://10.231.0.1:14222', $errno, $errstr, 5);
if (! $bus) {
    throw new RuntimeException('Fixture bus unavailable');
}
stream_set_timeout($bus, 5);
$info = json_decode(substr((string) fgets($bus), 5), true, flags: JSON_THROW_ON_ERROR);
$sig = rtrim(strtr(base64_encode(sodium_crypto_sign_detached($info['nonce'], $key->value)), '+/', '-_'), '=');
$connect = json_encode(['name' => 'md3-disable-observer', 'verbose' => false, 'headers' => true,
    'nkey' => $key->getPublicKey(), 'sig' => $sig], JSON_THROW_ON_ERROR);
fwrite($bus, "CONNECT $connect\r\nSUB orbit.engine.> 1\r\nSUB orbit.node.*.orders 2\r\nSUB orbit.gw.engine 3\r\nSUB orbit.gw.receipts 4\r\nSUB orbit.receipts.* 5\r\nSUB orbit.node.*.reads 6\r\nPING\r\n");
$initialized = false;
while (! feof($bus)) {
    $line = fgets($bus);
    if ($line === false) {
        if (! $initialized) {
            throw new RuntimeException('Fixture bus observer did not initialize');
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
            throw new RuntimeException('Fixture listener rejected');
        case 'MSG':
        case 'HMSG':
            $bytes = (int) end($parts);
            $frame = stream_get_contents($bus, $bytes + 2);
            if (strlen($frame) !== $bytes + 2) {
                throw new RuntimeException('Incomplete fixture bus frame');
            }
            $headerBytes = $parts[0] === 'HMSG' ? (int) $parts[count($parts) - 2] : 0;
            $subject = $parts[1];
            $row = ['observed_ns' => hrtime(true), 'subject' => $subject, 'subscription' => (int) $parts[2]];
            if (str_starts_with($subject, 'orbit.engine.') || $subject === 'orbit.gw.engine') {
                $row['headers'] = trim(substr($frame, 0, $headerBytes));
                $row['reply'] = $parts[3];
                $row['body'] = json_decode(substr($frame, $headerBytes, $bytes - $headerBytes), true, flags: JSON_THROW_ON_ERROR);
            }
            echo json_encode($row, JSON_THROW_ON_ERROR)."\n";
            break;
    }
}
