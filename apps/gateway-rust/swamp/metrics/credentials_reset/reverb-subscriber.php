<?php

declare(strict_types=1);

use App\Infrastructure\AgentView\StreamWebSocketClient;
use App\Infrastructure\AgentView\WebSocketEndpoint;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Http\Client\RequestException;
use Illuminate\Support\Facades\Http;

require getcwd().'/vendor/autoload.php';
$app = require getcwd().'/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

$base = $argv[1];
$command = $argv[2] ?? 'metrics:credentials:reset';
$kind = $argv[3] ?? 'metrics.credentials_reset';
$gateway = $argv[4] ?? 'http://127.0.0.2:18431/api/v1/';
$api = static fn () => Http::acceptJson()->withoutRedirecting()->timeout(5)
    ->withOptions(['proxy' => '', 'verify' => "$base/orbit/ca/root.pem"]);
try {
    $realtime = $api()->get($gateway.'realtime')->throw()->json('data');
    if (! is_string($realtime['key'] ?? null) || $realtime['key'] === '') {
        throw new RuntimeException('Gateway has no confirmed Reverb app.');
    }
    $socket = new StreamWebSocketClient;
    $socket->connect(new WebSocketEndpoint('127.0.0.7', 443, 'reverb.orbit',
        '/app/'.$realtime['key'].'?protocol=7&client=metrics-proof&version=1', "$base/orbit/ca/root.pem"), 5);
    $id = null;
    $asked = [];
    while ($socket->isConnected()) {
        foreach ($socket->receive(0.1) as $frame) {
            $event = $frame['event'];
            $data = is_string($frame['data']) ? json_decode($frame['data'], true, flags: JSON_THROW_ON_ERROR) : $frame['data'];
            if ($event === 'pusher:connection_established') {
                $id = $data['socket_id'];
            } elseif ($event === 'pusher_internal:subscription_succeeded') {
                touch("$base/subscribed-".$frame['channel']);
            } elseif ($event === 'pusher:ping') {
                $socket->send(['event' => 'pusher:pong', 'data' => (object) []]);
            } elseif ($event === 'pusher:error') {
                throw new RuntimeException('Reverb refused the request');
            } elseif (in_array($event, ['activity.created', 'activity.updated', 'operation.created', 'operation.updated'], true)) {
                if (($data['data']['command'] ?? null) === $command
                    || ($data['data']['kind'] ?? null) === $kind) {
                    file_put_contents("$base/reverb-events.jsonl",
                        json_encode(['channel' => $frame['channel'], 'event' => $event, 'payload' => $data], JSON_THROW_ON_ERROR)."\n",
                        FILE_APPEND);
                }
            }
        }
        $channels = ['private-orbit'];
        if (is_file("$base/watch-operation")) {
            $channels[] = 'private-operation.'.trim((string) file_get_contents("$base/watch-operation"));
        }
        foreach ($channels as $channel) {
            if ($id === null || isset($asked[$channel])) {
                continue;
            }
            $auth = $api()->post($gateway.'broadcasting/auth', ['channel_name' => $channel, 'socket_id' => $id])->throw()->json('auth');
            $socket->send(['event' => 'pusher:subscribe', 'data' => ['channel' => $channel, 'auth' => $auth]]);
            $asked[$channel] = true;
        }
    }
} catch (Throwable $failure) {
    $status = $failure instanceof RequestException ? $failure->response->status() : (int) $failure->getCode();
    fwrite(STDERR, sprintf("Gateway Reverb subscriber failed (%s, status %d, line %d)\n",
        get_class($failure), $status, $failure->getLine()));
    exit(1);
}
