<?php

declare(strict_types=1);

namespace App\Infrastructure\Engine;

use App\Data\Nodes\NodeData;
use App\Domain\Broadcasting\RecordBroadcast;
use App\Domain\Broadcasting\RecordEventBroadcaster;
use App\Domain\Broadcasting\RecordEventType;
use App\Domain\Operations\OperationBroadcaster;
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
        })->orderBy('id')->limit(16)->get() as $row) {
            if (DB::table('rust_firewall_notices')->where('id', $row->id)->delete() !== 0) {
                $this->deliver($row);
            }
        }
    }

    /** Deliver a snapshot already claimed from the durable relay. */
    public function deliver(object $row): void
    {
        $type = RecordEventType::from((string) $row->type);
        $notice = ValidatedData::object(json_decode((string) $row->notice, true, flags: JSON_THROW_ON_ERROR));
        $id = ValidatedData::integer($notice['id']);
        $at = Carbon::parse((string) $row->created_at, 'UTC');
        if ($type === RecordEventType::NodeUpdated) {
            $node = Node::query()->find($id);
            if ($node === null) {
                return;
            }
            // Restore the committed role state even if another role writer has since changed the Node.
            $node->primary_agent = (bool) $notice['primary_agent'];
            $node->setRelation('roles', new Collection(array_map(static fn (array $assignment): NodeRole => (new NodeRole)->newFromBuilder([
                ...$assignment, 'node_id' => $id,
            ]), $notice['assignments'])));
            $notice = NodeData::fromModel($node)->toArray();
        }
        $context = ['type' => $type->value, 'id' => $id];
        if ($type === RecordEventType::OperationUpdated) {
            $this->broadcaster->deliver(new RecordBroadcast($type, $id, $notice, OperationBroadcaster::channel($id), $at), $context);
        }
        if ($row->fleet) {
            $this->broadcaster->deliver(new RecordBroadcast($type, $id, $notice, 'orbit', $at), $context);
        }
    }
}
