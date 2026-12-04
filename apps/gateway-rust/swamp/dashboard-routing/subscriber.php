<?php

declare(strict_types=1);

use App\Infrastructure\AgentView\StreamWebSocketClient;
use App\Infrastructure\AgentView\WebSocketEndpoint;

require getcwd().'/vendor/autoload.php';
$d = $argv[1];
function observed(array $observation): void
{
    global $d;
    file_put_contents("$d/authorizations.jsonl", json_encode($observation, JSON_THROW_ON_ERROR)."\n", FILE_APPEND);
}

function api(string $path, ?array $data = null, int $expectedCode = 200): array
{
    global $d;
    $curl = curl_init('https://127.0.0.1:18443/api/v1/'.$path);
    curl_setopt_array($curl, [CURLOPT_RETURNTRANSFER => true, CURLOPT_PROXY => '', CURLOPT_INTERFACE => '10.231.0.1',
        CURLOPT_CAINFO => "$d/routing/cert", CURLOPT_HTTPHEADER => ['Accept: application/json', 'Content-Type: application/json'],
        CURLOPT_TIMEOUT => 5]);
    if ($data !== null) {
        curl_setopt($curl, CURLOPT_POSTFIELDS, json_encode($data, JSON_THROW_ON_ERROR));
    }
    $body = curl_exec($curl);
    $code = curl_getinfo($curl, CURLINFO_RESPONSE_CODE);
    if ($code !== $expectedCode || ! is_string($body)) {
        throw new RuntimeException("Public $path returned $code");
    }
    $reply = json_decode($body, true, flags: JSON_THROW_ON_ERROR);
    observed(['path' => $path, 'http' => $code, 'channel' => $data['channel_name'] ?? $reply['data']['channel'] ?? null,
        'error_code' => $reply['error']['code'] ?? null]);
    return $reply;
}
$discovery = api('realtime')['data'];
if ($discovery['url'] !== 'wss://reverb.orbit' || $discovery['channel'] !== 'orbit') {
    throw new RuntimeException('Unexpected realtime discovery');
}
$ws = new StreamWebSocketClient;
$ws->connect(new WebSocketEndpoint('10.231.0.1', 443, 'reverb.orbit', '/app/'.$discovery['key'].'?protocol=7&client=dashboard-proof&version=1', "$d/ca/root.pem"), 5);
$joined = [];
while ($ws->isConnected()) {
    foreach ($ws->receive(0.1) as $frame) {
        $event = $frame['event'];
        $payload = is_string($frame['data']) ? json_decode($frame['data'], true, flags: JSON_THROW_ON_ERROR) : $frame['data'];
        if ($event === 'pusher:connection_established') {
            $socket = $payload['socket_id'];
            $denied = api('broadcasting/auth', ['channel_name' => 'private-operation.999999', 'socket_id' => $socket], 403);
            if (($denied['error']['code'] ?? null) !== 'broadcast.channel_forbidden') {
                throw new RuntimeException('Unexpected Operation subscription refusal');
            }
        } elseif ($event === 'pusher_internal:subscription_succeeded') {
            observed(['event' => $event, 'channel' => $frame['channel']]);
            touch("$d/subscribed-".$frame['channel']);
        } elseif ($event === 'pusher:ping') {
            $ws->send(['event' => 'pusher:pong', 'data' => (object) []]);
        } elseif (str_starts_with($event, 'operation.') || str_starts_with($event, 'firewall.')) {
            file_put_contents("$d/frames.jsonl", json_encode(['channel' => $frame['channel'], 'event' => $event, 'payload' => $payload], JSON_THROW_ON_ERROR)."\n", FILE_APPEND);
        } elseif ($event === 'pusher:error') {
            throw new RuntimeException('Reverb refused the request');
        }
    }
    $channels = ['private-orbit'];
    if (is_file("$d/watch")) {
        $channels[] = 'private-operation.'.trim(file_get_contents("$d/watch"));
    }
    foreach ($channels as $channel) {
        if (isset($socket) && ! isset($joined[$channel])) {
            $auth = api('broadcasting/auth', ['channel_name' => $channel, 'socket_id' => $socket]);
            $ws->send(['event' => 'pusher:subscribe', 'data' => ['channel' => $channel, 'auth' => $auth['auth']]]);
            $joined[$channel] = true;
        }
    }
}
throw new RuntimeException('WebSocket disconnected');
