<?php

declare(strict_types=1);

use App\Actions\Operations\CancelOperationAction;
use App\Data\Operations\OperationData;
use App\Domain\Broadcasting\RecordEventType;
use App\Domain\Instances\Power\ExecutorWakeNotices;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\OperationBudgetTable;
use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\RetiredOperationSettlement;
use App\Infrastructure\AgentView\WebSocketClient;
use App\Jobs\Operations\BroadcastOperationNotice;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\Node;
use App\Models\NodeAccess;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Bus;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Log;
use Illuminate\Support\Facades\Schema;
use Tests\Support\HandshakeCountingServe;

uses(LazilyRefreshDatabase::class);

/*
 * Durable Conn launches and the T3 restart left the registry. Their old Operations stay in the database as history: lists and shows
 * render them under their recorded kind. An open restart with a bound run still follows its native terminal result.
 */
const REMOVED_CONN_KINDS = ['conn.launch' => 'conn_profile', 'conn.launch_inspect' => 'instance', 'conn.launch_dispatch' => 'instance',
    'conn.environment_restart' => 'instance'];

beforeEach(function (): void {
    $this->gateway = Node::withoutEvents(static fn (): Node => Node::query()->create(['name' => 'gateway', 'status' => 'active', 'platform' => 'linux',
        'public_ssh_host' => '10.44.0.2', 'wireguard_ip' => '10.44.0.2', 'user' => 'orbit']));
    $this->gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
});

/** An Operation of a removed kind as the old Gateway stored it. */
function removedConnOperation(string $kind, OperationStatus $status, int $minutes = 90, array $state = [], int $attempts = 0): Operation
{
    $terminal = $status->terminal();

    return Operation::query()->create(['kind' => $kind, 'target_type' => REMOVED_CONN_KINDS[$kind], 'target_id' => 9,
        'node_id' => Node::query()->value('id'), 'input' => ['launch_operation_id' => 3], 'status' => $status,
        'result' => $status === OperationStatus::Succeeded ? ['answer' => 'restarted'] : null,
        'error_code' => $status === OperationStatus::Failed ? 'conn.launch_workspace_failed' : null,
        'lock_key' => $terminal ? null : REMOVED_CONN_KINDS[$kind].':9', 'state' => $state, 'attempts' => $attempts,
        'started_at' => now()->subMinutes($minutes), 'finished_at' => $terminal ? now()->subMinutes($minutes - 5) : null]);
}

it('has no registry entry or budget for the removed kinds', function (string $kind): void {
    expect(OperationKinds::names())->not->toContain($kind)
        ->and(app(DirectOperation::class)->definition($kind))->toBeNull()
        ->and(OperationBudgetTable::SecondsByKind)->not->toHaveKey($kind);
})->with(array_keys(REMOVED_CONN_KINDS));

it('lists and shows an old Operation of a removed kind in every state under its recorded kind', function (string $kind, OperationStatus $status): void {
    $operation = removedConnOperation($kind, $status);
    $api = test()->withServerVariables(['REMOTE_ADDR' => '10.44.0.2']);

    $list = $api->getJson('/api/v1/operations?kind='.$kind)->assertOk();
    $show = $api->getJson('/api/v1/operations/'.$operation->id)->assertOk();

    expect(array_column($list->json('data'), 'id'))->toBe([$operation->id])
        ->and($list->json('data.0'))->toMatchArray(['kind' => $kind, 'status' => $status->value])
        ->and($show->json('data'))->toMatchArray(['id' => $operation->id, 'kind' => $kind, 'status' => $status->value])
        ->and(OperationData::summary($operation->refresh())->toArray())->toMatchArray(['kind' => $kind, 'status' => $status->value]);
})->with(array_keys(REMOVED_CONN_KINDS))
    ->with([OperationStatus::Queued, OperationStatus::Running, OperationStatus::Waiting, OperationStatus::Succeeded, OperationStatus::Failed,
        OperationStatus::Cancelled, OperationStatus::Interrupted]);

it('leaves a finished Operation of a removed kind as it is on a reconcile pass', function (string $kind, OperationStatus $status): void {
    $operation = removedConnOperation($kind, $status);
    $before = $operation->refresh()->toArray();

    app()->call([new ReconcileSwampOperations, 'handle']);

    expect($operation->refresh()->toArray())->toBe($before);
})->with(array_keys(REMOVED_CONN_KINDS))
    ->with([OperationStatus::Succeeded, OperationStatus::Failed, OperationStatus::Cancelled, OperationStatus::Interrupted]);

