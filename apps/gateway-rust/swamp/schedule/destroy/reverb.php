<?php

declare(strict_types=1);

use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Schedule;
use Illuminate\Contracts\Console\Kernel;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

[$script, $dir, $backend] = $argv;
$actor = Node::query()->where('wireguard_ip', '10.232.0.2')->sole();
$parts = preg_split('/\s+/', trim(file_get_contents("$dir/swamp-ssh.pub")));
NodeRole::query()->firstOrCreate(['node_id' => $actor->id, 'role' => 'swamp'], ['status' => 'active']);
Node::withoutEvents(static function () use ($actor, $parts): void {
    $actor->forceFill([
        'user' => 'orbit',
        'ssh_host_key_type' => $parts[0],
        'ssh_host_key' => $parts[1],
    ])->save();
});
$id = '77777777-7777-4777-8777-777777777777';
Schedule::query()->create([
    'id' => $id,
    'target_type' => Node::class,
    'target_id' => $actor->id,
    'host_node_id' => $actor->id,
    'name' => 'reverb-destroy-proof',
    'calendar' => '0 0 1 1 *',
    'command' => 'printf destroy-reverb-fixture',
    'timeout_seconds' => 120,
    'trigger' => 'swamp',
    'desired_timer_state' => 'disabled',
    'status' => 'active',
    'swamp_workflow_id' => null,
]);
$curl = curl_init("https://gateway.orbit/api/v1/schedules/$id");
curl_setopt_array($curl, [
    CURLOPT_CUSTOMREQUEST => 'DELETE',
    CURLOPT_POSTFIELDS => '{}',
    CURLOPT_HTTPHEADER => ['Accept: application/json', 'Content-Type: application/json', 'Idempotency-Key: reverb-schedule-destroy'],
    CURLOPT_CAINFO => "$dir/ca/root.pem",
    CURLOPT_PROXY => '',
    CURLOPT_RETURNTRANSFER => true,
    CURLOPT_TIMEOUT => 30,
]);
$response = curl_exec($curl);
if (curl_getinfo($curl, CURLINFO_RESPONSE_CODE) !== 202 || ! is_string($response)) {
    throw new RuntimeException('Unexpected Schedule destroy status '.curl_getinfo($curl, CURLINFO_RESPONSE_CODE).' '.(string) $response);
}
if (Schedule::query()->whereKey($id)->exists()) {
    throw new RuntimeException('Schedule row was not deleted.');
}
$expected = ['id' => $id, 'name' => 'reverb-destroy-proof'];
$frames = "$dir/capture/frames.jsonl";
$deadline = hrtime(true) + 10_000_000_000;
do {
    foreach (is_file($frames) ? file($frames, FILE_IGNORE_NEW_LINES | FILE_SKIP_EMPTY_LINES) : [] as $line) {
        $frame = json_decode($line, true);
        if (($frame['event'] ?? null) !== 'schedule.deleted' || $frame['channel'] !== 'private-orbit') {
            continue;
        }
        $event = json_decode($frame['data'], true, flags: JSON_THROW_ON_ERROR);
        if ($event['id'] !== $id || $event['data'] !== $expected) {
            throw new RuntimeException('Schedule deleted record differs from PHP broadcaster.');
        }
        echo json_encode(['record' => $frame['event'], 'channel' => $frame['channel'], 'name' => $expected['name']], JSON_THROW_ON_ERROR)."\n";
        exit;
    }
    usleep(100_000);
} while (hrtime(true) < $deadline);
throw new RuntimeException('Schedule deleted record was not delivered to the subscriber.');
