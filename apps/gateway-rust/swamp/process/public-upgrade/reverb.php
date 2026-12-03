<?php

declare(strict_types=1);

use App\Domain\Operations\OperationBroadcaster;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Process;
use App\Models\ProcessArtifact;
use Illuminate\Contracts\Console\Kernel;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

[$script, $dir, $backend] = $argv;
$actor = Node::query()->where('wireguard_ip', '10.232.0.2')->sole();
$process = Process::query()->create([
    'owner_type' => Node::class,
    'owner_id' => $actor->id,
    'name' => 'reverb-upgrade-proc',
    'runtime' => 'systemd',
    'working_directory' => '/tmp',
    'runtime_config' => ['command' => ['/opt/demo/current/demo-bin', '--serve']],
    'restart_policy' => 'on-failure',
    'desired_state' => 'running',
    'status' => 'active',
    'keep_alive' => false,
    'restart_on_deploy' => true,
]);
ProcessArtifact::query()->create([
    'process_id' => $process->id,
    'source' => 'github-release',
    'repository' => 'example/demo',
    'asset' => 'demo-{version}.tar.gz',
    'binary' => 'demo-bin',
    'version' => '1.2.3',
]);
$curl = curl_init("https://gateway.orbit/api/v1/processes/{$process->id}/upgrade");
curl_setopt_array($curl, [
    CURLOPT_POSTFIELDS => json_encode(['version' => 'v1.2.3'], JSON_THROW_ON_ERROR),
    CURLOPT_HTTPHEADER => ['Accept: application/json', 'Content-Type: application/json', 'Idempotency-Key: reverb-process-upgrade'],
    CURLOPT_CAINFO => "$dir/ca/root.pem",
    CURLOPT_PROXY => '',
    CURLOPT_RETURNTRANSFER => true,
    CURLOPT_TIMEOUT => 30,
]);
$response = curl_exec($curl);
if (curl_getinfo($curl, CURLINFO_RESPONSE_CODE) !== 202 || ! is_string($response)) {
    throw new RuntimeException('Unexpected Process upgrade status '.curl_getinfo($curl, CURLINFO_RESPONSE_CODE).' '.(string) $response);
}
$decoded = json_decode($response, true, flags: JSON_THROW_ON_ERROR);
$operation = Operation::query()->findOrFail($decoded['data']['id']);
$expected = OperationBroadcaster::notice($operation);
$frames = "$dir/capture/frames.jsonl";
$deadline = hrtime(true) + 10_000_000_000;
do {
    foreach (is_file($frames) ? file($frames, FILE_IGNORE_NEW_LINES | FILE_SKIP_EMPTY_LINES) : [] as $line) {
        $frame = json_decode($line, true);
        if (! in_array($frame['event'] ?? null, ['operation.created', 'operation.updated'], true) || $frame['channel'] !== 'private-orbit') {
            continue;
        }
        $event = json_decode($frame['data'], true, flags: JSON_THROW_ON_ERROR);
        if (($event['data']['kind'] ?? null) !== 'process.upgrade' || ($event['data']['status'] ?? null) !== 'succeeded') {
            continue;
        }
        if ($event['id'] !== $operation->id || $event['data'] !== $expected) {
            throw new RuntimeException('Operation notice differs from PHP broadcaster.');
        }
        echo json_encode(['channel' => $frame['channel'], 'kind' => $expected['kind'], 'status' => $expected['status'], 'sequence' => $expected['sequence']], JSON_THROW_ON_ERROR)."\n";
        exit;
    }
    usleep(100_000);
} while (hrtime(true) < $deadline);
throw new RuntimeException('Process upgrade succeeded operation notice was not delivered to the subscriber.');