it('ends an open Operation of a removed kind at its budget on a reconcile pass, and frees its target', function (string $kind): void {
    $young = removedConnOperation($kind, OperationStatus::Running, minutes: 5);
    $young->forceFill(['target_id' => 10, 'lock_key' => REMOVED_CONN_KINDS[$kind].':10'])->save();
    $stale = removedConnOperation($kind, OperationStatus::Running, minutes: 31,
        state: $kind === 'conn.environment_restart' ? [] : ['swamp_run_id' => 'ea55ab37-bcbe-4459-81dc-cbb397e7d870'], attempts: 1);

    app()->call([new ReconcileSwampOperations, 'handle']);

    expect(RetiredOperationSettlement::retired($stale))->toBeTrue()
        ->and($stale->refresh()->status)->toBe(OperationStatus::Failed)
        ->and($stale->error_code)->toBe('operation.timed_out')
        ->and($stale->lock_key)->toBeNull()
        ->and($young->refresh()->status)->toBe(OperationStatus::Running);
})->with(array_keys(REMOVED_CONN_KINDS));

it('cancels an open retired environment restart on a core cancel request', function (): void {
    $operation = removedConnOperation('conn.environment_restart', OperationStatus::Running, minutes: 5);

    test()->withServerVariables(['REMOTE_ADDR' => '10.44.0.2'])->call('POST', '/api/v1/operations/'.$operation->id.'/cancel', [], [], [], ['CONTENT_TYPE' => 'application/json', 'HTTP_ACCEPT' => 'application/json'], '{}')
        ->assertJsonPath('data.status', 'cancelled');

    expect($operation->refresh()->lock_key)->toBeNull();
});

it('refuses core cancellation of private launch history before changing the Operation', function (string $kind, string $targetType): void {
    $node = static fn (string $name, string $ip): Node => Node::withoutEvents(static fn (): Node => Node::query()->create([
        'name' => $name, 'wireguard_ip' => $ip, 'public_ssh_host' => $ip, 'platform' => 'linux', 'user' => 'orbit', 'status' => 'active',
    ]));
    $host = $node('host', '10.44.0.3');
    $caller = $node('caller', '10.44.0.4');
    $sibling = $node('sibling', '10.44.0.5');
    foreach ([$caller, $sibling] as $peer) {
        NodeAccess::query()->create(['consumer_node_id' => $peer->id, 'serving_node_id' => $host->id]);
    }

    $operation = Operation::query()->create(['kind' => $kind, 'target_type' => $targetType, 'target_id' => 9, 'node_id' => $host->id,
        'input' => ['caller_node_id' => $caller->id], 'triggered_by' => 'node:'.$caller->id, 'status' => OperationStatus::Running, 'lock_key' => $targetType.':9']);
    $url = '/api/v1/operations/'.$operation->id;
    test()->withServerVariables(['REMOTE_ADDR' => $caller->wireguard_ip])->getJson($url)->assertOk()->assertJsonPath('data.status', 'running');
    $before = $operation->refresh()->getAttributes();

    test()->withServerVariables(['REMOTE_ADDR' => $sibling->wireguard_ip])->call('POST', $url.'/cancel', [], [], [],
        ['CONTENT_TYPE' => 'application/json', 'HTTP_ACCEPT' => 'application/json'], '{}')->assertNotFound();

    expect($operation->refresh()->getAttributes())->toBe($before);
})->with([
    'launch by kind alone' => ['conn.launch', 'instance'],
    'launch inspection' => ['conn.launch_inspect', 'instance'],
    'launch dispatch' => ['conn.launch_dispatch', 'instance'],
    'historical profile target alone' => ['instance.create', 'conn_profile'],
]);

