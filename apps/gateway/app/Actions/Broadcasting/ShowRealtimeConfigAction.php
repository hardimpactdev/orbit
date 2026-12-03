<?php

declare(strict_types=1);

namespace App\Actions\Broadcasting;

use App\Data\Broadcasting\RealtimeConfigData;
use App\Domain\Broadcasting\RealtimeConnection;
use App\Infrastructure\Engine\GatewayBus;
use Spatie\LaravelData\Optional;

final readonly class ShowRealtimeConfigAction
{
    public function __construct(
        private RealtimeConnection $realtime,
    ) {}

    public function execute(): RealtimeConfigData
    {
        $connection = $this->realtime->resolve();
        $natsUrl = GatewayBus::natsUrl() ?? Optional::create();

        return new RealtimeConfigData(
            url: $connection?->url(),
            key: $connection?->key,
            channel: 'orbit',
            natsUrl: $natsUrl,
            relayUrl: $natsUrl,
        );
    }
}
