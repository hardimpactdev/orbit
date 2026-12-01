<?php

declare(strict_types=1);

use App\Domain\Broadcasting\RecordBroadcast;
use App\Infrastructure\Engine\RustFirewallNotices;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Event;

uses(LazilyRefreshDatabase::class);

it('relays committed operation and rule snapshots in order once with the original time and identity', function (): void {
    Event::fake([RecordBroadcast::class]);
    $table = DB::table('rust_firewall_notices');
    $snapshot = ['id' => 42, 'status' => 'running', 'sequence' => 5];
    $row = ['type' => 'operation.updated', 'fleet' => false, 'created_at' => '2026-01-02 03:04:05', 'notice' => json_encode($snapshot, JSON_THROW_ON_ERROR)];
    DB::beginTransaction();
    $table->insert($row);
    DB::rollBack();
    app(RustFirewallNotices::class)->relay();
    Event::assertNotDispatched(RecordBroadcast::class);

    $table->insert($row);
    $table->insert([...$row, 'fleet' => true, 'notice' => '{"id":42,"status":"succeeded","sequence":7}']);
    $table->insert([...$row, 'type' => 'firewall.deleted', 'fleet' => true, 'notice' => '{"id":3,"port":"8443","protocol":"tcp","source":"any"}']);
    app(RustFirewallNotices::class)->relay();
    app(RustFirewallNotices::class)->relay();
    $sent = Event::dispatched(RecordBroadcast::class)->map(static fn (array $args): RecordBroadcast => $args[0])->all();
    expect(array_map(static fn (RecordBroadcast $event): array => [$event->channel, $event->id, $event->type->value], $sent))->toBe([
        ['operation.42', 42, 'operation.updated'], ['operation.42', 42, 'operation.updated'],
        ['orbit', 42, 'operation.updated'], ['orbit', 3, 'firewall.deleted'],
    ])->and($sent[0]->broadcastWith())->toBe(['type' => 'operation.updated', 'id' => 42, 'at' => '2026-01-02T03:04:05+00:00', 'data' => $snapshot])
        ->and($table->count())->toBe(0);
});
