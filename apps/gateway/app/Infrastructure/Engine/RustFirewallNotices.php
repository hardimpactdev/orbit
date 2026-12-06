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

    public function __construct(private readonly RecordEventBroadcaster $broadcaster) {}

    /**
     * Called by the Gateway's existing machine-bus subscriber, including while the Rust worker is offline. A notice is deleted only
     * once the serving Reverb took it, so a failed broadcast is retried on the next tick; the first failure stops the batch to keep
     * the order of an Operation's events. One relay runs at a time, so a notice is sent once unless its delete is lost after the
     * broadcast, or a later channel of the same notice failed; a repeat carries the same record id and sequence.
     */
    public function relay(): void
    {
        if (hrtime(true) / 1e9 < $this->resumeAt) {
            return;
        }
        Cache::lock('rust-firewall-notices:relay', 60)->get(function (): void {
            if (! $this->relayBatch()) {
                $this->resumeAt = hrtime(true) / 1e9 + self::PauseAfterFailedBroadcastSeconds;
            }
        });
    }

    /**
     * One pass over the oldest notices: false when the serving Reverb refused a broadcast. A notice that cannot be built (its
     * record lookup or snapshot throws) is reported and kept, and its record's later notices wait behind it in this pass, while
     * other records' notices go on; once it is older than DropUnbuiltAfterSeconds it is dropped.
     */
    private function relayBatch(): bool
    {
        $held = [];
        foreach (DB::table('rust_firewall_notices')->whereNotExists(static function ($query): void {
            $query->selectRaw('1')->from('rust_task_cancel_effects')
                ->whereColumn('created_notice_id', 'rust_firewall_notices.id')
                ->orWhereColumn('updated_notice_id', 'rust_firewall_notices.id');
        })->whereNotExists(static function ($query): void {
            $query->selectRaw('1')->from('rust_cluster_router_unset_notices')
                ->whereColumn('created_notice_id', 'rust_firewall_notices.id')
                ->orWhereColumn('updated_notice_id', 'rust_firewall_notices.id');
        })->orderBy('id')->limit(16)->get() as $row) {
            $record = self::record((string) $row->type, (string) $row->notice);
            if ($record === null) {
                // An unreadable notice can never be sent; keeping it would hold back every later one.
                Log::error('Dropped an unreadable Rust record notice.', ['id' => $row->id, 'type' => $row->type]);
                DB::table('rust_firewall_notices')->where('id', $row->id)->delete();

                continue;
            }
            if (isset($held[$record])) {
                continue;
            }
            try {
                $delivered = $this->deliver((string) $row->type, (string) $row->notice, (string) $row->created_at, (bool) $row->fleet);
            } catch (Throwable $exception) {
                if (Carbon::parse((string) $row->created_at, 'UTC')->addSeconds(self::DropUnbuiltAfterSeconds)->isPast()) {
                    Log::error('Dropped a Rust record notice that could not be built.', ['id' => $row->id, 'type' => $row->type, 'exception' => $exception->getMessage()]);
                    DB::table('rust_firewall_notices')->where('id', $row->id)->delete();

                    continue;
                }
                report($exception);
                $held[$record] = true;

                continue;
            }
            if (! $delivered) {
                return false;
            }
            DB::table('rust_firewall_notices')->where('id', $row->id)->delete();
        }

        return true;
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

    /** Deliver a snapshot of the durable relay: whether every channel's serving Reverb took it. A record that is gone sends nothing. */
    public function deliver(string $name, string $payload, string $createdAt, bool $fleet): bool
    {
        $type = RecordEventType::from($name);
        $notice = ValidatedData::object(json_decode($payload, true, flags: JSON_THROW_ON_ERROR));
        $id = ValidatedData::integer($notice['id']);
        $at = Carbon::parse($createdAt, 'UTC');
        if (in_array($type, [RecordEventType::DatabaseCreated, RecordEventType::DatabaseUpdated], true)) {
            $connection = DatabaseConnection::query()->find($id);
            if ($connection === null) {
                return true;
            }
            $notice = DatabaseConnectionData::fromModel($connection)->toArray();
        }
        if ($type === RecordEventType::NodeUpdated) {
            $node = Node::query()->find($id);
            if ($node === null) {
                return true;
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
        $context = ['type' => $type->value, 'id' => $id];
        $delivered = true;
        if ($type === RecordEventType::OperationUpdated) {
            $delivered = $this->broadcaster->deliver(new RecordBroadcast($type, $id, $notice, OperationBroadcaster::channel($id), $at), $context);
        }
        if ($delivered && $fleet) {
            $delivered = $this->broadcaster->deliver(new RecordBroadcast($type, $id, $notice, 'orbit', $at), $context);
        }

        return $delivered;
    }
}
