<?php

declare(strict_types=1);

namespace App\Infrastructure\Engine;

use App\Data\DatabaseConnections\DatabaseConnectionData;
use App\Data\Nodes\NodeData;
use App\Domain\Broadcasting\RecordBroadcast;
use App\Domain\Broadcasting\RecordEventBroadcaster;
use App\Domain\Broadcasting\RecordEventType;
use App\Domain\Operations\OperationBroadcaster;
use App\Models\DatabaseConnection;
use App\Models\Node;
use App\Models\NodeRole;
use App\Support\ValidatedData;
use Illuminate\Database\Eloquent\Collection;
use Illuminate\Support\Carbon;
use Illuminate\Support\Facades\Cache;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Log;
use Throwable;

final class RustFirewallNotices
{
    /** A notice that still cannot be built after this long is dropped, so its record's later notices go on. */
    private const int DropUnbuiltAfterSeconds = 600;

    /** After the serving Reverb refused a broadcast, the relay rests this long, so an outage does not slow every engine tick. */
    private const float PauseAfterFailedBroadcastSeconds = 10.0;

    private float $resumeAt = 0.0;

    /** @var array<int, true> The notice rows whose `orbit` event this process already published to the machine bus. */
    private array $busPublished = [];

    /** While Reverb rests: every notice row up to this id is already on the bus, or gone. */
    private int $busThrough = 0;

    public function __construct(private readonly RecordEventBroadcaster $broadcaster) {}

    /**
     * Called by the Gateway's existing machine-bus subscriber, including while the Rust worker is offline. A notice is deleted only
     * once the serving Reverb took it, so a failed broadcast is retried on the next tick; the first failure stops the batch to keep
     * the order of an Operation's events. One relay runs at a time, so a notice is sent once unless its delete is lost after the
     * broadcast, or a later channel of the same notice failed; a repeat carries the same record id and sequence.
     */
    public function relay(): void
    {
        Cache::lock('rust-firewall-notices:relay', 60)->get(function (): void {
            $this->relayBatch(hrtime(true) / 1e9 >= $this->resumeAt);
        });
    }

    /**
     * One pass over the oldest notices, for two transports. The machine bus (NATS `EVENTS`) gets each notice's `orbit` event once,
     * in id order, whatever Reverb does; `$busPublished` remembers the rows it has in this process. Reverb gets each notice in id
     * order until it refuses one: then only Reverb waits behind it, rests for PauseAfterFailedBroadcastSeconds, and the passes in
     * between do bus work only. A row is deleted once both have it.
     *
     * A notice that cannot be built (its record lookup or snapshot throws) is reported and kept, and its record's later notices
     * wait behind it in this pass on both transports, while other records' notices go on; once it is older than
     * DropUnbuiltAfterSeconds it is dropped.
     */
    private function relayBatch(bool $reverbOpen): void
    {
        $query = DB::table('rust_firewall_notices')->whereNotExists(static function ($query): void {
            $query->selectRaw('1')->from('rust_task_cancel_effects')
                ->whereColumn('created_notice_id', 'rust_firewall_notices.id')
                ->orWhereColumn('updated_notice_id', 'rust_firewall_notices.id');
        })->whereNotExists(static function ($query): void {
            $query->selectRaw('1')->from('rust_cluster_router_unset_notices')
                ->whereColumn('created_notice_id', 'rust_firewall_notices.id')
                ->orWhereColumn('updated_notice_id', 'rust_firewall_notices.id');
        });
        if (! $reverbOpen) {
            // Reverb rests: only notices after the bus cursor can need bus work. One bound value, however long the outage.
            $query->where('id', '>', $this->busThrough);
        }
        $held = [];
        // In a resting pass the cursor follows the rows the bus has, up to the first one held back, and stays below every notice a
        // cancel or router-unset batch still hides, so that notice is not left behind the cursor once the batch releases it.
        $advance = ! $reverbOpen;
        $hidden = $advance ? self::lowestHidden() : null;
        foreach ($query->orderBy('id')->limit(16)->get() as $row) {
            $id = (int) $row->id;
            $record = self::record((string) $row->type, (string) $row->notice);
            if ($record === null) {
                // An unreadable notice can never be sent; keeping it would hold back every later one.
                Log::error('Dropped an unreadable Rust record notice.', ['id' => $id, 'type' => $row->type]);
                $this->forget($id);

                continue;
            }
            if (isset($held[$record])) {
                $advance = false;

                continue;
            }
            try {
                $broadcasts = $this->broadcasts((string) $row->type, (string) $row->notice, (string) $row->created_at, (bool) $row->fleet);
            } catch (Throwable $exception) {
                if (Carbon::parse((string) $row->created_at, 'UTC')->addSeconds(self::DropUnbuiltAfterSeconds)->isPast()) {
                    Log::error('Dropped a Rust record notice that could not be built.', ['id' => $id, 'type' => $row->type, 'exception' => $exception->getMessage()]);
                    $this->forget($id);

                    continue;
                }
                report($exception);
                $held[$record] = true;
                $advance = false;

                continue;
            }
            if (! isset($this->busPublished[$id])) {
                foreach ($broadcasts as $broadcast) {
                    $this->broadcaster->publishBus($broadcast);
                }
                $this->busPublished[$id] = true;
            }
            if ($advance) {
                $this->busThrough = $hidden === null ? $id : min($id, $hidden - 1);
            }
            if (! $reverbOpen) {
                continue;
            }
            foreach ($broadcasts as $broadcast) {
                if (! $this->broadcaster->deliverReverb($broadcast, ['type' => $broadcast->type->value, 'id' => $broadcast->id])) {
                    $reverbOpen = false;
                    $this->resumeAt = hrtime(true) / 1e9 + self::PauseAfterFailedBroadcastSeconds;

                    continue 2;
                }
            }
            $this->forget($id);
        }
    }

