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

final readonly class RustFirewallNotices
{
    public function __construct(private RecordEventBroadcaster $broadcaster) {}

    /**
     * Called by the Gateway's existing machine-bus subscriber, including while the Rust worker is offline. A notice is deleted only
     * once the serving Reverb took it, so a failed broadcast is retried on the next tick; the first failure stops the batch to keep
     * the order of an Operation's events. One relay runs at a time, so a notice is sent once unless its delete is lost after the
     * broadcast, or a later channel of the same notice failed; a repeat carries the same record id and sequence.
     */
    public function relay(): void
    {
        Cache::lock('rust-firewall-notices:relay', 60)->get(function (): void {
            $this->relayBatch();
        });
    }

    private function relayBatch(): void
    {
        foreach (DB::table('rust_firewall_notices')->whereNotExists(static function ($query): void {
            $query->selectRaw('1')->from('rust_task_cancel_effects')
                ->whereColumn('created_notice_id', 'rust_firewall_notices.id')
                ->orWhereColumn('updated_notice_id', 'rust_firewall_notices.id');
        })->whereNotExists(static function ($query): void {
            $query->selectRaw('1')->from('rust_cluster_router_unset_notices')
                ->whereColumn('created_notice_id', 'rust_firewall_notices.id')
                ->orWhereColumn('updated_notice_id', 'rust_firewall_notices.id');
        })->orderBy('id')->limit(16)->get() as $row) {
            if (! self::readable((string) $row->type, (string) $row->notice)) {
                // An unreadable notice can never be sent; keeping it would hold back every later one.
                Log::error('Dropped an unreadable Rust record notice.', ['id' => $row->id, 'type' => $row->type]);
            } elseif (! $this->deliver((string) $row->type, (string) $row->notice, (string) $row->created_at, (bool) $row->fleet)) {
                return;
            }
            DB::table('rust_firewall_notices')->where('id', $row->id)->delete();
        }
    }

    private static function readable(string $type, string $notice): bool
    {
        $decoded = json_decode($notice, true);

        return RecordEventType::tryFrom($type) !== null && is_array($decoded) && is_int($decoded['id'] ?? null);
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
