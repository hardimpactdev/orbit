<?php

declare(strict_types=1);

use App\Domain\Operations\OperationStatus;
use App\Domain\Schedules\RustScheduleCron;
use App\Domain\Schedules\RustScheduleDue;
use App\Domain\Schedules\SchedulePrivateMaterial;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Schedule;
use Illuminate\Database\Events\QueryExecuted;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;

uses(LazilyRefreshDatabase::class);

it('fences a cron offer and advances the cursor only when a disposition is recorded', function (
    bool $missed, bool $busy, bool $sameSchedule, int $leaseEpoch, ?string $expected, bool $loseLease = false,
): void {
    $key = tempnam(sys_get_temp_dir(), 'schedule-key-');
    if ($key === false) {
        throw new RuntimeException('Could not create fixture key.');
    }
    try {
        chmod($key, 0600);
        file_put_contents($key, base64_encode(random_bytes(SODIUM_CRYPTO_SECRETBOX_KEYBYTES))."\n");
        config()->set([
            'orbit.schedule_material_key_file' => $key, 'orbit.rust_engine_socket' => '/fixture/engine.sock',
            'orbit.schedule_due_concurrency' => 1, 'orbit.schedule_transient_recipients' => '{}',
        ]);
        $node = Node::withoutEvents(fn (): Node => Node::query()->create([
            'name' => 'schedule-due', 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => '10.44.0.2',
            'public_ssh_host' => '10.44.0.2', 'user' => 'orbit',
        ]));
        $schedule = new Schedule([
            'target_type' => Node::class, 'target_id' => $node->id, 'host_node_id' => $node->id, 'name' => 'due',
            'calendar' => '* * * * *', 'command' => '', 'status' => 'active', 'desired_timer_state' => 'enabled',
        ]);
        $schedule->runtime_owner = RustScheduleCron::Owner;
        $schedule->save();
        DB::table('schedule_native_definitions')->insert([
            'schedule_id' => $schedule->id, 'revision' => 'definition', 'material_revision' => 'material',
            'command_sha256' => hash('sha256', 'true'), 'placement_hash' => str_repeat('a', 64), 'trigger_epoch' => 3,
        ]);
        app(SchedulePrivateMaterial::class)->put($schedule, 'material', 'true');
        $at = time() - 2;
        DB::table('schedule_native_lease')->insert([
            'id' => 1, 'epoch' => 4, 'worker' => 'fixture', 'started_at' => $at - 100, 'expires_at' => $at + 120,
        ]);
        DB::table('schedule_native_triggers')->insert([
            'schedule_id' => $schedule->id, 'definition_revision' => 'definition', 'epoch' => 3, 'enabled_after' => $at - 60,
            'cursor' => $at - 60, 'next_due' => $at,
        ]);
        if ($busy) {
            $fire = Operation::query()->create([
                'kind' => 'schedule.run', 'target_type' => 'node_schedules', 'target_id' => $node->id, 'node_id' => $node->id,
                'status' => OperationStatus::Running, 'triggered_by' => 'schedule', 'input' => ['id' => $schedule->id],
            ]);
            DB::table('schedule_native_fires')->insert([
                'schedule_id' => $sameSchedule ? $schedule->id : 'other-schedule', 'trigger_epoch' => 3, 'due_at' => $at - 60,
                'operation_id' => $fire->id, 'disposition' => 'admitted',
            ]);
        }
        Http::fake(['http://127.0.0.1/engine/schedule/due' => Http::response(['slots' => [
            ['schedule_id' => $schedule->id, 'definition_revision' => 'definition', 'epoch' => 3, 'lease_epoch' => $leaseEpoch,
                'due_at' => $at, 'seen_next_due' => $at, 'next_due' => $at + 60, 'missed' => $missed],
        ]])]);

        if ($loseLease) {
            $expired = false;
            DB::listen(static function (QueryExecuted $query) use (&$expired, $at): void {
                if (! $expired && str_contains($query->sql, 'schedule_native_material')) {
                    $expired = true;
                    DB::table('schedule_native_lease')->where('id', 1)->update(['expires_at' => $at]);
                }
            });
            expect(fn () => app(RustScheduleDue::class)->dispatch())
                ->toThrow(ResourceOperationException::class, 'The Schedule runtime is unavailable.');
            expect($expired)->toBeTrue()
                ->and(DB::table('schedule_native_lease')->where('id', 1)->value('expires_at'))->toBe($at + 120);
        } else {
            app(RustScheduleDue::class)->dispatch();
            app(RustScheduleDue::class)->dispatch();
        }

        expect(DB::table('schedule_native_fires')->where('schedule_id', $schedule->id)->where('due_at', $at)->pluck('disposition')->all())
            ->toBe($expected === null ? [] : [$expected])
            ->and(DB::table('schedule_native_triggers')->where('schedule_id', $schedule->id)->value('next_due'))
            ->toBe($expected === null ? $at : $at + 60)
            ->and(Operation::query()->where('kind', 'schedule.run')->count())->toBe((int) $busy);
    } finally {
        unlink($key);
    }
})->with([
    'missed slot' => [true, false, false, 4, 'missed'],
    'overlap' => [false, true, true, 4, 'overlap'],
    'concurrency deferral' => [false, true, false, 4, null],
    'unavailable recipient' => [false, false, false, 4, 'unavailable'],
    'lease lost during command admission' => [false, false, false, 4, null, true],
    'stale lease' => [false, false, false, 3, null],
]);
