<?php

declare(strict_types=1);

use App\Infrastructure\AgentView\StreamWebSocketClient;
use App\Infrastructure\AgentView\WebSocketEndpoint;

require 'vendor/autoload.php';

$fixture = $argv[1];
$channel = 'presence-node.2';
$client = new StreamWebSocketClient;
$client->connect(new WebSocketEndpoint(
    '127.0.0.4', 443, 'reverb.orbit',
    '/app/'.getenv('REVERB_APP_KEY').'?protocol=7&client=executor-proof&version=1',
    getenv('ORBIT_HOME').'/ca/root.pem',
), 5);

while ($client->isConnected()) {
    foreach ($client->receive(0.1) as $frame) {
        $event = $frame['event'];
        $data = is_string($frame['data']) ? json_decode($frame['data'], true, flags: JSON_THROW_ON_ERROR) : $frame['data'];
        if ($event === 'pusher:connection_established') {
            $auth = curl_init('http://127.0.0.1:18431/api/v1/agent/broadcasting/auth');
            curl_setopt_array($auth, [
                CURLOPT_RETURNTRANSFER => true,
                CURLOPT_TIMEOUT => 5,
                CURLOPT_INTERFACE => '127.0.0.2',
                CURLOPT_HTTPHEADER => [
                    'Accept: application/json', 'Content-Type: application/json',
                    'Authorization: Bearer '.trim((string) file_get_contents($fixture.'/agent-token')),
                ],
                CURLOPT_POSTFIELDS => json_encode(['channel_name' => $channel, 'socket_id' => $data['socket_id']], JSON_THROW_ON_ERROR),
            ]);
            $body = curl_exec($auth);
            if (curl_getinfo($auth, CURLINFO_RESPONSE_CODE) !== 200 || ! is_string($body)) {
                throw new RuntimeException('Gateway refused executor fixture agent subscription');
            }
            $ticket = json_decode($body, true, flags: JSON_THROW_ON_ERROR);
            $client->send(['event' => 'pusher:subscribe', 'data' => ['channel' => $channel, ...$ticket]]);
        } elseif ($event === 'pusher_internal:subscription_succeeded' && $frame['channel'] === $channel) {
            touch($fixture.'/agent-ready');
        } elseif ($event === 'executor-order' && $frame['channel'] === $channel) {
            $process = proc_open(['setpriv', '--reuid=65532', '--regid=65532', '--clear-groups', '/run/orbit-executor', 'relay'],
                [0 => ['pipe', 'r'], 1 => ['pipe', 'w'], 2 => ['file', '/dev/null', 'a']], $pipes);
            if (! is_resource($process)) {
                throw new RuntimeException('Executor relay could not start');
            }
            fwrite($pipes[0], $data['order']."\n");
            fclose($pipes[0]);
            while (($line = fgets($pipes[1])) !== false) {
                $client->send([
                    'event' => 'client-executor-result',
                    'channel' => $channel,
                    'data' => ['operation' => $data['operation'], 'line' => rtrim($line)],
                ]);
            }
            fclose($pipes[1]);
            if (proc_close($process) !== 0) {
                throw new RuntimeException('Executor relay did not complete');
            }
        } elseif ($event === 'pusher:ping') {
            $client->send(['event' => 'pusher:pong', 'data' => (object) []]);
        } elseif ($event === 'pusher:error') {
            throw new RuntimeException('Reverb refused the executor fixture agent');
        }
    }
}
throw new RuntimeException('Reverb disconnected');