it('keeps executor_wake_notices.reconcile_conn writable across rollout and rollback while defaulting to false for the new writer', function (): void {
    expect(Schema::hasColumn('executor_wake_notices', 'reconcile_conn'))->toBeTrue();

    // Recreate the pre-migration schema (NOT NULL without default) with an in-flight row and re-run the retirement migration.
    Schema::drop('executor_wake_notices');
    Schema::create('executor_wake_notices', function (Blueprint $table): void {
        $table->id();
        $table->unsignedBigInteger('operation_id');
        $table->string('type');
        $table->string('channel');
        $table->json('notice');
        $table->boolean('reconcile_conn');
    });

    $operation = removedConnOperation('conn.launch', OperationStatus::Running, minutes: 5);
    $preMigrationId = DB::table('executor_wake_notices')->insertGetId([
        'operation_id' => $operation->id,
        'type' => RecordEventType::OperationUpdated->value,
        'channel' => 'orbit',
        'notice' => json_encode(['status' => 'queued'], JSON_THROW_ON_ERROR),
        'reconcile_conn' => true,
    ]);

    (require database_path('migrations/2027_04_03_000103_retire_conn_launches.php'))->up();

    expect(Schema::hasColumn('executor_wake_notices', 'reconcile_conn'))->toBeTrue()
        ->and((bool) DB::table('executor_wake_notices')->where('id', $preMigrationId)->value('reconcile_conn'))->toBeTrue();

    // Outgoing Gateway writer still inserts reconcile_conn explicitly during rollout and rollback.
    $outgoingTrueId = DB::table('executor_wake_notices')->insertGetId([
        'operation_id' => $operation->id,
        'type' => RecordEventType::OperationUpdated->value,
        'channel' => 'orbit',
        'notice' => json_encode(['status' => 'succeeded'], JSON_THROW_ON_ERROR),
        'reconcile_conn' => true,
    ]);
    $outgoingFalseId = DB::table('executor_wake_notices')->insertGetId([
        'operation_id' => $operation->id,
        'type' => RecordEventType::OperationUpdated->value,
        'channel' => 'operation.'.$operation->id,
        'notice' => json_encode(['status' => 'running'], JSON_THROW_ON_ERROR),
        'reconcile_conn' => false,
    ]);

    expect((bool) DB::table('executor_wake_notices')->where('id', $outgoingTrueId)->value('reconcile_conn'))->toBeTrue()
        ->and((bool) DB::table('executor_wake_notices')->where('id', $outgoingFalseId)->value('reconcile_conn'))->toBeFalse();

    // New Gateway writer omits reconcile_conn and receives false from the schema default.
    app(ExecutorWakeNotices::class)->record($operation, RecordEventType::OperationUpdated, ['status' => 'running'], 'orbit');
    $newWriterRow = DB::table('executor_wake_notices')->orderByDesc('id')->first();

    expect($newWriterRow)->not->toBeNull()
        ->and($newWriterRow->reconcile_conn)->not->toBeNull()
        ->and((bool) $newWriterRow->reconcile_conn)->toBeFalse();

    Bus::fake([BroadcastOperationNotice::class]);
    app(ExecutorWakeNotices::class)->relay($operation->id);

    Bus::assertDispatchedTimes(BroadcastOperationNotice::class, 4);
    expect(DB::table('executor_wake_notices')->count())->toBe(0);
});

it('preserves launch intent and dispatch data for the draining and rolled-back Gateway', function (): void {
    // Start at the schema shipped by the outgoing Gateway.
    Schema::dropIfExists('conn_launch_intents');
    (require database_path('migrations/2027_03_07_000000_create_conn_launch_intents_table.php'))->up();
    $launch = removedConnOperation('conn.launch', OperationStatus::Running);
    $intents = DB::table('conn_launch_intents');
    $intents->insert(['operation_id' => $launch->id, 'request' => '{"target":"one"}', 'dispatch' => '{"step":"ready"}']);

    (require database_path('migrations/2027_04_03_000103_retire_conn_launches.php'))->up();

    expect((array) $intents->clone()->where('operation_id', $launch->id)->first())->toMatchArray(['request' => '{"target":"one"}', 'dispatch' => '{"step":"ready"}'])
        ->and(DB::table('sqlite_schema')->where('name', 'operations_version_launch_retry')->exists())->toBeTrue()
        ->and(DB::table('operation_version_dependencies')->where('kind', 'conn.launch')->where('child_kind', 'conn.launch_dispatch')->exists())->toBeTrue();
    $launch->update(['lock_key' => null]);
    $next = removedConnOperation('conn.launch', OperationStatus::Queued);
    $intents->insert(['operation_id' => $next->id, 'request' => '{"target":"two"}']);
    expect($intents->where('operation_id', $next->id)->value('request'))->toBe('{"target":"two"}');
});

function retiredConnServe(): HandshakeCountingServe
{
    $serve = new HandshakeCountingServe;
    config(['swamp.address' => 'swamp.test', 'swamp.ca_path' => __FILE__, 'swamp.read_token' => 'read-token', 'swamp.run_token' => 'run-token']);
    app()->instance(WebSocketClient::class, $serve);

    return $serve;
}