    /** The lowest notice id a task-cancel or router-unset batch still holds back from the relay, or null when none does. */
    private static function lowestHidden(): ?int
    {
        $lowest = null;
        foreach (['rust_task_cancel_effects', 'rust_cluster_router_unset_notices'] as $table) {
            foreach (['created_notice_id', 'updated_notice_id'] as $column) {
                $value = DB::table($table)->min($column);
                if (is_numeric($value)) {
                    $lowest = min($lowest ?? (int) $value, (int) $value);
                }
            }
        }

        return $lowest;
    }

    private function forget(int $id): void
    {
        DB::table('rust_firewall_notices')->where('id', $id)->delete();
        unset($this->busPublished[$id]);
    }

    /** The record a notice is about, such as `operation:7`, or null when the notice cannot be read. */
    private static function record(string $type, string $notice): ?string
    {
        $decoded = json_decode($notice, true);
        if (RecordEventType::tryFrom($type) === null || ! is_array($decoded) || ! is_int($decoded['id'] ?? null)) {
            return null;
        }

        return strstr($type, '.', true).':'.$decoded['id'];
    }

    /** Deliver a snapshot at once on both transports: whether every channel's serving Reverb took it. */
    public function deliver(string $name, string $payload, string $createdAt, bool $fleet): bool
    {
        foreach ($this->broadcasts($name, $payload, $createdAt, $fleet) as $broadcast) {
            if (! $this->broadcaster->deliver($broadcast, ['type' => $broadcast->type->value, 'id' => $broadcast->id])) {
                return false;
            }
        }

        return true;
    }

    /**
     * The events one notice sends, in order: an Operation update on its own channel first, then the `orbit` event. A record that is
     * gone sends nothing.
     *
     * @return list<RecordBroadcast>
     */
    private function broadcasts(string $name, string $payload, string $createdAt, bool $fleet): array
    {
        $type = RecordEventType::from($name);
        $notice = ValidatedData::object(json_decode($payload, true, flags: JSON_THROW_ON_ERROR));
        $id = ValidatedData::integer($notice['id']);
        $at = Carbon::parse($createdAt, 'UTC');
        if (in_array($type, [RecordEventType::DatabaseCreated, RecordEventType::DatabaseUpdated], true)) {
            $connection = DatabaseConnection::query()->find($id);
            if ($connection === null) {
                return [];
            }
            $notice = DatabaseConnectionData::fromModel($connection)->toArray();
        }
        if ($type === RecordEventType::NodeUpdated) {
            $node = Node::query()->find($id);
            if ($node === null) {
                return [];
            }
            // Restore the committed role state even if another role writer has since changed the Node.
            $node->primary_agent = (bool) $notice['primary_agent'];
            $roles = [];
            $assignments = $notice['assignments'] ?? null;
            if (is_array($assignments)) {
                foreach ($assignments as $assignment) {
                    $roles[] = (new NodeRole)->newFromBuilder([...ValidatedData::object($assignment), 'node_id' => $id]);
                }
            }
            $node->setRelation('roles', new Collection($roles));
            $notice = NodeData::fromModel($node)->toArray();
        }
        $broadcasts = [];
        if ($type === RecordEventType::OperationUpdated) {
            $broadcasts[] = new RecordBroadcast($type, $id, $notice, OperationBroadcaster::channel($id), $at);
        }
        if ($fleet) {
            $broadcasts[] = new RecordBroadcast($type, $id, $notice, 'orbit', $at);
        }

        return $broadcasts;
    }
}
