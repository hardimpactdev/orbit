<?php

declare(strict_types=1);

use App\Domain\Operations\OperationKinds;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\GatewayBus;
use App\Models\Instance;
use App\Models\Operation;
use App\Models\Task;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;
use Orbit\Extensions\Conn\Domain\ConnLaunchChild;
use Orbit\Extensions\Conn\Domain\ConnLaunchSettlement;

chdir(__DIR__.'/../../apps/gateway');
require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

if (GatewayBus::address() !== '10.45.0.1' || ! is_file('/run/orbit-proof-clones/gateway-env')) {
    throw new RuntimeException('The sleep fault requires the isolated proof Gateway.');
}
$mode = $argv[1] ?? null;
if (in_array($mode, ['active-task', 'conn-restore'], true)) {
    $id = $argv[2] ?? '';
    $instance = ctype_digit($id) ? Instance::query()->with('project')->findOrFail((int) $id) : null;
    if ($instance === null || ! str_starts_with($instance->project->slug, 'proof-clones-')) {
        throw new RuntimeException('The case input requires a disposable proof Instance.');
    }
    if ($mode === 'active-task') {
        // A stale active top-level task is an admission case input.
        $task = Task::query()->forceCreate(['taskable_type' => $instance->getMorphClass(), 'taskable_id' => $instance->id,
            'project_id' => $instance->project_id, 'title' => 'sleep proof stale task', 'brief' => 'Admission case input.', 'status' => 'running']);
        echo json_encode(['task' => $task->id], JSON_THROW_ON_ERROR), "\n";
        exit;
    }

    // Case input: this launch was cancelled after its owned wake and before dispatch. The real Conn cleanup worker
    // must recheck the living target, admit its restoration and wait for the signed receipt before finishing.
    $launch = DB::transaction(static function () use ($instance): Operation {
        $at = now();
        $caller = 'node:'.$instance->node_id;
        $launch = Operation::query()->create(['kind' => OperationKinds::ConnLaunch, 'target_type' => 'conn_profile', 'target_id' => 1,
            'node_id' => $instance->node_id, 'status' => 'running', 'cancel_requested_at' => $at, 'triggered_by' => $caller,
            'input' => ['project_id' => $instance->project_id, 'instance_id' => $instance->id], 'state' => ['launch_phase' => 'cancelling']]);
        $key = 'conn-launch:'.$launch->id.':wake:case-input';
        $wake = Operation::query()->create(['kind' => 'instance.wake', 'target_type' => 'instance', 'target_id' => $instance->id,
            'node_id' => $instance->node_id, 'triggered_by' => $caller, 'status' => 'succeeded', 'idempotency_key' => $key,
            'started_at' => $at->copy()->subSecond(), 'finished_at' => $at, 'state' => ['conn_launch_owner' => $launch->id]]);
        $launch->update(['state' => [...$launch->state,
            'launch_children' => [ConnLaunchChild::Wake->value => ['id' => $wake->id, 'key' => $key, 'owned' => true]]]]);

        return $launch;
    });
    $app->make(ConnLaunchSettlement::class)->advance($launch);
    echo json_encode(['launch' => $launch->id], JSON_THROW_ON_ERROR), "\n";
    exit;
}
$seconds = match ($argv[1] ?? null) {
    'pause' => 180,
    'resume' => -5,
    default => throw new RuntimeException('Expected pause or resume.'),
};
$consumer = match ($argv[2] ?? null) {
    'receipts' => 'RECEIPTS.gateway-receipts',
    'orders' => isset($argv[3]) && ctype_digit($argv[3]) ? 'ORDERS.node-'.$argv[3] : throw new RuntimeException('A Node is required.'),
    default => throw new RuntimeException('Expected receipts or orders.'),
};
$answer = $app->make(EngineBus::class)->client()->dispatch('$JS.API.CONSUMER.PAUSE.'.$consumer,
    ['pause_until' => gmdate(DATE_ATOM, time() + $seconds)]);
$data = json_decode((string) $answer, true, flags: JSON_THROW_ON_ERROR);
if (isset($data['error']) || ($data['paused'] ?? false) !== ($seconds > 0)) {
    throw new RuntimeException('JetStream did not change delivery for the selected consumer.');
}