it('settles a receipt-backed restart from the engine and never reads its synthetic ID from Swamp', function (bool $finished): void {
    $result = ['answer' => 'busy', 'reason' => 'processes', 'terminals' => 1, 'commands' => 2];
    $operation = removedConnOperation('conn.environment_restart', OperationStatus::Running, minutes: 1);
    $engine = ['owner' => 'rust', 'started_ms' => now()->subMinute()->getTimestampMs(), 'deadline_ms' => now()->addMinutes(2)->getTimestampMs(),
        'receipt_plan' => ['kind' => $operation->kind, 'fence' => $operation->lock_key]];
    $operation->update(['state' => ['swamp_run_id' => 'engine-'.$operation->id, 'engine' => $engine]]);
    $serve = retiredConnServe();
    $serve->answer = static fn (array $frame): array => ['id' => $frame['id'], 'type' => 'error'];
    app()->call([new ReconcileSwampOperations, 'handle']);
    expect($operation->refresh()->lock_key)->toBe('instance:9')->and($serve->frames)->toBeEmpty();

    if ($finished) {
        $operation->update(['state' => [...$operation->state, 'engine' => [...$engine, 'finished_ms' => now()->getTimestampMs(),
            'receipt_outcome' => ['status' => 'succeeded'], 'restart_result' => $result]]]);
    } else {
        $this->travel(32)->minutes();
    }
    app()->call([new ReconcileSwampOperations, 'handle']);

    expect($operation->refresh()->status)->toBe($finished ? OperationStatus::Succeeded : OperationStatus::Failed)
        ->and($operation->error_code)->toBe($finished ? null : 'operation.timed_out')->and($operation->lock_key)->toBeNull()
        ->and($serve->frames)->toBeEmpty();
    test()->withServerVariables(['REMOTE_ADDR' => '10.44.0.2'])->getJson('/api/v1/operations/'.$operation->id)
        ->assertOk()->assertJsonPath('data.result', $finished ? $result : ['error_code' => 'operation.timed_out']);
})->with(['committed receipt' => true, 'abandoned plan' => false]);

it('recovers an uncertain restart before releasing its Instance lock', function (bool $found, bool $expired): void {
    $operation = removedConnOperation('conn.environment_restart', OperationStatus::Running, minutes: 5);
    $workflow = 'operation-conn-environment-restart';
    $start = ['key' => 'operation:'.$operation->id, 'workflow' => $workflow];
    $operation->update(['state' => ['swamp_start' => $start], 'error_code' => 'swamp.start_uncertain']);
    if ($expired) {
        $operation->update(['status' => OperationStatus::Failed, 'error_code' => 'operation.timed_out', 'finished_at' => now()->subHours(2),
            'cancel_requested_at' => now()->subHours(2), 'state' => [...$operation->state, 'native_timeout' => ['budget_seconds' => 600]]]);
    }
    $status = $operation->status;
    $finishedAt = $operation->finished_at?->toISOString();
    $id = 'ea55ab37-bcbe-4459-81dc-cbb397e7d870';
    $identity = ['operation_id' => $operation->id, 'node_id' => $operation->node_id, 'kind' => $operation->kind];
    $serve = retiredConnServe();
    $search = ['runId' => $id, 'workflowName' => $workflow, 'inputs' => $identity, 'tags' => ['orbit_start_key' => 'different']];
    $runStatus = 'running';
    $serve->answer = static function (array $frame) use (&$search, &$runStatus, $id, $workflow, $identity): array {
        $data = match ($frame['type']) {
            'workflow.run.search' => ['total' => $search === null ? 0 : 1, 'data' => ['results' => $search === null ? [] : [$search]]],
            'workflow.history.get' => ['data' => ['id' => $id, 'status' => $runStatus, 'workflowName' => $workflow, 'inputs' => $identity]],
            'workflow.cancel' => ['data' => ['runId' => $id, 'status' => 'cancellation_requested']],
        };

        return ['type' => $frame['type'], 'id' => $frame['id'], 'payload' => $data];
    };

    app(CancelOperationAction::class)->execute($operation);
    app()->call([new ReconcileSwampOperations, 'handle']);
    expect($operation->refresh()->status)->toBe($status)->and($operation->lock_key)->toBe('instance:9')
        ->and($serve->frames[0]['type'] ?? null)->toBe('workflow.run.search')
        ->and($serve->frames[0]['payload']['tags'])->toBe(['orbit_start_key' => $start['key']]);

    $search = $found ? [...$search, 'tags' => ['orbit_start_key' => $start['key']]] : null;
    app()->call([new ReconcileSwampOperations, 'handle']);
    if ($found) {
        expect($operation->refresh()->state['swamp_run_id'])->toBe($id)->and($operation->lock_key)->toBe('instance:9')
            ->and(array_column($serve->frames, 'type'))->toContain('workflow.cancel');
        $runStatus = 'cancelled';
        app()->call([new ReconcileSwampOperations, 'handle']);
    }
    expect($operation->refresh()->lock_key)->toBeNull()->and($operation->status)->toBe($expired ? OperationStatus::Failed : OperationStatus::Cancelled)
        ->and(array_column($serve->frames, 'type'))->not->toContain('workflow.run');
    if ($expired) {
        expect($operation->finished_at->toISOString())->toBe($finishedAt)->and($operation->error_code)->toBe('operation.timed_out');
    }
})->with(['accepted start' => true, 'verified non-start' => false])->with(['open' => false, 'previous timeout' => true]);

