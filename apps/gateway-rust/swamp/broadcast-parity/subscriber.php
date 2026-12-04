<?php

declare(strict_types=1);

use App\Infrastructure\AgentView\StreamWebSocketClient;
use App\Infrastructure\AgentView\WebSocketEndpoint;

require getcwd().'/vendor/autoload.php';

[$script, $capture, $gateway, $peer, $reverbAddress, $ca] = $argv;
$unauthorizedPeer = $argv[6] ?? '127.0.0.1';

function gatewayRequest(string $base, string $peer, string $path, string $ca, ?array $payload = null, int $status = 200): array
{
    $curl = curl_init($base.'/api/v1/'.$path);
    curl_setopt_array($curl, [
        CURLOPT_RETURNTRANSFER => true,
        CURLOPT_CAINFO => $ca,
        CURLOPT_PROXY => '',
        CURLOPT_INTERFACE => $peer,
        CURLOPT_HTTPHEADER => ['Accept: application/json', 'Content-Type: application/json'],
        CURLOPT_TIMEOUT => 5,
    ]);
    if ($payload !== null) {
        curl_setopt($curl, CURLOPT_POSTFIELDS, json_encode($payload, JSON_THROW_ON_ERROR));
    }
    $reply = curl_exec($curl);
    if (curl_getinfo($curl, CURLINFO_RESPONSE_CODE) !== $status || ! is_string($reply)) {
        throw new RuntimeException("Unexpected Gateway status for {$path}");
    }

    return json_decode($reply, true, flags: JSON_THROW_ON_ERROR);
}

$realtime = gatewayRequest($gateway, $peer, 'realtime', $ca)['data'];
$host = parse_url($realtime['url'], PHP_URL_HOST);
$ws = new StreamWebSocketClient;
$ws->connect(new WebSocketEndpoint($reverbAddress, 443, $host, '/app/'.rawurlencode($realtime['key']).'?protocol=7&client=orbit-parity&version=1', $ca), 5);
$joined = [];
$socket = null;
while ($ws->isConnected()) {
    foreach ($ws->receive(0.1) as $frame) {
        $event = $frame['event'];
        if ($event === 'pusher:connection_established') {
            $socket = json_decode($frame['data'], true, flags: JSON_THROW_ON_ERROR)['socket_id'];
            if (($argv[6] ?? null) !== '--wireguard-only') {
                gatewayRequest($gateway, $unauthorizedPeer, 'broadcasting/auth', $ca, ['channel_name' => 'private-orbit', 'socket_id' => $socket], 403);
                touch($capture.'/unauthorized-denied');
            }
        } elseif ($event === 'pusher_internal:subscription_succeeded') {
            touch($capture.'/subscribed-'.$frame['channel']);
        } elseif ($event === 'pusher:ping') {
            $ws->send(['event' => 'pusher:pong', 'data' => (object) []]);
        } elseif ($event === 'pusher:error') {
            throw new RuntimeException('Reverb refused the request');
        } elseif (isset($frame['channel']) && str_contains($event, '.')) {
            file_put_contents($capture.'/frames.jsonl', json_encode([
                'received_us' => (int) (microtime(true) * 1_000_000),
                'event' => $event, 'channel' => $frame['channel'], 'data' => $frame['data'],
            ], JSON_THROW_ON_ERROR)."\n", FILE_APPEND);
        }
    }

    $channels = ['private-orbit'];
    foreach (glob($capture.'/watch-*') as $watch) {
        $channels[] = 'private-operation.'.substr(basename($watch), 6);
    }
    foreach ($channels as $channel) {
        if ($socket === null || isset($joined[$channel])) {
            continue;
        }
        $reply = gatewayRequest($gateway, $peer, 'broadcasting/auth', $ca, ['channel_name' => $channel, 'socket_id' => $socket]);
        $ws->send(['event' => 'pusher:subscribe', 'data' => ['channel' => $channel, 'auth' => $reply['auth']]]);
        $joined[$channel] = true;
    }
}
throw new RuntimeException('Reverb disconnected');
