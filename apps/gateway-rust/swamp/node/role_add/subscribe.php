<?php

declare(strict_types=1);

use App\Infrastructure\AgentView\StreamWebSocketClient;
use App\Infrastructure\AgentView\WebSocketEndpoint;

require 'vendor/autoload.php';

[$script, $fixture, $gatewayPort] = $argv;
$gatewayHost = $argv[3] ?? '127.0.0.1';
$channel = 'private-orbit';
$client = new StreamWebSocketClient;
$client->connect(new WebSocketEndpoint(
    '127.0.0.4', 443, 'reverb.orbit',
    '/app/'.getenv('REVERB_APP_KEY').'?protocol=7&client=role-proof&version=1',
    getenv('ORBIT_HOME').'/ca/root.pem',
), 5);

while ($client->isConnected()) {
    foreach ($client->receive(0.1) as $frame) {
        $event = $frame['event'];
        $payload = is_string($frame['data']) ? json_decode($frame['data'], true, flags: JSON_THROW_ON_ERROR) : $frame['data'];
        if ($event === 'pusher:connection_established') {
            $auth = curl_init("http://{$gatewayHost}:{$gatewayPort}/api/v1/broadcasting/auth");
            curl_setopt_array($auth, [
                CURLOPT_RETURNTRANSFER => true,
                CURLOPT_TIMEOUT => 5,
                CURLOPT_PROXY => '',
                CURLOPT_INTERFACE => '127.0.0.4',
                CURLOPT_HTTPHEADER => ['Accept: application/json', 'Content-Type: application/json'],
                CURLOPT_POSTFIELDS => json_encode(['channel_name' => $channel, 'socket_id' => $payload['socket_id']], JSON_THROW_ON_ERROR),
            ]);
            $body = curl_exec($auth);
            $status = curl_getinfo($auth, CURLINFO_RESPONSE_CODE);
            if ($status !== 200 || ! is_string($body)) {
                throw new RuntimeException("Gateway refused private-orbit subscription (HTTP {$status})");
            }
            $ticket = json_decode($body, true, flags: JSON_THROW_ON_ERROR);
            $client->send(['event' => 'pusher:subscribe', 'data' => ['channel' => $channel, 'auth' => $ticket['auth']]]);
        } elseif ($event === 'pusher_internal:subscription_succeeded' && $frame['channel'] === $channel) {
            touch("$fixture/subscribed");
        } elseif ($frame['channel'] === $channel && ($event === 'node.updated'
            || ((getenv('PROOF_CAPTURE_ALL') === '1' || in_array(getenv('PROOF_CASE'), ['executor_proof', 'ssh_access_converge', 'tool.apt_repository_remove', 'gateway.release'], true)) && (str_starts_with($event, 'operation.') || str_starts_with($event, 'activity.'))))) {
            file_put_contents("$fixture/reverb.jsonl", json_encode($payload, JSON_THROW_ON_ERROR)."\n", FILE_APPEND | LOCK_EX);
        } elseif ($event === 'pusher:ping') {
            $client->send(['event' => 'pusher:pong', 'data' => (object) []]);
        } elseif ($event === 'pusher:error') {
            throw new RuntimeException('Reverb refused the subscription');
        }
    }
}
throw new RuntimeException('Reverb disconnected');
