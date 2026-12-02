<?php

declare(strict_types=1);

use App\Domain\Broadcasting\RealtimeConnection;
use App\Domain\Broadcasting\RecordBroadcast;
use App\Domain\Executor\ExecutorOrderBroadcast;
use App\Infrastructure\Engine\RustFirewallNotices;
use App\Infrastructure\Executor\ExecutorResults;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Broadcasting\Broadcasters\PusherBroadcaster;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Redis\Events\CommandExecuted;
use Illuminate\Support\Facades\Broadcast;
use Illuminate\Support\Facades\Event;

/** Counts Valkey pushes on the fixture's dedicated server, including RPUSH inside the listener's EVAL. */
function resultPushes(): int
{
    $info = app('redis')->connection('gateway')->client()->executeRaw(['INFO', 'commandstats']);
    preg_match('/^cmdstat_rpush:calls=(\d+),/m', (string) $info, $matches);

    return (int) ($matches[1] ?? 0);
}

$phase = 'bootstrap';
try {
    [$script, $source, $backend, $action, $nodeId] = $argv;
    require $source.'/apps/gateway/vendor/autoload.php';
    $app = require $source.'/apps/gateway/bootstrap/app.php';
    $app->make(Kernel::class)->bootstrap();
    require $source.'/tools/swamp-proof-guest/executor-order.php';

    $phase = 'qualification';
    $node = Node::query()->findOrFail((int) $nodeId);
    $keyPath = storage_path('app/private/executor-proof.key');
    $configured = config('orbit.executor.signing_key');
    if (! is_file($keyPath) || (fileperms($keyPath) & 0777) !== 0600 || ! is_string($configured)
        || ! hash_equals(base64_encode(secret($keyPath)), $configured)) {
        throw new LogicException('Expected the fixture-only signing key.');
    }

    $realtime = app(RealtimeConnection::class);
    $connections = $realtime->all();
    if (count($connections) !== 1 || ! $realtime->configureBroadcasting($connections[0])) {
        throw new LogicException('Expected one serving Reverb.');
    }
    $broadcaster = Broadcast::connection('reverb');
    if (! $broadcaster instanceof PusherBroadcaster) {
        throw new LogicException('Expected the stock Reverb publisher.');
    }
    $members = $broadcaster->getPusher()->getPresenceUsers('presence-node.'.$node->id)->users;
    $ids = array_map(static fn (object $user): string => $user->id, $members);
    if (! in_array('agent.'.$node->id, $ids, true)
        || ! array_any($ids, static fn (string $id): bool => str_starts_with($id, 'gateway.'))) {
        throw new LogicException('Expected the authorized observer and listener.');
    }
    if ($action === 'qualify') {
        echo json_encode([
            'ready' => true,
            'node' => $node->id,
            'serving_reverb' => 1,
            'key_fingerprint' => hash('sha256', sodium_crypto_sign_publickey_from_secretkey(secret($keyPath))),
        ], JSON_THROW_ON_ERROR)."\n";

        return;
    }
    if ($action !== 'act' || ! in_array($backend, ['php', 'rust'], true)) {
        throw new LogicException('Expected the approved round trip.');
    }

    $phase = 'observe';
    $before = resultPushes();
    $lastId = Operation::query()->max('id') ?? 0;
    $orders = $notices = $pops = [];
    Event::listen(ExecutorOrderBroadcast::class, static function (ExecutorOrderBroadcast $event) use (&$orders): void {
        $orders[$event->order->operation][] = hash('sha256', $event->order->nonce);
    });
    Event::listen(RecordBroadcast::class, static function (RecordBroadcast $event) use (&$notices): void {
        $fields = array_keys($event->data);
        sort($fields);
        if ($fields === ['current_step', 'id', 'kind', 'sequence', 'status', 'target_id', 'target_type']) {
            $notices[$event->id][] = [$event->type->value, $event->data['sequence'], $event->data['status'], $event->channel];
        }
    });
    app('redis')->connection('gateway')->setEventDispatcher(app('events'));
    Event::listen(CommandExecuted::class, static function (CommandExecuted $event) use (&$pops): void {
        if (strtolower($event->command) === 'blpop') {
            $key = $event->parameters[0][0] ?? '';
            if (is_string($key)) {
                $pops[$key][] = $event->time;
            }
        }
    });

    $phase = 'round-trip';
    putenv('ORBIT_FIXTURE_EXECUTOR_PROOF_OWNER='.$backend);
    $answer = proofRoundTrip(['mode' => 'round_trip', 'node' => $node->id, 'count' => 1]);
    $trip = $answer['round_trips'][0];
    $id = (int) $trip['operation'];
    $pushes = resultPushes() - $before;
    if ($backend === 'rust') {
        app(RustFirewallNotices::class)->relay();
    }

    $phase = 'durable-read';
    $operation = Operation::query()->findOrFail($id);
    $line = $trip['line'];
    $nonceHash = hash('sha256', $trip['nonce']);
    $operationNotices = $notices[$id] ?? [];
    echo json_encode([
        'node' => $node->id,
        'operation' => $id,
        'operation_count' => Operation::query()->where('id', '>', $lastId)->where('kind', 'executor.proof')->count(),
        'owner' => $operation->state['executor_proof_owner'] ?? 'php',
        'status' => $operation->status->value,
        'code' => $operation->error_code,
        'accepted_ms' => $trip['accepted_ms'],
        'wait_ms' => $trip['wait_ms'],
        'wait_bound_ms' => $answer['wait_ms'],
        'latency_ms' => $trip['latency_ms'],
        'nonce_sha256' => $nonceHash,
        'binding' => $operation->operation_version === 1 && $operation->kind === 'executor.proof'
            && $operation->target_type === 'node' && $operation->target_id === $node->id && $operation->node_id === $node->id
            && $operation->lock_key === null && $operation->parent_operation_id === null
            && ($operation->input['action'] ?? null) === 'proof.noop',
        'child_count' => Operation::query()->where('parent_operation_id', $id)->count(),
        'attempts' => $operation->attempts,
        'has_workflow' => isset($operation->state['swamp_run_id']) || isset($operation->state['swamp_start']) || isset($operation->state['engine']),
        'first_receipt' => $trip['recorded'] === $line && $operation->executor_result === $line
            && $operation->executor_result_received_us > 0 && $operation->result === $line
            && ($line['status'] ?? null) === 'done' && ($line['repeat'] ?? null) === false
            && ($line['operation'] ?? null) === (string) $id && ($line['target'] ?? null) === (string) $node->id
            && ($line['action'] ?? null) === 'proof.noop',
        'signed_publishes' => ($orders[$id] ?? []) === [$nonceHash] ? 1 : 0,
        'valkey_pushes' => $pushes,
        'blpop_attempts' => count($pops[ExecutorResults::resultKey($id)] ?? []),
        'notices' => $operationNotices,
    ], JSON_THROW_ON_ERROR)."\n";
} catch (Throwable) {
    // Framework exceptions may contain a request URL with Reverb credentials.
    fwrite(STDERR, "Executor proof observation failed at {$phase}.\n");
    exit(1);
}