it('deletes only the retiring dispatch private vault key and logs a failed deletion safely', function (bool $available, bool $cancel): void {
    $operation = removedConnOperation('conn.launch_dispatch', OperationStatus::Running, state: ['swamp_run_id' => 'ea55ab37-bcbe-4459-81dc-cbb397e7d870'], attempts: 1);
    $serve = retiredConnServe();
    $serve->answer = static fn (array $frame): array => ['id' => $frame['id'], ...($available
        ? ['type' => $frame['type'], 'payload' => ['data' => []]] : ['type' => 'error', 'error' => ['message' => 'private vault diagnostic']])];
    Log::spy();
    if ($cancel) {
        app(CancelOperationAction::class)->execute($operation);
    }
    app()->call([new ReconcileSwampOperations, 'handle']);
    app()->call([new ReconcileSwampOperations, 'handle']);

    expect($operation->refresh()->status)->toBe($cancel ? OperationStatus::Cancelled : OperationStatus::Failed)
        ->and(array_column($serve->frames, 'type'))->toBe(['vault.delete'])
        ->and($serve->frames[0]['payload'])->toBe(['vaultName' => 'orbit-control-inputs', 'key' => 'conn-launch-dispatch-'.$operation->id]);
    if (! $available) {
        Log::shouldHaveReceived('warning')->once()->withArgs(static fn (string $message, array $context): bool => ($context['operation_id'] ?? null) === $operation->id && ! str_contains($message.json_encode($context), 'private vault diagnostic'));
    }
})->with(['deleted' => true, 'vault unavailable' => false])->with(['cancel' => true, 'expiry' => false]);

it('drains a signed restart order through its latest publication window before retiring on cancel', function (): void {
    $operation = removedConnOperation('conn.environment_restart', OperationStatus::Running);
    $now = now()->getTimestampMs();
    $operation->update(['state' => ['swamp_run_id' => 'engine-'.$operation->id, 'engine' => ['owner' => 'rust',
        'deadline_ms' => $now - 1000, 'receipt_publication' => ['step' => 'restart', 'expires_ms' => $now + 8_000]]]]);
    OperationEngineStep::query()->create(['operation_id' => $operation->id, 'name' => 'restart', 'action' => 'systemd.unit.restart',
        'node_id' => $operation->node_id, 'target' => (string) $operation->node_id, 'after' => [], 'status' => 'sent',
        'budget_ms' => 100_000, 'resend_ms' => 10_000, 'first_order_expires_ms' => $now - 120_000]);

    app(CancelOperationAction::class)->execute($operation);
    $this->travel(100)->seconds();
    app()->call([new ReconcileSwampOperations, 'handle']);
    expect($operation->refresh()->lock_key)->toBe('instance:9')->and($operation->status)->toBe(OperationStatus::Running);

    $this->travel(9)->seconds();
    app()->call([new ReconcileSwampOperations, 'handle']);
    expect($operation->refresh()->lock_key)->toBeNull()->and($operation->status)->toBe(OperationStatus::Cancelled);
});

it('removes the settled child copy if the old launch coordinator stopped before cleanup', function (): void {
    $launch = removedConnOperation('conn.launch', OperationStatus::Running);
    $dispatch = removedConnOperation('conn.launch_dispatch', OperationStatus::Succeeded);
    $dispatch->update(['input' => ['launch_operation_id' => $launch->id]]);
    $launch->update(['state' => ['launch_dispatch_operation_id' => $dispatch->id]]);
    $serve = retiredConnServe();
    $serve->answer = static fn (array $frame): array => ['id' => $frame['id'], 'type' => $frame['type'], 'payload' => ['data' => []]];

    app()->call([new ReconcileSwampOperations, 'handle']);

    expect($launch->refresh()->status)->toBe(OperationStatus::Failed)->and($dispatch->refresh()->status)->toBe(OperationStatus::Succeeded)
        ->and(array_column($serve->frames, 'payload'))->toBe([['vaultName' => 'orbit-control-inputs', 'key' => 'conn-launch-dispatch-'.$dispatch->id]]);
});
