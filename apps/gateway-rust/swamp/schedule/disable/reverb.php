<?php

declare(strict_types=1);

use App\Data\Schedules\ScheduleData;
use App\Domain\Schedules\SchedulePrivateMaterial;
use App\Models\Node;
use App\Models\Schedule;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

[$script, $dir, $backend] = $argv;
$id = '55ef0acc-8d20-416f-9080-473422752da6';
$actor = Node::query()->where('wireguard_ip', '10.232.0.2')->sole();
$command = 'printf fixture';
$keyFile = config()->string('orbit.schedule_material_key_file');
file_put_contents($keyFile, base64_encode(random_bytes(32))."\n");
chmod($keyFile, 0600);
$schedule = new Schedule([
    'id' => $id, 'target_type' => Node::class, 'target_id' => $actor->id, 'host_node_id' => $actor->id,
    'name' => 'sealed disable proof', 'calendar' => '0 0 1 1 *', 'command' => '',
    'desired_timer_state' => 'enabled',
    'trigger' => 'swamp', 'status' => 'active',
]);
$schedule->forceFill(['runtime_owner' => 'rust_schedule_v1'])->save();
DB::table('schedule_native_definitions')->insert([
    'schedule_id' => $id, 'revision' => 'fixture-definition', 'material_revision' => 'fixture-material',
    'command_sha256' => hash('sha256', $command), 'placement_hash' => str_repeat('0', 64), 'trigger_epoch' => 1,
]);
app(SchedulePrivateMaterial::class)->put($schedule, 'fixture-material', $command);
DB::table('schedule_native_triggers')->insert([
    'schedule_id' => $id, 'definition_revision' => 'fixture-definition', 'epoch' => 1,
    'enabled_after' => time(), 'cursor' => time(), 'next_due' => time() + 3600,
]);
$path = "/api/v1/schedules/$id/disable";
$curl = curl_init(($backend === 'rust' ? 'http://127.0.0.1' : 'https://gateway.orbit').$path);
$headers = ['Accept: application/json', 'Content-Type: application/json', 'Idempotency-Key: sealed-schedule-disable'];
if ($backend === 'rust') {
    // Exercise the existing trusted adapter while public Schedule ownership stays in PHP.
    $headers[] = 'X-Orbit-Ingress-Peer: 10.232.0.2';
    $headers[] = 'X-Orbit-Ingress-Fingerprint: '.str_repeat('a', 64);
    curl_setopt($curl, CURLOPT_UNIX_SOCKET_PATH, "$dir/ws.sock");
} else {
    curl_setopt($curl, CURLOPT_CAINFO, "$dir/ca/root.pem");
}
curl_setopt_array($curl, [
    CURLOPT_POSTFIELDS => $backend === 'rust'
        ? json_encode(['caller_node_id' => $actor->id, 'operation_version' => 1], JSON_THROW_ON_ERROR)
        : '{}',
    CURLOPT_HTTPHEADER => $headers,
    CURLOPT_PROXY => '',
    CURLOPT_RETURNTRANSFER => true,
    CURLOPT_TIMEOUT => 8,
]);
$response = curl_exec($curl);
if (curl_getinfo($curl, CURLINFO_RESPONSE_CODE) !== 202 || ! is_string($response)) {
    throw new RuntimeException('Unexpected Schedule disable status '.curl_getinfo($curl, CURLINFO_RESPONSE_CODE));
}
$expected = ScheduleData::fromModel($schedule->refresh())->toArray();
if ($expected['command'] !== $command || $expected['desired_timer_state'] !== 'disabled'
    || $schedule->getRawOriginal('command') !== '' || DB::table('schedule_native_triggers')->where('schedule_id', $id)->exists()) {
    throw new RuntimeException('Fixture command storage or Schedule disable result differs.');
}
$frames = "$dir/capture/frames.jsonl";
$deadline = hrtime(true) + 10_000_000_000;
do {
    foreach (is_file($frames) ? file($frames, FILE_IGNORE_NEW_LINES | FILE_SKIP_EMPTY_LINES) : [] as $line) {
        $frame = json_decode($line, true);
        if (($frame['event'] ?? null) !== 'schedule.updated' || $frame['channel'] !== 'private-orbit') {
            continue;
        }
        $event = json_decode($frame['data'], true, flags: JSON_THROW_ON_ERROR);
        if ($event['id'] !== $id || $event['data'] !== $expected) {
            throw new RuntimeException('Schedule record differs from the PHP DTO.');
        }
        echo json_encode(['record' => $frame['event'], 'channel' => $frame['channel'], 'command_parity' => true], JSON_THROW_ON_ERROR)."\n";
        exit;
    }
    usleep(100_000);
} while (hrtime(true) < $deadline);
throw new RuntimeException('Schedule record was not delivered to the subscriber.');
