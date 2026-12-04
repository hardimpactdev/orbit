<?php

declare(strict_types=1);

namespace App\Domain\Schedules;

use App\Domain\Shared\ResourceOperationException;
use App\Models\Schedule;
use App\Support\ValidatedData;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Http\Client\PendingRequest;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;

final class RustScheduleCron
{
    public const string Owner = 'rust_schedule_v1';

    public static function owns(Schedule $schedule): bool
    {
        return $schedule->runtime_owner === self::Owner;
    }

    public static function placementHash(ScheduleTarget $target): string
    {
        return hash('sha256', json_encode([$target->node->id, $target->user, $target->group, $target->home,
            $target->workingDirectory, $target->shell, $target->loginShell], JSON_THROW_ON_ERROR));
    }

    /** @return array{lease_epoch:int,enabled_after:int,next_due:int}|null */
    public function plan(string $calendar): ?array
    {
        try {
            $reply = $this->client()?->post('http://127.0.0.1/engine/schedule/plan', ['expression' => $calendar]);
        } catch (ConnectionException) {
            return null;
        }
        if ($reply === null || ! $reply->ok()) {
            return null;
        }

        return [
            'lease_epoch' => ValidatedData::integer($reply->json('lease_epoch')),
            'enabled_after' => ValidatedData::integer($reply->json('enabled_after')),
            'next_due' => ValidatedData::integer($reply->json('next_due')),
        ];
    }

    /** @return list<array<string,mixed>> */
    public function due(): array
    {
        try {
            $reply = $this->client()?->get('http://127.0.0.1/engine/schedule/due');
        } catch (ConnectionException) {
            return [];
        }

        $slots = $reply?->ok() === true ? $reply->json('slots') : null;

        return is_array($slots) ? array_values(array_map(ValidatedData::object(...), $slots)) : [];
    }

    public static function writer(): void
    {
        // Acquire SQLite's write reservation before any reads against which admission makes a decision.
        DB::table('schedule_native_lease')->where('id', 0)->update(['epoch' => 0]);
    }

    /** @phpstan-impure */
    public static function ownsLease(int $epoch): bool
    {
        return DB::table('schedule_native_lease')->where('id', 1)->where('epoch', $epoch)->where('expires_at', '>', time())->exists();
    }

    public static function unavailable(): ResourceOperationException
    {
        return new ResourceOperationException('swamp.schedule_publish_unavailable', 'The Schedule runtime is unavailable.', 503);
    }

    private function client(): ?PendingRequest
    {
        $socket = config()->string('orbit.rust_engine_socket');

        return $socket === '' ? null : Http::withoutRedirecting()->connectTimeout(1)->timeout(2)
            ->withOptions(['proxy' => '', 'curl' => [CURLOPT_UNIX_SOCKET_PATH => $socket]]);
    }
}
