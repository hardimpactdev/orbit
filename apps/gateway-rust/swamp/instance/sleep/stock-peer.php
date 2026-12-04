<?php

declare(strict_types=1);

use App\Infrastructure\AgentView\StreamWebSocketClient;
use App\Infrastructure\AgentView\WebSocketEndpoint;

require 'vendor/autoload.php';
[$script, $dir, $agent] = $argv;
$mode = $argv[3] ?? (basename($agent) === 'fixture-executor' ? 'executor' : 'agent');
$relay = [$agent, ...($mode === 'agent' ? ['execute'] : []), 'relay'];
$tenant = json_decode(file_get_contents("$dir/websocket.json"), true, flags: JSON_THROW_ON_ERROR);
$channel = 'presence-node.2';
$peer = new StreamWebSocketClient;
$peer->connect(new WebSocketEndpoint('127.0.0.1', 443, 'reverb.orbit',
    '/app/'.$tenant['key'].'?protocol=7&client=js&version=8.4.0&flash=false', "$dir/ca/root.pem"), 5);
$frame = $peer->receive(5)[0];
$socket = json_decode($frame['data'], true, flags: JSON_THROW_ON_ERROR)['socket_id'];
$presence = json_encode(['user_id' => 'agent.2', 'user_info' => ['kind' => 'agent']], JSON_THROW_ON_ERROR);
$signature = hash_hmac('sha256', "$socket:$channel:$presence", $tenant['secret']);
$peer->send(['event' => 'pusher:subscribe', 'data' => ['channel' => $channel, 'auth' => $tenant['key'].':'.$signature, 'channel_data' => $presence]]);

while ($peer->isConnected()) {
    foreach ($peer->receive(2) as $message) {
        switch ($message['event'] ?? null) {
            case 'pusher_internal:subscription_succeeded':
                file_put_contents("$dir/stock-peer.ready", "ready\n");
                continue 2;
            case 'pusher:ping':
                $peer->send(['event' => 'pusher:pong', 'data' => new stdClass]);
                continue 2;
            case 'executor-order':
                break;
            default:
                continue 2;
        }
        $data = is_string($message['data']) ? json_decode($message['data'], true, flags: JSON_THROW_ON_ERROR) : $message['data'];
        [$encoded, $signature] = explode('.', $data['order'], 2);
        $bytes = base64_decode($encoded, true);
        if (! sodium_crypto_sign_verify_detached(base64_decode($signature, true), $bytes, base64_decode(trim(file_get_contents("$dir/public")), true))) {
            throw new RuntimeException('The stock Gateway order signature did not verify.');
        }
        file_put_contents("$dir/stock-orders.jsonl", $bytes."\n", FILE_APPEND);
        $process = proc_open(['setpriv', '--reuid=61890', '--regid=61890', '--clear-groups', ...$relay],
            [0 => ['pipe', 'r'], 1 => ['pipe', 'w'], 2 => STDERR], $pipes);
        fwrite($pipes[0], $data['order']."\n");
        fclose($pipes[0]);
        while (($line = fgets($pipes[1])) !== false) {
            $line = rtrim($line, "\r\n");
            file_put_contents("$dir/stock-results.jsonl", $line."\n", FILE_APPEND);
            $peer->send(['event' => 'client-executor-result', 'channel' => $channel, 'data' => ['operation' => $data['operation'], 'line' => $line]]);
        }
        fclose($pipes[1]);
        if (proc_close($process) !== 0) {
            throw new RuntimeException('The fixture observer could not relay the signed order.');
        }
    }
}
