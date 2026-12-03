<?php

declare(strict_types=1);

namespace App\Domain\Broadcasting;

use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Log;
use Throwable;

final readonly class RustRecordOutbox
{
    /** The Rust drain takes the lock only while claiming rows, before connecting to Reverb. */
    public static function deferUntilResponse(): void
    {
        if (! config()->boolean('orbit.rust_direct_broadcast')) {
            return;
        }

        $lock = @fopen(config()->string('orbit.home').'/rust-broadcast-response.lock', 'c');
        if ($lock === false) {
            Log::warning('Could not defer Rust broadcasts.', ['broadcast_failures' => 1]);

            return;
        }

        if (! flock($lock, LOCK_SH)) {
            fclose($lock);
            Log::warning('Could not defer Rust broadcasts.', ['broadcast_failures' => 1]);

            return;
        }

        app()->terminating(static fn () => fclose($lock));
    }

    /** @param list<mixed> $snapshot */
    public static function stage(RecordEventType $type, string $channel, array $snapshot): void
    {
        try {
            DB::table('rust_broadcast_outbox')->insert([
                'event' => $type->value,
                'channel' => $channel,
                'snapshot' => json_encode($snapshot, JSON_THROW_ON_ERROR),
            ]);
        } catch (Throwable) {
            Log::warning('Could not stage a Rust record broadcast.', ['broadcast_failures' => 1]);
        }
    }
}
