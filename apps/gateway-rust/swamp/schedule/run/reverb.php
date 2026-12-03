<?php

declare(strict_types=1);

use App\Domain\Operations\OperationBroadcaster;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use App\Models\Schedule;
use Illuminate\Contracts\Console\Kernel;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

[$script, $dir, $backend] = $argv;
$actor = Node::query()->where('wireguard_ip', '10.232.0.2')->sole();
NodeRole::query()->firstOrCreate(['node_id' => $actor->id, 'role' => 'swamp'], ['status' => 'active']);
$id = '44444444-4444-4444-8444-444444444444';
Schedule::query()->create([
    'id' => $id,
    'target_type' => Node::class,
    'target_id' => $actor->id,
    'host_node_id' => $actor->id,
    'name' => 'reverb-run-proof',
    'calendar' => '0 0 1 1 *',
    'command' => 'printf run-reverb-fixture',
    'timeout_seconds' => 120,
    'trigger' => 'swamp',
    'desired_timer_state' => 'enabled',
    'status' => 'active',
]);
$curl = curl_init("https://gateway.orbit/api/v1/schedules/$id/run");
curl_setopt_array($curl, [
    CURLOPT_POSTFIELDS => '{}',
    CURLOPT_HTTPHEADER => ['Accept: application/json', 'Content-Type: application/json', 'Idempotency-Key: reverb-schedule-run'],
    CURLOPT_CAINFO => "$dir/ca/root.pem",
    CURLOPT_PROXY => '',
    CURLOPT_RETURNTRANSFER => true,
    CURLOPT_TIMEOUT => 30,
]);
$response = curl_exec($curl);
if (curl_getinfo($curl, CURLINFO_RESPONSE_CODE) !== 202 || ! is_string($response)) {
    throw new RuntimeException('Unexpected Schedule run status '.curl_getinfo($curl, CURLINFO_RESPONSE_CODE).' '.(string) $response);
}
$decoded = json_decode($response, true, flags: JSON_THROW_ON_ERROR);
$operation = Operation::query()->findOrFail($decoded['data']['id']);
$expected = OperationBroadcaster::notice($operation);
$frames = "$dir/capture/frames.jsonl";
$deadline = hrtime(true) + 10_000_000_000;
do {
    foreach (is_file($frames) ? file($frames, FILE_IGNORE_NEW_LINES | FILE_SKIP_EMPTY_LINES) : [] as $line) {
        $frame = json_decode($line, true);
        if (($frame['event'] ?? null) !== 'operation.created' || $frame['channel'] !== 'private-orbit') {
            continue;
        }
        $event = json_decode($frame['data'], true, flags: JSON_THROW_ON_ERROR);
        if (($event['data']['kind'] ?? null) !== 'schedule.run') {
            continue;
        }
        if ($event['id'] !== $operation->id || $event['data'] !== $expected) {
            throw new RuntimeException('Operation created notice differs from PHP broadcaster.');
        }
        echo json_encode(['record' => $frame['event'], 'channel' => $frame['channel'], 'kind' => $expected['kind'], 'status' => $expected['status']], JSON_THROW_ON_ERROR)."\n";
        exit;
    }
    usleep(100_000);
} while (hrtime(true) < $deadline);
throw new RuntimeException('Schedule run operation.created notice was not delivered to the subscriber.');
