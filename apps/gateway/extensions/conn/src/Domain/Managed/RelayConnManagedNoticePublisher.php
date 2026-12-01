<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Domain\Managed;

use App\Domain\Broadcasting\RealtimeConnection;
use App\Infrastructure\Engine\EngineBus;
use Illuminate\Broadcasting\PrivateChannel;
use Illuminate\Contracts\Broadcasting\Broadcaster;
use Illuminate\Support\Facades\Broadcast;
use Illuminate\Support\Facades\Log;
use Throwable;

/**
 * Offers the same revision to JetStream and the serving Reverb. A target that misses a notice finds it on its next probe.
 */
final readonly class RelayConnManagedNoticePublisher implements ConnManagedNoticePublisher
{
    public function __construct(private RealtimeConnection $realtime, private EngineBus $bus) {}

    public function publish(string $channel, array $data): bool
    {
        $sent = $this->reverb($channel, $data);
        $this->bus->publishTargetRevocation($data['environment_id'], $data['generation'], $data['revision'], $data['edge_ids']);

        return $sent;
    }

    /** @param array{environment_id: string, generation: int, revision: int, edge_ids: list<int>} $data */
    private function reverb(string $channel, array $data): bool
    {
        try {
            $connection = $this->realtime->resolve();
            if ($connection === null || ! $this->realtime->configureBroadcasting($connection)) {
                return false;
            }
            Broadcast::purge('reverb');
            $broadcaster = Broadcast::connection('reverb');
            if (! $broadcaster instanceof Broadcaster) {
                return false;
            }
            $broadcaster->broadcast([new PrivateChannel(substr($channel, strlen('private-')))], 'conn.authority.revoked', $data);

            return true;
        } catch (Throwable $exception) {
            Log::warning('Failed to publish a managed revocation notice.', ['channel' => $channel, 'exception' => $exception->getMessage()]);

            return false;
        }
    }
}
