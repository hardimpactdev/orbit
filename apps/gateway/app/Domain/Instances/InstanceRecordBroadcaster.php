<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Data\Instances\InstanceData;
use App\Domain\Broadcasting\RecordEventBroadcaster;
use App\Domain\Broadcasting\RecordEventType;
use App\Models\Instance;
use Illuminate\Support\Facades\DB;

/** Publishes Instance record changes produced by Operation settlement. */
final readonly class InstanceRecordBroadcaster
{
    public function __construct(private RecordEventBroadcaster $broadcaster) {}

    public function updated(Instance $instance, bool $rustOwned): void
    {
        $snapshot = InstanceData::fromModel($instance->load(['project', 'node', 'routes.targets']))->toArray();
        $this->publish(RecordEventType::InstanceUpdated, $instance->id, $snapshot, $rustOwned);
    }

    public function deleted(int $id, bool $rustOwned): void
    {
        $this->publish(RecordEventType::InstanceDeleted, $id, ['id' => $id], $rustOwned);
    }

    /** @param array<string, mixed> $snapshot */
    private function publish(RecordEventType $type, int $id, array $snapshot, bool $rustOwned): void
    {
        if (! $rustOwned || ! config()->boolean('orbit.rust_direct_broadcast')) {
            $this->broadcaster->broadcast($type, $id, $snapshot);

            return;
        }

        DB::table('rust_broadcast_outbox')->insert([
            'event' => $type->value,
            'channel' => 'orbit',
            'snapshot' => json_encode($snapshot, JSON_THROW_ON_ERROR),
        ]);
    }
}
