<?php

declare(strict_types=1);

use App\Infrastructure\AgentView\StreamWebSocketClient;
use App\Infrastructure\AgentView\WebSocketEndpoint;

[$script, $app, $fixture, $run] = $argv;
require $app.'/vendor/autoload.php';

$socket = StreamWebSocketClient::forSwamp();
$token = trim((string) file_get_contents($fixture.'/keys/swamp-access'));
$id = bin2hex(random_bytes(16));
try {
    $socket->connect(new WebSocketEndpoint('127.0.0.1', 443, 'swamp.orbit', '/', $fixture.'/keys/swamp.pem', $token), 5);
    $socket->send(['type' => 'workflow.history.get', 'id' => $id, 'payload' => ['workflowIdOrName' => $run]]);
    $deadline = microtime(true) + 10;
    while ($socket->isConnected() && microtime(true) < $deadline) {
        foreach ($socket->receive(1) as $message) {
            $data = $message['payload']['data'] ?? null;
            if (($message['id'] ?? null) !== $id || ($data['id'] ?? null) !== $run) {
                continue;
            }
            foreach ($data['jobs'] ?? [] as $job) {
                foreach ($job['steps'] ?? [] as $step) {
                    if (($step['name'] ?? null) === 'Create, start Processes-0') {
                        $status = $step['status'] ?? '';
                        echo in_array($status, ['succeeded', 'failed', 'skipped', 'cancelled'], true) ? $status : 'unknown';
                        exit;
                    }
                }
            }
        }
    }
} catch (Throwable) {
    // Print no connection diagnostic or workflow output.
} finally {
    $socket->close();
}
exit(1);
