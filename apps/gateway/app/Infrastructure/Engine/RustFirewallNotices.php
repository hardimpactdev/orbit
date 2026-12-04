<?php

declare(strict_types=1);

namespace App\Infrastructure\Engine;

use App\Data\DatabaseConnections\DatabaseConnectionData;
use App\Data\Nodes\NodeData;
use App\Data\Nodes\NodeUpdatingData;
use App\Domain\Broadcasting\RecordBroadcast;
use App\Domain\Broadcasting\RecordEventBroadcaster;
use App\Domain\Broadcasting\RecordEventType;
use App\Domain\Nodes\NodeUpdateKind;
use App\Domain\Operations\OperationBroadcaster;
use App\Models\DatabaseConnection;
use App\Models\Node;
use App\Models\NodeRole;
use App\Support\ValidatedData;
use Illuminate\Database\Eloquent\Collection;
use Illuminate\Support\Carbon;
use Illuminate\Support\Facades\DB;

final readonly class RustFirewallNotices
{
    public function __construct(private RecordEventBroadcaster $broadcaster) {}

    /** Called by the Gateway's existing machine-bus subscriber, including while the Rust worker is offline. */
    public function relay(): void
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
            if (DB::table('rust_firewall_notices')->where('id', $row->id)->delete() !== 0) {
                $this->deliver((string) $row->type, (string) $row->notice, (string) $row->created_at, (bool) $row->fleet);
            }
        }
    }

    /** Deliver a snapshot already claimed from the durable relay. */
    public function deliver(string $name, string $payload, string $createdAt, bool $fleet): void
    {
        $type = RecordEventType::from($name);
        $notice = ValidatedData::object(json_decode($payload, true, flags: JSON_THROW_ON_ERROR));
        $id = ValidatedData::integer($notice['id']);
        $at = Carbon::parse($createdAt, 'UTC');
        if (in_array($type, [RecordEventType::DatabaseCreated, RecordEventType::DatabaseUpdated], true)) {
            $connection = DatabaseConnection::query()->find($id);
            if ($connection === null) {
                return;
            }
            $notice = DatabaseConnectionData::fromModel($connection)->toArray();
        }
        if ($type === RecordEventType::NodeUpdated) {
            $notice = self::nodeSnapshot($id, $notice);
            if ($notice === null) {
                return;
            }
        }
        $context = ['type' => $type->value, 'id' => $id];
        if ($type === RecordEventType::OperationUpdated) {
            $this->broadcaster->deliver(new RecordBroadcast($type, $id, $notice, OperationBroadcaster::channel($id), $at), $context);
        }
        if ($fleet) {
            $this->broadcaster->deliver(new RecordBroadcast($type, $id, $notice, 'orbit', $at), $context);
        }
    }

    /** @param array<string,mixed> $notice
     * @return array<string,mixed>|null
     */
    public static function nodeSnapshot(int $id, array $notice): ?array
    {
        $node = Node::query()->find($id);
        if ($node === null) {
            return null;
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

        $updates = isset($notice['gateway_release'], $notice['gateway_release_since'])
            ? [$id => new NodeUpdatingData(
                NodeUpdateKind::GatewayRelease,
                ValidatedData::string($notice['gateway_release_since']),
                ValidatedData::integer($notice['gateway_release']),
            )]
            : null;

        return NodeData::fromModel($node, $updates)->toArray();
    }
}
