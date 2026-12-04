<?php

declare(strict_types=1);

namespace App\Domain\Schedules;

use App\Domain\Operations\OperationIdempotency;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Schedule;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;

final readonly class RustScheduleDue
{
    private const int QueueSeconds = 300;

    public function __construct(
        private RustScheduleCron $cron,
        private RustScheduleRun $run,
        private ScheduleOperationAdmission $admission,
        private OperationIdempotency $idempotency,
    ) {}

    public function dispatch(): void
    {
        foreach ($this->cron->due() as $proposal) {
            $this->claim($proposal);
        }
    }

    /** @param array<string,mixed> $proposal */
    private function claim(array $proposal): void
    {
        DB::transaction(function () use ($proposal): void {
            RustScheduleCron::writer();
            $uuid = ValidatedData::string($proposal['schedule_id']);
            $epoch = ValidatedData::integer($proposal['epoch']);
            $lease = ValidatedData::integer($proposal['lease_epoch']);
            $slot = ValidatedData::integer($proposal['due_at']);
            $next = ValidatedData::integer($proposal['next_due']);
            $now = time();
            if ($slot > $now || $next <= $slot || ! RustScheduleCron::ownsLease($lease)) {
                return;
            }
            $effective = DB::table('schedule_native_effective')->where('schedule_id', $uuid)
                ->where('definition_revision', ValidatedData::string($proposal['definition_revision']))
                ->where('epoch', $epoch)->where('next_due', ValidatedData::integer($proposal['seen_next_due']))->where('cursor', '<', $slot);
            if (! $effective->exists()) {
                return;
            }
            $active = DB::table('schedule_native_fires as fire')->join('operations as operation', 'fire.operation_id', '=', 'operation.id')
                ->whereNotNull('fire.trigger_epoch')->whereNull('operation.finished_at');
            $disposition = match (true) {
                $proposal['missed'] === true || $now - $slot >= self::QueueSeconds => 'missed',
                (clone $active)->where('fire.schedule_id', $uuid)->exists() => 'overlap',
                default => null,
            };
            if ($disposition === null) {
                if ($active->count() >= max(1, config()->integer('orbit.schedule_due_concurrency'))) {
                    return;
                }
                $schedule = Schedule::query()->findOrFail($uuid);
                try {
                    $input = $this->admission->inputFor($schedule, 'run');
                    $key = "schedule-cron:$uuid:$epoch:$slot";
                    $operation = $this->idempotency->under(RustScheduleRun::Kind, $key, hash('sha256', $key),
                        fn () => $this->run->admit($schedule, $input, NativeSchedules::owner($schedule), null, ['epoch' => $epoch, 'due_at' => $slot]));
                    if ($operation === null) {
                        $disposition = 'unavailable';
                    }
                } catch (ResourceOperationException $exception) {
                    // A placement or custody refusal precedes the Run reservation.
                    if (! in_array($exception->errorCode, ['schedule.target_unavailable', 'schedule.target_inactive'], true)) {
                        throw $exception;
                    }
                    $disposition = 'unavailable';
                }
            }
            if (! RustScheduleCron::ownsLease($lease)) {
                throw RustScheduleCron::unavailable();
            }
            if ($disposition !== null) {
                DB::table('schedule_native_fires')->insert([
                    'schedule_id' => $uuid, 'trigger_epoch' => $epoch, 'due_at' => $slot, 'disposition' => $disposition,
                ]);
            }
            DB::table('schedule_native_triggers')->where('schedule_id', $uuid)->where('epoch', $epoch)
                ->update(['cursor' => $slot, 'next_due' => $next]);
        });
    }
}
