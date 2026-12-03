<?php

declare(strict_types=1);

use App\Data\Operations\OperationData;
use App\Domain\Broadcasting\RecordEventType;
use App\Domain\Instances\Power\ExecutorWakeNotices;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\OperationBudgetTable;
use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\RetiredOperationSettlement;
use App\Jobs\Operations\BroadcastOperationNotice;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Bus;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Schema;

uses(LazilyRefreshDatabase::class);

/*
 * Durable Conn launches and the T3 restart left the registry. Their old Operations stay in the database as history: lists and shows
 * render them under their recorded kind, and the reconcile pass ends an open one by its cancel request or its budget, as for every
 * retired kind (docs/reference/old-paths.md).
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
    $stale = removedConnOperation($kind, OperationStatus::Running, minutes: 31, state: ['swamp_run_id' => 'ea55ab37-bcbe-4459-81dc-cbb397e7d870'], attempts: 1);

    app()->call([new ReconcileSwampOperations, 'handle']);

    expect(RetiredOperationSettlement::retired($stale))->toBeTrue()
        ->and($stale->refresh()->status)->toBe(OperationStatus::Failed)
        ->and($stale->error_code)->toBe('operation.timed_out')
        ->and($stale->lock_key)->toBeNull()
        ->and($young->refresh()->status)->toBe(OperationStatus::Running);
})->with(array_keys(REMOVED_CONN_KINDS));

it('cancels an open Operation of a removed kind on a cancel request', function (string $kind): void {
    $operation = removedConnOperation($kind, OperationStatus::Running, minutes: 5);

    test()->withServerVariables(['REMOTE_ADDR' => '10.44.0.2'])->call('POST', '/api/v1/operations/'.$operation->id.'/cancel', [], [], [], ['CONTENT_TYPE' => 'application/json', 'HTTP_ACCEPT' => 'application/json'], '{}')
        ->assertJsonPath('data.status', 'cancelled');

    expect($operation->refresh()->lock_key)->toBeNull();
})->with(array_keys(REMOVED_CONN_KINDS));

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
