<?php

declare(strict_types=1);

namespace App\Data\Broadcasting;

use Spatie\LaravelData\Attributes\MapOutputName;
use Spatie\LaravelData\Data;
use Spatie\LaravelData\Mappers\SnakeCaseMapper;
use Spatie\LaravelData\Optional;

/**
 * What a CLI needs to connect to Reverb on its own: the WebSocket URL, the
 * Reverb app key, and the one channel every record event broadcasts on.
 * `url` and `key` are null when broadcasting is not configured. `nats_url` is
 * the bus's WebSocket URL, present when the Gateway serves one.
 */
#[MapOutputName(SnakeCaseMapper::class)]
final class RealtimeConfigData extends Data
{
    public function __construct(
        public ?string $url,
        public ?string $key,
        public string $channel,
        public string|Optional $natsUrl,
        /**
         * The same value as `nats_url`, a temporary alias that `conn-server 0.6.6` reads. Remove it once no Node runs
         * `conn-server 0.6.6`.
         */
        public string|Optional $relayUrl,
    ) {}
}
