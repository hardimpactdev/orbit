<?php

declare(strict_types=1);

use App\Data\Schedules\ScheduleData;
use App\Models\Node;
use App\Models\Schedule;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

[$script, $dir, $backend] = $argv;
$actor = Node::query()->where('wireguard_ip', '10.232.0.2')->sole();
$command = 'printf create-reverb-fixture';
$keyFile = config()->string('orbit.schedule_material_key_file');
file_put_contents($keyFile, base64_encode(random_bytes(32))."\n");
chmod($keyFile, 0600);
DB::table('schedule_native_lease')->updateOrInsert(
    ['id' => 1],
    ['epoch' => 1, 'worker' => 'reverb-fixture', 'started_at' => time(), 'expires_at' => time() + 600],
);
$payload = [
    'target_type' => 'node',
    'target_id' => $actor->id,
    'name' => 'sealed-create-proof',
    'calendar' => '0 0 1 1 *',
    'command' => $command,
    'timeout_seconds' => 120,
    'start' => true,
];
$curl = curl_init('https://gateway.orbit/api/v1/schedules');
curl_setopt_array($curl, [
    CURLOPT_POSTFIELDS => json_encode($payload, JSON_THROW_ON_ERROR),
    CURLOPT_HTTPHEADER => ['Accept: application/json', 'Content-Type: application/json', 'Idempotency-Key: sealed-schedule-create'],
    CURLOPT_CAINFO => "$dir/ca/root.pem",
    CURLOPT_PROXY => '',
    CURLOPT_RETURNTRANSFER => true,
    CURLOPT_TIMEOUT => 15,
]);
$response = curl_exec($curl);
if (curl_getinfo($curl, CURLINFO_RESPONSE_CODE) !== 202 || ! is_string($response)) {
    throw new RuntimeException('Unexpected Schedule create status '.curl_getinfo($curl, CURLINFO_RESPONSE_CODE).' '.(string) $response);
}
$schedule = Schedule::query()->where('name', 'sealed-create-proof')->sole();
$expected = ScheduleData::fromModel($schedule)->toArray();
if ($expected['command'] !== $command || $expected['desired_timer_state'] !== 'enabled'
    || $schedule->runtime_owner !== 'rust_schedule_v1'
    || $schedule->getRawOriginal('command') !== ''
    || ! DB::table('schedule_native_material')->where('schedule_id', $schedule->id)->exists()
    || ! DB::table('schedule_native_effective')->where('schedule_id', $schedule->id)->exists()) {
    throw new RuntimeException('Fixture cron Schedule create storage or trigger differs.');
}
$frames = "$dir/capture/frames.jsonl";
$deadline = hrtime(true) + 10_000_000_000;
do {
    foreach (is_file($frames) ? file($frames, FILE_IGNORE_NEW_LINES | FILE_SKIP_EMPTY_LINES) : [] as $line) {
        $frame = json_decode($line, true);
        if (($frame['event'] ?? null) !== 'schedule.created' || $frame['channel'] !== 'private-orbit') {
            continue;
        }
        $event = json_decode($frame['data'], true, flags: JSON_THROW_ON_ERROR);
        if ($event['id'] !== $schedule->id || $event['data'] !== $expected) {
            throw new RuntimeException('Schedule created record differs from the PHP DTO.');
        }
        echo json_encode(['record' => $frame['event'], 'channel' => $frame['channel'], 'command_parity' => true], JSON_THROW_ON_ERROR)."\n";
        exit;
    }
    usleep(100_000);
} while (hrtime(true) < $deadline);
throw new RuntimeException('Schedule created record was not delivered to the subscriber.');
